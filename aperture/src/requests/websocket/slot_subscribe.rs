use solana_rpc_client_api::response::SlotInfo;

use super::prelude::*;
use crate::requests::payload::NotificationPayload;

impl WsDispatcher {
    pub(crate) async fn slot_subscribe(&mut self) -> RpcResult<SubResult> {
        let rx = self.engine.blocks().subscribe().await;
        Ok(self.forward(rx, |id, block| {
            let slot = block.slot;
            let value = SlotInfo {
                slot,
                parent: slot.saturating_sub(1),
                root: slot,
            };
            NotificationPayload::encode_no_context(value, "slotNotification", id).map(Some)
        }))
    }
}
