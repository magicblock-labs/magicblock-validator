#[cfg(test)]
use std::time::Duration;
use std::time::Instant;

use program::{
    magic_scheduled_base_intent::ScheduledIntentBundle,
    outbox_intent_bundles::{OutboxIntentBundleStatus, OutboxRecovery},
};
use solana_instruction::error::InstructionError;
use solana_pubkey::Pubkey;
use solana_signer::Signer;
use solana_transaction_error::TransactionError;

use crate::{
    execution::{
        ExecutionContext, ExecutionOutput, IntentExecutionReport, IntentExecutionResult,
        error::{IntentExecutorError, IntentExecutorResult},
        progress::ExecutionProgress,
        task_builder::{TaskBuilder, TaskBuilderError},
        transaction::{
            runner::TransactionExecutor,
            utils::{requires_uniqueness_nonce, resolve_outbox_transaction},
        },
        utils::report_and_close_intent,
        worker::ExecutorSlot,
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
        started_at: Instant,
        history: &OutboxRecovery,
        slot: &mut ExecutorSlot,
    ) -> IntentExecutorResult<ExecutionOutput> {
        use crate::execution::transaction::error::TransactionExecutionError;

        let committed_pubkeys = intent.get_all_committed_pubkeys();
        let mut failed_transaction = None;
        let selected_actions = history.stage_actions.as_deref();
        let pending = PendingExecution::from_status(status);
        if let Some(pending) = pending {
            report.progress.confirmed_commit = pending.confirmed_commit;
            if selected_actions.is_none()
                && (pending.has_follow_up || pending.confirmed_commit.is_some())
                && intent.intent_bundle.actions().next().is_some()
            {
                return Err(IntentExecutorError::MissingStageActions(
                    pending.transaction.signature,
                ));
            }
            // Resolve the old transaction before building replacement work. It may still land.
            match resolve_outbox_transaction(
                &self.intent_client,
                &pending.transaction,
                &mut report.progress.transaction,
                slot,
            )
            .await?
            {
                Some(Ok(())) => {
                    let callbacks = intent
                        .intent_bundle
                        .actions()
                        .filter(|action| {
                            selected_actions.is_some_and(|ids| ids.contains(&action.id))
                        })
                        .filter_map(|action| {
                            action.validated_callback().map(|cb| (action.id, cb.clone()))
                        })
                        .collect();
                    report.record_callbacks(
                        self,
                        callbacks,
                        Some(pending.transaction.signature),
                        Ok(()),
                    );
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
                }
                Some(Err(err)) => {
                    let needs_plan = match err {
                        TransactionError::InstructionError(
                            _,
                            InstructionError::MaxInstructionTraceLengthExceeded,
                        )
                        | TransactionError::MaxLoadedAccountsDataSizeExceeded => {
                            !pending.has_follow_up && !committed_pubkeys.is_empty()
                        }
                        TransactionError::InstructionError(..) => {
                            pending.confirmed_commit.is_some() || !committed_pubkeys.is_empty()
                        }
                        _ => false,
                    };
                    if needs_plan {
                        failed_transaction = Some((pending.transaction, err));
                    } else if pending.confirmed_commit.is_none() {
                        return Err(TransactionExecutionError::landed(
                            err,
                            pending.transaction.signature,
                            None,
                        )
                        .into());
                    }
                }
                None => {}
            }
        } else if intent.is_empty() {
            return Err(IntentExecutorError::EmptyIntentError);
        }

        let plan = if report.progress.confirmed_commit.is_some() {
            let follow_up_actions =
                selected_actions.filter(|_| pending.is_some_and(|p| !p.has_follow_up));
            self.build_follow_up(intent, follow_up_actions).await.map(Into::into)
        } else {
            self.build_strategy(pending, intent, &committed_pubkeys).await
        };
        let plan = plan.map_err(|build_err| {
            failed_transaction.take().map_or(build_err, |(pending, err)| {
                IntentExecutorError::UnverifiedOutboxFailure(pending.signature, err)
            })
        })?;
        let mut executor =
            TransactionExecutor::new(self, report, intent.intent_id, &committed_pubkeys, plan);
        executor.rejected_follow_up =
            pending.filter(|p| p.confirmed_commit.is_some()).map(|p| p.transaction);
        if let Some((pending, err)) = failed_transaction {
            executor.recover_outbox_failure(pending, err, slot).await?;
        }
        executor
            .execute(slot, || {
                self.actions_timeout.checked_sub(started_at.elapsed())
            })
            .await
    }

    async fn build_strategy(
        &self,
        pending: Option<PendingExecution>,
        intent: &ScheduledIntentBundle,
        committed_pubkeys: &[Pubkey],
    ) -> IntentExecutorResult<TransactionPlan> {
        let authority = self.signer().pubkey();
        let (mut commit_tasks, follow_up_tasks) =
            TaskBuilder::build_tasks(self.task_info_provider.as_ref(), intent).await?;
        if committed_pubkeys.is_empty() {
            return Ok(TaskStrategist::build_strategy(
                commit_tasks,
                &authority,
                Some(intent.intent_id),
            )?
            .into());
        }
        let nonce = requires_uniqueness_nonce(&commit_tasks).then_some(intent.intent_id);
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
        follow_up_actions: Option<&[u64]>,
    ) -> IntentExecutorResult<TransactionStrategy> {
        let accounts: Vec<AccountSnapshot> = intent
            .get_commit_intent_accounts()
            .into_iter()
            .chain(intent.get_undelegate_intent_accounts())
            .chain(intent.get_commit_finalize_and_undelegate_intent_accounts())
            .flatten()
            .map(|account| (account.pubkey, account.remote_slot))
            .collect();
        let min_context_slot = intent
            .intent_bundle
            .committed_accounts()
            .map(|account| account.remote_slot)
            .max()
            .unwrap_or_default();
        let delegation_metadata = self
            .task_info_provider
            .fetch_delegation_metadata(&accounts, min_context_slot)
            .await
            .map_err(TaskBuilderError::FollowUpTasksBuildError)?;
        let pubkeys: Vec<_> = intent
            .get_commit_intent_pubkeys()
            .into_iter()
            .chain(intent.get_undelegate_intent_pubkeys())
            .flatten()
            .collect();
        self.intent_client.finalize_legacy_commits(self.signer(), &pubkeys).await?;

        // The commit is confirmed; only actions and undelegation remain.
        let mut tasks = TaskBuilder::build_follow_up_tasks(intent, &delegation_metadata)?;
        if let Some(ids) = follow_up_actions {
            tasks.retain(|task| task.action_id().is_none_or(|id| ids.contains(&id)));
        }
        let uniqueness_nonce = intent
            .intent_bundle
            .committed_accounts()
            .any(|account| account.commit_id <= 1)
            .then_some(intent.intent_id);
        Ok(TaskStrategist::build_strategy(
            tasks,
            &self.signer().pubkey(),
            uniqueness_nonce,
        )?)
    }
}

impl ExecutionContext {
    pub(crate) async fn execute_recorded_intent(
        &self,
        intent: &ScheduledIntentBundle,
        status: &OutboxIntentBundleStatus,
        history: &OutboxRecovery,
        slot: &mut ExecutorSlot,
    ) -> (
        IntentExecutionResult,
        Vec<crate::execution::preparation::cleanup_resources::CleanupResources>,
    ) {
        let started_at = Instant::now();
        let meta = ScheduledBaseIntentMeta::new(intent);
        let mut report = IntentExecutionReport {
            patched_errors: history.patched_errors.clone(),
            callback_results: self
                .actions_callback_executor
                .submit(intent.intent_id, &history.callbacks, true)
                .await,
            ..Default::default()
        };
        let result =
            self.execute_inner(status, intent, &mut report, started_at, history, slot).await;
        let result = report_and_close_intent(result, meta, &mut report, self).await;

        let result = IntentExecutionResult {
            inner: result,
            progress: report.progress,
            callbacks_reported: !report.callback_results.is_empty(),
        };
        (result, report.cleanup)
    }
}
