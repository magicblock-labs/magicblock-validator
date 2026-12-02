use program::{
    magic_scheduled_base_intent::ScheduledIntentBundle,
    outbox_intent_bundles::OutboxIntentBundleStatus,
};
use solana_pubkey::Pubkey;
use solana_signer::Signer;

use crate::{
    execution::{
        ExecutionContext, ExecutionOutput, IntentExecutionReport, IntentExecutionResult,
        error::{IntentExecutorError, IntentExecutorResult},
        progress::{ExecutionProgress, TransactionProgress},
        task_builder::{TaskBuilder, TaskBuilderError},
        transaction::{
            runner::TransactionExecutor,
            utils::{requires_uniqueness_nonce, resolve_pending_signature},
        },
        utils::report_and_close_intent,
    },
    shared::{
        account_state::AccountSnapshot,
        outbox::{ScheduledBaseIntentMeta, progress::PendingExecution},
        tasks::task_strategist::{TaskStrategist, TransactionPlan, TransactionStrategy},
    },
};

#[cfg(test)]
mod tests;

impl ExecutionContext {
    async fn execute_inner(
        &self,
        status: &OutboxIntentBundleStatus,
        intent: &ScheduledIntentBundle,
        report: &mut IntentExecutionReport,
    ) -> IntentExecutorResult<ExecutionOutput> {
        let mut unsettled = None;
        if let Some(pending) = PendingExecution::from_status(status) {
            report.progress = ExecutionProgress {
                confirmed_commit: pending.confirmed_commit,
                transaction: TransactionProgress::Submitted(pending.transaction.signature),
            };
            // Resolve the old transaction before building replacement work: it may still land.
            let resolved =
                resolve_pending_signature(&self.intent_client, &pending.transaction).await?;
            if let Some(Ok(())) = resolved {
                report.progress.transaction =
                    TransactionProgress::Confirmed(pending.transaction.signature);
                if !pending.has_follow_up {
                    return Ok(ExecutionOutput {
                        confirmed_commit: pending.confirmed_commit,
                        signature: pending.transaction.signature,
                    });
                }
                report.progress = ExecutionProgress {
                    confirmed_commit: Some(pending.transaction.signature),
                    ..Default::default()
                };
            } else {
                report.progress.transaction =
                    TransactionProgress::Rejected(pending.transaction.signature);
                unsettled = resolved.map(|_| pending.transaction);
            }
        } else if intent.is_empty() {
            return Err(IntentExecutorError::EmptyIntentError);
        }

        let committed_pubkeys = intent.get_all_committed_pubkeys();
        let mut executor = if let Some(commit_signature) = report.progress.confirmed_commit {
            let strategy = self.build_follow_up(intent).await?;
            TransactionExecutor::resume_follow_up(
                self,
                report,
                intent.intent_id,
                commit_signature,
                strategy,
            )
        } else {
            let strategy = self.build_strategy(status, intent, &committed_pubkeys).await?;
            TransactionExecutor::new(self, report, intent.intent_id, &committed_pubkeys, strategy)
        };
        executor.pending_transaction = unsettled;
        let deadline = intent.slot.saturating_add(self.actions_timeout_slots);
        executor.execute(|| self.slot_reached(deadline)).await
    }

    async fn slot_reached(&self, slot: u64) {
        while self.engine.blocks().current_slot() < slot {
            let mut blocks = self.engine.blocks().subscribe().await;
            while self.engine.blocks().current_slot() < slot && blocks.recv().await.is_some() {}
        }
    }

    async fn build_strategy(
        &self,
        status: &OutboxIntentBundleStatus,
        intent: &ScheduledIntentBundle,
        committed_pubkeys: &[Pubkey],
    ) -> IntentExecutorResult<TransactionPlan> {
        let authority = self.signer().pubkey();
        let pending = PendingExecution::from_status(status);
        if pending.is_none() && committed_pubkeys.is_empty() {
            // Standalone actions use one transaction with a per-intent uniqueness nonce.
            let tasks = TaskBuilder::commit_tasks(&self.task_info_provider, intent).await?;
            return Ok(
                TaskStrategist::build_strategy(tasks, &authority, Some(intent.intent_id))?.into(),
            );
        }

        let (commit_tasks, follow_up_tasks) = futures_util::future::join(
            TaskBuilder::commit_tasks(&self.task_info_provider, intent),
            TaskBuilder::follow_up_tasks(&self.task_info_provider, intent),
        )
        .await;
        let (mut commit_tasks, follow_up_tasks) = (commit_tasks?, follow_up_tasks?);
        // Resumed standalone actions still need their per-intent uniqueness nonce.
        let nonce = (committed_pubkeys.is_empty() || requires_uniqueness_nonce(&commit_tasks))
            .then_some(intent.intent_id);
        // Resumed work must respect the plan already recorded in the outbox.
        if pending.is_some_and(|progress| !progress.has_follow_up) {
            commit_tasks.extend(follow_up_tasks.iter().cloned());
            let strategy = TaskStrategist::build_strategy(commit_tasks, &authority, nonce)?;
            return Ok(TransactionPlan::combined(strategy, &follow_up_tasks));
        }
        Ok(if pending.is_some() {
            TaskStrategist::build_split_plan(commit_tasks, follow_up_tasks, &authority, nonce)?
        } else {
            TaskStrategist::build_plan(commit_tasks, follow_up_tasks, &authority, nonce)?
        })
    }

    async fn build_follow_up(
        &self,
        intent: &ScheduledIntentBundle,
    ) -> IntentExecutorResult<TransactionStrategy> {
        let accounts: Vec<AccountSnapshot> = intent
            .get_commit_intent_accounts()
            .into_iter()
            .chain(intent.get_undelegate_intent_accounts())
            .flatten()
            .map(|account| (account.pubkey, account.remote_slot))
            .collect();
        if !accounts.is_empty() {
            let min_context_slot = accounts.iter().map(|(_, slot)| *slot).max().unwrap_or_default();
            self.task_info_provider
                .fetch_delegation_metadata(&accounts, min_context_slot)
                .await
                .map_err(TaskBuilderError::FollowUpTasksBuildError)?;
            let pubkeys: Vec<_> = accounts.iter().map(|(pubkey, _)| *pubkey).collect();
            self.intent_client.finalize_legacy_commits(self.signer(), &pubkeys).await?;
        }

        // The commit is confirmed; only actions and undelegation remain.
        let tasks = TaskBuilder::follow_up_tasks(&self.task_info_provider, intent).await?;
        let uniqueness_nonce = intent
            .get_all_committed_accounts()
            .iter()
            .any(|account| account.commit_id == 1)
            .then_some(intent.intent_id);
        Ok(TaskStrategist::build_strategy(
            tasks,
            &self.signer().pubkey(),
            uniqueness_nonce,
        )?)
    }
}

impl ExecutionContext {
    pub(crate) async fn execute_intent(
        &self,
        intent: &ScheduledIntentBundle,
        status: &OutboxIntentBundleStatus,
    ) -> (
        IntentExecutionResult,
        Vec<crate::execution::preparation::cleanup_resources::CleanupResources>,
    ) {
        let meta = ScheduledBaseIntentMeta::new(intent);
        let mut report = IntentExecutionReport::default();
        let result = self.execute_inner(status, intent, &mut report).await;
        let result =
            report_and_close_intent(result, meta, &mut report, self.outbox_client.as_ref()).await;

        let result = IntentExecutionResult {
            inner: result,
            progress: report.progress,
            callbacks_reported: report.callbacks_reported(),
        };
        (result, report.cleanup)
    }
}
