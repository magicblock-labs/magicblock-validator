#![doc = include_str!("../README.md")]
#![allow(deprecated)]

mod signature_confirmer;
pub mod utils;

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::future::try_join_all;
use json::json;
use serde::de::DeserializeOwned;
use signature_confirmer::{SignatureConfirmer, SignatureConfirmerConfig};
use solana_account::Account;
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_address_lookup_table_interface::state::{AddressLookupTable, LookupTableMeta};
use solana_clock::Slot;
use solana_commitment_config::{CommitmentConfig, CommitmentLevel};
use solana_hash::Hash;
use solana_instruction_error::InstructionError;
use solana_pubkey::Pubkey;
use solana_rpc_client::{nonblocking::rpc_client::RpcClient, rpc_client::SerializableTransaction};
use solana_rpc_client_api::{
    client_error::{Error as RpcClientError, ErrorKind as RpcClientErrorKind},
    config::{RpcAccountInfoConfig, RpcSendTransactionConfig, RpcTransactionConfig},
    request::{RpcError, RpcRequest},
    response::{Response, RpcBlockhash},
};
use solana_signature::Signature;
use solana_transaction_error::{TransactionError, TransactionResult};
use solana_transaction_status_client_types::{
    EncodedConfirmedTransactionWithStatusMeta, UiTransactionEncoding,
};
use tokio::sync::Mutex as TMutex;
use tracing::*;

/// The encoding to use when sending transactions
pub const SEND_TRANSACTION_ENCODING: UiTransactionEncoding = UiTransactionEncoding::Base64;

/// The configuration to use when sending transactions
pub const SEND_TRANSACTION_CONFIG: RpcSendTransactionConfig = RpcSendTransactionConfig {
    preflight_commitment: None,
    skip_preflight: true,
    encoding: Some(SEND_TRANSACTION_ENCODING),
    max_retries: None,
    min_context_slot: None,
};

// -----------------
// MagicBlockRpcClientError
// -----------------
#[derive(Debug, thiserror::Error)]
pub enum MagicBlockRpcClientError {
    #[error("RPC Client error: {0}")]
    RpcClientError(Box<solana_rpc_client_api::client_error::Error>),

    #[error("Error getting blockhash: {0} ({0:?})")]
    GetLatestBlockhash(Box<solana_rpc_client_api::client_error::Error>),

    #[error("Error getting slot: {0} ({0:?})")]
    GetSlot(Box<solana_rpc_client_api::client_error::Error>),

    #[error("Error deserializing lookup table: {0}")]
    LookupTableDeserialize(InstructionError),

    #[error("Error sending transaction: {0} ({0:?})")]
    SendTransaction(Box<solana_rpc_client_api::client_error::Error>),

    #[error("Error getting signature status for: {0} {1}")]
    CannotGetTransactionSignatureStatus(Signature, String),

    #[error("Error confirming signature status of {0} at desired commitment level {1}")]
    CannotConfirmTransactionSignatureStatus(Signature, CommitmentLevel),

    #[error("Sent transaction {1} but got error: {0:?}")]
    SentTransactionError(TransactionError, Signature),
}

impl From<solana_rpc_client_api::client_error::Error> for MagicBlockRpcClientError {
    fn from(e: solana_rpc_client_api::client_error::Error) -> Self {
        Self::RpcClientError(Box::new(e))
    }
}

impl MagicBlockRpcClientError {
    /// Returns the signature of the transaction that caused the error
    /// if available.
    pub fn signature(&self) -> Option<Signature> {
        use MagicBlockRpcClientError::*;
        match self {
            CannotGetTransactionSignatureStatus(sig, _)
            | SentTransactionError(_, sig)
            | CannotConfirmTransactionSignatureStatus(sig, _) => Some(*sig),
            _ => None,
        }
    }

    pub fn is_transaction_too_large(&self) -> bool {
        fn is_send_transaction_too_large(err: &RpcClientError) -> bool {
            matches!(err.request, Some(RpcRequest::SendTransaction))
                && matches!(
                    &*err.kind,
                    RpcClientErrorKind::RpcError(
                        RpcError::RpcResponseError { code: -32602, message, .. }
                    ) if message.contains("VersionedTransaction too large")
                        || message.contains("base64 encoded too large")
                )
        }

        match self {
            MagicBlockRpcClientError::RpcClientError(err)
            | MagicBlockRpcClientError::SendTransaction(err) => is_send_transaction_too_large(err),
            _ => false,
        }
    }

