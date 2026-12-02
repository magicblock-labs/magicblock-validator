use std::time::Duration;

use mbv_core::{
    intent::BaseActionCallback,
    traits::{ActionError, ActionResult, ActionsCallbackScheduler},
};
use program::outbox::PendingTransaction;
use rpc_client::utils::decide_rpc_error_flow;
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction_error::{TransactionError, TransactionResult};
use tokio::time::sleep;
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

pub(in crate::execution) enum PendingSignatureStatus {
    /// The transaction landed successfully.
    Succeeded,
    /// The transaction landed and failed with this error.
    Failed(TransactionError),
    /// Not found on-chain yet while its blockhash is still within its valid
    /// window, or found below the client's commitment - it may still land.
    /// Callers must not resend.
    Pending,
    /// Its blockhash has expired without the transaction landing -
    /// guaranteed dead, safe to send a new transaction.
    Rejected,
    /// The RPC returned no entry at all for the single signature we asked
    /// about - a contract violation, not a normal "not found yet" response.
    /// Distinct from `Pending` so repeated occurrences can be bounded
    /// instead of retried forever.
    Anomalous,
}

/// Checks a pending signature loaded from the outbox against the full
/// transaction history. A signature that isn't found on-chain is ambiguous
/// on its own — Solana's RPC can't tell "never sent" apart from "sent but
/// not yet landed" — so we additionally check whether its blockhash is
/// still valid to decide between `Pending` (may still land) and `Rejected`
/// (guaranteed dead).
///
/// Blockhash validity is checked *before* signature status, not after.
/// Validity is monotonic (once expired, it stays expired), so a
/// slightly-stale "expired" reading is still safe to act on later. But
/// "signature not found" is a snapshot that can flip to "found" at any
/// later instant — if we checked it first and the blockhash-expired check
/// second, the tx could land in the gap between the two calls and we'd
/// wrongly conclude `Rejected`, causing a double execution.
pub(in crate::execution) async fn check_pending_signature(
    client: &IntentExecutionClient,
    pending: &PendingTransaction,
) -> IntentExecutorResult<PendingSignatureStatus> {
    let blockhash_still_valid = client
        .is_blockhash_valid(&pending.blockhash)
        .await
        .map_err(IntentExecutorError::GetPendingSignatureStatusError)?;

    let statuses = client
        .get_signature_statuses_with_history(std::slice::from_ref(&pending.signature))
        .await
        .map_err(IntentExecutorError::GetPendingSignatureStatusError)?;

    match statuses.first() {
        Some(Some(status)) if status.satisfies_commitment(client.commitment()) => {
            match &status.err {
                None => Ok(PendingSignatureStatus::Succeeded),
                Some(err) => {
                    info!(pending_signature = ?pending.signature, error = ?err, "Transaction corresponding to pending signature failed");
                    Ok(PendingSignatureStatus::Failed(err.clone()))
                }
            }
        }
        Some(Some(_)) => Ok(PendingSignatureStatus::Pending),
        // Not found on-chain (but present in the response): could be
        // genuinely never sent, or simply not landed yet.
        Some(None) => {
            if blockhash_still_valid {
                Ok(PendingSignatureStatus::Pending)
            } else {
                info!(pending_signature = ?pending.signature, "Pending transaction's blockhash expired without landing");
                Ok(PendingSignatureStatus::Rejected)
            }
        }
        // We requested exactly one signature, so a response with no entry
        // at all violates the RPC contract - the node is misbehaving. Report
        // `Anomalous` rather than `Rejected`, since wrongly concluding the tx
        // is dead risks a double-send/double-execution; callers bound how
        // many consecutive anomalies they tolerate before giving up.
        None => {
            error!(pending_signature = ?pending.signature, "RPC returned no entry for requested signature status");
            Ok(PendingSignatureStatus::Anomalous)
        }
    }
}

/// Waits until a pending signature resolves definitively, sleeping and
/// re-checking while `Pending` (naturally bounded by the blockhash's own
/// expiry window) or while the lookup fails with a transient RPC error.
/// Returns `Some(Ok(()))` if the transaction landed
/// successfully, `Some(Err(_))` with its error if it landed and failed, and
/// `None` if its blockhash expired without landing.
/// Callers that don't already sit inside a retry loop (e.g. resuming after
/// a restart) should use this instead of calling `check_pending_signature`
/// directly, to avoid acting on a `Pending` result as if it were safe to
/// resend.
pub(in crate::execution) async fn resolve_pending_signature(
    client: &IntentExecutionClient,
    pending: &PendingTransaction,
) -> IntentExecutorResult<Option<TransactionResult<()>>> {
    /// Consecutive `Anomalous` responses tolerated before giving up -
    /// genuine `Pending` is unbounded (it already ends once the blockhash
    /// expires), this only guards against a misbehaving RPC that never
    /// returns a usable answer.
    const MAX_CONSECUTIVE_ANOMALIES: u8 = 5;

    let mut consecutive_anomalies = 0u8;
    loop {
        let status = match check_pending_signature(client, pending).await {
            Err(IntentExecutorError::GetPendingSignatureStatusError(err))
                if decide_rpc_error_flow(&err).is_continue() =>
            {
                warn!(pending_signature = ?pending.signature, error = ?err, "Retrying pending signature lookup");
                PendingSignatureStatus::Pending
            }
            status => status?,
        };
        match status {
            PendingSignatureStatus::Succeeded => return Ok(Some(Ok(()))),
            PendingSignatureStatus::Failed(err) => return Ok(Some(Err(err))),
            PendingSignatureStatus::Rejected => return Ok(None),
            PendingSignatureStatus::Pending => {
                consecutive_anomalies = 0;
            }
            PendingSignatureStatus::Anomalous => {
                consecutive_anomalies += 1;
            }
        }

        if consecutive_anomalies >= MAX_CONSECUTIVE_ANOMALIES {
            break Err(IntentExecutorError::PendingSignatureResolutionError(
                pending.signature,
            ));
        } else {
            sleep(PENDING_SIGNATURE_POLL_INTERVAL).await;
        };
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
