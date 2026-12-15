use metrics::metrics::settlement;
use tracing::warn;

use crate::{
    execution::{
        ExecutionOutput, IntentExecutionReport,
        error::{IntentExecutorError, IntentExecutorResult},
    },
    shared::outbox::{OutboxClient, ScheduledBaseIntentMeta},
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
    outbox_client: &dyn OutboxClient,
) -> IntentExecutorResult<ExecutionOutput> {
    // An unsettled reservation cannot be discarded: later IDs depend on it.
    // Retain its outbox for recovery even when the delivery error is permanent.
    if let Err(err) = &result
        && (!is_terminal_execution_error(err)
            || (!meta.included_pubkeys.is_empty()
                && execution_report.progress.confirmed_commit.is_none()))
    {
        return result;
    }

    let payload = crate::execution::report::build_sent_commit(meta, &result, execution_report);
    let intent_id = payload.intent_id;
    let base_confirmed = result.is_ok() || execution_report.progress.confirmed_commit.is_some();
    outbox_client.notify_commit_sent(payload).await.inspect_err(|error| {
        settlement::receipt_write_failed(base_confirmed);
        warn!(intent_id, base_confirmed, %error, "Settlement receipt write failed");
    })?;

    result
}

fn is_terminal_execution_error(err: &IntentExecutorError) -> bool {
    match err {
        IntentExecutorError::OutboxClientError(_)
        | IntentExecutorError::GetPendingSignatureStatusError(_)
        | IntentExecutorError::PendingSignatureResolutionError(_)
        | IntentExecutorError::TransactionAttemptLimitReached(_)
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