    /// A temporary failure can clear on retry. For an unresolved submission,
    /// retry the status check using the saved signature.
    pub fn is_transient(&self) -> bool {
        use solana_rpc_client_api::custom_error::{
            JSON_RPC_SERVER_ERROR_BLOCK_NOT_AVAILABLE,
            JSON_RPC_SERVER_ERROR_BLOCK_STATUS_NOT_AVAILABLE_YET,
            JSON_RPC_SERVER_ERROR_EPOCH_REWARDS_PERIOD_ACTIVE,
            JSON_RPC_SERVER_ERROR_LONG_TERM_STORAGE_UNREACHABLE,
            JSON_RPC_SERVER_ERROR_MIN_CONTEXT_SLOT_NOT_REACHED,
        };

        let err = match self {
            Self::LookupTableDeserialize(_) | Self::SentTransactionError(..) => return false,
            Self::CannotGetTransactionSignatureStatus(..)
            | Self::CannotConfirmTransactionSignatureStatus(..) => return true,
            Self::RpcClientError(err)
            | Self::SendTransaction(err)
            | Self::GetSlot(err)
            | Self::GetLatestBlockhash(err) => err,
        };

        // Preflight can fail before the transaction reaches a block.
        if let Some(tx_err) = err.get_transaction_error() {
            return matches!(
                tx_err,
                TransactionError::AlreadyProcessed
                    | TransactionError::BlockhashNotFound
                    | TransactionError::AccountInUse
                    | TransactionError::ClusterMaintenance
                    | TransactionError::WouldExceedMaxBlockCostLimit
                    | TransactionError::WouldExceedMaxAccountCostLimit
                    | TransactionError::WouldExceedMaxVoteCostLimit
                    | TransactionError::WouldExceedAccountDataBlockLimit
                    | TransactionError::WouldExceedAccountDataTotalLimit
            );
        }

        match err.kind() {
            RpcClientErrorKind::RpcError(
                RpcError::RpcResponseError {
                    code:
                        -32603
                        | JSON_RPC_SERVER_ERROR_BLOCK_NOT_AVAILABLE
                        | JSON_RPC_SERVER_ERROR_BLOCK_STATUS_NOT_AVAILABLE_YET
                        | JSON_RPC_SERVER_ERROR_EPOCH_REWARDS_PERIOD_ACTIVE
                        | JSON_RPC_SERVER_ERROR_LONG_TERM_STORAGE_UNREACHABLE
                        | JSON_RPC_SERVER_ERROR_MIN_CONTEXT_SLOT_NOT_REACHED,
                    ..
                }
                | RpcError::RpcRequestError(_)
                | RpcError::ParseError(_),
            )
            | RpcClientErrorKind::SerdeJson(_)
            | RpcClientErrorKind::Middleware(_)
            | RpcClientErrorKind::Custom(_) => true,
            _ => utils::decide_rpc_native_flow(err).is_continue(),
        }
    }
}

pub type MagicBlockRpcClientResult<T> = Result<T, MagicBlockRpcClientError>;

// -----------------
// SendAndConfirmTransaction Config and Outcome
// -----------------
pub enum MagicBlockSendTransactionConfig {
    /// Just send the transaction and return the signature.
    Send,
    /// Wait for commitment until blockhash expiry or twice the usual confirmation timeout.
    ConfirmUntilBlockhashExpires,
    /// Send a transaction and confirm it with the given parameters.
    SendAndConfirm {
        /// If provided we will wait for the given blockhash to become valid if
        /// getting the signature status fails due to `BlockhashNotFound`.
        wait_for_blockhash_to_become_valid: Option<Duration>,
        /// If provided we will try multiple time so find the signature status
        /// of the transaction at the 'processed' level even if the recent blockhash
        /// already became valid.
        wait_for_processed_level: Option<Duration>,
        /// How long to wait in between checks for processed commitment level.
        check_for_processed_interval: Option<Duration>,
        /// If provided it will wait for the transaction to be committed at the given
        /// commitment level. If not we just wait for the transaction to be processed and
        /// return the processed status.
        wait_for_commitment_level: Option<Duration>,
        /// How long to wait in between checks for desired commitment level.
        check_for_commitment_interval: Option<Duration>,
    },
}

// This seems rather large, but if we pick a lower value then test fail locally running
// against a (busy) solana test validator
// I verified that it actually takes this long for the transaction to become available
// in the explorer. Power settings on my machine actually affect this behavior.
const DEFAULT_MAX_TIME_TO_PROCESSED: Duration = Duration::from_millis(50_000);
/// How often a sent transaction is resent while its outcome is awaited.
const REBROADCAST_INTERVAL: Duration = Duration::from_secs(2);

impl MagicBlockSendTransactionConfig {
    // This will be used if we change the strategy for reallocs or writes
    #[allow(dead_code)]
    pub fn ensure_sent() -> Self {
        Self::Send
    }

    pub fn ensure_processed() -> Self {
        Self::SendAndConfirm {
            wait_for_blockhash_to_become_valid: Some(Duration::from_millis(2_000)),
            wait_for_processed_level: Some(DEFAULT_MAX_TIME_TO_PROCESSED),
            check_for_processed_interval: Some(Duration::from_millis(400)),
            wait_for_commitment_level: None,
            check_for_commitment_interval: None,
        }
    }

    /// Waits for processed and committed results
    /// NOTE: processed may fail, while committed - succeeds
    pub fn ensure_processed_and_committed() -> Self {
        Self::SendAndConfirm {
            wait_for_blockhash_to_become_valid: Some(Duration::from_millis(2_000)),
            wait_for_processed_level: Some(DEFAULT_MAX_TIME_TO_PROCESSED),
            check_for_processed_interval: Some(Duration::from_millis(400)),
            // NOTE: that this time is after we already verified that the transaction was
            //       processed
            wait_for_commitment_level: Some(Duration::from_millis(8_000)),
            check_for_commitment_interval: Some(Duration::from_millis(400)),
        }
    }

    /// Waits for committed stage results
    pub fn ensure_committed() -> Self {
        Self::ConfirmUntilBlockhashExpires
    }

