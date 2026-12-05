//! Process-wide snapshot and transport metrics.
use crate::http::Outcome;
use crate::websocket::Error as WebSocketError;
use nucleus::metrics::{
    IntCounterVec, IntGaugeVec, MetricOperation, MetricSpec, OperationCounters, OperationTimer,
    counter_vec, gauge_value, gauge_vec, with_metrics,
};
use std::sync::OnceLock;
static METRICS: OnceLock<Metrics> = OnceLock::new();
#[derive(Clone, Copy)]
pub(crate) enum Op {
    HttpFetch,
    HttpAttempt,
}
impl MetricOperation for Op {
    fn label(self) -> &'static str {
        match self {
            Self::HttpFetch => "http_fetch",
            Self::HttpAttempt => "http_attempt",
        }
    }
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

struct Metrics {
    durations: OperationCounters,
    http: IntCounterVec,
    transport: IntCounterVec,
    ws_subscription_rejections: IntCounterVec,
    grpc_clock_slot: IntGaugeVec,
}
pub(crate) fn init() {
    METRICS.get_or_init(|| Metrics {
        durations: OperationCounters::new(spec(
            "chainsync_duration_micros",
            "ChainSync operation duration in microseconds",
        )),
        http: counter_vec(
            spec("chainsync_http_attempts", "HTTP attempt results"),
            &["outcome"],
        ),
        transport: counter_vec(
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
    });
}
fn spec(name: &'static str, help: &'static str) -> MetricSpec {
    MetricSpec { name, help }
}

/// Records elapsed microseconds on drop; a no-op before initialization.
pub(crate) fn time(op: Op) -> OperationTimer<'static> {
    op.time(METRICS.get().map(|metrics| &metrics.durations))
}

/// Counts one failed WS attempt or gRPC outer session by transport.
/// Yellowstone's internal reconnects do not enter this boundary.
pub(crate) fn transport(transport: Transport) {
    with_metrics(&METRICS, |metrics| {
        metrics.transport.with_label_values(&[transport.label()]).inc();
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
        metrics.http.with_label_values(&[outcome.label()]).inc();
    });
}
