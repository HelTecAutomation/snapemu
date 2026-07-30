use crate::event::config_cache;
use crate::man::downlink::DownlinkRequest;
use crate::man::gw::{DataWrapper, GwCmdResponse};
use crate::man::lora::LoRaNodeManager;
use crate::man::Id;
use crate::protocol::mqtt::{LinkRx, LinkTx, Notification};
use crate::{DeviceError, DeviceResult, GLOBAL_DOWNLOAD_RESPONSE, GLOBAL_STATE};
use base64::Engine;
use common_define::db::{DbErr, DeviceLoraGateColumn, DeviceLoraGateEntity, Eui};
use common_define::event::DownloadMessage;
use derive_new::new;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, warn};

#[derive(Debug, Deserialize, Serialize)]
pub struct ForwardResult {
    pub port: u8,
    pub payload: String,
    pub status: i32,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ForwardPayload {
    pub port: u8,
    pub payload: String,
    #[serde(default = "_default_timeout")]
    pub timeout: u32,
}

fn _default_timeout() -> u32 {
    10
}

const MAX_SEND_SIZE: usize = 900;

#[derive(Debug, new)]
pub struct MqttMessage {
    pub topic: String,
    pub payload: bytes::Bytes,
}

pub struct MqPublisher {
    client: Mutex<LinkTx>,
}

#[derive(Debug, thiserror::Error)]
pub enum MqttError {
    #[error("UserNotFound")]
    UserNotFound,
    #[error("EuiNotFound")]
    EuiNotFound,
    #[error("TopicNotFound")]
    TopicNotFound,
    #[error("ActionNotFound")]
    ActionNotFound,
    #[error("DbErr {0}")]
    DbErr(#[from] DbErr),
    #[error("serde_json {0}")]
    SerdeError(#[from] serde_json::Error),
    #[error("SeaDb {0}")]
    SeaDb(#[from] sea_orm::DbErr),
    #[error("DeviceError {0}")]
    DeviceError(#[from] DeviceError),
    #[error("Downlink dispatcher is unavailable")]
    DownlinkUnavailable,
    #[error("Invalid downlink response timeout: {0}")]
    InvalidTimeout(u32),
}

impl MqPublisher {
    pub fn new(client: LinkTx) -> MqPublisher {
        MqPublisher { client: Mutex::new(client) }
    }
    pub async fn publish(&self, message: crate::integration::mqtt::MqttMessage) -> DeviceResult {
        let mut client = self
            .client
            .lock()
            .map_err(|_| DeviceError::Connect("MQTT publisher lock poisoned".to_string()))?;
        client
            .publish(message.topic, message.message)
            .map_err(|error| DeviceError::Connect(format!("MQTT publish failed: {error}")))?;
        Ok(())
    }
}

pub struct MessageProcessor {
    rx: LinkRx,
    sender: mpsc::Sender<MqttMessage>,
    down: mpsc::Sender<DownlinkRequest>,
}

impl MessageProcessor {
    pub fn new_with_sender(
        rx: LinkRx,
        sender: mpsc::Sender<MqttMessage>,
        down: mpsc::Sender<DownlinkRequest>,
    ) -> Self {
        Self { sender, rx, down }
    }

    pub async fn start(mut self) {
        while let Ok(message) = self.rx.next().await {
            if let Some(Notification::Forward(publish)) = message {
                let down = self.down.clone();
                match String::from_utf8(publish.publish.topic.to_vec()) {
                    Ok(topic) => {
                        tokio::spawn(async move {
                            if let Err(e) =
                                process_mqtt(MqttMessage::new(topic, publish.publish.payload), down)
                                    .await
                            {
                                warn!("mqtt payload: {}", e)
                            }
                        });
                    }
                    Err(_) => {
                        warn!("Snap Mqtt message contained invalid UTF-8");
                    }
                }
            }
        }
    }
}

async fn process_mqtt(
    message: MqttMessage,
    down: mpsc::Sender<DownlinkRequest>,
) -> Result<(), MqttError> {
    let mut topic = message.topic.splitn(3, '/');
    topic.next();
    if let Some(user_id) = topic.next() {
        let id = Id::from_str(user_id)?;
        let topic = topic.next().ok_or(MqttError::TopicNotFound)?;
        if topic.starts_with("gw") {
            process_gateway(id, message).await?;
            return Ok(());
        }
        if topic.starts_with("device") {
            process_downlink(id, message, down).await?;
            return Ok(());
        }
    }
    Ok(())
}
async fn process_downlink(
    user_id: Id,
    message: MqttMessage,
    down: mpsc::Sender<DownlinkRequest>,
) -> Result<(), MqttError> {
    let mut topic = message.topic.split('/');
    topic.next();
    topic.next();
    topic.next();
    let eui_s = topic.next().ok_or(MqttError::EuiNotFound)?;
    let action = topic.next().ok_or(MqttError::ActionNotFound)?;
    let eui = Eui::from_str(eui_s)?;
    if action == "forward" {
        if let Some(node) = LoRaNodeManager::get_node_by_eui(eui).await? {
            if node.info.user_id == Some(user_id) {
                let data: ForwardPayload = serde_json::from_slice(&message.payload)?;
                if !(1..=60).contains(&data.timeout) {
                    return Err(MqttError::InvalidTimeout(data.timeout));
                }
                let rx = GLOBAL_DOWNLOAD_RESPONSE.add(eui);
                let topic = format!("user/{}/device/{}/forward_result", user_id, eui);
                match rx {
                    Some((response_id, rx)) => {
                        if down
                            .send(DownlinkRequest {
                                message: DownloadMessage {
                                    eui,
                                    port: data.port,
                                    data: data.payload,
                                },
                                response_id: Some(response_id),
                            })
                            .await
                            .is_err()
                        {
                            GLOBAL_DOWNLOAD_RESPONSE.remove(eui, response_id);
                            return Err(MqttError::DownlinkUnavailable);
                        }
                        let response = tokio::time::timeout(Duration::from_secs(data.timeout as u64), rx).await;
                        match response {
                            Ok(Ok(response)) => {
                                let payload = serde_json::to_string(&ForwardResult {
                                    port: response.1,
                                    payload: base64::engine::general_purpose::STANDARD
                                        .encode(response.0.as_slice()),
                                    status: 0,
                                })?;
                                GLOBAL_STATE
                                    .mq
                                    .publish(crate::integration::mqtt::MqttMessage::new(
                                        payload, topic,
                                    ))
                                    .await?;
                            }
                            Ok(Err(_)) => {
                                debug!(device = %eui, "downlink response waiter was canceled");
                            }
                            Err(_) => {
                                GLOBAL_DOWNLOAD_RESPONSE.remove(eui, response_id);
                                debug!(device = %eui, "downlink response timed out");
                            }
                        }
                    }
                    None => {
                        let payload = serde_json::to_string(&ForwardResult {
                            port: 0,
                            payload: "".to_string(),
                            status: -1,
                        })?;
                        GLOBAL_STATE
                            .mq
                            .publish(crate::integration::mqtt::MqttMessage::new(payload, topic))
                            .await?;
                    }
                }
            }
        }
    }
    Ok(())
}
async fn process_gateway(user_id: Id, message: MqttMessage) -> Result<(), MqttError> {
    let mut topic = message.topic.split('/');
    topic.next();
    topic.next();
    topic.next();
    let eui_s = topic.next().ok_or(MqttError::EuiNotFound)?;
    let action = topic.next().ok_or(MqttError::ActionNotFound)?;
    if "up" == action {
        let cmd: GwCmdResponse =
            serde_json::from_slice(message.payload.as_ref()).map_err(MqttError::SerdeError)?;
        let eui = Eui::from_str(eui_s)?;
        let gate = DeviceLoraGateEntity::find()
            .filter(DeviceLoraGateColumn::Eui.eq(eui))
            .one(&GLOBAL_STATE.db)
            .await?;
        if let Some(gate) = gate {
            match cmd {
                // Shell responses currently have no correlated request state.
                GwCmdResponse::ShellCmd(_) => {}
                GwCmdResponse::Config(DataWrapper { id, data: config }) => {
                    if let Some(sender) = config_cache(&gate.device_id, &user_id, id) {
                        if sender.send(config).is_err() {
                            debug!(device_id = %gate.device_id, request_id = id, "config response receiver was canceled");
                        }
                    }
                }
                GwCmdResponse::UpdateConfig(DataWrapper { id, data: config }) => {
                    if let Some(sender) = config_cache(&gate.device_id, &user_id, id) {
                        if sender.send(config).is_err() {
                            debug!(device_id = %gate.device_id, request_id = id, "config response receiver was canceled");
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
