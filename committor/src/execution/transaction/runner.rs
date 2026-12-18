use std::{mem, time::Duration};

use mbv_core::traits::ActionError;
use metrics::metrics::settlement::Repair;
use program::outbox::PendingTransaction;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_signer::Signer;
use tokio::time::timeout;
use tracing::{info, warn};

use super::{
    error::TransactionExecutionError,
    utils::{
        Submission, handle_actions_result, recovery_commit_nonces, resolve_pending_signature,
        split_for_follow_up,
    },
};
use crate::{
    execution::{
        ExecutionContext, ExecutionOutput, IntentExecutionReport,
        client::SignedTransaction,
        error::{IntentExecutorError, IntentExecutorResult},
        preparation::cleanup_resources::CleanupResources,
        progress::{ExecutionProgress, TransactionProgress},
        utils::is_terminal_execution_error,
        worker::Retry,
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

/// Runs the selected transaction and any remaining actions or undelegations.
/// A confirmed commit is never included in subsequent recovery attempts.
pub(in crate::execution) struct TransactionExecutor<'a> {
    pub(super) ctx: &'a ExecutionContext,
    pub(super) report: &'a mut IntentExecutionReport,
    pub(super) intent_id: u64,
    pub(super) committed_pubkeys: &'a [Pubkey],
    pub(super) current: TransactionStrategy,
    follow_up: Option<TransactionStrategy>,
    pending_transaction: Option<PendingTransaction>,
    signed_transaction: Option<SignedTransaction>,
    pub(super) pending_finalization: Option<(Pubkey, PendingTransaction, SignedTransaction)>,
    pub(super) finalized: std::collections::HashSet<Pubkey>,
}

impl<'a> TransactionExecutor<'a> {
    pub(in crate::execution) fn new(
        ctx: &'a ExecutionContext,
        report: &'a mut IntentExecutionReport,
        intent_id: u64,
        committed_pubkeys: &'a [Pubkey],
        plan: TransactionPlan,
    ) -> Self {
        let TransactionPlan { current, follow_up } = plan;
        Self {
            ctx,
            report,
            intent_id,
            committed_pubkeys,
            current,
            follow_up,
            pending_transaction: None,
            signed_transaction: None,
            pending_finalization: None,
            finalized: Default::default(),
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
        retry: &mut Retry,
        time_left: impl Fn() -> Option<Duration>,
    ) -> IntentExecutorResult<ExecutionOutput> {
        loop {
            let result = match self.execute_with_timeout(time_left(), retry).await {
                Err(IntentExecutorError::Stopped) => return Err(IntentExecutorError::Stopped),
                Ok(Err(err))
                    if self.is_combined()
                        && !self.committed_pubkeys.is_empty()
                        && self.has_tasks_after_commit()
                        && err.is_recoverable_by_splitting() =>
                {
                    self.record_repair(Repair::Split, &err, None);
                    let (current, follow_up) = split_for_follow_up(
                        &self.ctx.signer().pubkey(),
                        mem::take(&mut self.current),
                    );
                    self.current = current;
                    self.follow_up = Some(follow_up);
                    self.report.add_patched_error(err);
                    continue;
                }
                result => result,
            };

            let unsettled =
                self.report.progress.needs_recovery_on_error(!self.committed_pubkeys.is_empty());
            // After a stage write fails, restart can still send the action until the receipt lands.
            let failed_follow_up = self.report.progress.confirmed_commit.is_some()
                && !matches!(result, Err(IntentExecutorError::OutboxClientError(_)))
                && result.as_ref().is_err_and(|err| is_terminal_execution_error(err, true));
            let report_callbacks = (self.is_combined() || result.is_ok() || failed_follow_up)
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
        time_left: Option<Duration>,
        retry: &mut Retry,
    ) -> IntentExecutorResult<Result<Signature, TransactionExecutionError>> {
        if self.current.has_actions_callbacks()
            || self.follow_up.as_ref().is_some_and(TransactionStrategy::has_actions_callbacks)
        {
            if let Some(time_left) = time_left
                && let Ok(result) = timeout(time_left, self.execute_current(retry)).await
            {
                return result;
            }
            // Only callbacks expire. Keep actions and resolve any pending transaction
            // before preparing another one, since the cancelled send may still land.
            info!("Intent callbacks timed out; continuing execution");
            self.execute_callbacks(None, Err(ActionError::TimeoutError));
            // The timeout can interrupt a backoff while the slot is released.
            retry.acquire().await?;
        }
        self.execute_current(retry).await
    }

    #[tracing::instrument(skip_all, fields(stage =
        if self.follow_up.is_some() { "commit" }
        else if self.report.progress.confirmed_commit.is_some() { "follow_up" }
        else { "combined" }
    ))]
    async fn execute_current(
        &mut self,
        retry: &mut Retry,
    ) -> IntentExecutorResult<Result<Signature, TransactionExecutionError>> {
        let ctx = self.ctx;
        let confirmed_commit = self.report.progress.confirmed_commit;
        // A callback timeout can interrupt confirmation of a legacy repair.
        if let Some((account, pending, tx)) = self.pending_finalization.take()
            && resolve_pending_signature(
                &ctx.intent_client,
                &pending,
                Submission::Interrupted(&tx, &[]),
                retry,
            )
            .await?
        {
            self.finalized.insert(account);
        }
        loop {
            if self.pending_transaction.is_none()
                && matches!(
                    self.report.progress.transaction,
                    TransactionProgress::Preparing | TransactionProgress::Prepared(_)
                )
            {
                self.pending_transaction = self.recover_pending_from_outbox().await;
            }

            if let Some(pending) = self.pending_transaction
                && self.signed_transaction.is_none()
            {
                self.report.progress.transaction =
                    TransactionProgress::Submitted(pending.signature);
                if resolve_pending_signature(&ctx.intent_client, &pending, Submission::Saved, retry)
                    .await?
                {
                    self.report.progress.transaction =
                        TransactionProgress::Confirmed(pending.signature);
                    break Ok(Ok(pending.signature));
                }
                self.clear_pending(pending);
            }

            // Resolve a previously sent transaction before skipping an empty follow-up.
            if let Some(commit_signature) = confirmed_commit
                && self.current.tasks.is_empty()
            {
                return Ok(Ok(commit_signature));
            }

            let execution_err = match self.submit(retry).await {
                Ok(signature) => {
                    self.report.progress.transaction = TransactionProgress::Confirmed(signature);
                    return Ok(Ok(signature));
                }
                Err(IntentExecutorError::FailedExecution(err)) => err,
                Err(err) => return Err(err),
            };
            if let Some(pending) = self.pending_transaction.take() {
                self.report.progress.transaction = TransactionProgress::Rejected(pending.signature);
                if matches!(
                    execution_err,
                    TransactionExecutionError::UnfinalizedAccountError(..)
                ) {
                    self.report.previous_blockhash = Some(pending.blockhash);
                }
            }
            let flow = self.recover(&execution_err, retry).await?;
            if flow.is_break() {
                return Ok(Err(execution_err));
            }
            if let Some(commit_signature) = confirmed_commit
                && self.current.tasks.is_empty()
            {
                ctx.intent_client.invalidate_cached_blockhash().await;
                // Failed actions can leave no work after a confirmed commit.
                // Keep undelegation failures visible even when patching removes all tasks.
                if matches!(execution_err, TransactionExecutionError::ActionsError(..)) {
                    self.report.add_patched_error(execution_err);
                    return Ok(Ok(commit_signature));
                }
                return Ok(Err(execution_err));
            }

            self.report.add_patched_error(execution_err);
            ctx.intent_client.invalidate_cached_blockhash().await;
        }
    }

    /// Keep the prepared instructions and reservations across blockhash expiry.
    async fn submit(&mut self, retry: &mut Retry) -> IntentExecutorResult<Signature> {
        let ctx = self.ctx;
        // The callback expired during a live send. Resolve it through the same
        // recovery path as a fresh submission, keeping the prepared message.
        let mut message = if let (Some(pending), Some(signed)) =
            (self.pending_transaction, self.signed_transaction.take())
        {
            if resolve_pending_signature(
                &ctx.intent_client,
                &pending,
                Submission::Interrupted(&signed, &self.current.tasks),
                retry,
            )
            .await?
            {
                return Ok(pending.signature);
            }
            self.clear_pending(pending);
            signed.tx.message
        } else {
            let cleanup = self.report.cleanup.push_mut(CleanupResources::default());
            // A confirmed commit or reported callback rules out restarting the intent.
            // Retry this strategy in place and release its ALT reservation between attempts.
            retry.reset();
            loop {
                match ctx
                    .transaction_preparator
                    .prepare_for_strategy(ctx.signer(), &self.current, cleanup)
                    .await
                {
                    Err(err) if err.is_transient() => {
                        retry.warn(|intent_id| warn!(intent_id, error = ?err, "Retrying transaction preparation"));
                        let _ = ctx
                            .transaction_preparator
                            .cleanup_resources(ctx.signer(), cleanup, false)
                            .await;
                        cleanup.alt_reservation.clear();
                        retry.wait().await?;
                    }
                    result => break result?,
                }
            }
        };
        // Signing can be cancelled by the callback deadline. Keep the excluded hash
        // until the outbox records its replacement.
        if let Some(hash) = self.report.previous_blockhash {
            message.set_recent_blockhash(hash);
        }
        retry.reset();
        loop {
            let (signed, pending) = ctx.intent_client.sign(ctx.signer(), message, retry).await?;
            // Record in the outbox before sending. Keep the signed bytes locally
            // in case the callback deadline interrupts confirmation.
            self.report.progress.transaction = TransactionProgress::Prepared(pending.signature);
            let stage = PendingExecution {
                transaction: pending,
                confirmed_commit: self.report.progress.confirmed_commit,
                has_follow_up: self.follow_up.is_some(),
            };
            while let Err(error) = ctx
                .outbox_client
                .set_intent_execution_stage(
                    self.intent_id,
                    stage.into_stage(),
                    recovery_commit_nonces(&self.current.tasks),
                )
                .await
            {
                if stage.confirmed_commit.is_none() || !error.can_retry_stage_write() {
                    return Err(error.into());
                }
                // Retry the same follow-up signature without replaying the commit.
                retry.wait().await?;
            }
            self.report.previous_blockhash = None;
            self.pending_transaction = Some(pending);
            let signed = self.signed_transaction.insert(signed);
            self.report.progress.transaction = TransactionProgress::Submitted(pending.signature);
            let confirmed = resolve_pending_signature(
                &ctx.intent_client,
                &pending,
                Submission::New(signed, &self.current.tasks),
                retry,
            )
            .await;
            message = mem::take(&mut signed.tx.message);
            self.signed_transaction = None;
            if confirmed? {
                return Ok(pending.signature);
            }
            self.clear_pending(pending);
        }
    }

    fn clear_pending(&mut self, pending: PendingTransaction) {
        self.pending_transaction = None;
        self.report.progress.transaction = TransactionProgress::Rejected(pending.signature);
        self.report.previous_blockhash = Some(pending.blockhash);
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

    fn has_tasks_after_commit(&self) -> bool {
        self.current
            .tasks
            .iter()
            .rposition(|task| matches!(task, Task::CommitFinalize(_)))
            .is_some_and(|index| index + 1 < self.current.tasks.len())
    }
}
