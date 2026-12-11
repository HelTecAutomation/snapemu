use crate::man::data::DownloadData;
use crate::man::lora::LoRaNodeManager;
use crate::man::redis_client::RedisClient;
use crate::protocol::snap::DownJson;
use crate::{DeviceError, DeviceResult, GLOBAL_STATE};
use base64::Engine;
use common_define::event::DownloadMessage;
use device_info::snap::SnapDeviceInfo;
use tokio::sync::mpsc;
use tracing::info;

pub struct DownlinkRequest {
    pub message: DownloadMessage,
    pub response_id: Option<u64>,
}

pub struct DownlinkManager {
    recv: mpsc::Receiver<DownlinkRequest>,
}
impl DownlinkManager {
    pub fn new(recv: mpsc::Receiver<DownlinkRequest>) -> DownlinkManager {
        DownlinkManager { recv }
    }

    pub async fn start_downlink(&mut self) {
        while let Some(msg) = self.recv.recv().await {
            match Self::process_downlink(msg).await {
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!("Error processing downlink: {}", e);
                }
            }
        }
    }

    async fn process_downlink(request: DownlinkRequest) -> DeviceResult {
        let DownlinkRequest { message: down, response_id } = request;
        if let Some(s) = LoRaNodeManager::get_node_by_eui(down.eui).await? {
            let data =
                base64::engine::general_purpose::STANDARD.decode(down.data.as_bytes())?;
            info!("{}, down message", down.eui);
            let mut task = DownloadData::new_data_with_id(data, 1, down.port);
            task.response_id = response_id;
            s.dispatch_task_now(task).await?;
            return Ok(());
        }
        let mut conn = RedisClient::get_client().get_multiplexed_conn().await?;

        let snap = SnapDeviceInfo::load(down.eui, &mut conn)
            .await?
            .ok_or_else(|| DeviceError::Device("downlink device not found".to_string()))?;
        let down_link = snap.down.ok_or_else(|| {
            DeviceError::Device("snap device downlink topic not found".to_string())
        })?;
        let freq = snap
            .freq
            .ok_or_else(|| DeviceError::Device("snap device frequency not found".to_string()))?;
        let data = base64::engine::general_purpose::STANDARD.decode(down.data.as_bytes())?;
        let down_count = SnapDeviceInfo::reserve_down_count(down.eui, &mut conn).await?;
        let encoded = crate::protocol::snap::DownloadData::new_with_eui(down.eui)
            .set_port(down.port)
            .set_counter(down_count)
            .encode_payload(&data, &snap.key)
            .map_err(|error| {
                DeviceError::Data(format!("failed to encode Snap downlink: {error:?}"))
            })?;
        let payload =
            serde_json::to_string(&DownJson { token: rand::random(), freq, data: encoded })?;
        GLOBAL_STATE
            .mq
            .publish(crate::integration::mqtt::MqttMessage::new(payload, down_link))
            .await?;
        Ok(())
    }
}
