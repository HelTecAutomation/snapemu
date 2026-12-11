pub mod gateway;

mod platform;

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::task::{ready, Context, Poll};
use std::time::Duration;
use crate::man::data::DownloadData;
use crate::man::lora::{LoRaGate, LoRaNode, LoRaNodeManager};
use crate::protocol::lora::payload::LoRaPayload;
use crate::service::lorawan_node::PushData;
use base64::Engine;
use common_define::db::{
    DeviceAuthorityColumn, DeviceAuthorityEntity, DeviceLoraGateColumn, DeviceLoraGateEntity, Eui,
    LoRaAddr,
};
use device_info::lorawan::NodeInfo;
use lorawan::parser::{AsPhyPayloadBytes, DataHeader};
use once_cell::sync::Lazy;
use prost::Message;
use tokio::sync::oneshot;
use tonic::{Request, Response, Status};
use tracing::debug;
use common_define::{lorawan_bridge, Id};
use common_define::lorawan_bridge::GatewayUpData;
use common_define::product::ShareType;
use device_info::snap::SnapDeviceInfo;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use snap_proto::manager::{DownloadMessage, DownloadResponse, LogRequest, LogResponse, DeviceIdentity, LogType, GwConfigRequest, GwConfig, UpdateConfigRequest, ResultStatus};
use utils::base64::EncodeBase64;
use crate::GLOBAL_STATE;
use crate::man::gw::{DataWrapper, GwCmd};
use crate::man::redis_client::RedisClient;
use crate::protocol::snap::DownJson;

#[derive(Debug, thiserror::Error)]
pub enum EventError {
    #[error(transparent)]
    Send(#[from] tokio::sync::broadcast::error::SendError<LogResponse>)
}
pub struct DeviceEventSender {
    tx: tokio::sync::broadcast::Sender<Result<LogResponse, tonic::Status>>
}

pub struct BroadcastStreamWrapper<T>(tokio_stream::wrappers::BroadcastStream<T>);

impl<T: 'static + Clone + Send> tokio_stream::Stream for BroadcastStreamWrapper<T> {
    type Item = T;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = Pin::new(&mut self.get_mut().0);
        let res = ready!(this.poll_next(cx));
        match res {
            Some(Ok(res)) => Poll::Ready(Some(res)),
            Some(Err(_e)) => Poll::Pending,
            None => Poll::Ready(None)
        }

    }
}

pub struct DeviceManagerServer {
    tx: tokio::sync::broadcast::Sender<Result<LogResponse, tonic::Status>>
}

impl DeviceManagerServer {
    pub fn new(tx: tokio::sync::broadcast::Sender<Result<LogResponse, tonic::Status>>) -> DeviceManagerServer {
        Self {
            tx
        }
    }
}

struct ConfigWaiter {
    user_id: Id,
    sender: oneshot::Sender<GwConfig>,
}

static CONFIG_CACHE: Lazy<Mutex<HashMap<(Id, u32), ConfigWaiter>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn insert_config_waiter(device_id: Id, user_id: Id, key: u32, sender: oneshot::Sender<GwConfig>) {
    CONFIG_CACHE.lock().unwrap().insert((device_id, key), ConfigWaiter { user_id, sender });
}

fn remove_config_waiter(device_id: &Id, key: u32) -> Option<ConfigWaiter> {
    CONFIG_CACHE.lock().unwrap().remove(&(*device_id, key))
}

pub fn config_cache(device_id: &Id, user_id: &Id, key: u32) -> Option<oneshot::Sender<GwConfig>> {
    let mut cache = CONFIG_CACHE.lock().unwrap();
    let cache_key = (*device_id, key);
    if cache.get(&cache_key).is_some_and(|waiter| waiter.user_id == *user_id) {
        cache.remove(&cache_key).map(|waiter| waiter.sender)
    } else {
        None
    }
}

fn expire_config_waiter(device_id: Id, key: u32) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(6)).await;
        drop(remove_config_waiter(&device_id, key));
    });
}

fn next_id() -> u32 {
    static ID: AtomicU32 = AtomicU32::new(0);
    ID.fetch_add(1, Ordering::Relaxed)
}