    pub fn ensures_committed(&self) -> bool {
        use MagicBlockSendTransactionConfig::*;
        match self {
            Send => false,
            ConfirmUntilBlockhashExpires => true,
            SendAndConfirm { wait_for_commitment_level, .. } => wait_for_commitment_level.is_some(),
        }
    }

    /// The combined processed and commitment waits bound resends after the initial send succeeds.
    fn total_timeout(&self) -> Duration {
        match self {
            Self::Send => Duration::ZERO,
            Self::ConfirmUntilBlockhashExpires => 2 * DEFAULT_MAX_TIME_TO_PROCESSED,
            Self::SendAndConfirm {
                wait_for_processed_level,
                wait_for_commitment_level,
                ..
            } => wait_for_processed_level
                .unwrap_or_default()
                .saturating_add(wait_for_commitment_level.unwrap_or_default()),
        }
    }
}

#[derive(Debug)]
pub struct MagicBlockSendTransactionOutcome {
    signature: Signature,
    processed_err: Option<TransactionError>,
    confirmed_err: Option<TransactionError>,
}

impl MagicBlockSendTransactionOutcome {
    pub fn into_signature(self) -> Signature {
        self.signature
    }

    pub fn into_signature_and_error(self) -> (Signature, Option<TransactionError>) {
        (self.signature, self.confirmed_err.or(self.processed_err))
    }

    /// Returns the error that occurred when processing the transaction.
    /// NOTE: this is never set if we use the [MagicBlockSendConfig::Send] option.
    pub fn error(&self) -> Option<&TransactionError> {
        self.confirmed_err.as_ref().or(self.processed_err.as_ref())
    }

    pub fn into_error(self) -> Option<TransactionError> {
        self.confirmed_err.or(self.processed_err)
    }

    pub fn into_result(self) -> Result<Signature, MagicBlockRpcClientError> {
        if let Some(err) = self.confirmed_err.or(self.processed_err) {
            Err(MagicBlockRpcClientError::SentTransactionError(
                err,
                self.signature,
            ))
        } else {
            Ok(self.signature)
        }
    }
}

// -----------------
// MagicBlockRpcClient
// -----------------

// Derived from error from helius RPC: Failed to download accounts: Error { request: Some(GetMultipleAccounts), kind: RpcError(RpcResponseError { code: -32602, message: "Too many inputs provided; max 100", data: Empty }) }
const MAX_MULTIPLE_ACCOUNTS: usize = 100;
// Keep this below the default 50ms * 150 slot blockhash lifetime.
const BLOCKHASH_CACHE_TTL: Duration = Duration::from_secs(5);
const SLOT_CACHE_TTL: Duration = Duration::from_millis(400);

#[derive(Default)]
struct RpcClientCache {
    blockhash: TMutex<BlockhashCache>,
    slot: TMutex<Option<CachedSlot>>,
}

#[derive(Default)]
struct BlockhashCache {
    latest: Option<CachedBlockhash>,
    recent: HashMap<Hash, CachedBlockhash>,
}

#[derive(Clone, Copy)]
struct CachedBlockhash {
    blockhash: Hash,
    context_slot: Slot,
    last_valid_block_height: u64,
    fetched_at: Instant,
}

#[derive(Clone, Copy)]
struct CachedSlot {
    slot: Slot,
    fetched_at: Instant,
}

/// Wraps a [RpcClient] to provide improved functionality, specifically
/// for sending transactions.
#[derive(Clone)]
pub struct MagicblockRpcClient {
    client: Arc<RpcClient>,
    cache: Arc<RpcClientCache>,
    chain_slot: Option<Arc<AtomicU64>>,
    confirmer: Arc<SignatureConfirmer>,
}

impl From<RpcClient> for MagicblockRpcClient {
    fn from(client: RpcClient) -> Self {
        Self::new(Arc::new(client))
    }
}

impl MagicblockRpcClient {
    /// Create a new [MagicBlockRpcClient] from an existing [RpcClient].
    pub fn new(client: Arc<RpcClient>) -> Self {
        Self::new_with_options(client, None, None)
    }

    pub fn new_with_chain_slot(client: Arc<RpcClient>, chain_slot: Arc<AtomicU64>) -> Self {
        Self::new_with_options(client, Some(chain_slot), None)
    }

    pub fn new_with_websocket(client: Arc<RpcClient>, websocket_url: Option<String>) -> Self {
        Self::new_with_options(client, None, websocket_url)
    }

    pub fn new_with_chain_slot_and_websocket(
        client: Arc<RpcClient>,
        chain_slot: Arc<AtomicU64>,
        websocket_url: Option<String>,
    ) -> Self {
        Self::new_with_options(client, Some(chain_slot), websocket_url)
    }

    fn new_with_options(
        client: Arc<RpcClient>,
        chain_slot: Option<Arc<AtomicU64>>,
        websocket_url: Option<String>,
    ) -> Self {
        let confirmer = Arc::new(SignatureConfirmer::new(
            client.clone(),
            SignatureConfirmerConfig::with_websocket_url(websocket_url),
        ));
        Self {
            client,
            cache: Arc::new(RpcClientCache::default()),
            chain_slot,
            confirmer,
        }
    }

    pub async fn get_latest_blockhash(&self) -> MagicBlockRpcClientResult<Hash> {
        self.get_latest_blockhash_with_expiry().await.map(|(hash, _)| hash)
    }

