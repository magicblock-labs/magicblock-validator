use std::mem;

use mbv_core::traits::ActionError;
use program::outbox::PendingTransaction;
use rpc_client::MagicBlockRpcClientError;
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::SerializableTransaction;
use solana_signature::Signature;
use solana_signer::Signer;
use tracing::{error, info, warn};

use super::{
    error::TransactionExecutionError,
    utils::{
        handle_actions_result, prepare_transaction, recovery_commit_nonces,
        resolve_pending_signature, split_for_follow_up,
    },
};
use crate::{
    execution::{
        ExecutionContext, ExecutionOutput, IntentExecutionReport,
        error::{IntentExecutorError, IntentExecutorResult},
        preparation::cleanup_resources::CleanupResources,
        progress::{ExecutionProgress, TransactionProgress},
    },
    shared::{
        outbox::progress::PendingExecution,
        tasks::{
            Task,
            task_strategist::{TransactionPlan, TransactionStrategy},
        },
    },
};

#[cfg(test)]
mod tests;

const TRANSACTION_LOOP_CEILING: u8 = 10;

/// Runs the selected transaction and any remaining actions or undelegations.
/// A confirmed commit is never included in subsequent recovery attempts.
pub(in crate::execution) struct TransactionExecutor<'a> {
    pub(super) ctx: &'a ExecutionContext,
    pub(super) report: &'a mut IntentExecutionReport,
    pub(super) intent_id: u64,
    pub(super) committed_pubkeys: &'a [Pubkey],
    pub(super) current: TransactionStrategy,
    follow_up: Option<TransactionStrategy>,
    follow_up_actions: Vec<u64>,
    pub(in crate::execution) pending_transaction: Option<PendingTransaction>,
    recovered_transaction: Option<PendingTransaction>,
    current_attempt: u8,
}

impl<'a> TransactionExecutor<'a> {
    pub(in crate::execution) fn new(
        ctx: &'a ExecutionContext,
        report: &'a mut IntentExecutionReport,
        intent_id: u64,
        committed_pubkeys: &'a [Pubkey],
        plan: TransactionPlan,
    ) -> Self {
        let TransactionPlan {
            current,
            follow_up,
            follow_up_actions,
        } = plan;
        Self {
            ctx,
            report,
            intent_id,
            committed_pubkeys,
            current,
            follow_up,
            follow_up_actions,
            pending_transaction: None,
            recovered_transaction: None,
            current_attempt: 0,
        }
    }

    pub(in crate::execution) fn resume_follow_up(
        ctx: &'a ExecutionContext,
        report: &'a mut IntentExecutionReport,
        intent_id: u64,
        commit_signature: Signature,
        strategy: TransactionStrategy,
    ) -> Self {
        let executor = Self::new(ctx, report, intent_id, &[], strategy.into());
        executor.report.progress.confirmed_commit = Some(commit_signature);
        executor
    }