async fn authorize_gateway_request(
    device_id: Id,
    eui: Eui,
    user_id: Id,
    require_modify: bool,
) -> Result<(), Status> {
    let gateway = DeviceLoraGateEntity::find()
        .filter(DeviceLoraGateColumn::Eui.eq(eui))
        .one(&GLOBAL_STATE.db)
        .await
        .map_err(|_| Status::internal("failed to validate gateway identity"))?
        .filter(|gateway| gateway.device_id == device_id)
        .ok_or_else(|| Status::permission_denied("gateway identity does not match"))?;

    let authority = DeviceAuthorityEntity::find()
        .filter(
            DeviceAuthorityColumn::DeviceId
                .eq(gateway.device_id)
                .and(DeviceAuthorityColumn::ShareId.eq(user_id))
                .and(DeviceAuthorityColumn::ShareType.eq(ShareType::User.as_ref())),
        )
        .one(&GLOBAL_STATE.db)
        .await
        .map_err(|_| Status::internal("failed to validate gateway permission"))?
        .ok_or_else(|| Status::permission_denied("gateway permission was not found"))?;

    if require_modify && !authority.modify {
        return Err(Status::permission_denied("gateway modify permission is required"));
    }
    Ok(())
}

#[tonic::async_trait]
impl snap_proto::manager::manager_server::Manager for DeviceManagerServer {

    type LogsStream = BroadcastStreamWrapper<Result<LogResponse, tonic::Status>>;
    async fn logs(&self, _request: tonic::Request<LogRequest>) -> Result<tonic::Response<Self::LogsStream>, tonic::Status> {
        Ok(tonic::Response::new(BroadcastStreamWrapper(tokio_stream::wrappers::BroadcastStream::new(self.tx.subscribe()))))
    }

    async fn download(&self, request: tonic::Request<DownloadMessage>) -> Result<tonic::Response<DownloadResponse>, tonic::Status> {
        let request = request.into_inner();
        let identity =
            request.identity.ok_or_else(|| Status::invalid_argument("identity is required"))?;
        let device_id = Id(identity.id);
        let eui = Eui(identity.eui);
        let port = u8::try_from(request.port)
            .map_err(|_| Status::invalid_argument("port must be between 0 and 255"))?;
        let data = base64::engine::general_purpose::STANDARD
            .decode(request.message.as_slice())
            .map_err(|_| Status::invalid_argument("message is not valid base64"))?;

        if let Some(node) = LoRaNodeManager::get_node_by_eui(eui)
            .await
            .map_err(|_| Status::internal("failed to load LoRa device"))?
        {
            if node.info.device_id != device_id {
                return Err(Status::permission_denied("identity does not match the LoRa device"));
            }
            node.dispatch_task_now(DownloadData::new_data_with_id(data, 1, port))
                .await
                .map_err(|_| Status::unavailable("failed to schedule LoRa downlink"))?;
            return Ok(Response::new(DownloadResponse {
                identity: Some(identity),
                result: ResultStatus::Ok as _,
                message: "Ok".to_owned(),
            }));
        }

        let mut conn = RedisClient::get_client()
            .get_multiplexed_conn()
            .await
            .map_err(|_| Status::internal("failed to connect to Redis"))?;
        let snap = SnapDeviceInfo::load(eui, &mut conn)
            .await
            .map_err(|_| Status::internal("failed to load Snap device"))?
            .ok_or_else(|| Status::not_found("device was not found"))?;
        if snap.id != device_id {
            return Err(Status::permission_denied("identity does not match the Snap device"));
        }
        let down_link = snap
            .down
            .ok_or_else(|| Status::failed_precondition("Snap downlink topic is unavailable"))?;
        let freq = snap
            .freq
            .ok_or_else(|| Status::failed_precondition("Snap frequency is unavailable"))?;
        let down_count = SnapDeviceInfo::reserve_down_count(eui, &mut conn)
            .await
            .map_err(|_| Status::internal("failed to reserve Snap downlink counter"))?;
        let encoded = crate::protocol::snap::DownloadData::new_with_eui(eui)
            .set_port(port)
            .set_counter(down_count)
            .encode_payload(&data, &snap.key)
            .map_err(|_| Status::internal("failed to encode Snap downlink"))?;
        let payload =
            serde_json::to_string(&DownJson { token: rand::random(), freq, data: encoded })
                .map_err(|_| Status::internal("failed to serialize Snap downlink"))?;
        GLOBAL_STATE
            .mq
            .publish(crate::integration::mqtt::MqttMessage::new(payload, down_link))
            .await
            .map_err(|_| Status::unavailable("failed to publish Snap downlink"))?;

        Ok(Response::new(DownloadResponse {
            identity: Some(identity),
            result: ResultStatus::Ok as _,
            message: "Ok".to_owned(),
        }))
    }
    async fn config(&self, request: Request<GwConfigRequest>) -> Result<Response<GwConfig>, Status> {
        let request = request.into_inner();
        let user_id = Id(request.user_id);
        if let Some(identity) = request.identity {
            let device_id = Id(identity.id);
            let (tx, rx) = oneshot::channel();
            let key = next_id();
            let eui = Eui(identity.eui);
            authorize_gateway_request(device_id, eui, user_id, false).await?;
            let topic = format!("user/{}/gw/{}/down", user_id, eui);
            let cmd = GwCmd::Config(DataWrapper::new(key, ()));
            let payload = serde_json::to_string(&cmd)
                .map_err(|_| Status::internal("failed to serialize config request"))?;
            insert_config_waiter(device_id, user_id, key, tx);
            expire_config_waiter(device_id, key);
            if GLOBAL_STATE
                .mq
                .publish(crate::integration::mqtt::MqttMessage::new(payload, topic))
                .await
                .is_err()
            {
                drop(remove_config_waiter(&device_id, key));
                return Err(Status::unavailable("failed to publish config request"));
            }
            let config = match tokio::time::timeout(Duration::from_secs(5), rx).await {
                Ok(Ok(config)) => config,
                Ok(Err(_)) => {
                    drop(remove_config_waiter(&device_id, key));
                    debug!(device_id = %device_id, request_id = key, "config response channel closed");
                    return Err(Status::unavailable("config response channel closed"));
                }
                Err(_) => {
                    drop(remove_config_waiter(&device_id, key));
                    return Err(Status::deadline_exceeded("config request timed out"));
                }
            };
            drop(remove_config_waiter(&device_id, key));
            Ok(Response::new(config))
        } else { Err(Status::not_found("Identity not found")) }
    }