    /// Returns the blockhash and the last block height at which it is valid.
    pub async fn get_latest_blockhash_with_expiry(&self) -> MagicBlockRpcClientResult<(Hash, u64)> {
        let mut cached = self.cache.blockhash.lock().await;
        if let Some(blockhash) = Self::fresh_cached_blockhash(&cached) {
            return Ok(blockhash);
        }

        let (blockhash, context_slot, last_valid_block_height) =
            self.fetch_latest_blockhash_with_context().await?;
        Self::cache_blockhash(
            &mut cached,
            CachedBlockhash {
                blockhash,
                context_slot,
                last_valid_block_height,
                fetched_at: Instant::now(),
            },
        );
        drop(cached);

        self.record_observed_slot(context_slot).await;

        Ok((blockhash, last_valid_block_height))
    }

    async fn fetch_latest_blockhash_with_context(
        &self,
    ) -> MagicBlockRpcClientResult<(Hash, Slot, u64)> {
        let resp: Response<RpcBlockhash> = self
            .client
            .send(RpcRequest::GetLatestBlockhash, json!([self.commitment()]))
            .await
            .map_err(|e| MagicBlockRpcClientError::GetLatestBlockhash(Box::new(e)))?;
        let blockhash = resp.value.blockhash.parse().map_err(|_| {
            MagicBlockRpcClientError::GetLatestBlockhash(Box::new(
                RpcClientError::new_with_request(
                    RpcClientErrorKind::RpcError(RpcError::ParseError("Hash".to_string())),
                    RpcRequest::GetLatestBlockhash,
                ),
            ))
        })?;

        Ok((
            blockhash,
            resp.context.slot,
            resp.value.last_valid_block_height,
        ))
    }

    pub async fn get_slot(&self) -> MagicBlockRpcClientResult<Slot> {
        let slot = self.fetch_slot().await?;
        self.record_observed_slot(slot).await;
        Ok(slot)
    }

    async fn get_cached_slot(&self) -> MagicBlockRpcClientResult<Slot> {
        let mut cached = self.cache.slot.lock().await;
        if let Some(slot) = Self::fresh_cached_slot(&cached) {
            return Ok(slot);
        }

        let slot = self.fetch_slot().await?;
        Self::cache_slot(&mut cached, slot);
        drop(cached);

        self.update_chain_slot(slot);

        Ok(slot)
    }

    async fn fetch_slot(&self) -> MagicBlockRpcClientResult<Slot> {
        self.client
            .get_slot()
            .await
            .map_err(|e| MagicBlockRpcClientError::GetSlot(Box::new(e)))
    }

    pub async fn invalidate_cached_blockhash(&self) {
        let mut cached = self.cache.blockhash.lock().await;
        cached.latest = None;
    }

    fn fresh_cached_blockhash(cached: &BlockhashCache) -> Option<(Hash, u64)> {
        cached
            .latest
            .as_ref()
            .filter(|value| value.fetched_at.elapsed() < BLOCKHASH_CACHE_TTL)
            .map(|value| {
                trace!(
                    context_slot = value.context_slot,
                    last_valid_block_height = value.last_valid_block_height,
                    "Using cached latest blockhash"
                );
                (value.blockhash, value.last_valid_block_height)
            })
    }

    fn cache_blockhash(cached: &mut BlockhashCache, blockhash: CachedBlockhash) {
        cached.latest = Some(blockhash);
        cached.recent.insert(blockhash.blockhash, blockhash);
        cached
            .recent
            .retain(|_, value| value.fetched_at.elapsed() < DEFAULT_MAX_TIME_TO_PROCESSED);
    }

    /// Best effort. Never delay a signed transaction behind a blockhash refresh.
    pub fn cached_last_valid_block_height(&self, blockhash: &Hash) -> Option<u64> {
        let cached = self.cache.blockhash.try_lock().ok()?;
        cached.recent.get(blockhash).map(|entry| entry.last_valid_block_height)
    }

    async fn cached_blockhash_metadata(&self, blockhash: &Hash) -> Option<CachedBlockhash> {
        let cached = self.cache.blockhash.lock().await;
        cached.recent.get(blockhash).copied()
    }

    fn fresh_cached_slot(cached: &Option<CachedSlot>) -> Option<Slot> {
        cached
            .as_ref()
            .filter(|value| value.fetched_at.elapsed() < SLOT_CACHE_TTL)
            .map(|value| value.slot)
    }

    async fn record_observed_slot(&self, slot: Slot) {
        self.update_chain_slot(slot);
        let mut cached = self.cache.slot.lock().await;
        Self::cache_slot(&mut cached, slot);
    }

    fn cache_slot(cached: &mut Option<CachedSlot>, slot: Slot) {
        if cached.as_ref().is_none_or(|value| slot >= value.slot) {
            *cached = Some(CachedSlot { slot, fetched_at: Instant::now() });
        }
    }

    fn observed_chain_slot(&self) -> Option<Slot> {
        self.chain_slot
            .as_ref()
            .map(|slot| slot.load(Ordering::Relaxed))
            .filter(|slot| *slot > 0)
    }

    fn update_chain_slot(&self, slot: Slot) {
        if let Some(chain_slot) = &self.chain_slot {
            chain_slot.fetch_max(slot, Ordering::Relaxed);
        }
    }

