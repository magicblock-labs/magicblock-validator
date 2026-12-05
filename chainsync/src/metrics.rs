//! Process-wide ChainSync metrics with fixed labels.

use std::{sync::OnceLock, time::Duration};

use nucleus::metrics::{
    Histogram, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGaugeVec,
    MetricOperation, MetricSpec, OperationCounters, OperationTimer, counter, counter_vec,
    gauge_value, gauge_vec, histogram_vec, with_metrics,
};

use crate::http::{BatchKind, Error as HttpError, Outcome};
use crate::websocket::Error as WebSocketError;

/// Shared collectors registered once for all ChainSync instances.
static METRICS: OnceLock<Metrics> = OnceLock::new();

/// Account synchronization operations measured by duration.
#[derive(Clone, Copy)]
pub(crate) enum Op {
    /// All acquisition waves, dependencies, leases, and materialization.
    Acquisition,
    /// A complete HTTP fetch, including retries and cooldown waits.
    HttpFetch,
    /// Applying an update from an active subscription, including time waiting for its Engine lease.
    Apply,
    /// Non-confined delegation finalization after assessment and dependency acquisition.
    Delegate,
    /// Handling one undelegation confirmation, including any projected ATA lookup.
    Undelegate,
    /// One provider request, including response decoding.
    HttpAttempt,
}

impl MetricOperation for Op {
    fn label(self) -> &'static str {
        match self {
            Self::Acquisition => "acquisition",
            Self::HttpFetch => "http_fetch",
            Self::Apply => "apply",
            Self::Delegate => "delegate",
            Self::Undelegate => "undelegate",
            Self::HttpAttempt => "http_attempt",
        }
    }
}

pub(crate) enum EnsureCaller {
    Accounts,
    Transaction,
    Lifecycle,
}

impl EnsureCaller {
    // Indexed by the caller discriminant.
    const LABELS: [&str; 3] = ["accounts", "transaction", "lifecycle"];
}

/// Subscription source and transport-failure label shared by the workers.
#[derive(Clone, Copy)]
pub(crate) enum Transport {
    WebSocket,
    Grpc,
}

impl Transport {
    fn label(self) -> &'static str {
        match self {
            Self::WebSocket => "ws",
            Self::Grpc => "grpc",
        }
    }
}

/// Process-wide collectors; labels are selected at each recording boundary.
struct Metrics {
    /// Elapsed microseconds grouped by operation.
    durations: OperationCounters,
    /// End-to-end ensure duration, including missing-account selection.
    ensure: HistogramVec,
    /// The common zero-round success buckets, cached to avoid a label lookup per call.
    ensure_local: [Histogram; EnsureCaller::LABELS.len()],
    /// Requested entries per logical batch, not per provider attempt.
    http_batch_size: HistogramVec,
    /// Active account subscriptions grouped by WebSocket-only, gRPC-only, or both transports.
    coverage: IntGaugeVec,
    /// Account subscriptions that lost their last active transport unexpectedly.
    coverage_losses: IntCounterVec,
    /// Failures caught before activation and outcomes of rescue.
    activation_failures: IntCounterVec,
    /// Confirmed ALT transaction observations that decoded at least one undelegation.
    alt_undelegation_transactions: IntCounter,
    /// Completed HTTP attempts grouped by result category.
    http_attempts: IntCounterVec,
    /// WS attempt and gRPC outer-session failures grouped by transport.
    transport_failures: IntCounterVec,
    ws_subscription_rejections: IntCounterVec,
    grpc_clock_slot: IntGaugeVec,
}

/// Registers namespaced collectors once; subsequent calls reuse them.
pub(crate) fn init() {
    METRICS.get_or_init(|| {
        let ensure = histogram_vec(
            HistogramOpts::new(
                "engine_chainsync_ensure_duration_seconds",
                "Completed ensure duration in seconds, including missing-account selection",
            )
            .buckets(vec![
                0.000_01, 0.000_05, 0.000_2, 0.001, 0.005, 0.025, 0.1, 0.5, 2.0, 10.0, 30.0,
            ]),
            &["caller", "rounds", "outcome"],
        );
        let ensure_local =
            EnsureCaller::LABELS.map(|caller| ensure.with_label_values(&[caller, "0", "ok"]));
        Metrics {
            durations: OperationCounters::new(spec(
                "chainsync_duration_micros",
                "ChainSync operation duration in microseconds",
            )),
            ensure,
            ensure_local,
            http_batch_size: histogram_vec(
                HistogramOpts::new(
                    "engine_chainsync_http_batch_size",
                    "Requested account entries per completed logical HTTP batch, excluding retries",
                )
                .buckets(vec![1.0, 2.0, 5.0, 10.0, 25.0, 50.0, 100.0]),
                &["kind", "outcome"],
            ),
            coverage: gauge_vec(
                spec("chainsync_coverage", "Logical subscriptions by coverage"),
                &["coverage"],
            ),
            coverage_losses: counter_vec(
                spec(
                    "chainsync_coverage_losses",
                    "Unexpected final-source losses",
                ),
                &["source"],
            ),
            activation_failures: counter_vec(
                spec(
                    "chainsync_activation_failures",
                    "AML assessment errors, dependency depth exhaustion, and completed rescue attempts by outcome",
                ),
                &["outcome"],
            ),
            alt_undelegation_transactions: counter(
                spec(
                    "chainsync_alt_undelegation_transactions",
                    "Confirmed gRPC transaction observations using address lookups that yielded an undelegation",
                ),
                0,
            ),
            http_attempts: counter_vec(
                spec("chainsync_http_attempts", "HTTP attempt results"),
                &["outcome"],
            ),
            transport_failures: counter_vec(
                spec(
                    "chainsync_transport_failures",
                    "WS attempt and gRPC outer-session failures",
                ),
                &["transport"],
            ),
            ws_subscription_rejections: counter_vec(
                spec(
                    "chainsync_ws_subscription_rejections",
                    "WebSocket subscription admission rejections",
                ),
                &["reason"],
            ),
            grpc_clock_slot: gauge_vec(
                spec(
                    "chainsync_grpc_clock_slot",
                    "Last confirmed Clock slot received per configured gRPC stream",
                ),
                &["stream"],
            ),
        }
    });
}

