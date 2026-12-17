use std::sync::OnceLock;

use nucleus::metrics::{IntCounter, IntCounterVec, Opts, counter, counter_vec};
use rpc_client::utils::SendRetry;

macro_rules! labels {
    ($name:ident { $($variant:ident => $label:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug)]
        pub(crate) enum $name { $($variant),+ }

        impl $name {
            const ALL: &[Self] = &[$(Self::$variant),+];

            pub(crate) const fn value(self) -> &'static str {
                match self { $(Self::$variant => $label),+ }
            }
        }
    };
}

labels!(Placement {
    Standalone => "standalone", PostCommit => "post_commit",
    PostCommitFinalize => "post_commit_finalize", PostUndelegate => "post_undelegate",
});
labels!(Repair {
    Split => "split_after_rejection", DropActions => "drop_actions",
    TruncateUndelegation => "truncate_undelegation", LegacyFinalize => "legacy_finalize",
});
labels!(Resolution {
    Confirmed => "confirmed", Failed => "failed_on_chain", Expired => "expired", RpcError => "rpc_error",
});

const PATHS: [&str; 2] = ["native", "alt"];
const SEND_RETRY_REASONS: [SendRetry; 4] = [
    SendRetry::Transport,
    SendRetry::ServerError,
    SendRetry::RateLimited,
    SendRetry::UnhealthyRpc,
];

fn retry_label(reason: SendRetry) -> &'static str {
    match reason {
        SendRetry::Transport => "transport",
        SendRetry::ServerError => "server_error",
        SendRetry::RateLimited => "rate_limited",
        SendRetry::UnhealthyRpc => "unhealthy_rpc",
    }
}

struct Metrics {
    mix: IntCounterVec,
    actions: IntCounterVec,
    send_retries: IntCounterVec,
    repairs: IntCounterVec,
    intent_retries: IntCounter,
    resolutions: IntCounterVec,
    receipts: IntCounterVec,
    preparation: IntCounterVec,
}

fn metrics() -> &'static Metrics {
    static METRICS: OnceLock<Metrics> = OnceLock::new();
    METRICS.get_or_init(|| {
        let metrics = Metrics {
            mix: counter_vec(
                Opts::new(
                    "mbv_committor_intent_mix_total",
                    "Newly accepted intent bundles by requested work",
                ),
                &["actions", "callbacks"],
            ),
            actions: counter_vec(
                Opts::new(
                    "mbv_committor_base_actions_requested_total",
                    "Base actions in newly accepted intent bundles",
                ),
                &["placement"],
            ),
            send_retries: counter_vec(
                Opts::new(
                    "mbv_committor_settlement_send_retries_total",
                    "Base settlement sends retried with the same signature after an RPC failure",
                ),
                &["reason"],
            ),
            repairs: counter_vec(
                Opts::new(
                    "mbv_committor_settlement_repairs_total",
                    "Settlement repairs selected after rejection, not transaction dispatches",
                ),
                &["reason"],
            ),
            intent_retries: counter(
                Opts::new(
                    "mbv_committor_settlement_intent_retries_total",
                    "Transient intent failures admitted for retry",
                ),
                0,
            ),
            resolutions: counter_vec(
                Opts::new(
                    "mbv_committor_settlement_signature_resolutions_total",
                    "Completed pending-signature resolutions",
                ),
                &["outcome"],
            ),
            receipts: counter_vec(
                Opts::new(
                    "mbv_committor_settlement_receipt_write_failures_total",
                    "Failed ER settlement receipt writes",
                ),
                &["base_confirmed"],
            ),
            preparation: counter_vec(
                Opts::new(
                    "mbv_committor_settlement_preparation_attempts_total",
                    "Settlement transaction preparation attempts started by path",
                ),
                &["path"],
            ),
        };
        for labels in [["none", "none"], ["present", "none"], ["present", "present"]] {
            metrics.mix.with_label_values(&labels);
        }
        for &placement in Placement::ALL {
            metrics.actions.with_label_values(&[placement.value()]);
        }
        for reason in SEND_RETRY_REASONS {
            metrics.send_retries.with_label_values(&[retry_label(reason)]);
        }
        for &repair in Repair::ALL {
            metrics.repairs.with_label_values(&[repair.value()]);
        }
        for &outcome in Resolution::ALL {
            metrics.resolutions.with_label_values(&[outcome.value()]);
        }
        for value in ["false", "true"] {
            metrics.receipts.with_label_values(&[value]);
        }
        for path in PATHS {
            metrics.preparation.with_label_values(&[path]);
        }
        metrics
    })
}

pub(crate) fn init() {
    metrics();
}

pub(crate) fn preparation_attempt(uses_alts: bool) {
    metrics().preparation.with_label_values(&[PATHS[usize::from(uses_alts)]]).inc();
}

pub(crate) fn intent(actions: bool, callbacks: bool) {
    let presence = |present| if present { "present" } else { "none" };
    metrics().mix.with_label_values(&[presence(actions), presence(callbacks)]).inc();
}

pub(crate) fn actions(placement: Placement, count: u64) {
    metrics().actions.with_label_values(&[placement.value()]).inc_by(count);
}

pub(crate) fn send_retry(reason: SendRetry) {
    metrics().send_retries.with_label_values(&[retry_label(reason)]).inc();
}

pub(crate) fn repair(repair: Repair) {
    metrics().repairs.with_label_values(&[repair.value()]).inc();
}

pub(crate) fn intent_retry() {
    metrics().intent_retries.inc();
}

pub(crate) fn resolution(outcome: Resolution) {
    metrics().resolutions.with_label_values(&[outcome.value()]).inc();
}

pub(crate) fn receipt_write_failed(base_confirmed: bool) {
    metrics()
        .receipts
        .with_label_values(&[if base_confirmed { "true" } else { "false" }])
        .inc();
}
