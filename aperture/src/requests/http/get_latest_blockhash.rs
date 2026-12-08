use nucleus::ledger::Block;
use solana_rpc_client_api::response::RpcBlockhash;

use super::{HandlerResult, RpcHandlers};
use crate::requests::{JsonHttpRequest as JsonRequest, payload::ResponsePayload};

impl RpcHandlers {
    pub(super) fn blockhash_response(&self, block: Block) -> RpcBlockhash {
        RpcBlockhash {
            blockhash: block.hash.to_string(),
            last_valid_block_height: block.slot + self.blockhash_validity_slots,
        }
    }

    pub(crate) fn get_latest_blockhash(&self, request: &JsonRequest) -> HandlerResult {
        let block = self.engine.blocks().latest();
        ResponsePayload::encode(&request.id, self.blockhash_response(block), block.slot)
    }
}
