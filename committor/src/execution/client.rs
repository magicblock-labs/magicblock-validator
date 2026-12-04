use std::{ops::ControlFlow, time::Duration};

use delegation_program_api::{
    discriminator::DlpDiscriminator, pda::commit_record_pda_from_delegated_account,
};
use mbv_core::intent::BaseAction;
use metrics::metrics;
use program::{magic_scheduled_base_intent::ScheduledIntentBundle, outbox::PendingTransaction};
use rpc_client::{
    MagicBlockRpcClientError, MagicBlockRpcClientResult, MagicBlockSendTransactionConfig,
    MagicblockRpcClient,
    utils::{
        SendErrorMapper, TransactionErrorMapper, decide_rpc_error_flow, get_with_retries,
        map_magicblock_client_error, send_transaction_with_retries,
    },
};
use solana_commitment_config::CommitmentConfig;
use solana_hash::Hash;
use solana_keypair::Keypair;
use solana_message::{AddressLookupTableAccount, VersionedMessage};
use solana_pubkey::Pubkey;
use solana_rpc_client_api::{
    config::RpcTransactionConfig, request::RpcRequest, response::Response,
};
use solana_signature::Signature;
use solana_signer::Signer;
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction_status_client_types::{TransactionStatus, UiTransactionEncoding};
use tracing::warn;

use crate::{
    execution::{
        ExecutionOutput,
        error::{IntentExecutorError, IntentExecutorResult, InternalError},
        preparation::error::TransactionPreparatorError,
        transaction::error::{IntentTransactionErrorMapper, TransactionExecutionError},
    },
    shared::tasks::{
        Task,
        task_strategist::TransactionStrategy,
        utils::{TransactionUtils, create_action_tasks},
    },
};

#[derive(Clone)]
pub(crate) struct IntentExecutionClient {
    rpc_client: MagicblockRpcClient,
    compute_unit_price: u64,
}

impl IntentExecutionClient {
    pub(crate) fn new(rpc_client: MagicblockRpcClient, compute_unit_price: u64) -> Self {
        IntentExecutionClient { rpc_client, compute_unit_price }
    }

    // Temporary compatibility for commit-only transactions; remove with #1801.
    /// Repairs a pre-upgrade commit without restoring the removed Finalize task.
    /// Retry the same signed transaction, never a fresh signature after an uncertain send.
    pub(in crate::execution) async fn finalize_legacy_commit(
        &self,
        authority: &Keypair,
        account: Pubkey,
    ) -> Result<Result<Signature, TransactionExecutionError>, TransactionPreparatorError> {
        let instruction =
            delegation_program_api::instruction_builder::finalize(authority.pubkey(), account);
        let budgets = TransactionUtils::budget_instructions(120_000, self.compute_unit_price, 0);
        let mut transaction =
            TransactionUtils::assemble_tx_raw(authority, &[instruction], &budgets, &[])?;
        let blockhash = self
            .get_latest_blockhash()
            .await
            .map_err(TransactionPreparatorError::GetLatestBlockhash)?;
        transaction.message.set_recent_blockhash(blockhash);
        let transaction = VersionedTransaction::try_new(transaction.message, &[authority])?;
        Ok(self
            .send_signed_tx_with_retries(&transaction, &[])
            .await
            .map(|()| transaction.signatures[0]))
    }

    /// On resumed two-stage intents, finalize only accounts with a remaining DLP commit record.
    pub(in crate::execution) async fn finalize_legacy_commits(
        &self,
        authority: &Keypair,
        accounts: &[Pubkey],
    ) -> IntentExecutorResult<()> {
        if accounts.is_empty() {
            return Ok(());
        }
        let records: Vec<_> =
            accounts.iter().map(commit_record_pda_from_delegated_account).collect();
        let records =
            self.rpc_client
                .get_inner()
                .get_multiple_accounts(&records)
                .await
                .map_err(|err| {
                    IntentExecutorError::FailedExecution(MagicBlockRpcClientError::from(err).into())
                })?;
        for (&pubkey, record) in accounts.iter().zip(records) {
            if record.is_none_or(|record| record.owner != delegation_program_api::id()) {
                continue;
            }
            self.finalize_legacy_commit(authority, pubkey)
                .await
                .map_err(IntentExecutorError::FailedPreparation)?
                .map_err(IntentExecutorError::FailedExecution)?;
        }
        Ok(())
    }

