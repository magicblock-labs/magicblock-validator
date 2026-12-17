//! Event-driven aperture metrics registered in the default Prometheus registry.

use nucleus::metrics::{
    HistogramOpts, HistogramTimer, HistogramVec, IntCounter, IntCounterVec, IntGauge, Opts,
    counter, counter_vec, gauge, histogram_vec,
};
use std::sync::OnceLock;

static METRICS: OnceLock<Metrics> = OnceLock::new();

struct Metrics {
    requests: IntCounterVec,
    duration: HistogramVec,
    skip_preflight: IntCounter,
}

fn metrics() -> &'static Metrics {
    METRICS.get_or_init(|| Metrics {
        requests: counter_vec(
            Opts::new(
                "mbv_aperture_rpc_requests_total",
                "Dispatched HTTP and WebSocket JSON-RPC calls by method. HTTP batch items are counted separately.",
            ),
            &["method"],
        ),
        duration: histogram_vec(
            HistogramOpts::new(
                "mbv_aperture_rpc_request_duration_seconds",
                "HTTP JSON-RPC handler duration in seconds by method. Includes successful response encoding and excludes HTTP body I/O.",
            )
            .buckets(vec![0.001, 0.01, 0.1, 1.0, 5.0, 10.0, 30.0, 60.0]),
            &["method"],
        ),
        skip_preflight: counter(
            Opts::new(
                "mbv_aperture_transactions_skip_preflight_total",
                "Transaction submissions that reach the skipPreflight scheduling path, including scheduling failures.",
            ),
            0,
        ),
    })
}

/// Counts each HTTP or WebSocket call reaching dispatch, not each batch envelope.
pub(crate) fn request(method: &str) {
    metrics().requests.with_label_values(&[method]).inc();
}
/// Times HTTP dispatch and handler work, including successful response encoding but not body I/O.
pub(crate) fn time_request(method: &str) -> HistogramTimer {
    metrics().duration.with_label_values(&[method]).start_timer()
}
/// Counts submissions that reach the skip-preflight path, even if scheduling fails.
pub(crate) fn skip_preflight() {
    metrics().skip_preflight.inc();
}

pub(crate) struct Yellowstone {
    pub(crate) active_subscriptions: IntGauge,
    pub(crate) slow_subscriber_disconnects: IntCounter,
    pub(crate) feed_updates: IntCounter,
}

pub(crate) fn yellowstone() -> &'static Yellowstone {
    static METRICS: OnceLock<Yellowstone> = OnceLock::new();
    METRICS.get_or_init(|| Yellowstone {
        active_subscriptions: gauge(
            Opts::new(
                "mbv_yellowstone_active_subscriptions",
                "Open Yellowstone Subscribe RPCs",
            ),
            0,
        ),
        slow_subscriber_disconnects: counter(
            Opts::new(
                "mbv_yellowstone_slow_subscriber_disconnects_total",
                "Yellowstone subscriptions stopped because the subscriber fell behind",
            ),
            0,
        ),
        feed_updates: counter(
            Opts::new(
                "mbv_yellowstone_feed_updates_total",
                "Updates read from the shared Yellowstone feed before fanout",
            ),
            0,
        ),
    })
}
