use metrics::metrics::settlement::{self, Backoff};
use tracing::warn;

use crate::{
    execution::{
        ExecutionOutput, IntentExecutionReport,
        error::{IntentExecutorError, IntentExecutorResult},
        worker::Retry,
    },
    shared::outbox::{
        OutboxClient, ScheduledBaseIntentMeta, outbox_client::InternalOutboxClientError,
    },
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
    retry: &mut Retry,
) -> IntentExecutorResult<ExecutionOutput> {
    let follow_up = execution_report.progress.confirmed_commit.is_some();
    if let Err(err) = &result
        && (!is_terminal_execution_error(err, follow_up)
            || execution_report
                .progress
                .needs_recovery_on_error(!meta.included_pubkeys.is_empty()))
    {
        return result;
    }

    let mut payload = crate::execution::report::build_sent_commit(meta, &result, execution_report);
    let intent_id = payload.intent_id;
    let base_confirmed = result.is_ok() || follow_up;
    let notify = async |receipt, retry: &mut Retry| {
        outbox_client.notify_commit_sent(receipt).await.inspect_err(|error| {
            settlement::receipt_write_failed(base_confirmed);
            retry.warn(
                Backoff::Receipt,
                |_| warn!(intent_id, base_confirmed, %error, "Settlement receipt write failed"),
            );
        })
    };

    // Dropping all rejected actions returns the commit signature as success.
    // Without a confirmed follow-up, an open outbox can replay it after the next commit.
    if let Some(commit) = execution_report.progress.confirmed_commit
        && result.as_ref().ok().is_none_or(|output| output.signature == commit)
    {
        // Retry only the receipt, checking for a lost acknowledgement first.
        retry.reset();
        while let Err(error) = notify(payload.clone(), retry).await {
            if matches!(outbox_client.fetch_outbox_intent(intent_id).await, Ok(None)) {
                break;
            }
            // A verbose Base error may exceed the ER instruction size.
            if matches!(error, InternalOutboxClientError::ReceiptEncoding(_))
                && let Some(message) = &mut payload.error_message
            {
                message.truncate(message.floor_char_boundary(512));
            }
            retry.wait(Backoff::Receipt).await?;
        }
    } else {
        notify(payload, retry).await?;
    }
    result
}

pub(super) fn is_terminal_execution_error(err: &IntentExecutorError, follow_up: bool) -> bool {
    match err {
        // A stage write fails before submission. The commit has already landed.
        IntentExecutorError::OutboxClientError(_) | IntentExecutorError::FailedPreparation(_) => {
            follow_up && !err.is_transient()
        }
        IntentExecutorError::Stopped | IntentExecutorError::SchedulerError(_) => false,
        IntentExecutorError::FailedExecution(err) => !err.is_transient(),
        IntentExecutorError::TaskBuilderError(err) => !err.is_transient(),
        IntentExecutorError::EmptyIntentError
        | IntentExecutorError::FailedToFitError
        | IntentExecutorError::CompileError(_)
        | IntentExecutorError::SignerError(_) => true,
    }
}
