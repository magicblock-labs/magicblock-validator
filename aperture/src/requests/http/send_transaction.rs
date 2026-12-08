use nucleus::runtime::TransactionView;
use solana_rpc_client_api::config::RpcSendTransactionConfig;
use solana_transaction_status::UiTransactionEncoding;
use tracing::warn;

use super::{HandlerResult, RpcHandlers};
use crate::{
    RpcResult,
    error::RpcError,
    metrics,
    requests::{JsonHttpRequest as JsonRequest, params::Base58, payload::ResponsePayload},
    transaction::decode_transaction,
};

impl RpcHandlers {
    pub(crate) async fn send_transaction(
        &self,
        request: &JsonRequest,
        fetches: &mut u64,
    ) -> HandlerResult {
        let transaction_str = request.required::<&str>(0)?;
        let config = request.optional::<RpcSendTransactionConfig>(1)?.unwrap_or_default();
        let encoding = config.encoding.unwrap_or(UiTransactionEncoding::Base58);

        let transaction = self.prepare_transaction(transaction_str, encoding, fetches).await?;
        let signature = transaction.signatures()[0];

        if config.skip_preflight {
            metrics::skip_preflight();
            self.engine.transaction(transaction)?.schedule().await?;
        } else {
            self.engine.transaction(transaction)?.execute().await??;
        }

        let signature = Base58(signature);
        ResponsePayload::encode_no_context(&request.id, signature)
    }

    /// Decode and synchronize transaction keys; unlike account reads, fetch errors reject admission.
    pub(super) async fn prepare_transaction(
        &self,
        transaction: &str,
        encoding: UiTransactionEncoding,
        fetches: &mut u64,
    ) -> RpcResult<TransactionView> {
        let transaction = decode_transaction(transaction, encoding)?;
        *fetches += self
            .chainsync
            .ensure_transaction_accounts(&transaction)
            .await
            .inspect_err(|error| warn!(?error, "failed to ensure transaction accounts"))
            .map_err(RpcError::transaction_verification)?;
        Ok(transaction)
    }
}