    pub(in crate::execution) async fn new_blockhash_after(
        &self,
        previous: &Hash,
    ) -> MagicBlockRpcClientResult<Hash> {
        Ok(self.rpc_client.get_inner().get_new_latest_blockhash(previous).await?)
    }

    pub(in crate::execution) async fn invalidate_cached_blockhash(&self) {
        self.rpc_client.invalidate_cached_blockhash().await;
    }

    // Sends signed tx
    // Returns success on successfully sent tx, signature can be extracted from tx itself
    pub(in crate::execution) async fn send_signed_tx_with_retries(
        &self,
        transaction: &VersionedTransaction,
        tasks: &[Task],
    ) -> Result<(), TransactionExecutionError> {
        const RETRY_FOR: Duration = Duration::from_secs(2 * 60);
        const MIN_ATTEMPTS: usize = 3;

        // Send with retries
        let send_error_mapper = IntentErrorMapper {
            transaction_error_mapper: IntentTransactionErrorMapper {
                tasks,
                task_instruction_offset: if matches!(transaction.message, VersionedMessage::V1(_)) {
                    0
                } else {
                    TransactionUtils::COMPUTE_BUDGET_INSTRUCTION_COUNT
                },
            },
        };
        // Retries send identical signed bytes, so actions cannot execute twice.
        let attempt = || async {
            self.rpc_client
                .send_transaction(
                    transaction,
                    &MagicBlockSendTransactionConfig::ensure_committed(),
                )
                .await
        };

        send_transaction_with_retries(attempt, send_error_mapper, |i, elapsed| {
            !(elapsed < RETRY_FOR || i < MIN_ATTEMPTS)
        })
        .await?;
        Ok(())
    }

    /// Queries the full transaction history for the given signatures.
    /// An entry is `None` when the node has no record of that signature.
    /// Callers must check a found status against the client's commitment
    /// before acting on it. A fork can still drop a processed transaction.
    /// Use this for restart recovery where txs may be older than the RPC
    /// node's recent signature cache.
    pub(in crate::execution) async fn get_signature_statuses_with_history(
        &self,
        signatures: &[Signature],
    ) -> MagicBlockRpcClientResult<Response<Vec<Option<TransactionStatus>>>> {
        let _timer = metrics::start_rpc_client_signature_history_timer();
        self.rpc_client
            .get_inner()
            .get_signature_statuses_with_history(signatures)
            .await
            .map_err(MagicBlockRpcClientError::from)
    }

    pub(in crate::execution) fn commitment(&self) -> CommitmentConfig {
        self.rpc_client.commitment()
    }

    async fn verified_transaction(
        &self,
        authority: &Keypair,
        signature: Signature,
    ) -> IntentExecutorResult<VersionedTransaction> {
        let config = RpcTransactionConfig {
            encoding: Some(UiTransactionEncoding::Base64),
            commitment: Some(self.commitment()),
            max_supported_transaction_version: Some(1),
        };
        self.rpc_client
            .get_transaction(&signature, Some(config))
            .await
            .map_err(IntentExecutorError::GetPendingSignatureStatusError)?
            .transaction
            .transaction
            .decode()
            .filter(|tx| {
                tx.signatures.as_slice() == [signature]
                    && tx.message.static_account_keys().first() == Some(&authority.pubkey())
                    && signature.verify(authority.pubkey().as_ref(), &tx.message.serialize())
            })
            .ok_or(IntentExecutorError::MissingStageActions(signature))
    }