    pub async fn get_account(&self, pubkey: &Pubkey) -> MagicBlockRpcClientResult<Option<Account>> {
        let err = match self.client.get_account(pubkey).await {
            Ok(acc) => return Ok(Some(acc)),
            Err(err) => match err.kind() {
                RpcClientErrorKind::RpcError(rpc_err) => {
                    if let RpcError::ForUser(msg) = rpc_err
                        && msg.starts_with("AccountNotFound")
                    {
                        return Ok(None);
                    }
                    err
                }
                _ => err,
            },
        };
        Err(MagicBlockRpcClientError::RpcClientError(Box::new(err)))
    }
    pub async fn get_multiple_accounts(
        &self,
        pubkeys: &[Pubkey],
        max_per_fetch: Option<usize>,
    ) -> MagicBlockRpcClientResult<Vec<Option<Account>>> {
        self.get_multiple_accounts_with_commitment(pubkeys, self.commitment(), max_per_fetch)
            .await
    }

    pub async fn get_multiple_accounts_with_commitment(
        &self,
        pubkeys: &[Pubkey],
        commitment: CommitmentConfig,
        max_per_fetch: Option<usize>,
    ) -> MagicBlockRpcClientResult<Vec<Option<Account>>> {
        self.get_multiple_accounts_with_config(
            pubkeys,
            RpcAccountInfoConfig {
                encoding: Some(UiAccountEncoding::Base64Zstd),
                commitment: Some(commitment),
                data_slice: None,
                min_context_slot: None,
            },
            max_per_fetch,
        )
        .await
    }

    pub async fn get_multiple_accounts_with_config(
        &self,
        pubkeys: &[Pubkey],
        config: RpcAccountInfoConfig,
        max_per_fetch: Option<usize>,
    ) -> MagicBlockRpcClientResult<Vec<Option<Account>>> {
        let max_per_fetch = max_per_fetch.unwrap_or(MAX_MULTIPLE_ACCOUNTS);
        let futs = pubkeys.chunks(max_per_fetch).map(|pubkey_chunk| {
            let config = config.clone();
            async move {
                let accounts = self
                    .client
                    .get_multiple_ui_accounts_with_config(pubkey_chunk, config)
                    .await?
                    .value;
                // Validate before flattening so a short batch cannot shift the next batch's keys.
                if accounts.len() != pubkey_chunk.len() {
                    return Err(RpcError::RpcRequestError(format!(
                        "getMultipleAccounts returned {} entries for {} keys",
                        accounts.len(),
                        pubkey_chunk.len()
                    ))
                    .into());
                }
                accounts
                    .into_iter()
                    .map(|account| match account {
                        None => Ok(None),
                        Some(ui) => ui.to_account().map(Some).ok_or_else(|| {
                            RpcError::RpcRequestError("Invalid getMultipleAccounts entry".into())
                                .into()
                        }),
                    })
                    .collect::<Result<Vec<_>, RpcClientError>>()
            }
        });
        Ok(try_join_all(futs).await?.into_iter().flatten().collect())
    }

    pub async fn get_lookup_table_meta(
        &self,
        pubkey: &Pubkey,
    ) -> MagicBlockRpcClientResult<Option<LookupTableMeta>> {
        let acc = self.get_account(pubkey).await?;
        let Some(acc) = acc else { return Ok(None) };

        let table = AddressLookupTable::deserialize(&acc.data)
            .map_err(MagicBlockRpcClientError::LookupTableDeserialize)?;
        Ok(Some(table.meta))
    }

    pub async fn get_lookup_table_addresses(
        &self,
        pubkey: &Pubkey,
    ) -> MagicBlockRpcClientResult<Option<Vec<Pubkey>>> {
        let acc = self.get_account(pubkey).await?;
        let Some(acc) = acc else { return Ok(None) };

        let table = AddressLookupTable::deserialize(&acc.data)
            .map_err(MagicBlockRpcClientError::LookupTableDeserialize)?;
        Ok(Some(table.addresses.to_vec()))
    }

    pub async fn request_airdrop(
        &self,
        pubkey: &Pubkey,
        lamports: u64,
    ) -> MagicBlockRpcClientResult<Signature> {
        self.client
            .request_airdrop(pubkey, lamports)
            .await
            .map_err(|e| MagicBlockRpcClientError::RpcClientError(Box::new(e)))
    }

    pub fn commitment(&self) -> CommitmentConfig {
        self.client.commitment()
    }

    pub fn commitment_level(&self) -> CommitmentLevel {
        self.commitment().commitment
    }

    pub async fn wait_for_next_slot(&self) -> MagicBlockRpcClientResult<Slot> {
        let slot = if let Some(slot) = self.observed_chain_slot() {
            slot
        } else {
            self.get_cached_slot().await?
        };
        self.wait_for_higher_slot(slot).await
    }

