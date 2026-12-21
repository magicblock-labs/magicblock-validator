use std::{ops::ControlFlow, time::Duration};

use ::metrics::metrics::{self, settlement};
use delegation_program_api::pda::commit_record_pda_from_delegated_account;
use rpc_client::{
    MagicBlockRpcClientError, MagicBlockRpcClientResult, MagicBlockSendTransactionConfig,
    MagicblockRpcClient,
    utils::{
        SendErrorMapper, TransactionErrorMapper, decide_rpc_error_flow, get_with_retries,
        map_magicblock_client_error, native_send_retry, send_transaction_with_retries,
    },
};
use solana_commitment_config::CommitmentConfig;
use solana_hash::Hash;
use solana_keypair::Keypair;
use solana_message::VersionedMessage;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::{
    config::{RpcContextConfig, RpcSignatureStatusConfig, RpcTransactionConfig},
    request::RpcRequest,
    response::Response,
};
use solana_signature::Signature;
use solana_signer::Signer;
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction_status_client_types::TransactionStatus;
use tracing::warn;

use crate::{
    execution::{
        ExecutionOutput,
        error::{IntentExecutorError, IntentExecutorResult, InternalError},
        preparation::error::TransactionPreparatorError,
        transaction::error::{IntentTransactionErrorMapper, TransactionExecutionError},
    },
    shared::tasks::{Task, utils::TransactionUtils},
};

pub(super) enum BlockhashExpiry {
    LastValidHeight(u64),
    UnknownHeight { valid_at: Option<u64> },
    AwaitingHistory(u64),
}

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
        let (blockhash, _) = self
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

    pub(super) async fn get_signature_statuses_with_history(
        &self,
        signatures: &[Signature],
        expiry: &BlockhashExpiry,
    ) -> MagicBlockRpcClientResult<Response<Vec<Option<TransactionStatus>>>> {
        let _timer = metrics::start_rpc_client_signature_history_timer();
        let mut config = RpcSignatureStatusConfig {
            search_transaction_history: true,
            ..Default::default()
        };
        // Only finalized history reports the highest complete root for a miss.
        if let BlockhashExpiry::AwaitingHistory(slot) = *expiry {
            config.commitment = Some(CommitmentConfig::finalized());
            config.min_context_slot = Some(slot);
        }
        self.rpc_client
            .get_inner()
            .get_signature_statuses_with_config(signatures, config)
            .await
            .map_err(MagicBlockRpcClientError::from)
    }

    pub(in crate::execution) fn commitment(&self) -> CommitmentConfig {
        self.rpc_client.commitment()
    }

    pub(super) fn blockhash_expiry(&self, hash: &Hash, height: Option<u64>) -> BlockhashExpiry {
        match height.or_else(|| self.rpc_client.cached_last_valid_block_height(hash)) {
            Some(height) => BlockhashExpiry::LastValidHeight(height),
            None => BlockhashExpiry::UnknownHeight { valid_at: None },
        }
    }

    /// A negative hash check still needs a fresh signature history lookup.
    pub(super) async fn check_blockhash(
        &self,
        hash: &Hash,
        expiry: &mut BlockhashExpiry,
    ) -> MagicBlockRpcClientResult<bool> {
        use BlockhashExpiry::{AwaitingHistory, LastValidHeight, UnknownHeight};

        let rpc = self.rpc_client.get_inner();
        match *expiry {
            LastValidHeight(height) => {
                if rpc.is_blockhash_valid(hash, self.commitment()).await? {
                    return Ok(true);
                }
                let bank =
                    rpc.get_epoch_info_with_commitment(CommitmentConfig::finalized()).await?;
                if bank.block_height > height {
                    *expiry = AwaitingHistory(bank.absolute_slot);
                }
            }
            UnknownHeight { valid_at } => {
                // Match the signing commitment. A finalized bank may predate a fresh hash.
                let config = RpcContextConfig {
                    commitment: Some(self.commitment()),
                    min_context_slot: valid_at,
                };
                let valid: Response<bool> = rpc
                    .send(
                        RpcRequest::IsBlockhashValid,
                        json::json!([hash.to_string(), config]),
                    )
                    .await?;
                // The hash may have expired before restart. A previous valid
                // observation only rules out stale replies.
                let slot = valid.context.slot;
                if valid_at.is_none_or(|last| slot > last) {
                    *expiry = if valid.value {
                        UnknownHeight { valid_at: Some(slot) }
                    } else {
                        AwaitingHistory(slot)
                    };
                }
                return Ok(valid.value);
            }
            AwaitingHistory(_) => {}
        }
        Ok(false)
    }

    pub(in crate::execution) async fn get_latest_blockhash(
        &self,
    ) -> MagicBlockRpcClientResult<(Hash, u64)> {
        const RETRY_FOR: Duration = Duration::from_secs(60);
        const MIN_ATTEMPTS: usize = 5;

        let attempt = || async { self.rpc_client.get_latest_blockhash_with_expiry().await };
        get_with_retries(attempt, DefaultGetErrorMapper, |i, elapsed| {
            !(elapsed < RETRY_FOR || i < MIN_ATTEMPTS)
        })
        .await
    }

    pub(crate) async fn intent_metrics(&self, execution_outcome: ExecutionOutput) {
        let config = RpcTransactionConfig {
            commitment: Some(self.rpc_client.commitment()),
            max_supported_transaction_version: Some(1),
            ..Default::default()
        };
        let mut total = 0;
        for signature in execution_outcome.progress().signatures(None) {
            match self.rpc_client.get_transaction_cus(&signature, Some(config)).await {
                Ok(Some(cu)) => total += cu,
                Ok(None) => return,
                Err(err) => {
                    warn!(error = ?err, "Failed to fetch CUs for intent");
                    return;
                }
            }
        }
        metrics::set_commmittor_intent_cu_usage(i64::try_from(total).unwrap_or(i64::MAX));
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

    fn on_retry(&self, err: &Self::ExecutionError) {
        if let TransactionExecutionError::InternalError(InternalError::MagicBlockRpcClientError(
            error,
        )) = err
            && let MagicBlockRpcClientError::RpcClientError(error)
            | MagicBlockRpcClientError::SendTransaction(error) = error.as_ref()
            && let Some(reason) = native_send_retry(error)
        {
            settlement::send_retry(reason);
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
                    solana_instruction_error::InstructionError::GenericError,
                ),
                false,
            ),
        ] {
            assert_eq!(mapper.map(error).is_recoverable_by_splitting(), splits);
        }
    }
}
