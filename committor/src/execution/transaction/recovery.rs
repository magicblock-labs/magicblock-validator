use std::ops::ControlFlow;

use mbv_core::traits::ActionError;
use program::outbox::PendingTransaction;
use solana_signer::Signer;
use solana_transaction_error::TransactionError;
use tracing::error;

use crate::{
    execution::{
        error::{IntentExecutorError, IntentExecutorResult},
        transaction::{
            error::TransactionExecutionError,
            utils::{handle_actions_result, handle_undelegation_error},
        },
        worker::ExecutorSlot,
    },
    shared::tasks::Task,
};

impl super::runner::TransactionExecutor<'_> {
    pub(in crate::execution) async fn recover_outbox_failure(
        &mut self,
        pending: PendingTransaction,
        err: TransactionError,
        slot: &ExecutorSlot,
    ) -> IntentExecutorResult<()> {
        let mapped =
            TransactionExecutionError::landed(err.clone(), pending.signature, Some(&self.current));
        let split = self.can_split(&mapped);
        let action = matches!(mapped, TransactionExecutionError::ActionsError(..));
        let follow_up_instruction = self.report.progress.confirmed_commit.is_some()
            && matches!(err, TransactionError::InstructionError(..))
            && !mapped.is_recoverable_by_splitting();
        if !(split || follow_up_instruction || (action && !self.committed_pubkeys.is_empty())) {
            return Err(TransactionExecutionError::landed(err, pending.signature, None).into());
        }
        if !slot
            .stop
            .run_until_cancelled(self.ctx.intent_client.matches_pending_strategy(
                self.ctx.signer(),
                &pending,
                &self.current,
            ))
            .await
            .ok_or(IntentExecutorError::Shutdown)?
        {
            return Err(IntentExecutorError::UnverifiedOutboxFailure(
                pending.signature,
                err,
            ));
        }
        if split {
            self.split(mapped);
        } else if action && self.recover(&mapped).await?.is_continue() {
            self.report.add_patched_error(mapped);
        } else {
            return Err(mapped.into());
        }
        Ok(())
    }

    /// Repairs rejected work; preparation records already own its cleanup resources.
    /// Follow-ups cannot repair commits, and standalone actions cannot be replayed.
    pub(in crate::execution) async fn recover(
        &mut self,
        err: &TransactionExecutionError,
    ) -> IntentExecutorResult<ControlFlow<()>> {
        let can_repair_commits = self.report.progress.confirmed_commit.is_none()
            && !self.committed_pubkeys.is_empty()
            && self.current.tasks.iter().any(|task| matches!(task, Task::CommitFinalize(_)));
        if !can_repair_commits && self.report.progress.confirmed_commit.is_none() {
            return Ok(ControlFlow::Break(()));
        }

        match err {
            TransactionExecutionError::ActionsError(err, signature) => handle_actions_result(
                &self.ctx.signer().pubkey(),
                self.ctx.actions_callback_executor.as_ref(),
                self.report,
                &mut self.current,
                *signature,
                Err(ActionError::ActionsError(err.clone(), *signature)),
            ),
            // Reserved IDs cannot be renumbered. A rejected commit stays pending;
            // recorded signatures are resolved by the normal resume path.
            TransactionExecutionError::UnfinalizedAccountError(_, _) if can_repair_commits => {
                let task_index = err.task_index(self.current.task_instruction_offset());
                let Some(Task::CommitFinalize(task)) =
                    task_index.and_then(|index| self.current.tasks.get(index as usize))
                else {
                    error!(?task_index, error = ?err, "RPC returned unexpected commit task index");
                    return Ok(ControlFlow::Break(()));
                };
                // Keep the pre-upgrade DLP bridge until #1801's rollout is complete.
                self.ctx
                    .intent_client
                    .finalize_legacy_commit(self.ctx.signer(), task.committed_account.pubkey)
                    .await
                    .map_err(IntentExecutorError::FailedPreparation)?
                    .map_err(IntentExecutorError::FailedExecution)?;
            }
            TransactionExecutionError::UndelegationError(_, _)
                if self.current.tasks.iter().any(|task| matches!(task, Task::Undelegate(_))) =>
            {
                // Report only discarded actions; retained actions still need to execute.
                let callbacks =
                    handle_undelegation_error(&self.ctx.signer().pubkey(), &mut self.current);
                if !callbacks.is_empty() {
                    self.report.add_callback_report(
                        self.ctx.actions_callback_executor.as_ref().schedule(
                            callbacks,
                            err.signature(),
                            Err(ActionError::from(err)),
                        ),
                    );
                }
            }
            _ => return Ok(ControlFlow::Break(())),
        };
        Ok(ControlFlow::Continue(()))
    }
}
