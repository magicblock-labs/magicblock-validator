use tracing_log::LogTracer;
use tracing_subscriber::{
    EnvFilter, Layer,
    fmt::{self, time::UtcTime},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

mod consolidate;
pub use consolidate::{log_trace_debug, log_trace_warn};

/// Initialize the process-wide tracing subscriber at startup.
/// It respects the `RUST_LOG` environment variable for filtering.
pub fn init() {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let layer = fmt::layer().with_timer(UtcTime::rfc_3339()).with_filter(env_filter);

    tracing_subscriber::registry().with(layer).init();
}

/// Initialize tracing for tests.
///
/// Uses `try_init()` to allow multiple test threads to call this safely.
/// Captures test output correctly with `TestWriter`.
pub fn init_for_tests() {
    let _ = LogTracer::init();

    let _ = fmt::Subscriber::builder()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_test_writer()
        .try_init();
}
