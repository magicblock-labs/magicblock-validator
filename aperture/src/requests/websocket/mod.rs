use engine::Engine;

mod prelude {
    pub(super) use super::{
        context_slot,
        dispatch::{SubResult, WsDispatcher},
    };
    pub(super) use crate::{
        RpcResult,
        requests::{JsonWsRequest as JsonRequest, params::Base58},
    };
}

/// Uses the latest local block as notification context, not a commitment lookup.
fn context_slot(engine: &Engine) -> u64 {
    engine.blocks().latest().slot
}

mod account_subscribe;
mod dispatch;
mod log_subscribe;
mod program_subscribe;
mod signature_subscribe;
mod slot_subscribe;
mod transaction_failure_subscribe;

pub(crate) use dispatch::WsDispatcher;