    pub async fn wait_for_higher_slot(&self, slot: Slot) -> MagicBlockRpcClientResult<Slot> {
        let higher_slot = loop {
            let next_slot = if let Some(next_slot) = self.observed_chain_slot() {
                next_slot
            } else {
                self.get_cached_slot().await?
            };
            if next_slot > slot {
                break next_slot;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        Ok(higher_slot)
    }

    /// Sends a transaction skipping preflight checks and then attempts to confirm
    /// it if so configured
    /// To confirm a transaction it uses the `client.commitment()` when waiting
    /// for a signature status.
    ///
    /// Does not support:
    /// - durable nonce transactions
    pub async fn send_transaction(
        &self,
        tx: &impl SerializableTransaction,
        config: &MagicBlockSendTransactionConfig,
    ) -> MagicBlockRpcClientResult<MagicBlockSendTransactionOutcome> {
        let sig = self
            .client
            .send_transaction_with_config(tx, SEND_TRANSACTION_CONFIG)
            .await
            .map_err(|e| MagicBlockRpcClientError::SendTransaction(Box::new(e)))?;

        // An RPC node may forward a transaction to the upcoming leaders only once, so
        // a transaction can be lost if those slots are skipped. After acceptance,
        // resend the same signed bytes within the configured confirmation window.
        // Some callers handle a failed initial send by signing a new transaction.
        let timeout = config.total_timeout();
        let outcome = self.await_outcome(sig, tx, config);
        tokio::pin!(outcome);
        let rebroadcast = async {
            loop {
                tokio::time::sleep(REBROADCAST_INTERVAL).await;
                let _ = self.client.send_transaction_with_config(tx, SEND_TRANSACTION_CONFIG).await;
            }
        };
        tokio::select! {
            biased;
            result = &mut outcome => result,
            // Stop resending while the confirmer finishes reporting its result.
            () = tokio::time::sleep(timeout) => outcome.await,
            () = rebroadcast => unreachable!("rebroadcast only ends when dropped"),
        }
    }

    async fn await_outcome(
        &self,
        sig: Signature,
        tx: &impl SerializableTransaction,
        config: &MagicBlockSendTransactionConfig,
    ) -> MagicBlockRpcClientResult<MagicBlockSendTransactionOutcome> {
        if matches!(
            config,
            MagicBlockSendTransactionConfig::ConfirmUntilBlockhashExpires
        ) {
            let commitment = self.commitment();
            let status = self
                .confirmer
                .wait_for_status(
                    &sig,
                    commitment,
                    signature_confirmer::StatusDeadline::Blockhash {
                        hash: *tx.get_recent_blockhash(),
                        until: tokio::time::Instant::now() + config.total_timeout(),
                    },
                    Duration::from_millis(400),
                )
                .await
                .ok_or(
                    MagicBlockRpcClientError::CannotConfirmTransactionSignatureStatus(
                        sig,
                        commitment.commitment,
                    ),
                )?;
            return Ok(MagicBlockSendTransactionOutcome {
                signature: sig,
                processed_err: None,
                confirmed_err: status.err(),
            });
        }
        let MagicBlockSendTransactionConfig::SendAndConfirm {
            wait_for_processed_level,
            check_for_processed_interval,
            wait_for_blockhash_to_become_valid,
            wait_for_commitment_level,
            check_for_commitment_interval,
        } = config
        else {
            return Ok(MagicBlockSendTransactionOutcome {
                signature: sig,
                processed_err: None,
                confirmed_err: None,
            });
        };

        // 1. Wait for processed status
        let processed_status = if let Some(wait_for_processed_level) = wait_for_processed_level {
            let processed_status = self
                .wait_for_processed_status(
                    &sig,
                    tx.get_recent_blockhash(),
                    wait_for_processed_level,
                    check_for_processed_interval,
                    wait_for_blockhash_to_become_valid,
                )
                .await?;

            if let Err(err) = processed_status {
                return Err(MagicBlockRpcClientError::SentTransactionError(err, sig));
            }

            Some(processed_status)
        } else {
            None
        };

        // 2. Wait for confirmed status if configured
        let confirmed_status = if let Some(wait_for_commitment_level) = wait_for_commitment_level {
            Some(
                self.wait_for_confirmed_status(
                    &sig,
                    wait_for_commitment_level,
                    check_for_commitment_interval,
                )
                .await?,
            )
        } else {
            None
        };

        Ok(MagicBlockSendTransactionOutcome {
            signature: sig,
            processed_err: processed_status.and_then(|status| status.err()),
            confirmed_err: confirmed_status.and_then(|status| status.err()),
        })
    }

    /// Waits for a transaction to reach processed status
    #[instrument(
        skip(self),
        fields(
            signature = %signature,
            blockhash = %recent_blockhash,
            timeout_ms = timeout.as_millis() as u64,
        )
    )]
    pub async fn wait_for_processed_status(
        &self,
        signature: &Signature,
        recent_blockhash: &Hash,
        timeout: &Duration,
        check_interval: &Option<Duration>,
        _blockhash_valid_timeout: &Option<Duration>,
    ) -> MagicBlockRpcClientResult<TransactionResult<()>> {
        let check_interval = check_interval.unwrap_or_else(|| Duration::from_millis(200));
        if let Some(status) = Box::pin(self.confirmer.wait_for_status(
            signature,
            CommitmentConfig::processed(),
            *timeout,
            check_interval,
        ))
        .await
        {
            return Ok(status);
        }

        let blockhash_message = match (
            self.cached_blockhash_metadata(recent_blockhash).await,
            self.observed_chain_slot(),
        ) {
            (Some(blockhash), Some(slot)) if slot <= blockhash.last_valid_block_height => {
                "timed out while blockhash was still within observed slot window"
            }
            (Some(_), Some(_)) => "timed out waiting for processed signature status",
            _ => "timed out waiting for processed signature status",
        };

        Err(
            MagicBlockRpcClientError::CannotGetTransactionSignatureStatus(
                *signature,
                blockhash_message.to_string(),
            ),
        )
    }

