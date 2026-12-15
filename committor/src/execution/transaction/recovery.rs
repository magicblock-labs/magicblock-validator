use std::ops::ControlFlow;

use mbv_core::{intent::outbox::outbox_intent_pda, traits::ActionError};
use metrics::metrics::settlement::{self, Repair};
use solana_signer::Signer;
use tracing::{error, warn};

use crate::{
    execution::{
        error::{IntentExecutorError, IntentExecutorResult},
        transaction::{
            error::TransactionExecutionError,
            utils::{handle_actions_result, handle_undelegation_error},
        },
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
            TransactionExecutionError::ActionsError(error, signature) => {
                self.record_repair(Repair::DropActions, err, None);
                handle_actions_result(
                    &self.ctx.signer().pubkey(),
                    self.ctx.actions_callback_executor.as_ref(),
                    self.report,
                    &mut self.current,
                    *signature,
                    Err(ActionError::ActionsError(error.clone(), *signature)),
                );
            }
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
                self.record_repair(Repair::LegacyFinalize, err, None);
                // Keep the pre-upgrade DLP bridge until #1801's rollout is complete.
                self.ctx
                    .intent_client
                    .finalize_legacy_commit(self.ctx.signer(), task.committed_account.pubkey)
                    .await
                    .map_err(IntentExecutorError::FailedPreparation)?
                    .map_err(IntentExecutorError::FailedExecution)?;
            }
            TransactionExecutionError::UndelegationError(_, _) => {
                let Some(first_undelegation) =
                    self.current.tasks.iter().position(|task| matches!(task, Task::Undelegate(_)))
                else {
                    return Ok(ControlFlow::Break(()));
                };
                self.record_repair(Repair::TruncateUndelegation, err, Some(first_undelegation));
                // Report only discarded actions; retained actions still need to execute.
                let callbacks = handle_undelegation_error(
                    &self.ctx.signer().pubkey(),
                    &mut self.current,
                    first_undelegation,
                );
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
            // The outcome is unknown. The runner resolves the kept signature, and resends
            // the same reserved ID only once that transaction can no longer land.
            _ if can_repair_commits && !err.is_rejected() && err.signature().is_some() => {}
            _ => return Ok(ControlFlow::Break(())),
        };
        Ok(ControlFlow::Continue(()))
    }

    pub(super) fn record_repair(
        &self,
        repair: Repair,
        error: &TransactionExecutionError,
        truncate_at: Option<usize>,
    ) {
        settlement::repair(repair);
        let task_index = error.task_index(self.current.task_instruction_offset());
        let task = task_index.and_then(|index| self.current.tasks.get(usize::from(index)));
        let (action_id, account, program, nonce) = match task {
            Some(Task::BaseAction(task)) => {
                let action = task.action();
                (
                    Some(action.id),
                    None,
                    Some(action.destination_program),
                    None,
                )
            }
            Some(Task::Undelegate(task)) => (
                None,
                Some(task.delegated_account),
                Some(task.owner_program),
                None,
            ),
            Some(Task::CommitFinalize(task)) => (
                None,
                Some(task.committed_account.pubkey),
                Some(task.committed_account.account.owner),
                Some(task.commit_id),
            ),
            None => (None, None, None, None),
        };
        warn!(
            event = "settlement_repair",
            reason = repair.value(),
            intent_id = self.intent_id,
            outbox = %outbox_intent_pda(self.intent_id),
            validator = %self.ctx.signer().pubkey(),
            attempt_signature = ?self.report.progress.transaction.signature(),
            %error,
            instruction_index = ?error.instruction_index(),
            truncate_at = ?truncate_at,
            action_id = ?action_id,
            account = ?account,
            program = ?program,
            commit_nonce = ?nonce,
            "Repairing settlement transaction"
        );
    }
}
