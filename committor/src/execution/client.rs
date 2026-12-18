use ::metrics::metrics::{self, settlement::Backoff};
use delegation_program_api::pda::commit_record_pda_from_delegated_account;
use program::outbox::PendingTransaction;
use rpc_client::{
    MagicBlockRpcClientError, MagicBlockRpcClientResult, MagicBlockSendTransactionConfig,
    MagicblockRpcClient, utils::map_magicblock_client_error,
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
        error::{IntentExecutorError, IntentExecutorResult},
        preparation::error::TransactionPreparatorError,
        transaction::{
            error::{IntentTransactionErrorMapper, TransactionExecutionError},
            utils::{Submission, resolve_pending_signature},
        },
        worker::Retry,
    },
    shared::tasks::{Task, utils::TransactionUtils},
};

pub(super) struct SignedTransaction {
    pub(super) tx: VersionedTransaction,
    pub(super) last_valid_block_height: u64,
}

impl SignedTransaction {
    pub(super) fn pending(&self) -> PendingTransaction {
        PendingTransaction {
            signature: self.tx.signatures[0],
            blockhash: *self.tx.message.recent_blockhash(),
        }
    }
}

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

    /// Temporary compatibility for pre-upgrade commits until #1801.
    pub(in crate::execution) async fn finalize_legacy_commit(
        &self,
        authority: &Keypair,
        account: Pubkey,
        retry: &mut Retry,
        in_flight: &mut Option<(Pubkey, SignedTransaction)>,
    ) -> IntentExecutorResult<()> {
        let instruction =
            delegation_program_api::instruction_builder::finalize(authority.pubkey(), account);
        let budgets = TransactionUtils::budget_instructions(120_000, self.compute_unit_price, 0);
        let mut message =
            TransactionUtils::assemble_tx_raw(authority, &[instruction], &budgets, &[])?.message;
        retry.reset();
        loop {
            let signed = self.sign(authority, message, retry).await?;
            let (_, signed) = in_flight.insert((account, signed));
            let pending = signed.pending();
            let confirmed =
                resolve_pending_signature(self, &pending, Submission::New(signed, &[]), retry)
                    .await;
            message = std::mem::take(&mut signed.tx.message);
            *in_flight = None;
            if confirmed? {
                return Ok(());
            }
        }
    }

    /// On resumed two-stage intents, finalize only accounts with a remaining DLP commit record.
    pub(in crate::execution) async fn finalize_legacy_commits(
        &self,
        authority: &Keypair,
        accounts: &[Pubkey],
        retry: &mut Retry,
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
            self.finalize_legacy_commit(authority, pubkey, retry, &mut None).await?;
        }
        Ok(())
    }

    pub(in crate::execution) async fn invalidate_cached_blockhash(&self) {
        self.rpc_client.invalidate_cached_blockhash().await;
    }

    pub(super) async fn send_and_confirm(
        &self,
        tx: &VersionedTransaction,
    ) -> MagicBlockRpcClientResult<()> {
        self.rpc_client
            .send_transaction(tx, &MagicBlockSendTransactionConfig::ensure_committed())
            .await?
            .into_result()
            .map(|_| ())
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

    pub(super) fn blockhash_expiry(&self, hash: &Hash) -> BlockhashExpiry {
        match self.rpc_client.cached_last_valid_block_height(hash) {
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

    pub(super) async fn sign(
        &self,
        authority: &Keypair,
        mut message: VersionedMessage,
        retry: &mut Retry,
    ) -> IntentExecutorResult<SignedTransaction> {
        let (blockhash, last_valid_block_height) = loop {
            match self.rpc_client.get_latest_blockhash_with_expiry().await {
                Ok((hash, height)) if &hash != message.recent_blockhash() => break (hash, height),
                Ok((hash, _)) => {
                    retry.warn(
                        Backoff::Blockhash,
                        |intent_id| warn!(intent_id, %hash, "Waiting for a new Base blockhash"),
                    );
                    self.invalidate_cached_blockhash().await;
                }
                Err(err) if !err.is_transient() => {
                    return Err(TransactionPreparatorError::GetLatestBlockhash(err).into());
                }
                Err(err) => retry.warn(
                    Backoff::Blockhash,
                    |intent_id| warn!(intent_id, error = ?err, "Retrying Base blockhash fetch"),
                ),
            }
            retry.wait(Backoff::Blockhash).await?;
        };
        message.set_recent_blockhash(blockhash);
        let tx = VersionedTransaction::try_new(message, &[authority])
            .map_err(TransactionPreparatorError::Signer)?;
        Ok(SignedTransaction { tx, last_valid_block_height })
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

pub(super) fn map_send_error(
    err: MagicBlockRpcClientError,
    signed: Option<(&VersionedTransaction, &[Task])>,
) -> TransactionExecutionError {
    if err.is_transaction_too_large() {
        return TransactionExecutionError::TransactionTooLargeError(err.into());
    }
    let (tasks, task_instruction_offset) = match signed {
        Some((tx, tasks)) if !matches!(tx.message, VersionedMessage::V1(_)) => {
            (tasks, TransactionUtils::COMPUTE_BUDGET_INSTRUCTION_COUNT)
        }
        Some((_, tasks)) => (tasks, 0),
        None => (&[][..], 0),
    };
    map_magicblock_client_error(
        &IntentTransactionErrorMapper { tasks, task_instruction_offset },
        err,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::test_utils::send_transaction_error;

    #[test]
    fn send_errors_distinguish_oversized_transactions() {
        for (error, too_large) in [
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
            assert_eq!(
                matches!(
                    map_send_error(error, None),
                    TransactionExecutionError::TransactionTooLargeError(_)
                ),
                too_large
            );
        }
    }
}
