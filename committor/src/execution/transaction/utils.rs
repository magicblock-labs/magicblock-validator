use mbv_core::{
    intent::BaseActionCallback,
    traits::{ActionError, ActionResult, ActionsCallbackScheduler},
};
use metrics::metrics::settlement::{self, Backoff, Resolution};
use program::outbox::PendingTransaction;
use rpc_client::{MagicBlockRpcClientError, MagicBlockRpcClientResult, utils::native_send_retry};
use solana_pubkey::Pubkey;
use solana_signature::Signature;

use crate::{
    execution::{
        IntentExecutionReport,
        client::{BlockhashExpiry, IntentExecutionClient, SignedTransaction, map_send_error},
        error::IntentExecutorResult,
        worker::Retry,
    },
    shared::tasks::{
        Task,
        task_strategist::{TaskStrategist, TransactionStrategy},
    },
};

pub(in crate::execution) fn recovery_commit_nonces(tasks: &[Task]) -> Vec<(Pubkey, u64)> {
    tasks
        .iter()
        .filter_map(|task| match task {
            Task::CommitFinalize(task) => Some((task.committed_account.pubkey, task.commit_id)),
            _ => None,
        })
        .collect()
}

enum PendingSignatureStatus {
    Succeeded,
    Pending,
    Absent,
    Expired,
}

async fn check_pending_signature(
    client: &IntentExecutionClient,
    pending: &PendingTransaction,
    expiry: &mut BlockhashExpiry,
) -> MagicBlockRpcClientResult<PendingSignatureStatus> {
    let rpc_error = |_: &MagicBlockRpcClientError| settlement::resolution(Resolution::RpcError);
    let statuses = client
        .get_signature_statuses_with_history(&[pending.signature], expiry)
        .await
        .inspect_err(rpc_error)?;
    match statuses.value.as_slice() {
        [Some(status)] if status.satisfies_commitment(client.commitment()) => {
            if let Some(err) = status.err.as_ref().or(status.status.as_ref().err()) {
                settlement::resolution(Resolution::Failed);
                tracing::info!(pending_signature = %pending.signature, error = ?err, "Pending settlement transaction failed on chain");
                return Err(MagicBlockRpcClientError::SentTransactionError(
                    err.clone(),
                    pending.signature,
                ));
            }
            settlement::resolution(Resolution::Confirmed);
            Ok(PendingSignatureStatus::Succeeded)
        }
        // A miss before expiry cannot rule out a later landing. Require a new
        // history read at or beyond the first finalized slot that proved expiry.
        [None] if let BlockhashExpiry::FinalizedAt(slot) = *expiry => {
            if statuses.context.slot < slot {
                return Ok(PendingSignatureStatus::Pending);
            }
            settlement::resolution(Resolution::Expired);
            tracing::info!(pending_signature = %pending.signature, "Pending settlement transaction expired without landing");
            client.invalidate_cached_blockhash().await;
            Ok(PendingSignatureStatus::Expired)
        }
        [None] => {
            let valid = client
                .check_blockhash(&pending.blockhash, expiry)
                .await
                .inspect_err(rpc_error)?;
            Ok(if valid {
                PendingSignatureStatus::Absent
            } else {
                PendingSignatureStatus::Pending
            })
        }
        _ => Ok(PendingSignatureStatus::Pending),
    }
}

pub(in crate::execution) enum Submission<'a> {
    New(&'a SignedTransaction, &'a [Task]),
    Interrupted(&'a SignedTransaction, &'a [Task]),
    Saved,
}

/// Return false on expiry or when a saved transaction failed on Base.
/// Live submissions pass the rejection to the runner for task-specific recovery.
pub(in crate::execution) async fn resolve_pending_signature(
    client: &IntentExecutionClient,
    pending: &PendingTransaction,
    submission: Submission<'_>,
    retry: &mut Retry,
) -> IntentExecutorResult<bool> {
    // An interrupted send may have landed. Check history before rebroadcasting.
    let mut initial_send = matches!(submission, Submission::New(..));
    let (signed, mut expiry) = match submission {
        Submission::New(signed, tasks) | Submission::Interrupted(signed, tasks) => (
            Some((&signed.tx, tasks)),
            BlockhashExpiry::LastValidHeight(signed.last_valid_block_height),
        ),
        Submission::Saved => (None, client.blockhash_expiry(&pending.blockhash)),
    };
    let mut broadcast = if initial_send { signed } else { None };
    let mut retry_reason = None;
    loop {
        let (stage, result) = if let Some((tx, _)) = broadcast.take() {
            if let Some(reason) = retry_reason.take() {
                settlement::send_retry(reason);
            }
            let sent = client.send_and_confirm(tx).await;
            if let Err(
                MagicBlockRpcClientError::RpcClientError(err)
                | MagicBlockRpcClientError::SendTransaction(err),
            ) = &sent
            {
                retry_reason = native_send_retry(err);
            }
            (
                Backoff::Send,
                sent.map(|_| PendingSignatureStatus::Succeeded),
            )
        } else {
            (
                Backoff::Signature,
                check_pending_signature(client, pending, &mut expiry).await,
            )
        };
        match result {
            Ok(PendingSignatureStatus::Succeeded) => return Ok(true),
            Ok(PendingSignatureStatus::Expired) => return Ok(false),
            Ok(PendingSignatureStatus::Absent) if signed.is_some() => {
                broadcast = signed;
                continue;
            }
            Ok(PendingSignatureStatus::Absent | PendingSignatureStatus::Pending) => {}
            Err(MagicBlockRpcClientError::SentTransactionError(..)) if signed.is_none() => {
                return Ok(false);
            }
            // A wire-size rejection applies to every send of the same bytes.
            Err(err)
                if matches!(err, MagicBlockRpcClientError::SentTransactionError(..))
                    || err.is_transaction_too_large()
                    || (initial_send && !err.is_transient()) =>
            {
                return Err(map_send_error(err, signed).into());
            }
            Err(err) => retry.warn(stage, |intent_id| {
                tracing::warn!(
                    intent_id, stage = stage.value(), signature = %pending.signature,
                    ?err, "Base outcome unknown"
                )
            }),
        }
        initial_send = false;
        retry.wait(stage).await?;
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
