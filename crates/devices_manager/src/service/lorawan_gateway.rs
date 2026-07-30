use crate::man::lora::LoRaGate;
use crate::service::lorawan_node::{node_data, PushData};
use crate::{man::lora::LoRaGateManager, DeviceResult, GLOBAL_STATE};
use common_define::lorawan_bridge::{GatewayEventType, GatewayUpData, GatewayUpDataHeader, RXPK};
use tracing::log::debug;
use tracing::{instrument, warn};
use common_define::db::DevicesEntity;
use common_define::time::Timestamp;
use sea_orm::{EntityTrait, IntoActiveModel, ActiveValue, ActiveModelTrait};

pub(crate) fn gateway_event(event: GatewayUpData) {
    tokio::spawn(async move {
        gateway_event_process_warp(event).await;
    });
}

#[instrument]
async fn gateway_event_process_warp(event: GatewayUpData) {
    if let Err(e) = gateway_event_process(event).await {
        warn!("{}", e);
    }
}

async fn gateway_event_process(event: GatewayUpData) -> DeviceResult {
    let mut gw = LoRaGateManager::get_gate(event.eui).await?;
    gw.update_version(event.version).await?;
    GLOBAL_STATE.event.lora_gateway_status(&gw, event.clone()).await;
    if let Some(gate) = DevicesEntity::find_by_id(gw.id)
        .one(&GLOBAL_STATE.db)
        .await? {
        let mut model = gate.into_active_model();
        model.active_time = ActiveValue::Set(Some(Timestamp::now()));
        model.update(&GLOBAL_STATE.db).await?;
    }
    let (header, event) = event.into_inner();
    match event {
        // Status was already broadcast by lora_gateway_status above.
        GatewayEventType::Status(_) => {}
        GatewayEventType::PushData(pks) => gateway_push_data(pks, gw, header).await?,
        GatewayEventType::Pull => gateway_pull_data(header, gw).await?,
        // TX_ACK is not correlated with downlink state yet.
        GatewayEventType::TxAck => {}
    };
    Ok(())
}

async fn gateway_push_data(
    pks: Vec<RXPK>,
    mut gw: LoRaGate,
    header: GatewayUpDataHeader,
) -> DeviceResult {
    for pk in pks {
        let rssi = pk.rssi;
        let data = PushData {
            gateway: gw.id,
            eui: header.eui,
            token: header.token,
            version: header.version,
            time: header.time,
            pk,
        };
        tokio::spawn(node_data(gw.clone(), rssi, data));
    }
    gw.push_ack(header.token, header.source.ip).await?;
    Ok(())
}

async fn gateway_pull_data(header: GatewayUpDataHeader, mut gw: LoRaGate) -> DeviceResult {
    debug!("pull data");
    gw.update_down(header.source.ip).await?;
    gw.pull_ack(header.token).await?;
    Ok(())
}
