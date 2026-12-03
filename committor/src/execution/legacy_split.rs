use delegation_program_api::discriminator::DlpDiscriminator;
use mbv_core::intent::BaseAction;
use program::magic_scheduled_base_intent::ScheduledIntentBundle;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;

use super::{
    ExecutionContext,
    error::{IntentExecutorError, IntentExecutorResult},
};
use crate::shared::tasks::utils::create_action_tasks;

fn dlp_instructions(tx: &VersionedTransaction) -> impl Iterator<Item = &[u8]> {
    tx.message.instructions().iter().filter_map(|ix| {
        let program = tx.message.static_account_keys().get(usize::from(ix.program_id_index))?;
        (*program == delegation_program_api::id()).then_some(ix.data.as_slice())
    })
}

fn commit_side_actions(intent: &ScheduledIntentBundle) -> &[BaseAction] {
    let bundle = &intent.intent_bundle;
    if let Some(group) = &bundle.commit_finalize_and_undelegate {
        group.commit_action.base_actions()
    } else if bundle.commit_and_undelegate.is_none()
        && let Some(group) = &bundle.commit_finalize
    {
        group.base_actions()
    } else {
        &[]
    }
}

impl ExecutionContext {
    pub(super) async fn legacy_undelegations_outstanding(
        &self,
        intent: &ScheduledIntentBundle,
        commit: Signature,
        signature: Signature,
    ) -> IntentExecutorResult<bool> {
        let bundle = &intent.intent_bundle;
        let expected = intent
            .get_undelegate_intent_accounts()
            .into_iter()
            .chain(intent.get_commit_finalize_and_undelegate_intent_accounts())
            .map(Vec::len)
            .sum::<usize>();
        let trailing = commit_side_actions(intent);
        let prefix = std::iter::once(trailing)
            .chain(bundle.commit.iter().map(|group| group.base_actions()))
            .chain(
                bundle
                    .commit_and_undelegate
                    .iter()
                    .map(|group| group.commit_action.base_actions()),
            );
        if trailing.is_empty() && (expected == 0 || prefix.clone().all(|group| group.is_empty())) {
            return Ok(false);
        }
        let authority = self.engine.authority();
        let tx = self.intent_client.confirmed_transaction(signature, &authority).await?;
        let mut instructions = dlp_instructions(&tx);
        if !trailing.is_empty()
            && !prefix.flat_map(create_action_tasks).all(|task| {
                instructions.next() == Some(task.instruction(&authority).data.as_slice())
            })
        {
            self.check_legacy_commit_actions(intent, commit).await?;
        }
        let discriminator = DlpDiscriminator::Undelegate.to_vec();
        let actual = dlp_instructions(&tx).filter(|data| *data == discriminator).count();
        if actual == expected {
            Ok(false)
        } else if actual == 0 {
            Ok(true)
        } else {
            Err(IntentExecutorError::LegacySplitPlanUnavailable(signature))
        }
    }

    pub(super) async fn check_legacy_commit_actions(
        &self,
        intent: &ScheduledIntentBundle,
        commit: Signature,
    ) -> IntentExecutorResult<()> {
        let actions = commit_side_actions(intent);
        if actions.is_empty() {
            return Ok(());
        }
        let authority = self.engine.authority();
        let tx = self.intent_client.confirmed_transaction(commit, &authority).await?;
        let instructions: Vec<_> = dlp_instructions(&tx).collect();
        let direct = DlpDiscriminator::CommitFinalize.to_vec();
        let buffered = DlpDiscriminator::CommitFinalizeFromBuffer.to_vec();
        let last = instructions
            .iter()
            .rposition(|ix| ix.starts_with(&direct) || ix.starts_with(&buffered));
        let expected = create_action_tasks(actions).map(|task| task.instruction(&authority).data);
        if last.is_some_and(|i| instructions[i + 1..].iter().copied().eq(expected)) {
            Ok(())
        } else {
            Err(IntentExecutorError::LegacySplitPlanUnavailable(commit))
        }
    }
}
