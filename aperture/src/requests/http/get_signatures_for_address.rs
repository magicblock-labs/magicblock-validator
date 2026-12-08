use ledger::request::AccountSignaturesParams;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::{
    request::MAX_GET_CONFIRMED_SIGNATURES_FOR_ADDRESS2_LIMIT,
    response::RpcConfirmedTransactionStatusWithSignature,
};
use solana_signature::Signature;
use solana_transaction_status::TransactionConfirmationStatus;

use super::{HandlerResult, RpcHandlers};
use crate::{
    error::RpcError,
    requests::{JsonHttpRequest as JsonRequest, params::Base58, payload::ResponsePayload},
};

impl RpcHandlers {
    pub(crate) async fn get_signatures_for_address(&self, request: &JsonRequest) -> HandlerResult {
        #[derive(serde::Deserialize, Default)]
        #[serde(rename_all = "camelCase")]
        struct Config {
            until: Option<Base58<Signature>>,
            before: Option<Base58<Signature>>,
            limit: Option<usize>,
        }

        let pubkey = request.required::<Base58<Pubkey>>(0)?.0;
        let config = request.optional::<Config>(1)?.unwrap_or_default();
        let max = MAX_GET_CONFIRMED_SIGNATURES_FOR_ADDRESS2_LIMIT;
        let limit = config.limit.unwrap_or(max).min(max);

        let signatures = self
            .engine
            .accounts()
            .signatures(AccountSignaturesParams {
                pubkey,
                limit,
                before: config.before.map(|signature| signature.0),
                until: config.until.map(|signature| signature.0),
            })
            .await
            .map_err(RpcError::internal)?
            .into_iter()
            .map(|info| RpcConfirmedTransactionStatusWithSignature {
                signature: info.signature.to_string(),
                slot: info.slot,
                err: info.result.err().map(Into::into),
                memo: None,
                block_time: (info.blocktime != 0).then_some(info.blocktime),
                confirmation_status: Some(TransactionConfirmationStatus::Finalized),
                transaction_index: None,
            })
            .collect::<Vec<_>>();

        ResponsePayload::encode_no_context(&request.id, signatures)
    }
}
