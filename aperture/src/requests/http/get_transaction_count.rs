use super::{HandlerResult, RpcHandlers};
use crate::requests::{JsonHttpRequest as JsonRequest, payload::ResponsePayload};

impl RpcHandlers {
    pub(crate) fn get_transaction_count(&self, request: &JsonRequest) -> HandlerResult {
        let transactions = self.engine.ledger().transactions();
        ResponsePayload::encode_no_context(&request.id, transactions)
    }
}
