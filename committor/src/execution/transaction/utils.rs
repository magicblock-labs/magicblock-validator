use std::time::Duration;

use mbv_core::{
    intent::BaseActionCallback,
    traits::{ActionError, ActionResult, ActionsCallbackScheduler},
};
use metrics::metrics::settlement::{self, Resolution};
use program::outbox::PendingTransaction;
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction_status_client_types::TransactionStatus;
use tokio::time::sleep;
use tracing::{error, info};

use crate::{
    execution::{
        IntentExecutionReport,
        client::{BlockhashExpiry, IntentExecutionClient},
        error::{IntentExecutorError, IntentExecutorResult},
        preparation::{
            TransactionPreparator, cleanup_resources::CleanupResources,
            error::TransactionPreparatorError,
        },
        worker::Retry,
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
) -> Result<(VersionedTransaction, u64), TransactionPreparatorError> {
    let mut prepared_message = transaction_preparator
        .prepare_for_strategy(authority, transaction_strategy, cleanup)
        .await?;

    // Get latest blockhash(Part of preparation I guess)
    let (blockhash, last_valid_block_height) = client
        .get_latest_blockhash()
        .await
        .map_err(TransactionPreparatorError::GetLatestBlockhash)?;
    prepared_message.set_recent_blockhash(blockhash);

    // Create and sign transaction(Part of transaction preparation i guess, hence the errors)
    let transaction = VersionedTransaction::try_new(prepared_message, &[&authority])
        .map_err(TransactionPreparatorError::Signer)?;
    Ok((transaction, last_valid_block_height))
}

pub(in crate::execution) enum PendingSignatureStatus {
    /// The transaction landed successfully.
    Succeeded,
    /// Not found on-chain yet while its blockhash is still within its valid
    /// window, or found below the client's commitment - its outcome may
    /// still change. Callers must not resend.
    Pending,
    /// The transaction landed and failed, or its blockhash has expired
    /// without landing - guaranteed dead, safe to send a new transaction.
    Rejected,
    /// The RPC returned no entry at all for the single signature we asked
    /// about - a contract violation, not a normal "not found yet" response.
    /// Distinct from `Pending` so repeated occurrences can be bounded
    /// instead of retried forever.
    Anomalous,
}

async fn check_pending_signature(
    client: &IntentExecutionClient,
    pending: &PendingTransaction,
    expiry: &mut BlockhashExpiry,
) -> IntentExecutorResult<PendingSignatureStatus> {
    let statuses = client
        .get_signature_statuses_with_history(&[pending.signature], expiry)
        .await
        .map_err(IntentExecutorError::GetPendingSignatureStatusError)?;

    match statuses.value.as_slice() {
        [Some(status)] if !status.satisfies_commitment(client.commitment()) => {
            Ok(PendingSignatureStatus::Pending)
        }
        [Some(TransactionStatus { err: None, .. })] => {
            settlement::resolution(Resolution::Confirmed);
            Ok(PendingSignatureStatus::Succeeded)
        }
        [Some(TransactionStatus { err: Some(err), .. })] => {
            settlement::resolution(Resolution::Failed);
            info!(pending_signature = %pending.signature, error = ?err, "Pending settlement transaction failed on chain");
            Ok(PendingSignatureStatus::Rejected)
        }
        // A miss before expiry cannot rule out a later landing. Require a new
        // history read at or beyond the first finalized slot that proved expiry.
        [None] if let BlockhashExpiry::FinalizedAt(slot) = *expiry => {
            if statuses.context.slot < slot {
                return Ok(PendingSignatureStatus::Pending);
            }
            settlement::resolution(Resolution::Expired);
            info!(pending_signature = %pending.signature, "Pending settlement transaction expired without landing");
            client.invalidate_cached_blockhash().await;
            Ok(PendingSignatureStatus::Rejected)
        }
        [None] => {
            client
                .check_blockhash(&pending.blockhash, expiry)
                .await
                .map_err(IntentExecutorError::GetPendingSignatureStatusError)?;
            Ok(PendingSignatureStatus::Pending)
        }
        // Exactly one status is required for our single signature.
        _ => {
            error!(pending_signature = ?pending.signature, "RPC returned an unexpected number of signature statuses");
            Ok(PendingSignatureStatus::Anomalous)
        }
    }
}

/// Return true for a confirmed success, false for a confirmed failure
/// or a signature that is still absent after finalized expiry.
pub(in crate::execution) async fn resolve_pending_signature(
    client: &IntentExecutionClient,
    pending: &PendingTransaction,
    last_valid_block_height: Option<u64>,
    mut retry: Option<&mut Retry>,
) -> IntentExecutorResult<bool> {
    /// Only malformed responses count toward this limit. A pending signature
    /// remains unresolved until Base supplies evidence for the original hash.
    const MAX_CONSECUTIVE_ANOMALIES: u8 = 5;

    let mut expiry = client.blockhash_expiry(&pending.blockhash, last_valid_block_height);
    let mut consecutive_anomalies = 0u8;
    loop {
        let status = match check_pending_signature(client, pending, &mut expiry)
            .await
            .inspect_err(|_| settlement::resolution(Resolution::RpcError))
        {
            Err(err) if err.is_transient() => PendingSignatureStatus::Pending,
            result => result?,
        };
        match status {
            PendingSignatureStatus::Succeeded => return Ok(true),
            PendingSignatureStatus::Rejected => return Ok(false),
            PendingSignatureStatus::Pending => {
                consecutive_anomalies = 0;
            }
            PendingSignatureStatus::Anomalous => {
                consecutive_anomalies += 1;
            }
        }

        if consecutive_anomalies >= MAX_CONSECUTIVE_ANOMALIES {
            settlement::resolution(Resolution::RpcError);
            break Err(IntentExecutorError::PendingSignatureResolutionError(
                pending.signature,
            ));
        }
        if let Some(retry) = &mut retry {
            // Restart recovery keeps the account queues while yielding the worker slot.
            retry.wait().await.ok_or(IntentExecutorError::PendingSignatureResolutionError(
                pending.signature,
            ))?;
        } else {
            sleep(PENDING_SIGNATURE_POLL_INTERVAL).await;
        }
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
    position: usize,
) -> Vec<BaseActionCallback> {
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
