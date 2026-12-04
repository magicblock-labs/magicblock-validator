use crate::{
    execution::{
        ExecutionContext, ExecutionOutput, IntentExecutionReport,
        error::{IntentExecutorError, IntentExecutorResult},
    },
    shared::outbox::ScheduledBaseIntentMeta,
};

/// Reports terminal intent execution outcomes. The `ScheduledCommitSent`
/// instruction closes the outbox record atomically with the report, so
/// retryable lifecycle failures intentionally leave the outbox account open.
/// Note: we consider failed reporting to Outbox as overall intent failure
/// as it is part of intent execution lifecycle.
pub(in crate::execution) async fn report_and_close_intent(
    result: IntentExecutorResult<ExecutionOutput>,
    meta: ScheduledBaseIntentMeta,
    execution_report: &mut IntentExecutionReport,
    ctx: &ExecutionContext,
) -> IntentExecutorResult<ExecutionOutput> {
    // An unsettled reservation cannot be discarded: later IDs depend on it. A
    // confirmed commit still owes its follow-up. Retain the outbox for recovery
    // even when the delivery error is permanent.
    if matches!(
        result,
        Err(IntentExecutorError::Shutdown | IntentExecutorError::OutboxClientError(_))
    ) {
        return result;
    }
    execution_report.update_outbox(meta.id, ctx, None).await?;
    if let Err(err) = &result
        && (!is_terminal_execution_error(err) || !meta.included_pubkeys.is_empty())
    {
        return result;
    }

    let payload = crate::execution::report::build_sent_commit(meta, &result, execution_report);
    ctx.outbox_client.notify_commit_sent(payload).await?;

    result
}

fn is_terminal_execution_error(err: &IntentExecutorError) -> bool {
    match err {
        IntentExecutorError::Shutdown
        | IntentExecutorError::OutboxClientError(_)
        | IntentExecutorError::GetPendingSignatureStatusError(_)
        | IntentExecutorError::PendingSignatureResolutionError(_)
        | IntentExecutorError::MissingStageActions(_)
        | IntentExecutorError::UnverifiedOutboxFailure(..)
        | IntentExecutorError::FailedPreparation(_)
        | IntentExecutorError::SchedulerError(_)
        | IntentExecutorError::PoisonedIntentError => false,
        IntentExecutorError::FailedExecution(err) => !err.is_transient(),
        IntentExecutorError::TaskBuilderError(err) => !err.is_transient(),
        IntentExecutorError::EmptyIntentError
        | IntentExecutorError::FailedToFitError
        | IntentExecutorError::CompileError(_)
        | IntentExecutorError::SignerError(_) => true,
    }
}
