use prometheus::{IntCounter, IntCounterVec, Opts};

use super::REGISTRY;

macro_rules! labels {
    ($name:ident { $($variant:ident => $label:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug)]
        pub enum $name { $($variant),+ }

        impl $name {
            const ALL: &[Self] = &[$(Self::$variant),+];

            pub const fn value(self) -> &'static str {
                match self { $(Self::$variant => $label),+ }
            }
        }
    };
}

labels!(Placement {
    Standalone => "standalone", PostCommit => "post_commit",
    PostCommitFinalize => "post_commit_finalize", PostUndelegate => "post_undelegate",
});
labels!(SendRetry {
    Transport => "transport", ServerError => "server_error", RateLimited => "rate_limited",
    UnhealthyRpc => "unhealthy_rpc",
});
labels!(Backoff {
    Intent => "intent", FollowUp => "follow_up_planning", Preparation => "preparation",
    Blockhash => "blockhash", StageWrite => "stage_write", Send => "send",
    Signature => "signature_status", Receipt => "receipt_write",
});

impl Backoff {
    pub const COUNT: usize = Self::ALL.len();
}

labels!(Repair {
    Split => "split_after_rejection", DropActions => "drop_actions",
    TruncateUndelegation => "truncate_undelegation", LegacyFinalize => "legacy_finalize",
});
labels!(Resolution {
    Confirmed => "confirmed", Failed => "failed_on_chain", Expired => "expired", RpcError => "rpc_error",
});
#[derive(Clone, Copy)]
pub enum Callback {
    Success,
    Error,
    Timeout,
    Built,
    BuildFailed,
    RpcAccepted,
    RpcFailed,
}

impl Callback {
    const ALL: &[Self] = &[
        Self::Success,
        Self::Error,
        Self::Timeout,
        Self::Built,
        Self::BuildFailed,
        Self::RpcAccepted,
        Self::RpcFailed,
    ];

    fn labels(self) -> (&'static str, &'static str) {
        match self {
            Self::Success => ("reported_result", "success"),
            Self::Error => ("reported_result", "error"),
            Self::Timeout => ("reported_result", "timeout"),
            Self::Built => ("build", "signed"),
            Self::BuildFailed => ("build", "failed"),
            Self::RpcAccepted => ("submission", "rpc_accepted"),
            Self::RpcFailed => ("submission", "rpc_failed"),
        }
    }
}

fn counter(name: &str, help: &str, labels: &[&str]) -> IntCounterVec {
    IntCounterVec::new(Opts::new(name, help), labels).unwrap()
}

lazy_static::lazy_static! {
    static ref MIX: IntCounterVec = counter(
        "committor_intent_mix_total", "Newly accepted intent bundles by requested work",
        &["actions", "callbacks"],
    );
    static ref ACTIONS: IntCounterVec = counter(
        "committor_base_actions_requested_total", "Base actions in newly accepted intent bundles",
        &["placement"],
    );
    static ref CALLBACKS: IntCounterVec = counter(
        "committor_action_callbacks_total", "Action callback events by local lifecycle phase",
        &["phase", "outcome"],
    );
    static ref SEND_RETRIES: IntCounterVec = counter(
        "committor_settlement_send_retries_total", "Base settlement sends retried with the same signature after an RPC failure",
        &["reason"],
    );
    static ref BACKOFFS: IntCounterVec = counter(
        "committor_settlement_backoffs_total", "Settlement backoff waits started, including pending signature polls",
        &["stage"],
    );
    static ref REPAIRS: IntCounterVec = counter(
        "committor_settlement_repairs_total", "Settlement repairs selected after rejection, not transaction dispatches",
        &["reason"],
    );
    static ref INTENT_RETRIES: IntCounter = IntCounter::new(
        "committor_settlement_intent_retries_total", "Transient intent failures admitted for retry",
    ).unwrap();
    static ref RESOLUTIONS: IntCounterVec = counter(
        "committor_settlement_signature_resolutions_total", "Completed pending-signature resolutions",
        &["outcome"],
    );
    static ref RECEIPTS: IntCounterVec = counter(
        "committor_settlement_receipt_write_failures_total", "Failed ER settlement receipt writes",
        &["base_confirmed"],
    );
}

pub(super) fn register() {
    for labels in [["none", "none"], ["present", "none"], ["present", "present"]] {
        MIX.with_label_values(&labels);
    }
    for &placement in Placement::ALL {
        actions(placement, 0);
    }
    for &event in Callback::ALL {
        callback(event, 0);
    }
    for &reason in SendRetry::ALL {
        SEND_RETRIES.with_label_values(&[reason.value()]);
    }
    for &stage in Backoff::ALL {
        BACKOFFS.with_label_values(&[stage.value()]);
    }
    for &reason in Repair::ALL {
        REPAIRS.with_label_values(&[reason.value()]);
    }
    for &outcome in Resolution::ALL {
        RESOLUTIONS.with_label_values(&[outcome.value()]);
    }
    for value in ["false", "true"] {
        RECEIPTS.with_label_values(&[value]);
    }

    REGISTRY.register(Box::new(INTENT_RETRIES.clone())).unwrap();
    for counter in [
        &*MIX,
        &*ACTIONS,
        &*CALLBACKS,
        &*SEND_RETRIES,
        &*BACKOFFS,
        &*REPAIRS,
        &*RESOLUTIONS,
        &*RECEIPTS,
    ] {
        REGISTRY.register(Box::new(counter.clone())).unwrap();
    }
}

pub fn intent(actions: bool, callbacks: bool) {
    let presence = |present| if present { "present" } else { "none" };
    MIX.with_label_values(&[presence(actions), presence(callbacks)]).inc();
}

pub fn actions(placement: Placement, count: u64) {
    ACTIONS.with_label_values(&[placement.value()]).inc_by(count);
}

pub fn callback(event: Callback, count: u64) {
    let (phase, outcome) = event.labels();
    CALLBACKS.with_label_values(&[phase, outcome]).inc_by(count);
}

pub fn send_retry(reason: SendRetry) {
    SEND_RETRIES.with_label_values(&[reason.value()]).inc();
}

pub fn backoff(stage: Backoff) {
    BACKOFFS.with_label_values(&[stage.value()]).inc();
}

pub fn repair(repair: Repair) {
    REPAIRS.with_label_values(&[repair.value()]).inc();
}

pub fn intent_retry() {
    INTENT_RETRIES.inc();
}

pub fn resolution(outcome: Resolution) {
    RESOLUTIONS.with_label_values(&[outcome.value()]).inc();
}

pub fn receipt_write_failed(base_confirmed: bool) {
    RECEIPTS
        .with_label_values(&[if base_confirmed { "true" } else { "false" }])
        .inc();
}