fn spec(name: &'static str, help: &'static str) -> MetricSpec {
    MetricSpec { name, help }
}

/// Records elapsed microseconds on drop; a no-op before initialization.
pub(crate) fn time(op: Op) -> OperationTimer<'static> {
    op.time(METRICS.get().map(|metrics| &metrics.durations))
}

/// Records one completed ensure. Zero rounds means no acquisition, not necessarily a cache hit.
pub(crate) fn ensure(caller: EnsureCaller, rounds: usize, ok: bool, elapsed: Duration) {
    with_metrics(&METRICS, |metrics| {
        let caller = caller as usize;
        if rounds == 0 && ok {
            metrics.ensure_local[caller].observe(elapsed.as_secs_f64());
            return;
        }
        let caller = EnsureCaller::LABELS[caller];
        let rounds = match rounds {
            0 => "0",
            1 => "1",
            2 => "2",
            3 => "3",
            _ => "4+",
        };
        let outcome = if ok { "ok" } else { "error" };
        metrics
            .ensure
            .with_label_values(&[caller, rounds, outcome])
            .observe(elapsed.as_secs_f64());
    });
}

pub(crate) fn http_batch<T>(kind: BatchKind, size: usize, result: &Result<T, HttpError>) {
    with_metrics(&METRICS, |metrics| {
        let kind = match kind {
            BatchKind::Primary => "primary",
            BatchKind::AtaCompanion => "ata_companion",
            BatchKind::Lifecycle => "lifecycle",
        };
        let outcome = match result {
            Ok(_) => "ok",
            Err(HttpError::Deadline { .. }) => "deadline",
            Err(_) => "error",
        };
        metrics.http_batch_size.with_label_values(&[kind, outcome]).observe(size as f64);
    });
}

/// Updates gauges when a subscription changes between `ws_only`, `grpc_only`, and `both`.
/// `None` means no confirmed coverage; unchanged states do not update gauges.
pub(crate) fn coverage_changed(before: Option<&'static str>, after: Option<&'static str>) {
    if before == after {
        return;
    }
    with_metrics(&METRICS, |metrics| {
        if let Some(before) = before {
            metrics.coverage.with_label_values(&[before]).dec();
        }
        if let Some(after) = after {
            metrics.coverage.with_label_values(&[after]).inc();
        }
    });
}

/// Counts an unexpected final-source loss, not an intentional removal.
pub(crate) fn coverage_lost(source: Transport) {
    with_metrics(&METRICS, |metrics| {
        metrics.coverage_losses.with_label_values(&[source.label()]).inc()
    });
}

/// Records rescue at completion, not also on entry. Scheduling does not imply on-chain undelegation.
pub(crate) fn activation_failed(outcome: &'static str) {
    with_metrics(&METRICS, |metrics| {
        metrics.activation_failures.with_label_values(&[outcome]).inc()
    });
}

/// Counts each decoded transaction observation, not each release or unique signature.
pub(crate) fn alt_undelegation_transaction() {
    with_metrics(&METRICS, |metrics| {
        metrics.alt_undelegation_transactions.inc()
    });
}

/// Counts one failed WS attempt or gRPC outer session by transport.
/// Yellowstone's internal reconnects do not enter this boundary.
pub(crate) fn transport_failed(transport: Transport) {
    with_metrics(&METRICS, |metrics| {
        metrics.transport_failures.with_label_values(&[transport.label()]).inc();
    });
}

pub(crate) fn ws_subscription_rejected(error: &WebSocketError) {
    let reason = match error {
        WebSocketError::Capacity => "capacity",
        WebSocketError::Unavailable => "unavailable",
        WebSocketError::RouteBusy => "route_busy",
        _ => return,
    };
    with_metrics(&METRICS, |metrics| {
        metrics.ws_subscription_rejections.with_label_values(&[reason]).inc();
    });
}

/// Records the received slot, which can move backward during replay.
pub(crate) fn grpc_clock_slot(stream: usize, slot: u64) {
    with_metrics(&METRICS, |metrics| {
        metrics
            .grpc_clock_slot
            .with_label_values(&[&stream.to_string()])
            .set(gauge_value(slot));
    });
}

/// Counts a completed HTTP attempt using the retry policy's error categories.
pub(crate) fn http_attempt(outcome: Outcome) {
    with_metrics(&METRICS, |metrics| {
        metrics.http_attempts.with_label_values(&[outcome.label()]).inc()
    });
}
