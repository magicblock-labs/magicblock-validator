use chainsync::ChainSync;
use engine::Engine;
use parking_lot::Mutex;
use solana_clock::{DEFAULT_MS_PER_SLOT, MAX_PROCESSING_AGE};
use solana_rpc_client_api::response::RpcPerfSample;
use std::{collections::VecDeque, sync::Arc, time::Duration};

use crate::RpcResult;

/// A serialized RPC envelope, independent of HTTP status and headers.
pub(crate) type HandlerResult = RpcResult<Vec<u8>>;

mod accounts;
mod blocks;
mod dispatch;
mod get_fee_for_message;
mod get_identity;
mod get_latest_blockhash;
mod get_recent_performance_samples;
mod get_signature_statuses;
mod get_signatures_for_address;
mod get_slot;
mod get_transaction;
mod get_transaction_count;
mod get_version;
mod is_blockhash_valid;
mod mocked;
mod send_transaction;
mod simulate_transaction;
mod tokens;

/// RPC operations backed by Engine, with account materialization and service-local samples.
pub(crate) struct RpcHandlers {
    blockhash_validity_slots: u64,
    engine: Engine,
    chainsync: Arc<ChainSync>,
    /// Newest first; the collector replaces equal slots and caps retention at 720.
    samples: Mutex<VecDeque<RpcPerfSample>>,
}

impl RpcHandlers {
    pub(crate) fn new(engine: Engine, chainsync: Arc<ChainSync>, blocktime: Duration) -> Arc<Self> {
        let blocktime_ms = (blocktime.as_millis() as u64).max(1);
        let ratio = DEFAULT_MS_PER_SLOT as f64 / blocktime_ms as f64;
        Arc::new(Self {
            blockhash_validity_slots: (ratio * MAX_PROCESSING_AGE as f64) as u64,
            chainsync,
            engine,
            samples: Mutex::new(VecDeque::new()),
        })
    }
}
