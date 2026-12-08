use super::prelude::*;
use crate::requests::payload::NotificationPayload;
use solana_rpc_client_api::response::ProcessedSignatureResult;
use solana_signature::Signature;
use tracing::warn;

impl WsDispatcher {
    pub(crate) async fn signature_subscribe(
        &mut self,
        request: &JsonRequest,
    ) -> RpcResult<SubResult> {
        let signature = request.required::<Base58<Signature>>(0)?.0;

        let rx = self.engine.transactions().subscribe_signature(signature).await;
        let engine = self.engine.clone();
        Ok(self.spawn_subscription(move |id, tx| async move {
            let Ok(status) = rx.await else { return };
            let result = ProcessedSignatureResult {
                err: status.result.err().map(Into::into),
            };
            match NotificationPayload::encode(
                result,
                context_slot(&engine),
                "signatureNotification",
                id,
            ) {
                Ok(bytes) => {
                    let _ = tx.send(bytes).await;
                }
                Err(error) => {
                    warn!(?error, "signature notification serialization failed");
                }
            }
        }))
    }
}