    async fn update_config(&self, request: Request<UpdateConfigRequest>) -> Result<Response<GwConfig>, Status> {
        let request = request.into_inner();
        let user_id = Id(request.user_id);
        if let (Some(identity), Some(config) ) = (request.identity, request.config) {
            let device_id = Id(identity.id);
            let (tx, rx) = oneshot::channel();
            let key = next_id();
            let eui = Eui(identity.eui);
            authorize_gateway_request(device_id, eui, user_id, true).await?;
            let topic = format!("user/{}/gw/{}/down", user_id, eui);
            let cmd = GwCmd::UpdateConfig(DataWrapper::new(key, config));
            let payload = serde_json::to_string(&cmd)
                .map_err(|_| Status::internal("failed to serialize config update"))?;
            insert_config_waiter(device_id, user_id, key, tx);
            expire_config_waiter(device_id, key);
            if GLOBAL_STATE
                .mq
                .publish(crate::integration::mqtt::MqttMessage::new(payload, topic))
                .await
                .is_err()
            {
                drop(remove_config_waiter(&device_id, key));
                return Err(Status::unavailable("failed to publish config update"));
            }
            let config = match tokio::time::timeout(Duration::from_secs(5), rx).await {
                Ok(Ok(config)) => config,
                Ok(Err(_)) => {
                    drop(remove_config_waiter(&device_id, key));
                    debug!(device_id = %device_id, request_id = key, "config update response channel closed");
                    return Err(Status::unavailable("config update response channel closed"));
                }
                Err(_) => {
                    drop(remove_config_waiter(&device_id, key));
                    return Err(Status::deadline_exceeded("config update timed out"));
                }
            };
            drop(remove_config_waiter(&device_id, key));
            Ok(Response::new(config))
        } else {
            Err(Status::internal("Invalid UpdateConfigRequest"))
        }
    }
}

impl DeviceEventSender {