    /// Waits for a transaction to reach confirmed status
    pub async fn wait_for_confirmed_status(
        &self,
        signature: &Signature,
        timeout: &Duration,
        check_interval: &Option<Duration>,
    ) -> MagicBlockRpcClientResult<TransactionResult<()>> {
        let check_interval = check_interval.unwrap_or_else(|| Duration::from_millis(200));

        if let Some(status) = Box::pin(self.confirmer.wait_for_status(
            signature,
            self.client.commitment(),
            *timeout,
            check_interval,
        ))
        .await
        {
            return Ok(status);
        }

        Err(
            MagicBlockRpcClientError::CannotConfirmTransactionSignatureStatus(
                *signature,
                self.client.commitment().commitment,
            ),
        )
    }

    pub async fn get_transaction(
        &self,
        signature: &Signature,
        config: Option<RpcTransactionConfig>,
    ) -> MagicBlockRpcClientResult<EncodedConfirmedTransactionWithStatusMeta> {
        self.request_transaction(signature, config).await
    }

    async fn request_transaction<T: DeserializeOwned>(
        &self,
        signature: &Signature,
        config: Option<RpcTransactionConfig>,
    ) -> MagicBlockRpcClientResult<T> {
        let config = config.unwrap_or_else(|| RpcTransactionConfig {
            commitment: Some(self.commitment()),
            ..Default::default()
        });
        Ok(self
            .client
            .send(
                RpcRequest::GetTransaction,
                json!([signature.to_string(), config]),
            )
            .await?)
    }

    pub fn get_logs_from_transaction(
        tx: &EncodedConfirmedTransactionWithStatusMeta,
    ) -> Option<Vec<String>> {
        tx.transaction.meta.as_ref()?.log_messages.clone().into()
    }

    pub async fn get_transaction_logs(
        &self,
        signature: &Signature,
        config: Option<RpcTransactionConfig>,
    ) -> MagicBlockRpcClientResult<Option<Vec<String>>> {
        let tx = self.get_transaction(signature, config).await?;
        Ok(Self::get_logs_from_transaction(&tx))
    }

    pub fn get_cus_from_transaction(tx: &EncodedConfirmedTransactionWithStatusMeta) -> Option<u64> {
        tx.transaction.meta.as_ref()?.compute_units_consumed.clone().into()
    }

    /// Returns no CU data if the transaction or its CU metadata is unavailable.
    pub async fn get_transaction_cus(
        &self,
        signature: &Signature,
        config: Option<RpcTransactionConfig>,
    ) -> MagicBlockRpcClientResult<Option<u64>> {
        let tx: Option<_> = self.request_transaction(signature, config).await?;
        Ok(tx.as_ref().and_then(Self::get_cus_from_transaction))
    }