    pub(super) async fn verify_legacy_completion(
        &self,
        authority: &Keypair,
        signature: Signature,
        commit: Signature,
        intent: &ScheduledIntentBundle,
        deferred: &[BaseAction],
    ) -> IntentExecutorResult<()> {
        let undelegations = intent.get_undelegated_pubkeys().len();
        if undelegations == 0 && deferred.is_empty() {
            return Ok(());
        }
        let tx = self.verified_transaction(authority, signature).await?;
        let undelegate = DlpDiscriminator::Undelegate.to_vec();
        if dlp_instructions(&tx).filter(|data| *data == undelegate).count() != undelegations {
            return Err(IntentExecutorError::MissingStageActions(signature));
        }
        if let Some(first) = deferred.first() {
            let follow_up_actions =
                intent.intent_bundle.actions().skip_while(|a| a.id != first.id).count();
            if dlp_instructions(&tx).count() != follow_up_actions + undelegations {
                self.verify_commit_actions(authority, commit, deferred).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn verify_commit_actions(
        &self,
        authority: &Keypair,
        commit: Signature,
        actions: &[BaseAction],
    ) -> IntentExecutorResult<()> {
        let tx = self.verified_transaction(authority, commit).await?;
        let mut tail = dlp_instructions(&tx).rev();
        for task in create_action_tasks(actions).rev() {
            let ix = task.instruction(&authority.pubkey());
            if tail.next() != Some(ix.data.as_slice()) {
                return Err(IntentExecutorError::MissingStageActions(commit));
            }
        }
        Ok(())
    }

    pub(in crate::execution) async fn matches_pending_strategy(
        &self,
        authority: &Keypair,
        pending: &PendingTransaction,
        strategy: &TransactionStrategy,
    ) -> IntentExecutorResult<bool> {
        let candidate = if strategy.uses_alts() {
            let tx = self.verified_transaction(authority, pending.signature).await?;
            let Some(lookups) = tx.message.address_table_lookups() else {
                return Ok(false);
            };
            let mut tables = Vec::with_capacity(lookups.len());
            for lookup in lookups {
                let key = lookup.account_key;
                let Some(addresses) = self
                    .rpc_client
                    .get_lookup_table_addresses(&key)
                    .await
                    .map_err(IntentExecutorError::GetPendingSignatureStatusError)?
                else {
                    return Ok(false);
                };
                tables.push(AddressLookupTableAccount { key, addresses });
            }
            TransactionUtils::assemble_tasks_tx_with_uniqueness_nonce(
                authority,
                &strategy.tasks,
                self.compute_unit_price,
                &tables,
                strategy.uniqueness_nonce,
            )
        } else {
            TransactionUtils::assemble_tasks_v1_tx_with_uniqueness_nonce(
                authority,
                &strategy.tasks,
                self.compute_unit_price,
                strategy.uniqueness_nonce,
            )
        };
        let Ok(mut tx) = candidate else { return Ok(false) };
        tx.message.set_recent_blockhash(pending.blockhash);
        Ok(pending.signature.verify(authority.pubkey().as_ref(), &tx.message.serialize()))
    }

    /// Returns whether `blockhash` is still within its valid window, i.e.
    /// whether a transaction built with it could still land. Used to tell
    /// apart "not landed yet, may still land" from "guaranteed dead" when
    /// a pending signature isn't found on-chain.
    pub(in crate::execution) async fn is_blockhash_valid(
        &self,
        blockhash: &Hash,
    ) -> MagicBlockRpcClientResult<Response<bool>> {
        self.rpc_client
            .get_inner()
            .send(
                RpcRequest::IsBlockhashValid,
                json::json!([blockhash.to_string(), self.commitment()]),
            )
            .await
            .map_err(MagicBlockRpcClientError::from)
    }

    pub(in crate::execution) async fn get_latest_blockhash(
        &self,
    ) -> MagicBlockRpcClientResult<Hash> {
        const RETRY_FOR: Duration = Duration::from_secs(60);
        const MIN_ATTEMPTS: usize = 5;

        let attempt = || async { self.rpc_client.get_latest_blockhash().await };
        get_with_retries(attempt, DefaultGetErrorMapper, |i, elapsed| {
            !(elapsed < RETRY_FOR || i < MIN_ATTEMPTS)
        })
        .await
    }

    pub(crate) async fn intent_metrics(&self, execution_outcome: ExecutionOutput) {
        use solana_transaction_status_client_types::EncodedTransactionWithStatusMeta;
        fn extract_cu(tx: EncodedTransactionWithStatusMeta) -> Option<u64> {
            let cu = tx.meta?.compute_units_consumed;
            cu.into()
        }

        let config = RpcTransactionConfig {
            commitment: Some(self.rpc_client.commitment()),
            max_supported_transaction_version: Some(1),
            ..Default::default()
        };
        let cu_metrics = || async {
            let mut total = 0;
            for signature in execution_outcome.progress().signatures(None) {
                let tx = self.rpc_client.get_transaction(&signature, Some(config)).await?;
                let Some(cu) = extract_cu(tx.transaction) else { return Ok(None) };
                total += cu;
            }
            Ok::<_, MagicBlockRpcClientError>(Some(total))
        };

        match cu_metrics().await {
            Ok(Some(cu)) => {
                metrics::set_commmittor_intent_cu_usage(i64::try_from(cu).unwrap_or(i64::MAX))
            }
            Err(err) => warn!(error = ?err, "Failed to fetch CUs for intent"),
            _ => {}
        }
    }
}

struct IntentErrorMapper<TxMap> {
    transaction_error_mapper: TxMap,
}

impl<TxMap> SendErrorMapper<MagicBlockRpcClientError> for IntentErrorMapper<TxMap>
where
    TxMap: TransactionErrorMapper<ExecutionError = TransactionExecutionError>,
{
    type ExecutionError = TransactionExecutionError;
    fn map(&self, error: MagicBlockRpcClientError) -> Self::ExecutionError {
        if error.is_transaction_too_large() {
            TransactionExecutionError::TransactionTooLargeError(error.into())
        } else {
            map_magicblock_client_error(&self.transaction_error_mapper, error)
        }
    }

    fn decide_flow(&self, err: &Self::ExecutionError) -> ControlFlow<(), Duration> {
        match err {
            TransactionExecutionError::InternalError(InternalError::MagicBlockRpcClientError(
                err,
            )) => decide_rpc_error_flow(err),
            _ => ControlFlow::Break(()),
        }
    }
}

struct DefaultGetErrorMapper;
impl SendErrorMapper<MagicBlockRpcClientError> for DefaultGetErrorMapper {
    type ExecutionError = MagicBlockRpcClientError;

    fn map(&self, error: MagicBlockRpcClientError) -> Self::ExecutionError {
        error
    }

    fn decide_flow(&self, mapped_error: &Self::ExecutionError) -> ControlFlow<(), Duration> {
        decide_rpc_error_flow(mapped_error)
    }
}

fn dlp_instructions(tx: &VersionedTransaction) -> impl DoubleEndedIterator<Item = &[u8]> {
    tx.message.instructions().iter().filter_map(|ix| {
        let program = tx.message.static_account_keys().get(usize::from(ix.program_id_index))?;
        (*program == delegation_program_api::id()).then_some(ix.data.as_slice())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::test_utils::send_transaction_error;

    #[test]
    fn send_errors_preserve_split_recovery() {
        let mapper = IntentErrorMapper {
            transaction_error_mapper: IntentTransactionErrorMapper {
                tasks: &[],
                task_instruction_offset: 0,
            },
        };
        for (error, splits) in [
            (send_transaction_error("base64 encoded too large"), true),
            (
                send_transaction_error(
                    "base64 encoded solana_transaction::versioned::VersionedTransaction too large: 1684 bytes (max: encoded/raw 1644/1232)",
                ),
                true,
            ),
            (send_transaction_error("connection reset"), false),
            (
                MagicBlockRpcClientError::LookupTableDeserialize(
                    solana_instruction::error::InstructionError::GenericError,
                ),
                false,
            ),
        ] {
            assert_eq!(mapper.map(error).is_recoverable_by_splitting(), splits);
        }
    }
}