    pub fn new(tx: tokio::sync::broadcast::Sender<Result<LogResponse, tonic::Status>>) -> Self {
        Self { tx }
    }
    pub(crate) async fn lora_gateway_status(
        &self,
        gate: &LoRaGate,
        state: GatewayUpData
    )  {
        if let lorawan_bridge::GatewayEventType::Status(st)  = state.event {
            let payload = snap_proto::event::LoRaGatewayStatus {
                time: st.time,
                lati: st.lati,
                long: st.long,
                alti: st.alti,
                rxnb: st.rxnb,
                rxok: st.rxok,
                rwfw: st.rwfw,
                ackr: st.ackr,
                dwnb: st.dwnb,
                txnb: st.txnb,
            };

            let _ = self.tx.send(Ok(LogResponse {
                identity: Some(DeviceIdentity { id: gate.id.0, eui: gate.eui.0 }),
                log_type: LogType::LoRaGatewayStatus as _,
                payload: payload.encode_length_delimited_to_vec(),
            }));
        }
    }
    pub(crate) async fn lora_node_join_request(
        &self,
        _data: &PushData,
        device: &NodeInfo,
    ) {

        let payload = snap_proto::event::LoRaNodeJoinRequest {
            app_eui: device.app_eui.0,
            dev_eui: device.dev_eui.0,
            time: chrono::Utc::now().timestamp_millis(),
        };
        let _ = self.tx.send(Ok(LogResponse {
            identity: Some(DeviceIdentity { id: device.device_id.0, eui: device.dev_eui.0 }),
            log_type: LogType::LoRaNodeJoinRequest as _,
            payload: payload.encode_length_delimited_to_vec(),
        }));
    }

    pub(crate) async fn lora_node_join_accept(
        &self,
        addr: LoRaAddr,
        device: &NodeInfo,
    ) {
        let payload = snap_proto::event::LoRaNodeJoinAccept {
            dev_addr: addr.0,
            time: chrono::Utc::now().timestamp_millis(),
        };
        let _ = self.tx.send(Ok(LogResponse {
            identity: Some(DeviceIdentity { id: device.device_id.0, eui: device.dev_eui.0 }),
            log_type: LogType::LoRaNodeJoinAccept as _,
            payload: payload.encode_length_delimited_to_vec(),
        }));
    }

    pub(crate) async fn lora_node_uplink_data(
        &self,
        header: &LoRaPayload,
        device: &LoRaNode,
        gateway: &PushData,
        data: &[u8],
    ) {
        let gateway = snap_proto::event::GatewayRxStatus {
            id: gateway.gateway.0,
            eui: gateway.eui.0,
            time: gateway.time.timestamp_millis() as i64,
            rssi: gateway.pk.rssi,
            snr: gateway.pk.lsnr,
        };
        let payload = snap_proto::event::LoRaNodeUplinkData {
            dev_addr: device.info.dev_addr.0,
            confirm: header.is_confirmed(),
            f_port: header.f_port().unwrap_or_default() as _,
            f_cnt: header.fhdr().fcnt() as _,
            payload: Some(header.as_bytes().encode_base64()),
            decoded_payload: Some(data.encode_base64()),
            gateway: Some(gateway),
            time: chrono::Utc::now().timestamp_millis(),
        };
        let _ = self.tx.send(Ok(LogResponse {
            identity: Some(DeviceIdentity { id: device.info.device_id.0, eui: device.info.dev_eui.0 }),
            log_type: LogType::LoRaNodeUplinkData as _,
            payload: payload.encode_length_delimited_to_vec(),
        }));

    }

    pub(crate) async fn lora_node_downlink_data(
        &self,
        _data: &PushData,
        device: &NodeInfo,
        down: Option<&DownloadData>,
    ) {
        let payload = snap_proto::event::LoRaNodeDownLinkData {
            confirm: false,
            f_port: down.map(|i| i.port).unwrap_or(2) as i32,
            bytes: down.map(|i| {
                base64::engine::general_purpose::STANDARD.encode(i.bytes.as_ref())
            }),
            time: chrono::Utc::now().timestamp_millis(),
        };
        let _ = self.tx.send(Ok(LogResponse {
            identity: Some(DeviceIdentity { id: device.device_id.0, eui: device.dev_eui.0 }),
            log_type: LogType::LoRaNodeJoinAccept as _,
            payload: payload.encode_length_delimited_to_vec(),
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::{config_cache, insert_config_waiter, next_id};
    use common_define::Id;
    use tokio::sync::oneshot;

    #[test]
    fn config_waiter_checks_user_and_removes_only_requested_key() {
        let device_id = Id(u64::MAX - 1);
        let user_id = Id(u64::MAX - 2);
        let other_user_id = Id(u64::MAX - 3);
        let first_key = next_id();
        let second_key = next_id();
        let (first_tx, _first_rx) = oneshot::channel();
        let (second_tx, _second_rx) = oneshot::channel();
        insert_config_waiter(device_id, user_id, first_key, first_tx);
        insert_config_waiter(device_id, user_id, second_key, second_tx);

        assert!(config_cache(&device_id, &other_user_id, first_key).is_none());
        assert!(config_cache(&device_id, &user_id, first_key).is_some());
        assert!(config_cache(&device_id, &user_id, second_key).is_some());
    }
}