    pub fn get_inner(&self) -> &Arc<RpcClient> {
        &self.client
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use async_trait::async_trait;
    use futures_util::{SinkExt, StreamExt};
    use solana_rpc_client::{
        rpc_client::RpcClientConfig,
        rpc_sender::{RpcSender, RpcTransportStats},
    };
    use solana_rpc_client_api::client_error::Result as RpcResult;
    use solana_transaction::Transaction;
    use tokio::{net::TcpListener, time::timeout};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    use super::*;

    #[test]
    fn distinguishes_temporary_submission_failures_from_base_rejections() {
        for (error, transient) in [
            (TransactionError::BlockhashNotFound, true),
            (TransactionError::AccountInUse, true),
            (TransactionError::SignatureFailure, false),
            (TransactionError::AccountNotFound, false),
            (TransactionError::MaxLoadedAccountsDataSizeExceeded, false),
        ] {
            let client = RpcClientError::from(RpcClientErrorKind::TransactionError(error.clone()));
            let send = MagicBlockRpcClientError::SendTransaction(Box::new(client));
            assert_eq!(send.is_transient(), transient, "{send:?}");
            let sent = MagicBlockRpcClientError::SentTransactionError(error, Signature::default());
            assert!(!sent.is_transient(), "{sent:?}");
        }
    }

    /// Answers each submission after `hold`; the transaction lands on submission `lands_on`.
    struct CountingRpc {
        sends: Arc<AtomicUsize>,
        hold: Duration,
        lands_on: usize,
    }

    #[async_trait]
    impl RpcSender for CountingRpc {
        async fn send(&self, request: RpcRequest, _: json::Value) -> RpcResult<json::Value> {
            if request == RpcRequest::IsBlockhashValid {
                return Ok(json!({ "context": { "slot": 1 }, "value": true }));
            }
            if request == RpcRequest::SendTransaction {
                self.sends.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(self.hold).await;
                return Ok(json!(Signature::default().to_string()));
            }
            let landed = (self.sends.load(Ordering::Relaxed) >= self.lands_on).then(|| {
                json!({ "slot": 1, "confirmations": null, "err": null, "status": { "Ok": null } })
            });
            Ok(json!({ "context": { "slot": 1 }, "value": [landed] }))
        }

        fn get_transport_stats(&self) -> RpcTransportStats {
            RpcTransportStats::default()
        }

        fn url(&self) -> String {
            "counting".to_string()
        }
    }

    fn counting_client(
        hold: Duration,
        lands_on: usize,
        websocket_url: Option<String>,
    ) -> (MagicblockRpcClient, Transaction, Arc<AtomicUsize>) {
        let sends = Arc::new(AtomicUsize::new(0));
        let sender = CountingRpc {
            sends: sends.clone(),
            hold,
            lands_on,
        };
        let rpc = RpcClient::new_sender(sender, RpcClientConfig::default());
        let tx = Transaction {
            signatures: vec![Signature::default()],
            ..Transaction::default()
        };

        (
            MagicblockRpcClient::new_with_websocket(Arc::new(rpc), websocket_url),
            tx,
            sends,
        )
    }

    /// Sends one transaction to confirmation and returns how often it was submitted.
    async fn submissions(hold: Duration, lands_on: usize) -> usize {
        let (client, tx, sends) = counting_client(hold, lands_on, None);
        client
            .send_transaction(&tx, &MagicBlockSendTransactionConfig::ensure_committed())
            .await
            .unwrap();

        sends.load(Ordering::Relaxed)
    }

    #[tokio::test(start_paused = true)]
    async fn resends_until_the_transaction_lands() {
        // The 27th submission lands after 52 seconds with the same valid blockhash.
        assert_eq!(submissions(Duration::ZERO, 27).await, 27);
    }

    #[tokio::test(start_paused = true)]
    async fn returns_unconfirmed_when_rpc_keeps_reporting_a_valid_blockhash() {
        let (client, tx, sends) = counting_client(Duration::ZERO, usize::MAX, None);
        let config = MagicBlockSendTransactionConfig::ensure_committed();
        let limit = 2 * DEFAULT_MAX_TIME_TO_PROCESSED;
        let start = tokio::time::Instant::now();
        let err = timeout(
            limit + Duration::from_secs(1),
            client.send_transaction(&tx, &config),
        )
        .await
        .expect("confirmation must finish even when the RPC never reports expiry")
        .unwrap_err();
        assert!(err.is_transient());
        assert!(utils::decide_rpc_error_flow(&err).is_break());
        assert!(matches!(
            err,
            MagicBlockRpcClientError::CannotConfirmTransactionSignatureStatus(sig, _)
                if sig == tx.signatures[0]
        ));
        assert!(start.elapsed() >= limit);
        let submissions = sends.load(Ordering::Relaxed);
        assert!(submissions > 1);
        tokio::time::sleep(REBROADCAST_INTERVAL).await;
        assert_eq!(sends.load(Ordering::Relaxed), submissions);
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_resend_while_the_first_send_is_in_flight() {
        assert_eq!(submissions(Duration::from_secs(10), 1).await, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn stops_resending_at_the_deadline_while_the_outcome_is_pending() {
        let (client, tx, sends) = counting_client(Duration::ZERO, usize::MAX, None);
        let config = MagicBlockSendTransactionConfig::SendAndConfirm {
            wait_for_processed_level: Some(Duration::from_secs(3)),
            check_for_processed_interval: None,
            wait_for_commitment_level: None,
            check_for_commitment_interval: None,
            wait_for_blockhash_to_become_valid: None,
        };
        // After the processed timeout, the client reads this cache to report the error.
        let cache = client.cache.clone();
        let guard = cache.blockhash.lock().await;
        let send = tokio::spawn(async move { client.send_transaction(&tx, &config).await });

        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert_eq!(sends.load(Ordering::Relaxed), 2);
        tokio::time::sleep(3 * REBROADCAST_INTERVAL).await;
        assert_eq!(sends.load(Ordering::Relaxed), 2);
        assert!(!send.is_finished());

        drop(guard);
        assert!(matches!(
            send.await.unwrap(),
            Err(MagicBlockRpcClientError::CannotGetTransactionSignatureStatus(sig, _))
                if sig == Signature::default()
        ));
    }

    #[tokio::test]
    async fn returns_websocket_confirmation_without_an_unsubscribe_ack() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (client, tx, sends) = counting_client(Duration::ZERO, usize::MAX, Some(url));
        let config = MagicBlockSendTransactionConfig::ensure_committed();

        let confirm = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let message = socket.next().await.unwrap().unwrap();
            let request: json::Value = json::from_str(message.to_text().unwrap()).unwrap();
            assert_eq!(request["method"], "signatureSubscribe");
            let subscribed = json!({"jsonrpc": "2.0", "id": request["id"], "result": 1});
            let notification = json!({
                "jsonrpc": "2.0",
                "method": "signatureNotification",
                "params": {
                    "subscription": 1,
                    "result": {"context": {"slot": 1}, "value": {"err": null}}
                }
            });
            for response in [subscribed, notification] {
                socket.send(Message::text(response.to_string())).await.unwrap();
            }
            socket // Keep the connection open without acknowledging the unsubscribe.
        };
        let (outcome, mut socket) = timeout(REBROADCAST_INTERVAL, async {
            tokio::join!(client.send_transaction(&tx, &config), confirm)
        })
        .await
        .expect("confirmation should return before the first resend");
        assert_eq!(outcome.unwrap().into_signature(), Signature::default());

        let message = timeout(REBROADCAST_INTERVAL, socket.next()).await.unwrap().unwrap().unwrap();
        let request: json::Value = json::from_str(message.to_text().unwrap()).unwrap();
        assert_eq!(request["method"], "signatureUnsubscribe");
        tokio::time::pause();
        tokio::time::sleep(2 * REBROADCAST_INTERVAL).await;
        assert_eq!(sends.load(Ordering::Relaxed), 1);
    }
}
