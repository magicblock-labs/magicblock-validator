use std::{sync::Arc, time::Duration};

use solana_rpc_client_api::response::RpcPerfSample;
use tokio::time;
use tokio_util::sync::CancellationToken;

use super::{HandlerResult, RpcHandlers};
use crate::{
    error::RpcError,
    requests::{JsonHttpRequest as JsonRequest, payload::ResponsePayload},
};

const PERIOD_SECS: u64 = 60;
/// Twelve hours of minute samples, independent of block production rate.
const MAX_PERF_SAMPLES: usize = 720;

impl RpcHandlers {
    pub(crate) fn get_recent_performance_samples(&self, request: &JsonRequest) -> HandlerResult {
        let count = request.optional::<usize>(0)?.unwrap_or(MAX_PERF_SAMPLES);
        if count > MAX_PERF_SAMPLES {
            return Err(RpcError::invalid_params(format!(
                "Invalid limit; max {MAX_PERF_SAMPLES}"
            )));
        }
        // Release the sampling lock before encoding the response.
        let samples = self.samples.lock().iter().take(count).cloned().collect::<Vec<_>>();
        ResponsePayload::encode_no_context(&request.id, samples)
    }

    /// Retains at most 720 samples, replacing the newest when its slot is unchanged.
    pub(crate) async fn run_perf_samples_collector(self: Arc<Self>, cancel: CancellationToken) {
        let mut interval = time::interval(Duration::from_secs(PERIOD_SECS));
        let ledger = self.engine.ledger();
        let mut last_slot = self.engine.blocks().latest().slot;
        let mut last_transactions = ledger.transactions();
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let slot = self.engine.blocks().latest().slot;
                    let transactions = ledger.transactions();
                    let sample = RpcPerfSample {
                        slot,
                        num_slots: slot.saturating_sub(last_slot).max(1),
                        num_transactions: transactions.saturating_sub(last_transactions),
                        num_non_vote_transactions: None,
                        sample_period_secs: PERIOD_SECS as u16,
                    };
                    let mut samples = self.samples.lock();
                    if samples.front().is_some_and(|sample| sample.slot == slot) {
                        samples.pop_front();
                    }
                    samples.push_front(sample);
                    samples.truncate(MAX_PERF_SAMPLES);
                    last_slot = slot;
                    last_transactions = transactions;
                }
                _ = cancel.cancelled() => break,
            }
        }
    }
}
