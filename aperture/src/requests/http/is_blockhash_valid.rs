use super::{HandlerResult, RpcHandlers};
use crate::requests::{JsonHttpRequest as JsonRequest, params::Base58, payload::ResponsePayload};
use solana_hash::Hash;

impl RpcHandlers {
    pub(crate) fn is_blockhash_valid(&self, request: &JsonRequest) -> HandlerResult {
        let blockhash = request.required::<Base58<Hash>>(0)?.0;

        let valid = self.engine.blocks().is_valid(&blockhash);
        let slot = self.engine.blocks().latest().slot;

        ResponsePayload::encode(&request.id, valid, slot)
    }
}
