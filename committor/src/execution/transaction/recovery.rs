use std::ops::ControlFlow;

use mbv_core::traits::ActionError;
use tracing::error;

use crate::{
    execution::{
        error::{IntentExecutorError, IntentExecutorResult},
        transaction::{error::TransactionExecutionError, utils::handle_actions_result},
    },
    shared::tasks::Task,
};

impl super::runner::TransactionExecutor<'_> {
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
