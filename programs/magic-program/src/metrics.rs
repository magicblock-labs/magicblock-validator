//! Leader-only counters for instruction dispatch and validation.
//!
//! Simulations can increment these counters. They don't represent committed
//! transactions, and calls before initialization aren't recorded.

use std::sync::OnceLock;

use nucleus::metrics::{IntCounter, IntCounterVec, Opts, counter, counter_vec, with_metrics};

static METRICS: OnceLock<Metrics> = OnceLock::new();

struct Metrics {
    schedule: IntCounter,
    cancel: IntCounter,
    crank111: IntCounter,
    sponsored_limit: IntCounter,
    context_full: IntCounter,
    legacy_accounts: AccountRequests,
    magic_accounts: AccountRequests,
}

/// Shared operation labels for both Magic Account entrypoints.
pub(crate) enum AccountOp {
    Create,
    Resize,
    Close,
}

/// Counters resolved at startup so dispatch doesn't look up labels.
struct AccountRequests {
    create: IntCounter,
    resize: IntCounter,
    close: IntCounter,
}

impl AccountRequests {
    fn new(requests: &IntCounterVec, entrypoint: &str) -> Self {
        Self {
            create: requests.with_label_values(&["create", entrypoint]),
            resize: requests.with_label_values(&["resize", entrypoint]),
            close: requests.with_label_values(&["close", entrypoint]),
        }
    }

    fn record(&self, op: AccountOp) {
        let counter = match op {
            AccountOp::Create => &self.create,
            AccountOp::Resize => &self.resize,
            AccountOp::Close => &self.close,
        };
        counter.inc();
    }
}

/// Registers Magic Program metrics on the leader, including zero-use series.
pub fn init() {
    METRICS.get_or_init(|| {
        let crank_requests = counter_vec(
            Opts::new(
                "mbv_magic_legacy_crank_requests_total",
                "Legacy Magic Program crank instruction dispatches, including simulations.",
            ),
            &["op"],
        );
        let intent_rejections = counter_vec(
            Opts::new(
                "mbv_magic_intent_rejections_total",
                "Intent scheduling rejections due to the sponsored commit limit or MagicContext capacity, including simulations.",
            ),
            &["reason"],
        );
        let account_requests = counter_vec(
            Opts::new(
                "mbv_magic_account_requests_total",
                "Magic account create, resize, and close instruction dispatches by entrypoint, including simulations.",
            ),
            &["op", "entrypoint"],
        );
        Metrics {
            schedule: crank_requests.with_label_values(&["schedule"]),
            cancel: crank_requests.with_label_values(&["cancel"]),
            crank111: counter(
                Opts::new(
                    "mbv_magic_crank111_invocations_total",
                    "Validated Crank111 wrapper calls before invoking the target, including simulations.",
                ),
                0,
            ),
            sponsored_limit: intent_rejections.with_label_values(&["sponsored_limit"]),
            context_full: intent_rejections.with_label_values(&["context_full"]),
            legacy_accounts: AccountRequests::new(&account_requests, "magic_program"),
            magic_accounts: AccountRequests::new(&account_requests, "magic_account_program"),
        }
    });
}

/// Records a legacy schedule instruction before the Hydra shim handles it.
pub(crate) fn schedule() {
    with_metrics(&METRICS, |metrics| metrics.schedule.inc());
}

/// Records a legacy cancellation request even if no crank is cancelled.
pub(crate) fn cancel() {
    with_metrics(&METRICS, |metrics| metrics.cancel.inc());
}

/// Records a validated Crank111 call before the target instruction runs.
pub(crate) fn invoke_wrapper() {
    with_metrics(&METRICS, |metrics| metrics.crank111.inc());
}

/// Counts one rejection even when multiple accounts exceed the sponsored allowance.
pub(crate) fn sponsored_limit() {
    with_metrics(&METRICS, |metrics| metrics.sponsored_limit.inc());
}

/// Counts a write that exceeds MagicContext capacity, not a serialization failure.
pub(crate) fn context_full() {
    with_metrics(&METRICS, |metrics| metrics.context_full.inc());
}

/// Records use of the deprecated Magic Program alias before calling the shared handler.
pub(crate) fn legacy_account_request(op: AccountOp) {
    with_metrics(&METRICS, |metrics| metrics.legacy_accounts.record(op));
}

/// Records dispatch through the dedicated Magic Account program, regardless of handler outcome.
pub(crate) fn magic_account_request(op: AccountOp) {
    with_metrics(&METRICS, |metrics| metrics.magic_accounts.record(op));
}
