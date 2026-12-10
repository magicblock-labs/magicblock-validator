//! Event-driven rpc_client metrics registered in the default Prometheus registry.

use nucleus::metrics::{IntCounter, Opts, counter};
use std::sync::OnceLock;

static METRICS: OnceLock<Metrics> = OnceLock::new();

struct Metrics {
    ws_subscription_attempts: IntCounter,
    ws_notification: IntCounter,
    ws_fallback: IntCounter,
    status_batch: IntCounter,
    status_signatures: IntCounter,
}

fn metrics() -> &'static Metrics {
    METRICS.get_or_init(|| Metrics {
        ws_subscription_attempts: counter(
            Opts::new(
                "mbv_rpc_client_signature_ws_subscription_attempts_total",
                "Attempts to open a WebSocket signature subscription on an available client.",
            ),
            0,
        ),
        ws_notification: counter(
            Opts::new(
                "mbv_rpc_client_signature_ws_notifications_total",
                "Terminal signature status notifications received over WebSocket.",
            ),
            0,
        ),
        ws_fallback: counter(
            Opts::new(
                "mbv_rpc_client_signature_http_fallbacks_total",
                "Fallback calls into the batched HTTP status path from WebSocket confirmation.",
            ),
            0,
        ),
        status_batch: counter(
            Opts::new(
                "mbv_rpc_client_signature_status_batches_total",
                "HTTP signature status batch attempts, including failures.",
            ),
            0,
        ),
        status_signatures: counter(
            Opts::new(
                "mbv_rpc_client_signature_status_entries_total",
                "Signature entries requested in HTTP status batch attempts.",
            ),
            0,
        ),
    })
}

/// Counts a signature subscription attempt after a WebSocket client is available.
pub(crate) fn subscription_attempt() {
    metrics().ws_subscription_attempts.inc();
}
/// Counts a terminal signature status, not a notification that the signature was received.
pub(crate) fn notification() {
    metrics().ws_notification.inc();
}
/// Counts a confirmation wait entering HTTP polling, not the ensuing RPC calls.
pub(crate) fn fallback() {
    metrics().ws_fallback.inc();
}
/// Counts one status RPC attempt and the signature entries submitted, even on failure.
pub(crate) fn status_batch(count: usize) {
    let m = metrics();
    m.status_batch.inc();
    m.status_signatures.inc_by(count as u64);
}
