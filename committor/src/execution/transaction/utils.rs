use std::time::Duration;

use mbv_core::{
    intent::BaseActionCallback,
    traits::{ActionError, ActionResult, ActionsCallbackScheduler},
};
use program::outbox::PendingTransaction;
use rpc_client::{MagicBlockRpcClientResult, utils::decide_rpc_error_flow};
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction_error::TransactionResult;
use tracing::{error, info, warn};

use crate::{
    execution::{
        IntentExecutionReport,
        client::IntentExecutionClient,
        error::{IntentExecutorError, IntentExecutorResult},
        preparation::{
            TransactionPreparator, cleanup_resources::CleanupResources,
            error::TransactionPreparatorError,
        },
        progress::TransactionProgress,
        transaction::error::TransactionExecutionError,
        worker::ExecutorSlot,
    },
    shared::tasks::{
        Task,
        task_strategist::{TaskStrategist, TransactionStrategy},
    },
};

/// How long to wait between re-checks of a pending signature that is still
/// within its blockhash's valid window (i.e. it might still land).
const PENDING_SIGNATURE_POLL_INTERVAL: Duration = Duration::from_secs(2);

pub(in crate::execution) fn recovery_commit_nonces(tasks: &[Task]) -> Vec<(Pubkey, u64)> {
    tasks
        .iter()
        .filter_map(|task| match task {
            Task::CommitFinalize(task) => Some((task.committed_account.pubkey, task.commit_id)),
            _ => None,
        })
        .collect()
}

pub(crate) async fn prepare_transaction<T: TransactionPreparator + ?Sized>(
    client: &IntentExecutionClient,
    authority: &Keypair,
    transaction_preparator: &T,
    transaction_strategy: &TransactionStrategy,
    cleanup: &mut CleanupResources,
) -> Result<VersionedTransaction, TransactionPreparatorError> {
    let mut prepared_message = transaction_preparator
        .prepare_for_strategy(authority, transaction_strategy, cleanup)
        .await?;

    // Get latest blockhash(Part of preparation I guess)
    let blockhash = client
        .get_latest_blockhash()
        .await
        .map_err(TransactionPreparatorError::GetLatestBlockhash)?;
    prepared_message.set_recent_blockhash(blockhash);

    // Create and sign transaction(Part of transaction preparation i guess, hence the errors)
    let transaction = VersionedTransaction::try_new(prepared_message, &[&authority])
        .map_err(TransactionPreparatorError::Signer)?;
    Ok(transaction)
}

enum PendingSignatureStatus {
    /// The transaction reached the configured commitment, with its on-chain result.
    Landed(TransactionResult<()>),
    /// The signature may still land or reach commitment. Callers must keep polling.
    Pending,
    /// The blockhash expired and history has no record of the signature.
    Expired,
    /// The RPC omitted the entry for the requested signature.
    Anomalous,
}

/// A missing signature in transaction history is ambiguous while the blockhash
/// is valid. The transaction could still land even if the send timed out.
///
/// Check blockhash validity before signature status. Once the blockhash expires,
/// it stays expired. A transaction can land between the two reads, so checking
/// history first could mistake a landed transaction for one that is safe to resend.
async fn check_pending_signature(
    client: &IntentExecutionClient,
    pending: &PendingTransaction,
) -> MagicBlockRpcClientResult<PendingSignatureStatus> {
    let blockhash_still_valid = client.is_blockhash_valid(&pending.blockhash).await?;

    let statuses = client
        .get_signature_statuses_with_history(std::slice::from_ref(&pending.signature))
        .await?;

    match statuses.into_iter().next() {
        Some(Some(status)) if status.satisfies_commitment(client.commitment()) => Ok(
            PendingSignatureStatus::Landed(status.err.map_or(Ok(()), Err)),
        ),
        // A null entry means the node searched for the signature and did not find it.
        Some(None) if !blockhash_still_valid => {
            info!(pending_signature = ?pending.signature, "Pending transaction's blockhash expired without landing");
            Ok(PendingSignatureStatus::Expired)
        }
        Some(_) => Ok(PendingSignatureStatus::Pending),
        // A one-signature query must return one entry, even for an unknown signature.
        // Treating an empty response as expiry could execute the intent twice.
        None => {
            error!(pending_signature = ?pending.signature, "RPC returned no entry for requested signature status");
            Ok(PendingSignatureStatus::Anomalous)
        }
    }
}

/// Returns `true` for a successful outbox transaction and `false` for expiry.
/// A landed failure carries its original error and signature back to the caller.
pub(in crate::execution) async fn resolve_outbox_transaction(
    client: &IntentExecutionClient,
    pending: &PendingTransaction,
    progress: &mut TransactionProgress,
    slot: &mut ExecutorSlot,
) -> IntentExecutorResult<bool> {
    let signature = pending.signature;
    *progress = TransactionProgress::Submitted(signature);
    let result = resolve_pending_signature(client, pending, slot).await?;
    *progress = TransactionProgress::Rejected(signature);
    if let Some(result) = result {
        result.map_err(|err| TransactionExecutionError::landed(err, signature, None))?;
        *progress = TransactionProgress::Confirmed(signature);
        return Ok(true);
    }
    Ok(false)
}

/// Polls the same signature after an interrupted send or a restart. Returns the
/// on-chain result at the configured commitment, or `None` if the blockhash
/// expired without landing. Shutdown leaves the signature pending for restart.
pub(in crate::execution) async fn resolve_pending_signature(
    client: &IntentExecutionClient,
    pending: &PendingTransaction,
    slot: &mut ExecutorSlot,
) -> IntentExecutorResult<Option<TransactionResult<()>>> {
    let stop = slot.stop.clone();
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err(IntentExecutorError::Shutdown),
        result = poll_pending_signature(client, pending, slot) => result,
    }
}

