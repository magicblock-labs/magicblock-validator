use ledger::request::{BlockDetails, BlockParams};
use solana_rpc_client_api::config::{RpcEncodingConfigWrapper, RpcTransactionConfig};
use solana_signature::Signature;
use solana_transaction_status::{EncodedConfirmedTransactionWithStatusMeta, UiTransactionEncoding};

use super::{HandlerResult, RpcHandlers};
use crate::{
    error::RpcError,
    requests::{JsonHttpRequest as JsonRequest, params::Base58, payload::ResponsePayload},
    transaction::encode_retained_transaction,
};

impl RpcHandlers {
    pub(crate) async fn get_transaction(&self, request: &JsonRequest) -> HandlerResult {
        let signature = request.required::<Base58<Signature>>(0)?.0;
        let config = request
            .optional::<RpcEncodingConfigWrapper<RpcTransactionConfig>>(1)?
            .map(|config| config.convert_to_current())
            .unwrap_or_default();
        let encoding = config.encoding.unwrap_or(UiTransactionEncoding::Json);

        let Some(transaction) =
            self.engine.transactions().get(signature).await.map_err(RpcError::internal)?
        else {
            return ResponsePayload::encode_no_context(&request.id, json::Value::Null);
        };
        let slot = transaction.execution.header.slot;
        let block_time = self
            .engine
            .blocks()
            .get(BlockParams {
                slot,
                details: BlockDetails::None,
            })
            .await
            .map_err(RpcError::internal)?
            .map(|block| block.block().time);
        // Aperture can encode every supported transaction version.
        let transaction = encode_retained_transaction(transaction, encoding, Some(u8::MAX), true)?;
        let encoded = EncodedConfirmedTransactionWithStatusMeta {
            slot,
            transaction,
            block_time,
            // Engine's transaction lookup does not return the position in the block.
            transaction_index: None,
        };
        ResponsePayload::encode_no_context(&request.id, encoded)
    }
}