    pub(in crate::execution) async fn execute(
        mut self,
        deadline: u64,
    ) -> IntentExecutorResult<ExecutionOutput> {
        loop {
            let result = self.execute_with_timeout(deadline).await;
            let result = match result {
                Ok(Err(err))
                    if self.is_combined()
                        && !self.committed_pubkeys.is_empty()
                        && self.has_follow_up_tasks()
                        && err.is_recoverable_by_splitting() =>
                {
                    let (current, follow_up) = split_for_follow_up(
                        &self.ctx.signer().pubkey(),
                        mem::take(&mut self.current),
                        |task| self.is_follow_up(task),
                    );
                    self.current = current;
                    self.follow_up = Some(follow_up);
                    self.current_attempt = 0;
                    self.report.add_patched_error(err);
                    continue;
                }
                result => result,
            };

            // Retain the existing callback policy after settlement and for actions
            // alone. Unsettled reservations stay pending instead of reporting failure.
            let unsettled = self.report.progress.confirmed_commit.is_none()
                && !self.committed_pubkeys.is_empty();
            let report_callbacks = (self.is_combined() || result.is_ok())
                && (!unsettled || matches!(&result, Ok(Ok(_))));
            let result =
                result.and_then(|result| result.map_err(IntentExecutorError::FailedExecution));
            if report_callbacks {
                self.execute_callbacks(
                    result.as_ref().ok().copied(),
                    result.as_ref().map(|_| ()).map_err(ActionError::from),
                );
            }

            match result {
                Ok(signature) => {
                    if let Some(follow_up) = self.follow_up.take() {
                        self.current = follow_up;
                        self.report.progress = ExecutionProgress {
                            confirmed_commit: Some(signature),
                            ..Default::default()
                        };
                        self.pending_transaction = None;
                        self.current_attempt = 0;
                    } else {
                        let output = ExecutionOutput {
                            confirmed_commit: self.report.progress.confirmed_commit,
                            signature,
                        };
                        self.report.progress = output.progress();
                        return Ok(output);
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn execute_with_timeout(
        &mut self,
        deadline: u64,
    ) -> IntentExecutorResult<Result<Signature, TransactionExecutionError>> {
        if self.current.has_actions_callbacks()
            || self.follow_up.as_ref().is_some_and(TransactionStrategy::has_actions_callbacks)
        {
            if self.ctx.engine.blocks().current_slot() < deadline {
                let mut slots = self.ctx.current_slot.subscribe();
                tokio::select! {
                    biased;
                    _ = slots.wait_for(|slot| *slot >= deadline) => {}
                    result = self.execute_current() => return result,
                }
            }
            // Only callbacks expire. Keep actions and resolve any pending transaction
            // before preparing another one, since the cancelled send may still land.
            info!("Intent callbacks timed out; continuing execution");
            self.execute_callbacks(None, Err(ActionError::TimeoutError));
        }
        self.execute_current().await
    }

    #[tracing::instrument(skip_all, fields(stage =
        if self.follow_up.is_some() { "commit" }
        else if self.report.progress.confirmed_commit.is_some() { "follow_up" }
        else { "combined" }
    ))]
    async fn execute_current(
        &mut self,
    ) -> IntentExecutorResult<Result<Signature, TransactionExecutionError>> {
        let ctx = self.ctx;
        let confirmed_commit = self.report.progress.confirmed_commit;
        let has_follow_up = self.follow_up.is_some();
        let mut reconciled_outbox =
            self.recovered_transaction.is_some() || self.pending_transaction.is_some();
        loop {
            if self.pending_transaction.is_none() && !reconciled_outbox {
                reconciled_outbox = true;
                self.recovered_transaction = self.recover_pending_from_outbox().await;
            }

            if let Some(pending) = self.recovered_transaction {
                self.report.progress.transaction =
                    TransactionProgress::Submitted(pending.signature);
                let resolved = resolve_pending_signature(&ctx.intent_client, &pending).await?;
                self.recovered_transaction = None;
                if let Some(Ok(())) = resolved {
                    self.report.progress.transaction =
                        TransactionProgress::Confirmed(pending.signature);
                    break Ok(Ok(pending.signature));
                }
                self.report.progress.transaction = TransactionProgress::Rejected(pending.signature);
            }

            // Resolve a previously sent transaction before skipping an empty follow-up.
            if let Some(commit_signature) = confirmed_commit
                && self.current.tasks.is_empty()
            {
                return Ok(Ok(commit_signature));
            }

            let (pending, sent) = if let Some(pending) = self.pending_transaction {
                let commitment = ctx.intent_client.commitment().commitment;
                let unconfirmed = MagicBlockRpcClientError::CannotConfirmTransactionSignatureStatus(
                    pending.signature,
                    commitment,
                );
                (pending, Err(unconfirmed.into()))
            } else {
                self.current_attempt += 1;

                // Keep this attempt's resources outside the cancellable preparation future.
                let cleanup = self.report.cleanup.push_mut(CleanupResources::default());
                let prepared_transaction = prepare_transaction(
                    &ctx.intent_client,
                    ctx.signer(),
                    ctx.transaction_preparator.as_ref(),
                    &self.current,
                    cleanup,
                )
                .await
                .map_err(IntentExecutorError::FailedPreparation)?;

                // Record in outbox before sending
                let pending = PendingTransaction {
                    signature: *prepared_transaction.get_signature(),
                    blockhash: *prepared_transaction.get_recent_blockhash(),
                };
                self.report.progress.transaction = TransactionProgress::Prepared(pending.signature);
                let recovery_commit_nonces = recovery_commit_nonces(&self.current.tasks);
                self.report.record_callbacks(self.intent_id, ctx.outbox_client.as_ref()).await?;
                ctx.outbox_client
                    .set_intent_execution_stage(
                        self.intent_id,
                        PendingExecution {
                            transaction: pending,
                            confirmed_commit,
                            has_follow_up,
                        }
                        .into_stage(),
                        recovery_commit_nonces,
                    )
                    .await?;

                // Now record locally signature of tx we about to send
                // Precaution for timeout in between
                self.pending_transaction = Some(pending);
                self.report.progress.transaction =
                    TransactionProgress::Submitted(pending.signature);

                // Send signed tx
                let sent = ctx
                    .intent_client
                    .send_signed_tx_with_retries(&prepared_transaction, &self.current.tasks)
                    .await;
                (pending, sent)
            };
            let signature = &pending.signature;

            let mut expired = false;
            let execution_result = match sent {
                Err(err) if err.is_unconfirmed() => {
                    warn!(%signature, error = ?err, "Resolving unconfirmed transaction");
                    match resolve_pending_signature(&ctx.intent_client, &pending).await? {
                        Some(result) => result.map_err(|err| {
                            TransactionExecutionError::try_from_transaction_error(
                                err,
                                Some(*signature),
                                &self.current.tasks,
                                self.current.task_instruction_offset(),
                            )
                            .unwrap_or_else(|err| {
                                MagicBlockRpcClientError::SentTransactionError(err, *signature)
                                    .into()
                            })
                        }),
                        None => {
                            expired = true;
                            Err(err)
                        }
                    }
                }
                result => result,
            };

            let execution_err = match execution_result {
                Ok(()) => {
                    self.report.progress.transaction = TransactionProgress::Confirmed(*signature);
                    return Ok(Ok(*signature));
                }
                Err(err) => err,
            };
            if expired || execution_err.is_rejected() {
                self.report.progress.transaction = TransactionProgress::Rejected(*signature);
            }
            let stop = !expired && self.recover(&execution_err).await?.is_break();
            self.pending_transaction = None;
            if stop {
                return Ok(Err(execution_err));
            }

            if let Some(commit_signature) = confirmed_commit
                && self.current.tasks.is_empty()
            {
                // Failed actions can leave no work after a confirmed commit.
                // Keep undelegation failures visible even when patching removes all tasks.
                if matches!(execution_err, TransactionExecutionError::ActionsError(..)) {
                    self.report.add_patched_error(execution_err);
                    return Ok(Ok(commit_signature));
                }
                return Ok(Err(execution_err));
            }

            if self.current_attempt >= TRANSACTION_LOOP_CEILING {
                error!("CRITICAL! Recursion ceiling reached");
                return Ok(Err(execution_err));
            } else {
                self.report.add_patched_error(execution_err);
            }
            ctx.intent_client.invalidate_cached_blockhash().await;
        }
    }

    async fn recover_pending_from_outbox(&self) -> Option<PendingTransaction> {
        match self.ctx.outbox_client.fetch_outbox_intent(self.intent_id).await {
            Ok(Some(bundle)) => PendingExecution::from_status(bundle.status())
                .filter(|pending| {
                    pending.has_follow_up == self.follow_up.is_some()
                        && pending.confirmed_commit.is_some()
                            == self.report.progress.confirmed_commit.is_some()
                })
                .map(|pending| pending.transaction),
            Ok(None) => None,
            Err(_) => {
                warn!(
                    intent_id = self.intent_id,
                    "Failed to reconcile pending transaction from outbox"
                );
                None
            }
        }
    }

    fn execute_callbacks(&mut self, signature: Option<Signature>, result: Result<(), ActionError>) {
        handle_actions_result(
            &self.ctx.signer().pubkey(),
            self.ctx.actions_callback_executor.as_ref(),
            self.report,
            &mut self.current,
            signature,
            result.clone(),
        );
        if let (Err(_), Some(follow_up)) = (&result, &mut self.follow_up) {
            handle_actions_result(
                &self.ctx.signer().pubkey(),
                self.ctx.actions_callback_executor.as_ref(),
                self.report,
                follow_up,
                signature,
                result,
            );
        }
    }

    fn is_combined(&self) -> bool {
        self.follow_up.is_none() && self.report.progress.confirmed_commit.is_none()
    }

    fn has_follow_up_tasks(&self) -> bool {
        self.current.tasks.iter().any(|task| self.is_follow_up(task))
    }

    fn is_follow_up(&self, task: &Task) -> bool {
        match task {
            Task::CommitFinalize(_) => false,
            Task::Undelegate(_) => true,
            Task::BaseAction(task) => self.follow_up_actions.contains(&task.action().id),
        }
    }
}
