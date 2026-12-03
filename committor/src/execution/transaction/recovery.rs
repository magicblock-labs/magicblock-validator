use std::ops::ControlFlow;

use mbv_core::traits::ActionError;
use program::outbox::PendingTransaction;
use solana_transaction_error::TransactionError;
use tracing::error;

use crate::{
    execution::{
        error::{IntentExecutorError, IntentExecutorResult},
        transaction::{error::TransactionExecutionError, utils::handle_actions_result},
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
        let follow_up = self.report.progress.confirmed_commit.is_some();
        if follow_up {
            if !matches!(err, TransactionError::InstructionError(..)) {
                return Ok(());
            }
        } else if !(split || (action && !self.committed_pubkeys.is_empty())) {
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
            .unwrap_or(false)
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
        } else if !follow_up {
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
                self.ctx,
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
            _ => return Ok(ControlFlow::Break(())),
        };
        Ok(ControlFlow::Continue(()))
    }
}
