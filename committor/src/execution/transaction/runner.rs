use std::{mem, time::Duration};

use mbv_core::traits::ActionError;
use program::outbox::PendingTransaction;
use rpc_client::MagicBlockRpcClientError;
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::SerializableTransaction;
use solana_signature::Signature;
use solana_signer::Signer;
use tokio::time::timeout;
use tracing::{error, info, warn};

use super::{
    error::TransactionExecutionError,
    utils::{
        handle_actions_result, prepare_transaction, recovery_commit_nonces,
        resolve_outbox_transaction, resolve_pending_signature, split_for_follow_up,
    },
};
use crate::{
    execution::{
        ExecutionContext, ExecutionOutput, IntentExecutionReport,
        error::{IntentExecutorError, IntentExecutorResult},
        preparation::cleanup_resources::CleanupResources,
        progress::{ExecutionProgress, TransactionProgress},
        worker::ExecutorSlot,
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
    pending_transaction: Option<PendingTransaction>,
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
        let TransactionPlan { current, follow_up } = plan;
        Self {
            ctx,
            report,
            intent_id,
            committed_pubkeys,
            current,
            follow_up,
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
        slot: &mut ExecutorSlot,
        time_left: impl Fn() -> Option<Duration>,
    ) -> IntentExecutorResult<ExecutionOutput> {
        loop {
            let result = self.execute_with_timeout(slot, time_left()).await;
            let result = match result {
                Err(err @ IntentExecutorError::Shutdown) => return Err(err),
                Ok(Err(err))
                    if self.is_combined()
                        && !self.committed_pubkeys.is_empty()
                        && self.has_tasks_after_commit()
                        && err.is_recoverable_by_splitting() =>
                {
                    let (current, follow_up) = split_for_follow_up(
                        &self.ctx.signer().pubkey(),
                        mem::take(&mut self.current),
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
        slot: &mut ExecutorSlot,
        time_left: Option<Duration>,
    ) -> IntentExecutorResult<Result<Signature, TransactionExecutionError>> {
        if self.current.has_actions_callbacks()
            || self.follow_up.as_ref().is_some_and(TransactionStrategy::has_actions_callbacks)
        {
            if let Some(time_left) = time_left
                && let Ok(result) = timeout(time_left, self.execute_current(slot)).await
            {
                return result;
            }
            // Only callbacks expire. Keep actions and resolve any pending transaction
            // before preparing another one, since the cancelled send may still land.
            info!("Intent callbacks timed out; continuing execution");
            self.execute_callbacks(None, Err(ActionError::TimeoutError));
        }
        self.execute_current(slot).await
    }

    #[tracing::instrument(skip_all, fields(stage =
        if self.follow_up.is_some() { "commit" }
        else if self.report.progress.confirmed_commit.is_some() { "follow_up" }
        else { "combined" }
    ))]
    async fn execute_current(
        &mut self,
        slot: &mut ExecutorSlot,
    ) -> IntentExecutorResult<Result<Signature, TransactionExecutionError>> {
        let ctx = self.ctx;
        let confirmed_commit = self.report.progress.confirmed_commit;
        if self.pending_transaction.is_none() && self.recovered_transaction.is_none() {
            self.recovered_transaction = self.recover_pending_from_outbox().await?;
        }
        // Resolve a previously sent transaction before skipping an empty follow-up.
        if let Some(pending) = self.recovered_transaction {
            match resolve_outbox_transaction(
                &ctx.intent_client,
                &pending,
                &mut self.report.progress.transaction,
                slot,
            )
            .await?
            {
                Some(Ok(())) => {
                    self.recovered_transaction = None;
                    return Ok(Ok(pending.signature));
                }
                Some(Err(err)) => self.recover_outbox_action(pending, err, slot).await?,
                None => {}
            }
            self.recovered_transaction = None;
        }

        if let Some(commit_signature) = confirmed_commit
            && self.current.tasks.is_empty()
            && self.pending_transaction.is_none()
        {
            return Ok(Ok(commit_signature));
        }

        loop {
            let (pending, sent) = if let Some(pending) = self.pending_transaction {
                let commitment = ctx.intent_client.commitment().commitment;
                let unconfirmed = MagicBlockRpcClientError::CannotConfirmTransactionSignatureStatus(
                    pending.signature,
                    commitment,
                );
                (pending, Err(unconfirmed.into()))
            } else {
                self.send_current().await?
            };
            let signature = &pending.signature;

            let mut expired = false;
            let execution_result = match sent {
                Err(err) if err.is_unconfirmed() => {
                    warn!(%signature, error = ?err, "Resolving unconfirmed transaction");
                    match resolve_pending_signature(&ctx.intent_client, &pending, slot).await? {
                        Some(result) => result.map_err(|err| {
                            TransactionExecutionError::landed(err, *signature, Some(&self.current))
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
            // Keep the signature if the callback deadline interrupts recovery.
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
            }
            self.report.add_patched_error(execution_err);
            ctx.intent_client.invalidate_cached_blockhash().await;
        }
    }

    async fn send_current(
        &mut self,
    ) -> IntentExecutorResult<(PendingTransaction, Result<(), TransactionExecutionError>)> {
        let ctx = self.ctx;
        // Keep this attempt's resources outside the cancellable preparation future.
        let cleanup = self.report.cleanup.push_mut(CleanupResources::default());
        let tx = prepare_transaction(
            &ctx.intent_client,
            ctx.signer(),
            ctx.transaction_preparator.as_ref(),
            &self.current,
            cleanup,
        )
        .await
        .map_err(IntentExecutorError::FailedPreparation)?;

        let pending = PendingTransaction {
            signature: *tx.get_signature(),
            blockhash: *tx.get_recent_blockhash(),
        };
        self.report.progress.transaction = TransactionProgress::Prepared(pending.signature);
        // Record the signature and blockhash before sending so they survive a restart.
        ctx.outbox_client
            .set_intent_execution_stage(
                self.intent_id,
                PendingExecution {
                    transaction: pending,
                    confirmed_commit: self.report.progress.confirmed_commit,
                    has_follow_up: self.follow_up.is_some(),
                }
                .into_stage(),
                recovery_commit_nonces(&self.current.tasks),
            )
            .await?;

        // Keep the same signature in memory if the callback deadline interrupts the send.
        self.pending_transaction = Some(pending);
        self.report.progress.transaction = TransactionProgress::Submitted(pending.signature);
        self.current_attempt += 1;
        let result = ctx.intent_client.send_signed_tx_with_retries(&tx, &self.current.tasks).await;
        Ok((pending, result))
    }

    async fn recover_pending_from_outbox(
        &self,
    ) -> IntentExecutorResult<Option<PendingTransaction>> {
        let bundle = self.ctx.outbox_client.fetch_outbox_intent(self.intent_id).await?;
        Ok(bundle
            .and_then(|bundle| PendingExecution::from_status(bundle.status()))
            .filter(|pending| {
                pending.has_follow_up == self.follow_up.is_some()
                    && pending.confirmed_commit == self.report.progress.confirmed_commit
                    && self.report.progress.transaction
                        != TransactionProgress::Rejected(pending.transaction.signature)
            })
            .map(|pending| pending.transaction))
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
