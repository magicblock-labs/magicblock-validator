use crate::{execution::queue::IntentQueue, shared::outbox::outbox_client::InternalOutboxClient};
use ::metrics::metrics::{
    self,
    settlement::{self, Placement},
};
use mbv_core::intent::outbox::outbox_intent_pda_with_bump;
use mbv_core::intent::{BaseAction, CommitType, MagicIntentBundle, UndelegateType};
use program::outbox_intent_bundles::OutboxIntentBundle;
use std::{sync::Arc, time::Duration};
use tracing::error;

pub(crate) struct IntentIntake {
    pub outbox_client: Arc<InternalOutboxClient>,
    pub queue: Arc<IntentQueue>,
    pub slot_interval: Duration,
}

impl IntentIntake {
    pub(crate) async fn run(self) {
        let mut interval = tokio::time::interval(self.slot_interval);
        loop {
            interval.tick().await;
            let accept_result = self.outbox_client.accept_scheduled_intents().await;
            let intent_bundles = accept_result.unwrap_or_else(|(accepted_intents, err)| {
                error!("Failed to accept intents: {}", err);
                accepted_intents
            });

            let intent_bundles = intent_bundles
                .into_iter()
                .map(|bundle| {
                    record_intent_mix(&bundle.intent_bundle);
                    let bump = outbox_intent_pda_with_bump(bundle.intent_id).1;
                    OutboxIntentBundle::accepted(bundle, bump)
                })
                .collect::<Vec<_>>();
            metrics::inc_committor_intents_count_by(intent_bundles.len() as u64);
            if let Err(err) = self.queue.schedule(intent_bundles).await {
                error!("Failed to schedule intent execution: {}", err);
            }
        }
    }
}

fn record_intent_mix(bundle: &MagicIntentBundle) {
    fn commit_actions(commit: Option<&CommitType>) -> &[BaseAction] {
        match commit {
            Some(CommitType::WithBaseActions { base_actions, .. }) => base_actions,
            _ => &[],
        }
    }

    let mut has_actions = false;
    let mut has_callbacks = false;
    let mut record = |placement, actions: &[BaseAction]| {
        if !actions.is_empty() {
            has_actions = true;
            has_callbacks |= actions.iter().any(|action| action.callback.is_some());
            settlement::actions(placement, actions.len() as u64);
        }
    };
    record(Placement::Standalone, &bundle.standalone_actions);
    record(
        Placement::PostCommit,
        commit_actions(bundle.commit.as_ref()),
    );
    record(
        Placement::PostCommitFinalize,
        commit_actions(bundle.commit_finalize.as_ref()),
    );
    for (placement, entry) in [
        (Placement::PostCommit, &bundle.commit_and_undelegate),
        (
            Placement::PostCommitFinalize,
            &bundle.commit_finalize_and_undelegate,
        ),
    ] {
        if let Some(entry) = entry {
            record(placement, commit_actions(Some(&entry.commit_action)));
            if let UndelegateType::WithBaseActions(actions) = &entry.undelegate_action {
                record(Placement::PostUndelegate, actions.as_slice());
            }
        }
    }
    settlement::intent(has_actions, has_callbacks);
}