async fn poll_pending_signature(
    client: &IntentExecutionClient,
    pending: &PendingTransaction,
    slot: &mut ExecutorSlot,
) -> IntentExecutorResult<Option<TransactionResult<()>>> {
    // Bound consecutive malformed responses. A pending status or a retryable
    // transport error keeps the same signature under observation.
    const MAX_CONSECUTIVE_ANOMALIES: u8 = 5;

    let mut consecutive_anomalies = 0u8;
    loop {
        slot.acquire()
            .await
            .map_err(|_| IntentExecutorError::PendingSignatureResolutionError(pending.signature))?;
        match check_pending_signature(client, pending).await {
            Ok(PendingSignatureStatus::Landed(result)) => return Ok(Some(result)),
            Ok(PendingSignatureStatus::Expired) => return Ok(None),
            Ok(PendingSignatureStatus::Pending) => consecutive_anomalies = 0,
            Ok(PendingSignatureStatus::Anomalous) => consecutive_anomalies += 1,
            Err(err) if decide_rpc_error_flow(&err).is_continue() => {
                warn!(pending_signature = ?pending.signature, error = ?err, "Retrying pending signature lookup");
                consecutive_anomalies = 0;
            }
            Err(err) => return Err(IntentExecutorError::GetPendingSignatureStatusError(err)),
        }

        if consecutive_anomalies >= MAX_CONSECUTIVE_ANOMALIES {
            break Err(IntentExecutorError::PendingSignatureResolutionError(
                pending.signature,
            ));
        }
        slot.backoff(PENDING_SIGNATURE_POLL_INTERVAL).await;
    }
}

/// On the first commit of a delegation instance the nonce restarts at 1, so the
/// transaction can be byte-identical to a prior instance's landed commit and
/// alias its signature. Such intents must carry a per-intent uniqueness noop.
pub(in crate::execution) fn requires_uniqueness_nonce(commit_tasks: &[Task]) -> bool {
    commit_tasks.iter().any(|task| match task {
        Task::CommitFinalize(task) => task.commit_id <= 1,
        _ => false,
    })
}

/// Splits a transaction at its last commit, retaining later tasks in the follow-up.
pub(in crate::execution) fn split_for_follow_up(
    authority: &Pubkey,
    strategy: TransactionStrategy,
) -> (TransactionStrategy, TransactionStrategy) {
    // Keep tasks through the last commit together; the remaining tasks form the follow-up.
    let last_commit_ind =
        strategy.tasks.iter().rposition(|el| matches!(el, Task::CommitFinalize(_)));
    let (mut commit_tasks, mut follow_up_tasks) = (vec![], vec![]);
    for (i, el) in strategy.tasks.into_iter().enumerate() {
        if Some(i) <= last_commit_ind {
            commit_tasks.push(el);
        } else {
            follow_up_tasks.push(el);
        }
    }

    let commit_alt_pubkeys = if strategy.lookup_tables_keys.is_empty() {
        vec![]
    } else {
        TaskStrategist::collect_lookup_table_keys(
            authority,
            &commit_tasks,
            strategy.uniqueness_nonce,
        )
    };
    let commit_strategy = TransactionStrategy {
        tasks: commit_tasks,
        lookup_tables_keys: commit_alt_pubkeys,
        uniqueness_nonce: strategy.uniqueness_nonce,
    };

    let follow_up_alt_pubkeys = if strategy.lookup_tables_keys.is_empty() {
        vec![]
    } else {
        TaskStrategist::collect_lookup_table_keys(
            authority,
            &follow_up_tasks,
            strategy.uniqueness_nonce,
        )
    };
    let follow_up_strategy = TransactionStrategy {
        tasks: follow_up_tasks,
        lookup_tables_keys: follow_up_alt_pubkeys,
        uniqueness_nonce: strategy.uniqueness_nonce,
    };

    (commit_strategy, follow_up_strategy)
}

/// Handles undelegation error, stripping away actions
pub(in crate::execution) fn handle_undelegation_error(
    authority: &Pubkey,
    strategy: &mut TransactionStrategy,
) -> Vec<BaseActionCallback> {
    let position = strategy.tasks.iter().position(|el| matches!(el, Task::Undelegate(_)));

    if let Some(position) = position {
        // Remove everything after undelegation including post undelegation actions
        let callbacks = strategy
            .tasks
            .drain(position..)
            .filter_map(|task| match task {
                Task::BaseAction(mut action) => action.extract_callback(),
                _ => None,
            })
            .collect();
        strategy.refresh_lookup_table_keys(authority);
        callbacks
    } else {
        Vec::new()
    }
}

pub(in crate::execution) fn handle_actions_result<A>(
    authority: &Pubkey,
    callback_scheduler: &A,
    execution_report: &mut IntentExecutionReport,
    transaction_strategy: &mut TransactionStrategy,
    signature: Option<Signature>,
    result: ActionResult,
) where
    A: ActionsCallbackScheduler + ?Sized,
{
    let callbacks = match result {
        // TODO(edwin): add in PR description
        // Timeout may be triggered right after tx was sent
        // It could also be triggered prior
        // In order to give simple contract to user we keep actions in both cases
        Ok(()) | Err(ActionError::TimeoutError) => transaction_strategy.extract_action_callbacks(),
        _ => transaction_strategy.remove_actions(authority),
    };
    if !callbacks.is_empty() {
        let result = callback_scheduler.schedule(callbacks, signature, result);
        execution_report.add_callback_report(result);
    }
}
