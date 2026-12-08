use serde::Serialize;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_svm::transaction_processing_result::TransactionProcessingResultExtensions;
use solana_transaction_error::TransactionError;

use super::prelude::*;
use crate::requests::payload::NotificationPayload;

/// The value carried by a `logsNotification`.
#[derive(Serialize)]
struct LogsValue<'a> {
    signature: Base58<Signature>,
    err: Option<TransactionError>,
    logs: &'a [String],
}

impl WsDispatcher {
    pub(crate) async fn logs_subscribe(&mut self, request: &JsonRequest) -> RpcResult<SubResult> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum LogFilter {
            #[serde(alias = "allWithVotes")]
            All,
            Mentions([Base58<Pubkey>; 1]),
        }

        let filter = request.required::<LogFilter>(0)?;

        let pubkey = match filter {
            LogFilter::Mentions([pubkey]) => pubkey.0,
            LogFilter::All => {
                return Err(crate::error::RpcError::invalid_params(
                    "logsSubscribe 'all' filter is not supported",
                ));
            }
        };

        let rx = self.engine.transactions().subscribe_logs(pubkey).await;
        let engine = self.engine.clone();
        Ok(self.forward(rx, move |id, transaction| {
            let execution = transaction.execution.result.processed_transaction();
            let value = LogsValue {
                signature: Base58(transaction.transaction.signatures()[0]),
                err: transaction.execution.result.flattened_result().err(),
                logs: execution
                    .and_then(|execution| execution.execution_details.log_messages.as_deref())
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
            };
            NotificationPayload::encode(value, context_slot(&engine), "logsNotification", id)
                .map(Some)
        }))
    }
}
