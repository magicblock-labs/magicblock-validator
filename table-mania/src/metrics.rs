//! Event-driven table_mania metrics registered in the default Prometheus registry.

use nucleus::metrics::{IntCounter, Opts, counter};
use std::sync::OnceLock;

static METRICS: OnceLock<Metrics> = OnceLock::new();

struct Metrics {
    fetches: IntCounter,
    closure_checks: IntCounter,
}

fn metrics() -> &'static Metrics {
    METRICS.get_or_init(|| Metrics {
        fetches: counter(
            Opts::new(
                "mbv_lookup_table_readiness_fetch_attempts_total",
                "RPC batch attempts to fetch lookup table accounts at finalized commitment for readiness checks.",
            ),
            0,
        ),
        closure_checks: counter(
            Opts::new(
                "mbv_lookup_table_closure_checks_total",
                "RPC account lookups attempting to verify lookup table closure.",
            ),
            0,
        ),
    })
}

/// Counts one finalized readiness RPC attempt, regardless of the number of tables.
pub(crate) fn readiness_fetch() {
    metrics().fetches.inc();
}
/// Counts a lookup for closure; a missing account is the evidence of closure.
pub(crate) fn closure_check() {
    metrics().closure_checks.inc();
}
