use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use ::config::config::GrpcConfig;
pub(crate) use chain_pubsub_client::{
    ChainPubsubClient, ChainPubsubClientImpl, ReconnectableClient, SubscriptionGap,
};
pub(crate) use chain_rpc_client::{ChainRpcClient, ChainRpcClientImpl};
use config::RemoteAccountProviderConfig;
pub(crate) use errors::{RemoteAccountProviderError, RemoteAccountProviderResult};
use futures_util::future::{join_all, try_join_all};
use parking_lot::Mutex;
pub(crate) use remote_account::RemoteAccount;
pub use remote_account::RemoteAccountUpdateSource;
use solana_account::{Account, AccountBuilder, AccountMode};
use solana_account_decoder_client_types::{UiAccountEncoding, UiDataSliceConfig};
use solana_commitment_config::CommitmentConfig;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::{
    client_error::ErrorKind,
    config::{RpcAccountInfoConfig, RpcProgramAccountsConfig},
    custom_error::JSON_RPC_SERVER_ERROR_MIN_CONTEXT_SLOT_NOT_REACHED,
    request::RpcError,
};
use solana_sdk_ids::sysvar::clock;
pub use subscribed_accounts::SubscribedAccounts;
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot},
    task, time,
};
use tracing::*;

pub mod chain_slot;
use chain_slot::ChainSlot;
pub(crate) mod chain_laser_actor;
pub mod chain_laser_client;
pub mod chain_pubsub_actor;
pub mod chain_pubsub_client;
pub mod chain_rpc_client;
pub mod chain_updates_client;
pub mod config;
pub mod endpoint;
pub mod errors;
pub mod program_account;
pub mod pubsub_common;
pub mod pubsub_connection;
pub mod pubsub_connection_pool;
mod remote_account;
mod subscribed_accounts;
pub(crate) mod subscription_reconciler;

#[cfg(test)]
mod tests;

use ::metrics::{
    metrics,
    metrics::{
        AccountFetchContext, AccountFetchReason, ChainlinkCompanionFetchKind,
        ChainlinkCompanionFetchOutcome, ChainlinkEmptyPlaceholderStage, ChainlinkPendingFetchLayer,
        ChainlinkPendingFetchOutcome, Outcome, SubscriptionCleanupOutcome,
        SubscriptionCleanupSource, SubscriptionReasonLabel, SubscriptionRegistrationOrigin,
        SubscriptionRegistrationOutcome, SubscriptionReleaseOutcome,
        dec_chainlink_pending_fetch_waiters_gauge, inc_account_fetches_failed,
        inc_account_fetches_found_with_context, inc_account_fetches_not_found_with_context,
        inc_account_fetches_success, inc_chainlink_empty_placeholder_accounts_total_with_context,
        inc_chainlink_pending_fetch_accounts_with_context,
        inc_chainlink_pending_fetch_waiters_gauge,
        inc_chainlink_pending_fetch_waiters_with_context,
        inc_chainlink_subscription_cleanup_accounts,
        inc_chainlink_subscription_registration_accounts,
        inc_chainlink_subscription_release_accounts, observe_chainlink_companion_fetch_attempts,
        observe_chainlink_companion_fetch_duration_seconds,
        observe_chainlink_pending_fetch_owner_duration_seconds_with_context,
        set_monitored_accounts_count,
    },
};
pub use endpoint::{Endpoint, Endpoints};

use crate::{
    remote_account_provider::{
        chain_updates_client::ChainUpdatesClient,
        pubsub_common::{SubscriptionSource, SubscriptionUpdate},
    },
    submux::SubMuxClient,
};

const ACTIVE_SUBSCRIPTIONS_UPDATE_INTERVAL_MS: u64 = 60_000;
const UNDELEGATION_TRACKING_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
pub(crate) const DEFAULT_SUBSCRIPTION_RETRIES: usize = 5;
pub(crate) type ProdRemoteAccountProvider =
    RemoteAccountProvider<ChainRpcClientImpl, SubMuxClient<ChainUpdatesClient>>;

type SubscriptionKeyLocks = Arc<AsyncMutex<HashMap<Pubkey, Weak<AsyncMutex<()>>>>>;

pub(crate) async fn subscription_key_lock_from_map(
    subscription_key_locks: &SubscriptionKeyLocks,
    pubkey: &Pubkey,
) -> Arc<AsyncMutex<()>> {
    let mut locks = subscription_key_locks.lock().await;
    locks.retain(|_, lock| lock.strong_count() > 0);

    if let Some(lock) = locks.get(pubkey).and_then(Weak::upgrade) {
        return lock;
    }

    let lock = Arc::new(AsyncMutex::new(()));
    locks.insert(*pubkey, Arc::downgrade(&lock));
    lock
}

pub(crate) async fn subscription_key_owned_guard_from_map(
    subscription_key_locks: &SubscriptionKeyLocks,
    pubkey: Pubkey,
) -> tokio::sync::OwnedMutexGuard<()> {
    // The reconciler uses this to serialize repair work with normal
    // acquire/release/unsubscribe transitions for the same pubkey. Creating the
    // lock when it is missing is intentional: if reconciliation only looked up
    // existing locks, a new same-pubkey transition could start immediately after
    // the lookup and race the repair. Reconciliation only calls this for drifted
    // pubkeys it is about to repair, not for every subscribed account.
    let lock = subscription_key_lock_from_map(subscription_key_locks, &pubkey).await;
    lock.lock_owned().await
}

/// Holds the per-pubkey subscription boundary across account reconciliation.
pub(crate) struct SubscriptionGuard<'a, T: ChainRpcClient, U: ChainPubsubClient> {
    provider: &'a RemoteAccountProvider<T, U>,
    pubkey: Pubkey,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl<T: ChainRpcClient, U: ChainPubsubClient> SubscriptionGuard<'_, T, U> {
    /// Returns whether a subscription was acquired before this eviction began.
    pub(crate) fn is_watching(&self) -> bool {
        self.provider.is_watching(&self.pubkey)
    }

    /// Removes the subscription while retaining the per-pubkey boundary.
    pub(crate) async fn unsubscribe(&self) -> RemoteAccountProviderResult<()> {
        self.provider.unsubscribe_locked(&self.pubkey).await
    }

    /// Hands the watch off to the newly cached image without resubscribing.
    pub(crate) async fn complete_undelegation(&self, watch: u64) {
        if let Some(ownership) =
            self.provider.subscription_ownership.lock().await.get_mut(&self.pubkey)
            && ownership.undelegation_watch() == Some(watch)
        {
            // A fetch's temporary direct references cannot release the LRU's
            // ownership, and repeated handoffs do not accumulate references.
            ownership.cached_direct = true;
            ownership.release_all(SubscriptionReason::UndelegationTracking);
            // An RPC snapshot does not prove uninterrupted stream coverage.
            // A queued gap must still invalidate the cached image.
            ownership.recovered_at = None;
        }
    }

    /// A completed redelegation is authoritative locally and does not need the cache watch.
    pub(crate) async fn complete_redelegation(&self, watch: u64) {
        self.provider
            .forget_ownership_locked(&self.pubkey, |owner| {
                if owner.undelegation_watch() == Some(watch) {
                    owner.release_all(SubscriptionReason::DirectAccount);
                    owner.release_all(SubscriptionReason::UndelegationTracking);
                }
            })
            .await;
    }
}

type ChainUpdatesPubsub = (Arc<ChainUpdatesClient>, mpsc::Receiver<()>);

#[allow(clippy::too_many_arguments)]
async fn connect_pubsub_client(
    ep: Endpoint,
    commitment: CommitmentConfig,
    rpc_client: ChainRpcClientImpl,
    chain_slot: Arc<AtomicU64>,
    resubscription_delay: Duration,
    ws_subs_per_connection: Option<usize>,
    grpc_cfg: GrpcConfig,
) -> (String, RemoteAccountProviderResult<ChainUpdatesPubsub>) {
    let ep_label = ep.label().to_string();
    let (abort_tx, abort_rx) = mpsc::channel(1);
    let client = ChainUpdatesClient::try_new_from_endpoint(
        &ep,
        commitment,
        abort_tx,
        chain_slot,
        resubscription_delay,
        ws_subs_per_connection,
        rpc_client,
        &grpc_cfg,
    )
    .await;
    (ep_label, client.map(|c| (Arc::new(c), abort_rx)))
}

fn collect_connected_pubsubs(
    results: Vec<(String, RemoteAccountProviderResult<ChainUpdatesPubsub>)>,
) -> Vec<ChainUpdatesPubsub> {
    results
        .into_iter()
        .filter_map(|(label, result)| match result {
            Ok(client) => Some(client),
            Err(err) => {
                warn!(
                    endpoint = %label,
                    error = %err,
                    "Skipping pubsub client that failed to connect"
                );
                None
            }
        })
        .collect()
}

async fn reconcile_active_subscriptions_once<PubsubClient: ChainPubsubClient>(
    subscribed_accounts: &SubscribedAccounts,
    pubsub_client: &PubsubClient,
    internally_managed: &[Pubkey],
    stale_account_tx: &mpsc::Sender<Pubkey>,
    subscription_key_locks: &SubscriptionKeyLocks,
    subscription_ownership: &SubscriptionOwnershipMap,
) -> usize {
    subscription_reconciler::reconcile_subscriptions(
        subscribed_accounts,
        pubsub_client,
        internally_managed,
        stale_account_tx,
        Some(subscription_key_locks),
        Some(subscription_ownership),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
fn spawn_deferred_pubsub_clients(
    endpoints: Vec<Endpoint>,
    commitment: CommitmentConfig,
    rpc_client: ChainRpcClientImpl,
    chain_slot: Arc<AtomicU64>,
    resubscription_delay: Duration,
    ws_subs_per_connection: Option<usize>,
    grpc_cfg: GrpcConfig,
    submux: SubMuxClient<ChainUpdatesClient>,
    subscribed_accounts: Arc<SubscribedAccounts>,
) {
    // Deferred clients are the fallback update sources; retry connect/attach
    // with capped backoff instead of dropping them permanently on failure.
    const INITIAL_ATTACH_RETRY_DELAY: Duration = Duration::from_secs(1);
    const MAX_ATTACH_RETRY_DELAY: Duration = Duration::from_secs(300);
    for ep in endpoints {
        let rpc_client = rpc_client.clone();
        let chain_slot = chain_slot.clone();
        let grpc_cfg = grpc_cfg.clone();
        let submux = submux.clone();
        let subscribed_accounts = subscribed_accounts.clone();
        // Stop retrying when the owning mux shuts down so an unavailable
        // endpoint doesn't leak this task past the provider's lifetime
        let shutdown = submux.shutdown_token();
        tokio::spawn(async move {
            let mut retry_delay = INITIAL_ATTACH_RETRY_DELAY;
            loop {
                let connect = connect_pubsub_client(
                    ep.clone(),
                    commitment,
                    rpc_client.clone(),
                    chain_slot.clone(),
                    resubscription_delay,
                    ws_subs_per_connection,
                    grpc_cfg.clone(),
                );
                let (label, result) = tokio::select! {
                    _ = shutdown.cancelled() => return,
                    connected = connect => connected,
                };
                match result {
                    Ok((client, abort_rx)) => {
                        // Attach without the subscription transition lock:
                        // a paced resub of a large set can take minutes and
                        // would starve foreground transitions. The reconnect
                        // path already resubscribes lock-free.
                        let attach = submux.add_client(
                            client.clone(),
                            abort_rx,
                            subscribed_accounts.clone(),
                        );
                        let add_result = tokio::select! {
                            _ = shutdown.cancelled() => {
                                // Stop the partial client's subscription
                                // work; the mux is gone anyway
                                let _ = client.shutdown().await;
                                return;
                            }
                            res = attach => res,
                        };
                        match add_result {
                            Ok(()) => {
                                debug!(
                                    endpoint = %label,
                                    "Attached deferred pubsub client"
                                );
                                return;
                            }
                            Err(err) => {
                                warn!(
                                    endpoint = %label,
                                    error = %err,
                                    retry_in = ?retry_delay,
                                    "Deferred pubsub client failed to attach"
                                );
                                // Shut down so partially established
                                // subscriptions don't leak listener tasks
                                // before retrying with a fresh client
                                if let Err(err) = client.shutdown().await {
                                    debug!(
                                        endpoint = %label,
                                        error = %err,
                                        "Failed to shut down partially \
                                         attached pubsub client"
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => warn!(
                        endpoint = %label,
                        error = %err,
                        retry_in = ?retry_delay,
                        "Deferred pubsub client failed to connect"
                    ),
                }
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = time::sleep(retry_delay) => {}
                }
                retry_delay = (retry_delay * 2).min(MAX_ATTACH_RETRY_DELAY);
            }
        });
    }
}

// Maps pubkey -> (fetch_start_slot, requests_waiting)
type FetchResult = Result<RemoteAccount, RemoteAccountProviderError>;
type FetchingAccountGeneration = u64;

struct FetchingAccountState {
    generation: FetchingAccountGeneration,
    fetch_start_slot: u64,
    fetch_context: AccountFetchContext,
    owner_started_at: Instant,
    waiters: Vec<oneshot::Sender<FetchResult>>,
}

type FetchingAccounts = Mutex<HashMap<Pubkey, FetchingAccountState>>;

struct PendingFetchWaiterGaugeGuard {
    layer: ChainlinkPendingFetchLayer,
    active: bool,
}

impl PendingFetchWaiterGaugeGuard {
    fn active(layer: ChainlinkPendingFetchLayer) -> Self {
        Self { layer, active: true }
    }

    fn inactive(layer: ChainlinkPendingFetchLayer) -> Self {
        Self { layer, active: false }
    }

    fn finish(&mut self) {
        if self.active {
            dec_chainlink_pending_fetch_waiters_gauge(self.layer);
            self.active = false;
        }
    }
}

impl Drop for PendingFetchWaiterGaugeGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

struct ClaimedSubscriptionSetupGuard {
    fetching_accounts: Arc<FetchingAccounts>,
    claimed_pubkeys: Vec<Pubkey>,
    claimed_generations: HashMap<Pubkey, FetchingAccountGeneration>,
    cancellation_error_text: Option<String>,
}

impl ClaimedSubscriptionSetupGuard {
    fn new(
        fetching_accounts: Arc<FetchingAccounts>,
        claimed_pubkeys: Vec<Pubkey>,
        claimed_generations: HashMap<Pubkey, FetchingAccountGeneration>,
    ) -> Self {
        Self {
            fetching_accounts,
            claimed_pubkeys,
            claimed_generations,
            cancellation_error_text: Some("account subscription setup cancelled".to_string()),
        }
    }

    fn cleanup_with_error(&mut self, waiter_error_text: String) {
        {
            let mut fetching = self.fetching_accounts.lock();
            for pubkey in &self.claimed_pubkeys {
                let Some(generation) = self.claimed_generations.get(pubkey).copied() else {
                    continue;
                };
                if let Some(state) =
                    remove_fetching_account_if_generation_matches(&mut fetching, pubkey, generation)
                {
                    observe_chainlink_pending_fetch_owner_duration_seconds_with_context(
                        state.fetch_context,
                        ChainlinkPendingFetchLayer::RemoteAccountProvider,
                        ChainlinkPendingFetchOutcome::OwnerFailed,
                        state.owner_started_at.elapsed().as_secs_f64(),
                    );
                    for sender in state.waiters {
                        let _ = sender.send(Err(
                            RemoteAccountProviderError::AccountSubscriptionsTaskFailed(
                                waiter_error_text.clone(),
                            ),
                        ));
                    }
                }
            }
        }
        self.disarm();
    }

    fn disarm(&mut self) {
        self.claimed_pubkeys.clear();
        self.claimed_generations.clear();
        self.cancellation_error_text = None;
    }
}

impl Drop for ClaimedSubscriptionSetupGuard {
    fn drop(&mut self) {
        let Some(waiter_error_text) = self.cancellation_error_text.take() else {
            return;
        };
        self.cleanup_with_error(waiter_error_text);
    }
}

/// Internal ownership/refcount key for shared pubsub subscriptions.
///
/// `DirectAccount` is normal remote-account monitoring.
/// `UndelegationTracking` keeps monitoring delegated accounts while they are
/// being undelegated, even after direct ownership is released.
///
/// Delegated accounts that are not undelegating are locally authoritative and
/// should have `DirectAccount` ownership released once delegation is discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubscriptionReason {
    DirectAccount,
    DelegationRecord,
    ProgramData,
    UndelegationTracking,
    AtaProjection,
}

impl From<SubscriptionReason> for SubscriptionReasonLabel {
    fn from(reason: SubscriptionReason) -> Self {
        match reason {
            SubscriptionReason::DirectAccount => Self::DirectAccount,
            SubscriptionReason::DelegationRecord => Self::DelegationRecord,
            SubscriptionReason::ProgramData => Self::ProgramData,
            SubscriptionReason::UndelegationTracking => Self::UndelegationTracking,
            SubscriptionReason::AtaProjection => Self::AtaProjection,
        }
    }
}

pub(crate) type SubscriptionOwnershipMap = Arc<AsyncMutex<HashMap<Pubkey, SubscriptionOwnership>>>;

#[derive(Debug, Default, Clone)]
pub(crate) struct SubscriptionOwnership {
    reasons: HashMap<SubscriptionReason, usize>,
    cached_direct: bool,
    undelegation_generation: u64,
    // A queued disconnect must not erase a newer completed-undelegation watch.
    recovered_at: Option<Instant>,
}

impl SubscriptionOwnership {
    fn acquire(&mut self, reason: SubscriptionReason) {
        if reason == SubscriptionReason::UndelegationTracking {
            self.renew_undelegation_watch();
        }
        *self.reasons.entry(reason).or_default() += 1;
    }

    fn undelegation_watch(&self) -> Option<u64> {
        self.contains(SubscriptionReason::UndelegationTracking)
            .then_some(self.undelegation_generation)
    }

    fn renew_undelegation_watch(&mut self) {
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);
        self.undelegation_generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
    }

    fn contains(&self, reason: SubscriptionReason) -> bool {
        self.reasons.contains_key(&reason)
            || (reason == SubscriptionReason::DirectAccount && self.cached_direct)
    }

    fn release(&mut self, reason: SubscriptionReason) {
        if let Entry::Occupied(mut entry) = self.reasons.entry(reason) {
            let count = entry.get_mut();
            *count -= 1;
            if *count == 0 {
                entry.remove();
            }
        }
    }

    fn release_all(&mut self, reason: SubscriptionReason) {
        self.reasons.remove(&reason);
        if reason == SubscriptionReason::DirectAccount {
            self.cached_direct = false;
        }
    }

    fn is_empty(&self) -> bool {
        self.reasons.is_empty() && !self.cached_direct
    }
}

enum ReleaseReason {
    One,
    All { watch: Option<u64> },
}

#[derive(Clone)]
pub struct ForwardedSubscriptionUpdate {
    pub pubkey: Pubkey,
    pub account: RemoteAccount,
    /// The upstream subscription stream that produced this update. Consumers
    /// must distinguish account-sub vs program-sub updates because a pubkey
    /// can be tracked solely via a program subscription (e.g. delegated
    /// accounts whose direct subscription was released after cloning).
    pub source: SubscriptionSource,
}

unsafe impl Send for ForwardedSubscriptionUpdate {}
unsafe impl Sync for ForwardedSubscriptionUpdate {}

// Not sure why helius uses a different code for this error
const HELIUS_CONTEXT_SLOT_NOT_REACHED: i64 = -32603;
// Retries must ride out the RPC lagging the pubsub tip by several seconds (15 = ~5.6s),
// otherwise one-shot subscription updates (e.g. program upgrades) could be dropped
const RPC_FETCH_MAX_RETRIES: u64 = 15;
const RPC_FETCH_RETRY_DELAY: Duration = Duration::from_millis(400);
/// Attempts for a `dataSlice` fetch to reach the required context slot
/// before giving up; callers fall back to a full fetch.
const DATA_SLICE_FETCH_MAX_ATTEMPTS: usize = 5;
const RPC_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const MATCH_SLOTS_MAX_TOTAL_TIME: Duration = Duration::from_secs(10);

// getMultipleAccounts accepts at most this many keys per request.
pub(crate) const MAX_MULTIPLE_ACCOUNTS_PER_REQUEST: usize = 100;

// Splits keys into the minimum number of chunks that fit the RPC's
// getMultipleAccounts limit, sized as evenly as possible.
fn balanced_chunks<T: Copy>(keys: Vec<T>) -> Vec<Vec<T>> {
    if keys.len() <= MAX_MULTIPLE_ACCOUNTS_PER_REQUEST {
        return vec![keys];
    }
    let num_chunks = keys.len().div_ceil(MAX_MULTIPLE_ACCOUNTS_PER_REQUEST);
    let chunk_size = keys.len().div_ceil(num_chunks);
    keys.chunks(chunk_size).map(|chunk| chunk.to_vec()).collect()
}

pub struct RemoteAccountProvider<T: ChainRpcClient, U: ChainPubsubClient> {
    /// The RPC client to fetch accounts from chain the first time we receive
    /// a request for them
    rpc_client: T,
    /// The pubsub client to listen for updates on chain and keep the account
    /// states up to date
    pubsub_client: U,
    /// Minimal tracking of accounts currently being fetched to handle race conditions
    /// between fetch and subscription updates. Only used during active fetch operations.
    fetching_accounts: Arc<FetchingAccounts>,
    /// Monotonic generation for claimed fetching_accounts ownership.
    next_fetching_account_generation: AtomicU64,
    /// Subscription ownership reasons tracked per pubkey.
    subscription_ownership: Arc<AsyncMutex<HashMap<Pubkey, SubscriptionOwnership>>>,
    /// Per-pubkey locks serializing subscription acquire/release transitions.
    ///
    /// Values are weak references so pubkeys do not accumulate forever after
    /// their transient transition lock is no longer in use.
    subscription_key_locks: SubscriptionKeyLocks,
    /// The current slot on chain.
    ///
    /// This value is updated from two sources and always stores the maximum
    /// slot seen from either:
    ///
    /// 1. **WebSocket**: Updated in [RemoteAccountProvider::listen_for_account_updates] when clock
    ///    account (`clock::ID`) subscription updates are received.
    ///
    /// 2. **GRPC**: Updated directly in [chain_laser_actor::ChainLaserActor::process_subscription_update]
    ///    when slot updates [UpdateOneof::Slot] are received from the GRPC stream.
    ///
    /// Both sources use `fetch_max()` to ensure this value is monotonically
    /// increasing and reflects the highest known slot from any source.
    /// Metrics are automatically captured on updates inside [ChainSlot::update]
    chain_slot: ChainSlot,

    /// The slot of the last account update we received
    last_update_slot: Arc<AtomicU64>,

    /// The total number of account updates we received
    received_updates_count: Arc<AtomicU64>,

    /// Tracks which accounts are currently subscribed to
    subscribed_accounts: Arc<SubscribedAccounts>,

    /// Accounts whose remote subscription failed and whose local readonly
    /// state must be discarded before it can be fetched again.
    stale_account_tx: mpsc::Sender<Pubkey>,
    stale_account_rx: Mutex<Option<mpsc::Receiver<Pubkey>>>,

    subscription_forwarder: Arc<mpsc::Sender<ForwardedSubscriptionUpdate>>,
    /// Per-account latest replay of consumed subscription results, drained
    /// losslessly by a dedicated worker (newest slot wins).
    replay_outbox: Arc<Mutex<HashMap<Pubkey, ForwardedSubscriptionUpdate>>>,
    replay_notify: Arc<Notify>,

    /// Task that periodically reconciles subscriptions and updates the
    /// active subscriptions gauge.
    _active_subscriptions_task_handle: Option<task::JoinHandle<()>>,
    /// Task that periodically catches up undelegation-tracked accounts from
    /// RPC. Pubsub reconnects can restore the subscription without replaying
    /// account changes missed during the gap.
    _undelegation_tracking_refresh_task_handle: Option<task::JoinHandle<()>>,
}

impl<T: ChainRpcClient, U: ChainPubsubClient> Drop for RemoteAccountProvider<T, U> {
    fn drop(&mut self) {
        // The reconciler loops forever; abort it so a dropped provider
        // doesn't leak the task and the state it holds
        if let Some(handle) = &self._active_subscriptions_task_handle {
            handle.abort();
        }
        if let Some(handle) = &self._undelegation_tracking_refresh_task_handle {
            handle.abort();
        }
    }
}

// -----------------
// Configs
// -----------------
const DEFAULT_MATCH_SLOTS_MAX_RETRIES: u64 = 10;
const DEFAULT_MATCH_SLOTS_RETRY_INTERVAL_MS: u64 = 50;

pub struct MatchSlotsConfig {
    pub max_retries: u64,
    pub retry_interval_ms: u64,
    pub min_context_slot: Option<u64>,
    pub companion_fetch_kind: ChainlinkCompanionFetchKind,
}

impl MatchSlotsConfig {
    pub fn new(companion_fetch_kind: ChainlinkCompanionFetchKind) -> Self {
        Self {
            max_retries: DEFAULT_MATCH_SLOTS_MAX_RETRIES,
            retry_interval_ms: DEFAULT_MATCH_SLOTS_RETRY_INTERVAL_MS,
            min_context_slot: None,
            companion_fetch_kind,
        }
    }
}

struct MatchSlotsRetryConfig {
    max_retries: u64,
    retry_interval_ms: u64,
    min_context_slot: Option<u64>,
}

impl Default for MatchSlotsRetryConfig {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_MATCH_SLOTS_MAX_RETRIES,
            retry_interval_ms: DEFAULT_MATCH_SLOTS_RETRY_INTERVAL_MS,
            min_context_slot: None,
        }
    }
}

impl From<&MatchSlotsConfig> for MatchSlotsRetryConfig {
    fn from(config: &MatchSlotsConfig) -> Self {
        Self {
            max_retries: config.max_retries,
            retry_interval_ms: config.retry_interval_ms,
            min_context_slot: config.min_context_slot,
        }
    }
}

fn next_match_slots_retry(
    retries: &mut u64,
    start: Instant,
    config: &MatchSlotsRetryConfig,
) -> Result<Duration, String> {
    *retries += 1;
    if *retries == config.max_retries {
        return Err(format!("max retries {}", config.max_retries));
    }
    if start.elapsed() > MATCH_SLOTS_MAX_TOTAL_TIME {
        return Err(format!(
            "max total time of {} seconds",
            MATCH_SLOTS_MAX_TOTAL_TIME.as_secs()
        ));
    }
    Ok(match_slots_retry_delay(config))
}

fn next_match_slots_rpc_error_retry(
    retries: &mut u64,
    start: Instant,
    config: &MatchSlotsRetryConfig,
) -> Result<Duration, String> {
    next_match_slots_retry(retries, start, config).map(|delay| delay.max(RPC_FETCH_RETRY_DELAY))
}

fn match_slots_retry_delay(config: &MatchSlotsRetryConfig) -> Duration {
    Duration::from_millis(config.retry_interval_ms)
}

fn observe_companion_fetch_if_configured(
    context: AccountFetchContext,
    kind: Option<ChainlinkCompanionFetchKind>,
    outcome: ChainlinkCompanionFetchOutcome,
    attempts: u64,
    started_at: Instant,
) {
    if let Some(kind) = kind {
        observe_chainlink_companion_fetch_attempts(context.clone(), kind, outcome, attempts as f64);
        observe_chainlink_companion_fetch_duration_seconds(
            context.clone(),
            kind,
            outcome,
            started_at.elapsed().as_secs_f64(),
        );
    }
}

impl<T: ChainRpcClient, U: ChainPubsubClient> RemoteAccountProvider<T, U> {
    fn next_fetching_account_generation(&self) -> FetchingAccountGeneration {
        self.next_fetching_account_generation
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)
    }

    pub async fn try_new_from_clients(
        rpc_client: T,
        pubsub_client: U,
        subscription_forwarder: mpsc::Sender<ForwardedSubscriptionUpdate>,
        config: &RemoteAccountProviderConfig,
        subscribed_accounts: Arc<SubscribedAccounts>,
        chain_slot: Arc<AtomicU64>,
    ) -> RemoteAccountProviderResult<Self> {
        let chain_slot = ChainSlot::new(chain_slot);
        Self::new(
            rpc_client,
            pubsub_client,
            subscription_forwarder,
            config,
            subscribed_accounts,
            chain_slot,
        )
        .await
    }

    /// Creates a background task that periodically reconciles subscriptions
    /// with the pubsub tracking (repairing missing ones, e.g. after a partial
    /// resubscription) and optionally updates the active subscriptions gauge
    fn start_active_subscriptions_updater<PubsubClient: ChainPubsubClient>(
        subscribed_accounts: Arc<SubscribedAccounts>,
        pubsub_client: Arc<PubsubClient>,
        stale_account_tx: mpsc::Sender<Pubkey>,
        subscription_key_locks: SubscriptionKeyLocks,
        subscription_ownership: SubscriptionOwnershipMap,
        reconnect_reconciliation_rx: Option<mpsc::Receiver<SubscriptionGap>>,
        emit_metrics: bool,
    ) -> task::JoinHandle<()> {
        task::spawn(async move {
            let mut interval = time::interval(Duration::from_millis(
                ACTIVE_SUBSCRIPTIONS_UPDATE_INTERVAL_MS,
            ));
            let internally_managed = subscribed_accounts.internally_managed();
            let mut reconnect_reconciliation_rx = reconnect_reconciliation_rx;

            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let pubsub_total = reconcile_active_subscriptions_once(
                            &subscribed_accounts,
                            pubsub_client.as_ref(),
                            &internally_managed,
                            &stale_account_tx,
                            &subscription_key_locks,
                            &subscription_ownership,
                        )
                        .await;

                        debug!(count = pubsub_total, "Updating active subscriptions");
                        if emit_metrics {
                            set_monitored_accounts_count(pubsub_total);
                        }
                    }
                    event = async {
                        match reconnect_reconciliation_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    }, if reconnect_reconciliation_rx.is_some() => {
                        let Some(gap_candidates) = event else {
                            reconnect_reconciliation_rx = None;
                            continue;
                        };

                        let evicted =
                            subscription_reconciler::evict_uncovered_subscriptions(
                                &subscribed_accounts,
                                pubsub_client.as_ref(),
                                Some(gap_candidates),
                                &stale_account_tx,
                                Some(&subscription_key_locks),
                                Some(&subscription_ownership),
                            )
                            .await;
                        if evicted > 0 {
                            debug!(evicted, "Invalidated accounts after reconnect coverage loss");
                        }

                        let pubsub_total = reconcile_active_subscriptions_once(
                            &subscribed_accounts,
                            pubsub_client.as_ref(),
                            &internally_managed,
                            &stale_account_tx,
                            &subscription_key_locks,
                            &subscription_ownership,
                        )
                        .await;

                        debug!(count = pubsub_total, "Updating active subscriptions after reconnect");
                        if emit_metrics {
                            set_monitored_accounts_count(pubsub_total);
                        }
                    }
                }
            }
        })
    }

    fn start_undelegation_tracking_refresher(
        rpc_client: T,
        subscription_ownership: SubscriptionOwnershipMap,
        subscription_forwarder: Arc<mpsc::Sender<ForwardedSubscriptionUpdate>>,
    ) -> task::JoinHandle<()> {
        task::spawn(async move {
            loop {
                time::sleep(UNDELEGATION_TRACKING_REFRESH_INTERVAL).await;

                if !Self::refresh_undelegation_tracking_accounts_once(
                    &rpc_client,
                    &subscription_ownership,
                    subscription_forwarder.as_ref(),
                )
                .await
                {
                    return;
                }
            }
        })
    }

    /// Creates a new instance of the remote account provider
    /// By the time this method returns the current chain slot was resolved and
    /// a subscription setup to keep it up to date.
    pub(crate) async fn new(
        rpc_client: T,
        pubsub_client: U,
        subscription_forwarder: mpsc::Sender<ForwardedSubscriptionUpdate>,
        config: &RemoteAccountProviderConfig,
        subscribed_accounts: Arc<SubscribedAccounts>,
        chain_slot: ChainSlot,
    ) -> RemoteAccountProviderResult<Self> {
        let (stale_account_tx, stale_account_rx) = mpsc::channel(100);
        let subscription_key_locks: SubscriptionKeyLocks =
            Arc::new(AsyncMutex::new(HashMap::new()));
        let subscription_ownership: SubscriptionOwnershipMap =
            Arc::new(AsyncMutex::new(HashMap::new()));
        let subscription_forwarder = Arc::new(subscription_forwarder);
        let reconnect_reconciliation_rx = pubsub_client.take_reconnect_reconciliation_rx();

        // The reconciler always runs: partial resubscriptions rely on it for
        // repair. The config flag only gates the metrics emission.
        let active_subscriptions_updater = Some(Self::start_active_subscriptions_updater(
            subscribed_accounts.clone(),
            Arc::new(pubsub_client.clone()),
            stale_account_tx.clone(),
            subscription_key_locks.clone(),
            subscription_ownership.clone(),
            reconnect_reconciliation_rx,
            config.enable_subscription_metrics(),
        ));
        let undelegation_tracking_refresh_task_handle =
            Some(Self::start_undelegation_tracking_refresher(
                rpc_client.clone(),
                subscription_ownership.clone(),
                subscription_forwarder.clone(),
            ));

        let me = Self {
            fetching_accounts: Arc::<FetchingAccounts>::default(),
            next_fetching_account_generation: AtomicU64::default(),
            subscription_ownership,
            subscription_key_locks,
            rpc_client,
            pubsub_client,
            chain_slot,
            last_update_slot: Arc::<AtomicU64>::default(),
            received_updates_count: Arc::<AtomicU64>::default(),
            subscribed_accounts,
            stale_account_tx,
            stale_account_rx: Mutex::new(Some(stale_account_rx)),
            subscription_forwarder,
            replay_outbox: Arc::default(),
            replay_notify: Arc::new(Notify::new()),
            _active_subscriptions_task_handle: active_subscriptions_updater,
            _undelegation_tracking_refresh_task_handle: undelegation_tracking_refresh_task_handle,
        };

        let updates = me.pubsub_client.take_updates();
        me.listen_for_account_updates(updates)?;
        me.start_replay_outbox_worker();
        let clock_remote_account = me
            .try_get(
                clock::ID,
                AccountFetchContext::internal(AccountFetchReason::Clock),
            )
            .await?;
        match clock_remote_account {
            RemoteAccount::NotFound(_) => Err(
                RemoteAccountProviderError::ClockAccountCouldNotBeResolved(clock::ID.to_string()),
            ),
            RemoteAccount::Found(_) => {
                me.chain_slot.update(clock_remote_account.slot());
                Ok(me)
            }
        }
    }
}

impl ProdRemoteAccountProvider {
    pub async fn try_new_from_endpoints(
        endpoints: &Endpoints,
        commitment: CommitmentConfig,
        subscription_forwarder: mpsc::Sender<ForwardedSubscriptionUpdate>,
        config: &RemoteAccountProviderConfig,
        chain_slot: Arc<AtomicU64>,
    ) -> RemoteAccountProviderResult<Self> {
        debug!("Creating RemoteAccountProvider");
        if endpoints.is_empty() {
            return Err(RemoteAccountProviderError::AccountSubscriptionsTaskFailed(
                "No endpoints provided".to_string(),
            ));
        }

        // Build RPC clients (use the first RPC endpoint found)
        let rpc_url = endpoints.rpc_url().ok_or_else(|| {
            RemoteAccountProviderError::AccountSubscriptionsTaskFailed(
                "No RPC endpoint found".to_string(),
            )
        })?;
        let rpc_client = ChainRpcClientImpl::new_from_url(rpc_url.as_str(), commitment);

        // Build startup pubsub clients and wrap them into a SubMuxClient.
        // gRPC clients are cheap to create and backfill subscriptions, so
        // when present we let slower WebSocket clients attach after startup.
        // If gRPC cannot subscribe during startup, retry once with WebSocket
        // endpoints so mixed configs still have a live fallback.
        let pubsubs = endpoints.pubsubs();
        let has_grpc = pubsubs.iter().any(|ep| matches!(ep, Endpoint::Grpc { .. }));
        let (startup_pubsubs, deferred_pubsubs): (Vec<_>, Vec<_>) = pubsubs
            .into_iter()
            .cloned()
            .partition(|ep| !has_grpc || matches!(ep, Endpoint::Grpc { .. }));
        let fallback_pubsubs =
            (has_grpc && !deferred_pubsubs.is_empty()).then(|| deferred_pubsubs.clone());

        match Self::try_new_from_pubsubs(
            startup_pubsubs,
            deferred_pubsubs,
            commitment,
            rpc_client.clone(),
            chain_slot.clone(),
            subscription_forwarder.clone(),
            config,
        )
        .await
        {
            Ok((provider, deferred_pubsubs)) => {
                if !deferred_pubsubs.is_empty() {
                    spawn_deferred_pubsub_clients(
                        deferred_pubsubs,
                        commitment,
                        rpc_client,
                        chain_slot,
                        config.resubscription_delay(),
                        config.ws_subs_per_connection(),
                        config.grpc().clone(),
                        provider.pubsub_client.clone(),
                        provider.subscribed_accounts.clone(),
                    );
                }
                Ok(provider)
            }
            Err(err) => {
                let Some(fallback_pubsubs) = fallback_pubsubs else {
                    return Err(err);
                };
                warn!(
                    error = %err,
                    "gRPC startup pubsub failed; retrying with WebSocket fallback"
                );
                let (provider, _) = Self::try_new_from_pubsubs(
                    fallback_pubsubs,
                    Vec::new(),
                    commitment,
                    rpc_client,
                    chain_slot,
                    subscription_forwarder,
                    config,
                )
                .await?;
                Ok(provider)
            }
        }
    }

    async fn try_new_from_pubsubs(
        startup_pubsubs: Vec<Endpoint>,
        mut deferred_pubsubs: Vec<Endpoint>,
        commitment: CommitmentConfig,
        rpc_client: ChainRpcClientImpl,
        chain_slot: Arc<AtomicU64>,
        subscription_forwarder: mpsc::Sender<ForwardedSubscriptionUpdate>,
        config: &RemoteAccountProviderConfig,
    ) -> RemoteAccountProviderResult<(Self, Vec<Endpoint>)> {
        let resubscription_delay = config.resubscription_delay();
        let pubsub_futs = startup_pubsubs.into_iter().map(|ep| {
            connect_pubsub_client(
                ep,
                commitment,
                rpc_client.clone(),
                chain_slot.clone(),
                resubscription_delay,
                config.ws_subs_per_connection(),
                config.grpc().clone(),
            )
        });
        let results = join_all(pubsub_futs).await;
        let mut pubsubs = collect_connected_pubsubs(results);

        if pubsubs.is_empty() && !deferred_pubsubs.is_empty() {
            warn!("No startup pubsub clients connected; falling back to deferred pubsub endpoints");
            let fallback_pubsub_futs = deferred_pubsubs.iter().cloned().map(|ep| {
                connect_pubsub_client(
                    ep,
                    commitment,
                    rpc_client.clone(),
                    chain_slot.clone(),
                    resubscription_delay,
                    config.ws_subs_per_connection(),
                    config.grpc().clone(),
                )
            });
            let results = join_all(fallback_pubsub_futs).await;
            pubsubs = collect_connected_pubsubs(results);
            deferred_pubsubs.clear();
        }

        if pubsubs.is_empty() {
            return Err(RemoteAccountProviderError::AllPubsubClientsFailed);
        }
        let subscribed_accounts = Arc::new(SubscribedAccounts::default());

        let submux = SubMuxClient::new(pubsubs, subscribed_accounts.clone(), None);

        if !config.program_subs().is_empty() {
            let count = config.program_subs().len();
            debug!(count, "Subscribing to program accounts");
            let subscribe_program_futs = config
                .program_subs()
                .iter()
                .map(|program_id| submux.subscribe_program(*program_id));
            try_join_all(subscribe_program_futs).await?;
        }

        let provider = Self::new(
            rpc_client,
            submux,
            subscription_forwarder,
            config,
            subscribed_accounts,
            ChainSlot::new(chain_slot),
        )
        .await?;
        Ok((provider, deferred_pubsubs))
    }
}

impl<T: ChainRpcClient, U: ChainPubsubClient> RemoteAccountProvider<T, U> {
    pub(crate) async fn get_slot(&self) -> RemoteAccountProviderResult<u64> {
        time::timeout(RPC_FETCH_TIMEOUT, self.rpc_client.get_slot())
            .await
            .map_err(|_| {
                RemoteAccountProviderError::AccountResolutionsFailed(format!(
                    "RPC call timeout fetching slot after {}ms",
                    RPC_FETCH_TIMEOUT.as_millis()
                ))
            })?
            .map_err(|err| {
                RemoteAccountProviderError::AccountResolutionsFailed(format!(
                    "RpcError fetching slot: {err:?}"
                ))
            })
    }

    pub(crate) async fn get_program_accounts_with_config(
        &self,
        pubkey: &Pubkey,
        mut config: RpcProgramAccountsConfig,
    ) -> RemoteAccountProviderResult<Vec<(Pubkey, Account)>> {
        config.account_config.commitment = Some(self.rpc_client.commitment());

        time::timeout(RPC_FETCH_TIMEOUT, async {
            self.rpc_client.get_program_accounts_with_config(pubkey, config).await
        })
        .await
        .map_err(|_| {
            RemoteAccountProviderError::AccountResolutionsFailed(format!(
                "RPC call timeout fetching program accounts for {pubkey} after {}ms",
                RPC_FETCH_TIMEOUT.as_millis()
            ))
        })?
        .map_err(|err| {
            RemoteAccountProviderError::AccountResolutionsFailed(format!(
                "RpcError fetching program accounts for {pubkey}: {err:?}"
            ))
        })
    }

    pub fn chain_slot(&self) -> u64 {
        self.chain_slot.load()
    }

    pub fn try_get_stale_account_rx(&self) -> RemoteAccountProviderResult<mpsc::Receiver<Pubkey>> {
        let mut rx = self.stale_account_rx.lock();
        rx.take()
            .ok_or_else(|| RemoteAccountProviderError::StaleAccountSenderSupportsSingleReceiverOnly)
    }

    pub(crate) async fn send_stale_account(
        &self,
        pubkey: Pubkey,
    ) -> RemoteAccountProviderResult<()> {
        self.stale_account_tx
            .send(pubkey)
            .await
            .map_err(RemoteAccountProviderError::FailedToSendStaleAccount)
    }

    pub fn last_update_slot(&self) -> u64 {
        self.last_update_slot.load(Ordering::Relaxed)
    }

    pub fn received_updates_count(&self) -> u64 {
        self.received_updates_count.load(Ordering::Relaxed)
    }

    /// Shuts down the chain subscriptions feeding this provider, so no
    /// further account updates are delivered.
    pub async fn shutdown(&self) -> RemoteAccountProviderResult<()> {
        self.pubsub_client.shutdown().await
    }

    fn listen_for_account_updates(
        &self,
        mut updates: mpsc::Receiver<SubscriptionUpdate>,
    ) -> RemoteAccountProviderResult<()> {
        let fetching_accounts = self.fetching_accounts.clone();
        let chain_slot = self.chain_slot.clone();
        let received_updates_count = self.received_updates_count.clone();
        let last_update_slot = self.last_update_slot.clone();
        let subscription_forwarder = self.subscription_forwarder.clone();
        task::spawn(async move {
            while let Some(update) = updates.recv().await {
                let slot = update.slot;

                received_updates_count.fetch_add(1, Ordering::Relaxed);
                last_update_slot.store(slot, Ordering::Relaxed);

                if update.pubkey == clock::ID {
                    // We show as part of test_chain_pubsub_client_clock that the response
                    // context slot always matches the slot encoded in the slot data.
                    // Use fetch_max to ensure we always keep the highest slot value,
                    // since GRPC may have already updated chain_slot to a higher value.
                    chain_slot.update(slot);
                    // NOTE: we do not forward clock updates
                } else {
                    trace!(
                        pubkey = %update.pubkey,
                        slot,
                        "Received account update"
                    );
                    let remote_account = RemoteAccount::from_fresh_account(
                        update.account,
                        slot,
                        RemoteAccountUpdateSource::Subscription,
                    );

                    // Check if we're currently fetching this account
                    let forward_update = {
                        let mut fetching = fetching_accounts.lock();
                        if let Some(generation) =
                            fetching.get(&update.pubkey).map(|state| state.generation)
                        {
                            if let Some(state) = remove_fetching_account_if_generation_matches(
                                &mut fetching,
                                &update.pubkey,
                                generation,
                            ) {
                                // If subscription update is newer than when we started fetching,
                                // resolve with the subscription data instead
                                if slot >= state.fetch_start_slot {
                                    trace!(pubkey = %update.pubkey, slot = slot, fetch_start_slot = state.fetch_start_slot, generation, "Using subscription update instead of fetch");
                                    observe_chainlink_pending_fetch_owner_duration_seconds_with_context(
                                        state.fetch_context.clone(),
                                        ChainlinkPendingFetchLayer::RemoteAccountProvider,
                                        ChainlinkPendingFetchOutcome::ResolvedBySubscriptionUpdate,
                                        state.owner_started_at.elapsed().as_secs_f64(),
                                    );
                                    inc_chainlink_pending_fetch_accounts_with_context(
                                        state.fetch_context,
                                        ChainlinkPendingFetchLayer::RemoteAccountProvider,
                                        ChainlinkPendingFetchOutcome::ResolvedBySubscriptionUpdate,
                                        1,
                                    );

                                    // Resolve all pending requests with the
                                    // subscription data and also forward it:
                                    // callers such as status reads may not
                                    // clone the result themselves.
                                    for sender in state.waiters {
                                        let _ = sender.send(Ok(remote_account.clone()));
                                    }
                                    Some(ForwardedSubscriptionUpdate {
                                        pubkey: update.pubkey,
                                        account: remote_account.clone(),
                                        source: update.source,
                                    })
                                } else {
                                    // Subscription is stale, put the fetch tracking back
                                    debug!(pubkey = %update.pubkey, slot = slot, fetch_start_slot = state.fetch_start_slot, generation, "Received stale subscription update");
                                    fetching.insert(update.pubkey, state);
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            Some(ForwardedSubscriptionUpdate {
                                pubkey: update.pubkey,
                                account: remote_account,
                                source: update.source,
                            })
                        }
                    };

                    if let Some(forward_update) = forward_update
                        && let Err(err) = subscription_forwarder.send(forward_update).await
                    {
                        warn!(
                            pubkey = %update.pubkey,
                            error = ?err,
                            "Failed to forward subscription update"
                        );
                    }
                }
            }
        });
        Ok(())
    }

    /// Convenience wrapper around [`RemoteAccountProvider::try_get_multi`] to fetch
    /// a single account.
    #[instrument(skip(self, fetch_context))]
    pub async fn try_get(
        &self,
        pubkey: Pubkey,
        fetch_context: impl Into<AccountFetchContext>,
    ) -> RemoteAccountProviderResult<RemoteAccount> {
        self.try_get_multi(&[pubkey], None, fetch_context, None).await.and_then(|accs| {
            accs.into_iter().next().ok_or_else(|| {
                RemoteAccountProviderError::AccountResolutionsFailed(format!(
                    "No result for account {pubkey}"
                ))
            })
        })
    }

    #[instrument(skip(self, pubkeys, config, fetch_context))]
    pub async fn try_get_multi_until_slots_match(
        &self,
        pubkeys: &[Pubkey],
        config: Option<MatchSlotsConfig>,
        fetch_context: impl Into<AccountFetchContext>,
    ) -> RemoteAccountProviderResult<Vec<RemoteAccount>> {
        use SlotsMatchResult::*;
        let fetch_context = fetch_context.into();
        let companion_fetch_kind = config.as_ref().map(|config| config.companion_fetch_kind);
        let config = config.as_ref().map(MatchSlotsRetryConfig::from).unwrap_or_default();
        let companion_fetch_started_at = Instant::now();
        let mut companion_fetch_attempts = 1u64;
        // 1. Fetch the _normal_ way and hope the slots match and if required
        //    the min_context_slot is met
        let mut remote_accounts =
            match self.try_get_multi(pubkeys, None, fetch_context.clone(), None).await {
                Ok(accounts) => accounts,
                Err(err) => {
                    observe_companion_fetch_if_configured(
                        fetch_context.clone(),
                        companion_fetch_kind,
                        ChainlinkCompanionFetchOutcome::FailedRpc,
                        companion_fetch_attempts,
                        companion_fetch_started_at,
                    );
                    return Err(err);
                }
            };
        // State observed at slot S must never be superseded by an older
        // view: raise the floor to any found result already consumed.
        let mut min_context_slot =
            raised_min_context_slot(config.min_context_slot, &remote_accounts);
        if let Match = slots_match_and_meet_min_context(&remote_accounts, min_context_slot) {
            observe_companion_fetch_if_configured(
                fetch_context.clone(),
                companion_fetch_kind,
                ChainlinkCompanionFetchOutcome::Succeeded,
                companion_fetch_attempts,
                companion_fetch_started_at,
            );
            return Ok(remote_accounts);
        }

        // Subscription results consumed to resolve this fetch must re-enter
        // the update pipeline if the fetch fails, or they are lost.
        let consumed_subscription_results: Vec<(Pubkey, RemoteAccount)> = pubkeys
            .iter()
            .zip(&remote_accounts)
            .filter(|(_, account)| {
                account.is_found()
                    && account.source() == Some(RemoteAccountUpdateSource::Subscription)
            })
            .map(|(pubkey, account)| (*pubkey, account.clone()))
            .collect();

        // The fetch start slot honors the strictest floor observed so far:
        // the caller's min_context_slot or any found result consumed above.
        let mut fetch_start_slot = self.chain_slot.load().max(min_context_slot.unwrap_or_default());
        // 2. Wait for the slots to match. Once the fast path mixed slots,
        // retry with an RPC-only batch so all accounts share one response slot.
        let start = Instant::now();
        let mut retries = 0;
        loop {
            if tracing::enabled!(Level::TRACE) {
                let slots = account_slots(&remote_accounts);
                let pubkey_slots = pubkeys
                    .iter()
                    .zip(slots)
                    .map(|(pk, slot)| format!("{pk}:{slot}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                trace!(
                    "Retry({}) account fetch to sync non-matching slots [{}]",
                    retries + 1,
                    pubkey_slots
                );
            }
            companion_fetch_attempts += 1;
            remote_accounts = match self
                .fetch_multi_rpc_only(pubkeys, fetch_start_slot, fetch_context.clone())
                .await
            {
                Ok(remote_accounts) => remote_accounts,
                Err(err) => {
                    let retry = next_match_slots_rpc_error_retry(&mut retries, start, &config);
                    debug!(
                        pubkeys = %pubkeys_str(pubkeys),
                        min_context_slot = ?min_context_slot,
                        retries = retries,
                        elapsed_ms = start.elapsed().as_millis() as u64,
                        error = %err,
                        "RPC-only account fetch failed while resolving accounts to compatible slots"
                    );
                    match retry {
                        Ok(retry_delay) => {
                            time::sleep(retry_delay).await;
                            continue;
                        }
                        Err(_) => {
                            observe_companion_fetch_if_configured(
                                fetch_context,
                                companion_fetch_kind,
                                ChainlinkCompanionFetchOutcome::FailedRpc,
                                companion_fetch_attempts,
                                companion_fetch_started_at,
                            );
                            self.reforward_consumed_subscription_results(
                                &consumed_subscription_results,
                            );
                            return Err(err);
                        }
                    }
                }
            };
            min_context_slot = raised_min_context_slot(min_context_slot, &remote_accounts);
            fetch_start_slot = fetch_start_slot.max(min_context_slot.unwrap_or_default());
            let slots_match_result =
                slots_match_and_meet_min_context(&remote_accounts, min_context_slot);
            if let Match = slots_match_result {
                observe_companion_fetch_if_configured(
                    fetch_context.clone(),
                    companion_fetch_kind,
                    ChainlinkCompanionFetchOutcome::Succeeded,
                    companion_fetch_attempts,
                    companion_fetch_started_at,
                );
                return Ok(remote_accounts);
            }

            match next_match_slots_retry(&mut retries, start, &config) {
                Ok(retry_delay) => {
                    // If the slots don't match then wait for a bit and retry
                    time::sleep(retry_delay).await;
                    continue;
                }
                Err(limit) => {
                    let remote_account_slots = account_slots(&remote_accounts);
                    let remote_account_sources =
                        remote_accounts.iter().map(|account| account.source()).collect::<Vec<_>>();
                    warn!(
                        pubkeys = %pubkeys_str(pubkeys),
                        slots = ?remote_account_slots,
                        sources = ?remote_account_sources,
                        min_context_slot = ?min_context_slot,
                        retries = retries,
                        elapsed_ms = start.elapsed().as_millis() as u64,
                        limit = %limit,
                        "Failed to resolve accounts to compatible slots"
                    );
                    match slots_match_result {
                        // SAFETY: Match case is already handled and returns
                        Match => unreachable!("we would have returned above"),
                        Mismatch => {
                            observe_companion_fetch_if_configured(
                                fetch_context,
                                companion_fetch_kind,
                                ChainlinkCompanionFetchOutcome::FailedSlotMismatch,
                                companion_fetch_attempts,
                                companion_fetch_started_at,
                            );
                            self.reforward_consumed_subscription_results(
                                &consumed_subscription_results,
                            );
                            return Err(RemoteAccountProviderError::SlotsDidNotMatch(
                                pubkeys_str(pubkeys),
                                remote_account_slots,
                                limit,
                            ));
                        }
                        MatchButBelowMinContextSlot(slot) => {
                            observe_companion_fetch_if_configured(
                                fetch_context,
                                companion_fetch_kind,
                                ChainlinkCompanionFetchOutcome::FailedMinContextSlot,
                                companion_fetch_attempts,
                                companion_fetch_started_at,
                            );
                            self.reforward_consumed_subscription_results(
                                &consumed_subscription_results,
                            );
                            return Err(RemoteAccountProviderError::MatchingSlotsNotSatisfyingMinContextSlot(
                                pubkeys_str(pubkeys),
                                remote_account_slots,
                                slot,
                                limit,
                            ));
                        }
                    }
                }
            }
        }
    }

    /// Re-forwards found results consumed from the update pipeline by a
    /// fetch that is now failing; otherwise the consumed update is lost.
    /// Coalesced per account (newest slot wins) into an outbox drained by
    /// [Self::start_replay_outbox_worker], so callers never block and the
    /// backlog is bounded by the number of affected accounts.
    fn reforward_consumed_subscription_results(&self, consumed: &[(Pubkey, RemoteAccount)]) {
        if consumed.is_empty() {
            return;
        }
        {
            let mut outbox = self.replay_outbox.lock();
            for (pubkey, account) in consumed {
                let entry = outbox.entry(*pubkey);
                match entry {
                    Entry::Occupied(mut existing)
                        if existing.get().account.slot() < account.slot() =>
                    {
                        existing.insert(ForwardedSubscriptionUpdate {
                            pubkey: *pubkey,
                            account: account.clone(),
                            source: SubscriptionSource::Replay,
                        });
                    }
                    Entry::Occupied(_) => {}
                    Entry::Vacant(vacant) => {
                        vacant.insert(ForwardedSubscriptionUpdate {
                            pubkey: *pubkey,
                            account: account.clone(),
                            source: SubscriptionSource::Replay,
                        });
                    }
                }
            }
        }
        self.replay_notify.notify_one();
    }

    /// Drains the replay outbox into the update pipeline. Runs detached so
    /// replays never block a failing resolution; exits when the pipeline
    /// closes.
    fn start_replay_outbox_worker(&self) {
        let outbox = Arc::clone(&self.replay_outbox);
        let notify = Arc::clone(&self.replay_notify);
        let forwarder = Arc::clone(&self.subscription_forwarder);
        task::spawn(async move {
            loop {
                notify.notified().await;
                loop {
                    let update = {
                        let mut outbox = outbox.lock();
                        let Some(pubkey) = outbox.keys().next().copied() else {
                            break;
                        };
                        outbox.remove(&pubkey)
                    };
                    let Some(update) = update else {
                        break;
                    };
                    if forwarder.send(update).await.is_err() {
                        return;
                    }
                }
            }
        });
    }

    async fn undelegation_watches(
        subscription_ownership: &SubscriptionOwnershipMap,
    ) -> Vec<(Pubkey, u64)> {
        subscription_ownership
            .lock()
            .await
            .iter()
            .filter_map(|(&pubkey, ownership)| Some((pubkey, ownership.undelegation_watch()?)))
            .collect()
    }

    async fn refresh_undelegation_tracking_accounts_once(
        rpc_client: &T,
        subscription_ownership: &SubscriptionOwnershipMap,
        subscription_forwarder: &mpsc::Sender<ForwardedSubscriptionUpdate>,
    ) -> bool {
        let watches = Self::undelegation_watches(subscription_ownership).await;
        if watches.is_empty() {
            return true;
        }

        for watches in balanced_chunks(watches) {
            let pubkeys: Vec<_> = watches.iter().map(|&(pubkey, _)| pubkey).collect();
            let fetch_context =
                AccountFetchContext::internal(AccountFetchReason::UndelegatingRefresh);
            let accounts = match Self::fetch_multi_rpc_only_with_client(
                rpc_client,
                &pubkeys,
                0,
                fetch_context,
            )
            .await
            {
                Ok(accounts) => accounts,
                Err(err) => {
                    warn!(
                        pubkey_count = pubkeys.len(),
                        pubkeys = %pubkeys_str(&pubkeys),
                        error = %err,
                        "Failed to refresh undelegation-tracked accounts"
                    );
                    continue;
                }
            };

            for ((pubkey, watch), account) in watches.into_iter().zip(accounts) {
                let slot = account.slot();
                if subscription_forwarder
                    .send(ForwardedSubscriptionUpdate {
                        pubkey,
                        account,
                        source: SubscriptionSource::UndelegationRefresh(watch),
                    })
                    .await
                    .is_err()
                {
                    debug!(
                        "Stopping undelegation tracking refresh; subscription \
                         pipeline closed"
                    );
                    return false;
                }
                trace!(
                    pubkey = %pubkey,
                    slot,
                    "Forwarded refreshed undelegation-tracked account"
                );
            }
        }

        true
    }

    /// Gets the accounts for the given pubkeys by fetching from RPC.
    /// Always fetches fresh data. FetchCloner handles request deduplication.
    /// Subscribes first to catch any updates that arrive during fetch.
    #[instrument(skip(self, pubkeys, mark_empty_if_not_found, fetch_context))]
    pub async fn try_get_multi(
        &self,
        pubkeys: &[Pubkey],
        mark_empty_if_not_found: Option<&[Pubkey]>,
        fetch_context: impl Into<AccountFetchContext>,
        fetch_start_slot: Option<u64>,
    ) -> RemoteAccountProviderResult<Vec<RemoteAccount>> {
        if pubkeys.is_empty() {
            return Ok(vec![]);
        }
        let fetch_context = fetch_context.into();

        if tracing::enabled!(Level::TRACE) {
            trace!("Fetching accounts");
        }

        let fetch_start_slot = fetch_start_slot.unwrap_or_else(|| self.chain_slot.load());

        // Receivers awaited by this call. One entry per input pubkey, in
        // input order. Each receiver corresponds to a sender that was
        // pushed into the FetchingAccountState.waiters queue (either
        // because this call inserted the entry, or because it joined an
        // existing in-flight fetch as a waiter).
        let mut await_receivers: Vec<(
            Pubkey,
            oneshot::Receiver<FetchResult>,
            PendingFetchWaiterGaugeGuard,
        )> = Vec::with_capacity(pubkeys.len());

        // Pubkeys this call actually inserted.
        // Only these pubkeys cause side effects (subscription setup, fetch)
        // by this call. Waiter-only pubkeys already have a subscription owned
        // by the original claimer and are being fetched by them.
        let mut claimed_pubkeys: Vec<Pubkey> = Vec::new();
        let mut claimed_generations: HashMap<Pubkey, FetchingAccountGeneration> = HashMap::new();

        {
            let mut fetching = self.fetching_accounts.lock();
            for &pubkey in pubkeys {
                let (sender, receiver) = oneshot::channel();
                let mut claimed = false;
                let layer = ChainlinkPendingFetchLayer::RemoteAccountProvider;
                let mut waiter_guard = PendingFetchWaiterGaugeGuard::inactive(layer);
                match fetching.entry(pubkey) {
                    Entry::Occupied(mut entry) => {
                        entry.get_mut().waiters.push(sender);
                        inc_chainlink_pending_fetch_accounts_with_context(
                            fetch_context.clone(),
                            layer,
                            ChainlinkPendingFetchOutcome::JoinedExisting,
                            1,
                        );
                        inc_chainlink_pending_fetch_waiters_with_context(
                            fetch_context.clone(),
                            layer,
                            1,
                        );
                        inc_chainlink_pending_fetch_waiters_gauge(layer);
                        waiter_guard = PendingFetchWaiterGaugeGuard::active(layer);
                    }
                    Entry::Vacant(entry) => {
                        let generation = self.next_fetching_account_generation();
                        entry.insert(FetchingAccountState {
                            generation,
                            fetch_start_slot,
                            fetch_context: fetch_context.clone(),
                            owner_started_at: Instant::now(),
                            waiters: vec![sender],
                        });
                        inc_chainlink_pending_fetch_accounts_with_context(
                            fetch_context.clone(),
                            layer,
                            ChainlinkPendingFetchOutcome::Owned,
                            1,
                        );
                        claimed_generations.insert(pubkey, generation);
                        claimed = true;
                    }
                }
                if claimed {
                    claimed_pubkeys.push(pubkey);
                }
                await_receivers.push((pubkey, receiver, waiter_guard));
            }
        }

        if fetch_context.should_count_remote_account_claims() && !claimed_pubkeys.is_empty() {
            let unique_claimed_pubkey_count =
                claimed_pubkeys.iter().copied().collect::<HashSet<_>>().len();
            fetch_context.add_remote_account_claims(unique_claimed_pubkey_count);
        }

        // Setup subscriptions and trigger the fetch only for pubkeys this
        // call actually claimed. Waiter-only pubkeys already have a
        // subscription and an in-flight fetch owned by the original
        // claimer; doing it again here would duplicate work and (for
        // setup_subscriptions) double-count subscription side effects.
        if !claimed_pubkeys.is_empty() {
            let mut subscription_setup_guard = ClaimedSubscriptionSetupGuard::new(
                self.fetching_accounts.clone(),
                claimed_pubkeys.clone(),
                claimed_generations.clone(),
            );
            if let Err(err) =
                self.setup_subscriptions(&claimed_pubkeys, fetch_context.clone()).await
            {
                subscription_setup_guard.cleanup_with_error(err.to_string());
                return Err(err);
            }
            subscription_setup_guard.disarm();

            // Start the fetch for the claimed pubkeys only. Claim sets
            // above the RPC limit are split into evenly sized chunks
            let min_context_slot = fetch_start_slot;
            for chunk in balanced_chunks(claimed_pubkeys) {
                self.fetch(
                    chunk,
                    claimed_generations.clone(),
                    mark_empty_if_not_found,
                    min_context_slot,
                    fetch_context.clone(),
                );
            }
        }

        // Wait for all accounts to resolve (either from fetch or
        // subscription override). We await receivers in input pubkey
        // order so the returned Vec is index-aligned with `pubkeys`.
        let mut resolved_accounts = vec![];
        let mut errors = vec![];

        for (idx, (pubkey, receiver, mut waiter_guard)) in await_receivers.into_iter().enumerate() {
            let receiver_result = receiver.await;
            waiter_guard.finish();
            match receiver_result {
                Ok(result) => match result {
                    Ok(remote_account) => resolved_accounts.push(remote_account),
                    Err(err) => {
                        warn!(pubkey = %pubkey, error = %err, "Failed to fetch account");
                        errors.push((idx, err));
                    }
                },
                Err(err) => {
                    warn!(pubkey = %pubkey, stream_index = idx, error = ?err, total_pubkeys = pubkeys.len(), "Failed to resolve account (unexpected RecvError)");
                    errors.push((idx, RemoteAccountProviderError::RecvrError(err)));
                }
            }
        }

        if errors.is_empty() {
            // Waiters are awaited 1:1 with `pubkeys`, so lengths should match.
            // Prefer Err over assert_eq! so a mismatch fails the fetch like the
            // cardinality check in `fetch_multi_rpc_only` instead of panicking.
            if resolved_accounts.len() != pubkeys.len() {
                return Err(RemoteAccountProviderError::AccountResolutionsFailed(
                    format!(
                        "Resolved {} accounts for {} requested accounts",
                        resolved_accounts.len(),
                        pubkeys.len(),
                    ),
                ));
            }
            Ok(resolved_accounts)
        } else {
            Err(RemoteAccountProviderError::AccountResolutionsFailed(
                errors
                    .iter()
                    .map(|(idx, err)| {
                        let pubkey = pubkeys
                            .get(*idx)
                            .map(|pk| pk.to_string())
                            .unwrap_or_else(|| "BUG: could not match pubkey".to_string());
                        format!("{pubkey}: {err:?}")
                    })
                    .collect::<Vec<_>>()
                    .join(",\n"),
            ))
        }
    }

    /// Reads a single RPC snapshot without acquiring account subscriptions.
    pub(crate) async fn fetch_snapshot_until_slot(
        &self,
        pubkeys: &[Pubkey],
        min_context_slot: u64,
        fetch_context: AccountFetchContext,
        companion_fetch_kind: Option<ChainlinkCompanionFetchKind>,
    ) -> RemoteAccountProviderResult<Vec<RemoteAccount>> {
        let started_at = Instant::now();
        let config = MatchSlotsRetryConfig::default();
        let mut retries = 0;
        let mut attempts = 0;
        loop {
            attempts += 1;
            match self
                .fetch_multi_rpc_only(pubkeys, min_context_slot, fetch_context.clone())
                .await
            {
                Ok(accounts) => {
                    observe_companion_fetch_if_configured(
                        fetch_context,
                        companion_fetch_kind,
                        ChainlinkCompanionFetchOutcome::Succeeded,
                        attempts,
                        started_at,
                    );
                    return Ok(accounts);
                }
                Err(err) => {
                    match next_match_slots_rpc_error_retry(&mut retries, started_at, &config) {
                        Ok(delay) => time::sleep(delay).await,
                        Err(_) => {
                            observe_companion_fetch_if_configured(
                                fetch_context,
                                companion_fetch_kind,
                                ChainlinkCompanionFetchOutcome::FailedRpc,
                                attempts,
                                started_at,
                            );
                            return Err(err);
                        }
                    }
                }
            }
        }
    }

    /// Probes base-chain accounts via RPC without acquiring subscriptions.
    ///
    /// Returns `(pubkey, exists, response_slot)` in input order. Uses a zero-byte
    /// `dataSlice` so existing accounts do not transfer payload bytes prior to
    /// the post-subscribe `try_get_multi` fetch. Counts remote account claims and
    /// `not_found` fetch metrics for missing accounts only; callers follow up
    /// with `try_get_multi` for existing accounts so claims and `found` metrics
    /// are recorded once per requested account.
    pub(crate) async fn probe_multi_rpc_only(
        &self,
        pubkeys: &[Pubkey],
        fetch_context: AccountFetchContext,
    ) -> RemoteAccountProviderResult<Vec<(Pubkey, bool, u64)>> {
        if pubkeys.is_empty() {
            return Ok(Vec::new());
        }

        let min_context_slot = self.chain_slot.load();
        let commitment = self.rpc_client.commitment();
        let chunks = balanced_chunks(pubkeys.to_vec());

        let chunk_results = try_join_all(chunks.into_iter().map(|chunk| {
            let fetch_context = fetch_context.clone();
            async move {
                let (response_slot, response_value) = self
                    .fetch_chunk_with_retries(
                        &chunk,
                        min_context_slot,
                        commitment,
                        UiAccountEncoding::Base64,
                        Some(UiDataSliceConfig { offset: 0, length: 0 }),
                        &fetch_context,
                    )
                    .await?;
                Ok::<_, RemoteAccountProviderError>((chunk, response_slot, response_value))
            }
        }))
        .await?;

        let mut results = Vec::with_capacity(pubkeys.len());
        let mut not_found_count = 0u64;
        let mut missing_claims = HashSet::new();
        for (chunk, response_slot, response_value) in chunk_results {
            for (pubkey, account) in chunk.into_iter().zip(response_value) {
                let exists = account.is_some();
                if !exists {
                    not_found_count += 1;
                    missing_claims.insert(pubkey);
                }
                results.push((pubkey, exists, response_slot));
            }
        }

        if not_found_count > 0 {
            inc_account_fetches_success(not_found_count);
            inc_account_fetches_not_found_with_context(fetch_context.clone(), not_found_count);
            if fetch_context.should_count_remote_account_claims() {
                fetch_context.add_remote_account_claims(missing_claims.len());
            }
        }

        Ok(results)
    }

    async fn fetch_chunk_with_retries(
        &self,
        pubkeys: &[Pubkey],
        min_context_slot: u64,
        commitment: CommitmentConfig,
        encoding: UiAccountEncoding,
        data_slice: Option<UiDataSliceConfig>,
        fetch_context: &AccountFetchContext,
    ) -> RemoteAccountProviderResult<(u64, Vec<Option<Account>>)> {
        let fetch_started_at = Instant::now();
        let mut remaining_retries: u64 = RPC_FETCH_MAX_RETRIES;

        let (response_slot, response_value) = loop {
            if remaining_retries == 0 {
                let err_msg = format!(
                    "Max retries {RPC_FETCH_MAX_RETRIES} reached, giving up on probing accounts: {}",
                    pubkeys_str(pubkeys)
                );
                inc_account_fetches_failed(pubkeys.len() as u64);
                return Err(RemoteAccountProviderError::AccountResolutionsFailed(
                    err_msg,
                ));
            }
            metrics::inc_remote_account_provider_a_count();
            match time::timeout(RPC_FETCH_TIMEOUT, async {
                let config = RpcAccountInfoConfig {
                    commitment: Some(commitment),
                    min_context_slot: Some(min_context_slot),
                    encoding: Some(encoding),
                    data_slice,
                };
                if pubkeys.len() == 1 {
                    self.rpc_client
                        .get_account_with_config(&pubkeys[0], config)
                        .await
                        .map(|res| (res.context.slot, vec![res.value]))
                } else {
                    self.rpc_client
                        .get_multiple_accounts_with_config(pubkeys, config)
                        .await
                        .map(|res| (res.context.slot, res.value))
                }
            })
            .await
            {
                Ok(Ok((slot, value))) if slot >= min_context_slot => break (slot, value),
                Ok(Ok((slot, _))) => {
                    trace!("Probe response slot {slot} < {min_context_slot}. Retrying...");
                }
                Ok(Err(err)) if is_min_context_slot_retryable(&err) => {
                    trace!(
                        "Probing accounts hit lagging context slot {min_context_slot} for {commitment:?}: {err:?}"
                    );
                }
                Ok(Err(err)) => {
                    let err_msg = match err.kind.as_ref() {
                        ErrorKind::RpcError(error) => format!(
                            "RpcError probing accounts {}: {error:?}",
                            pubkeys_str(pubkeys)
                        ),
                        _ => format!(
                            "RpcError probing accounts {}: {err:?}",
                            pubkeys_str(pubkeys)
                        ),
                    };
                    inc_account_fetches_failed(pubkeys.len() as u64);
                    return Err(RemoteAccountProviderError::AccountResolutionsFailed(
                        err_msg,
                    ));
                }
                Err(_) => {
                    let attempt = RPC_FETCH_MAX_RETRIES - remaining_retries + 1;
                    warn!(
                        pubkey_count = pubkeys.len(),
                        pubkeys = %pubkeys_str(pubkeys),
                        attempt,
                        max_retries = RPC_FETCH_MAX_RETRIES,
                        remaining_retries = remaining_retries.saturating_sub(1),
                        timeout_ms = RPC_FETCH_TIMEOUT.as_millis() as u64,
                        elapsed_ms = fetch_started_at.elapsed().as_millis() as u64,
                        min_context_slot,
                        ?commitment,
                        fetch_entrypoint = %fetch_context.entrypoint(),
                        fetch_reason = %fetch_context.reason(),
                        "RPC probe call timeout. Retrying..."
                    );
                }
            }
            remaining_retries -= 1;
            if remaining_retries > 0 {
                time::sleep(RPC_FETCH_RETRY_DELAY).await;
            }
        };

        if response_value.len() != pubkeys.len() {
            let err_msg = format!(
                "RPC returned {} account results for {} probed accounts: {}",
                response_value.len(),
                pubkeys.len(),
                pubkeys_str(pubkeys)
            );
            inc_account_fetches_failed(pubkeys.len() as u64);
            return Err(RemoteAccountProviderError::AccountResolutionsFailed(
                err_msg,
            ));
        }

        Ok((response_slot, response_value))
    }

    pub(crate) async fn fetch_multi_rpc_only(
        &self,
        pubkeys: &[Pubkey],
        min_context_slot: u64,
        fetch_context: AccountFetchContext,
    ) -> RemoteAccountProviderResult<Vec<RemoteAccount>> {
        Self::fetch_multi_rpc_only_with_client(
            &self.rpc_client,
            pubkeys,
            min_context_slot,
            fetch_context,
        )
        .await
    }

    async fn fetch_multi_rpc_only_with_client(
        rpc_client: &T,
        pubkeys: &[Pubkey],
        min_context_slot: u64,
        fetch_context: AccountFetchContext,
    ) -> RemoteAccountProviderResult<Vec<RemoteAccount>> {
        // This must stay a single wire call so all results share one
        // response slot (the slot-match contract callers verify);
        // slot-consistent sets must fit within the RPC limit.
        debug_assert!(
            pubkeys.len() <= MAX_MULTIPLE_ACCOUNTS_PER_REQUEST,
            "fetch_multi_rpc_only cannot chunk {} keys (limit {})",
            pubkeys.len(),
            MAX_MULTIPLE_ACCOUNTS_PER_REQUEST
        );
        let config = RpcAccountInfoConfig {
            commitment: Some(rpc_client.commitment()),
            min_context_slot: Some(min_context_slot),
            encoding: Some(UiAccountEncoding::Base64Zstd),
            data_slice: None,
        };

        metrics::inc_remote_account_provider_a_count();
        let response = time::timeout(RPC_FETCH_TIMEOUT, async {
            rpc_client.get_multiple_accounts_with_config(pubkeys, config).await
        })
        .await
        .map_err(|_| {
            RemoteAccountProviderError::AccountResolutionsFailed(format!(
                "RPC call timeout fetching accounts {} after {}ms",
                pubkeys_str(pubkeys),
                RPC_FETCH_TIMEOUT.as_millis()
            ))
        })?
        .map_err(|err| {
            RemoteAccountProviderError::AccountResolutionsFailed(format!(
                "RpcError fetching accounts {}: {err:?}",
                pubkeys_str(pubkeys)
            ))
        })?;

        let response_slot = response.context.slot;
        if response_slot < min_context_slot {
            return Err(RemoteAccountProviderError::AccountResolutionsFailed(
                format!(
                    "Response slot {response_slot} < {min_context_slot} fetching accounts {}",
                    pubkeys_str(pubkeys)
                ),
            ));
        }

        let response_value_len = response.value.len();
        if response_value_len != pubkeys.len() {
            return Err(RemoteAccountProviderError::AccountResolutionsFailed(
                format!(
                    "RPC returned {response_value_len} account results for {} requested accounts: {}",
                    pubkeys.len(),
                    pubkeys_str(pubkeys)
                ),
            ));
        }

        let mut found_count = 0u64;
        let mut not_found_count = 0u64;
        let remote_accounts = response
            .value
            .into_iter()
            .map(|account| match account {
                Some(account) => {
                    found_count += 1;
                    RemoteAccount::from_fresh_account(
                        account,
                        response_slot,
                        RemoteAccountUpdateSource::Fetch,
                    )
                }
                None => {
                    not_found_count += 1;
                    RemoteAccount::NotFound(response_slot)
                }
            })
            .collect();

        inc_account_fetches_success(pubkeys.len() as u64);
        inc_account_fetches_found_with_context(fetch_context.clone(), found_count);
        inc_account_fetches_not_found_with_context(fetch_context, not_found_count);

        Ok(remote_accounts)
    }

    async fn setup_subscriptions(
        &self,
        pubkeys: &[Pubkey],
        fetch_context: AccountFetchContext,
    ) -> RemoteAccountProviderResult<()> {
        if tracing::enabled!(Level::TRACE) {
            let pubkeys_str =
                pubkeys.iter().map(|pk| pk.to_string()).collect::<Vec<_>>().join(", ");
            trace!(pubkeys = pubkeys_str, "Subscribing to accounts");
        }
        // Send all subscription requests in parallel (non-fail-fast).
        // We use join_all instead of try_join_all to ensure ALL acquire
        // attempts complete, even if some fail.
        let subscription_results = join_all(pubkeys.iter().map(|pubkey| {
            let fetch_context = fetch_context.clone();
            async move {
                self.acquire_subscription_with_origin(
                    pubkey,
                    SubscriptionReason::DirectAccount,
                    SubscriptionRegistrationOrigin::Fetch(fetch_context),
                )
                .await
            }
        }))
        .await;

        let mut errors = Vec::new();
        let mut acquired = Vec::new();
        for (result, pubkey) in subscription_results.iter().zip(pubkeys.iter()) {
            match result {
                Err(err) => {
                    error!(
                        pubkey = %pubkey, err = ?err,
                        "Failed to subscribe to account"
                    );
                    errors.push(format!("{}: {}", pubkey, err));
                }
                Ok(()) => acquired.push(*pubkey),
            }
        }

        if !errors.is_empty() {
            for pubkey in &acquired {
                if let Err(unsub_err) = self
                    .release_single_subscription(pubkey, SubscriptionReason::DirectAccount)
                    .await
                {
                    if matches!(
                        unsub_err,
                        RemoteAccountProviderError::AccountSubscriptionDoesNotExist(_)
                    ) {
                        debug!(
                            pubkey = %pubkey, err = ?unsub_err,
                            "Failed to unsubscribe after partial \
                             subscription failure"
                        );
                    } else {
                        warn!(
                            pubkey = %pubkey, err = ?unsub_err,
                            "Failed to unsubscribe after partial \
                             subscription failure"
                        );
                    }
                }
            }
            return Err(RemoteAccountProviderError::AccountSubscriptionsTaskFailed(
                format!(
                    "{} subscription(s) failed: [{}]",
                    errors.len(),
                    errors.join(", ")
                ),
            ));
        }

        Ok(())
    }

    /// Registers a new subscription for the given pubkey.
    async fn register_subscription(
        &self,
        pubkey: &Pubkey,
        reason: SubscriptionReason,
        origin: SubscriptionRegistrationOrigin,
    ) -> RemoteAccountProviderResult<()> {
        // 1. First realize subscription
        if let Err(err) = self.pubsub_client.subscribe(*pubkey, None).await {
            inc_chainlink_subscription_registration_accounts(
                origin,
                reason.into(),
                SubscriptionRegistrationOutcome::SubscribeError,
            );
            return Err(err);
        }

        let outcome = if self.subscribed_accounts.add(*pubkey) {
            SubscriptionRegistrationOutcome::Added
        } else {
            SubscriptionRegistrationOutcome::AlreadyPresent
        };
        inc_chainlink_subscription_registration_accounts(origin, reason.into(), outcome);

        Ok(())
    }

    /// Check if an account is currently being watched (subscribed to)
    /// This does not consider accounts like the clock sysvar that are watched as
    /// part of the provider's internal logic.
    pub fn is_watching(&self, pubkey: &Pubkey) -> bool {
        self.subscribed_accounts.contains(pubkey)
    }

    /// Serializes subscription ownership changes for `pubkey`.
    pub(crate) async fn lock_subscription(&self, pubkey: &Pubkey) -> SubscriptionGuard<'_, T, U> {
        let guard =
            subscription_key_owned_guard_from_map(&self.subscription_key_locks, *pubkey).await;
        SubscriptionGuard {
            provider: self,
            pubkey: *pubkey,
            _guard: guard,
        }
    }

    /// Does not wait on an eviction that may already hold the subscription
    /// lock and be waiting on the caller's Engine lease.
    pub(crate) async fn try_lock_undelegation(
        &self,
        pubkey: &Pubkey,
        watch: u64,
    ) -> Option<SubscriptionGuard<'_, T, U>> {
        let guard = self.subscription_key_lock(pubkey).await.try_lock_owned().ok()?;
        (self.undelegation_watch(pubkey).await == Some(watch)).then_some(SubscriptionGuard {
            provider: self,
            pubkey: *pubkey,
            _guard: guard,
        })
    }

    async fn subscription_key_lock(&self, pubkey: &Pubkey) -> Arc<AsyncMutex<()>> {
        subscription_key_lock_from_map(&self.subscription_key_locks, pubkey).await
    }

    pub async fn acquire_subscription(
        &self,
        pubkey: &Pubkey,
        reason: SubscriptionReason,
    ) -> RemoteAccountProviderResult<()> {
        self.acquire_subscription_with_mode(
            pubkey,
            reason,
            false,
            SubscriptionRegistrationOrigin::Internal,
        )
        .await
    }

    async fn acquire_subscription_with_origin(
        &self,
        pubkey: &Pubkey,
        reason: SubscriptionReason,
        origin: SubscriptionRegistrationOrigin,
    ) -> RemoteAccountProviderResult<()> {
        self.acquire_subscription_with_mode(pubkey, reason, false, origin).await
    }

    pub async fn ensure_subscription(
        &self,
        pubkey: &Pubkey,
        reason: SubscriptionReason,
    ) -> RemoteAccountProviderResult<()> {
        self.acquire_subscription_with_mode(
            pubkey,
            reason,
            true,
            SubscriptionRegistrationOrigin::Internal,
        )
        .await
    }

    async fn acquire_subscription_with_mode(
        &self,
        pubkey: &Pubkey,
        reason: SubscriptionReason,
        skip_existing_reason: bool,
        origin: SubscriptionRegistrationOrigin,
    ) -> RemoteAccountProviderResult<()> {
        let subscription_key_lock = self.subscription_key_lock(pubkey).await;
        let _subscription_guard = subscription_key_lock.lock().await;

        let mut ownership = self.subscription_ownership.lock().await;
        if let Some(existing) = ownership.get_mut(pubkey) {
            if !skip_existing_reason || !existing.contains(reason) {
                existing.acquire(reason);
            }
            self.subscribed_accounts.add(*pubkey);
            inc_chainlink_subscription_registration_accounts(
                origin,
                reason.into(),
                SubscriptionRegistrationOutcome::AlreadyPresent,
            );
            return Ok(());
        }
        drop(ownership);

        self.register_subscription(pubkey, reason, origin.clone()).await?;

        let mut ownership = self.subscription_ownership.lock().await;
        ownership.entry(*pubkey).or_default().acquire(reason);
        Ok(())
    }

    pub async fn release_single_subscription(
        &self,
        pubkey: &Pubkey,
        reason: SubscriptionReason,
    ) -> RemoteAccountProviderResult<bool> {
        match self.release_subscription(pubkey, reason, ReleaseReason::One).await {
            Ok(unsubscribed) => Ok(unsubscribed),
            Err(error) => {
                warn!(%pubkey, ?error, "Failed to unsubscribe");
                Ok(false)
            }
        }
    }

    pub(crate) async fn release_subscription_reason_silently_for_delegated_account(
        &self,
        pubkey: &Pubkey,
        reason: SubscriptionReason,
        watch: Option<u64>,
    ) -> RemoteAccountProviderResult<bool> {
        self.release_subscription(pubkey, reason, ReleaseReason::All { watch }).await
    }

    async fn release_subscription(
        &self,
        pubkey: &Pubkey,
        reason: SubscriptionReason,
        release: ReleaseReason,
    ) -> RemoteAccountProviderResult<bool> {
        let _subscription = self.lock_subscription(pubkey).await;
        if self.subscribed_accounts.is_internally_managed(pubkey) {
            inc_chainlink_subscription_release_accounts(
                reason.into(),
                SubscriptionReleaseOutcome::RetainedIntentionally,
            );
            return Ok(false);
        }

        let (all, watch, cleanup_source) = match release {
            ReleaseReason::One => (false, None, SubscriptionCleanupSource::NormalRelease),
            ReleaseReason::All { watch } => (
                true,
                watch,
                SubscriptionCleanupSource::DelegatedAccountSilent,
            ),
        };
        let record_absent = || {
            inc_chainlink_subscription_release_accounts(
                reason.into(),
                SubscriptionReleaseOutcome::AlreadyAbsent,
            );
            if all {
                inc_chainlink_subscription_cleanup_accounts(
                    cleanup_source,
                    SubscriptionCleanupOutcome::AlreadyAbsent,
                );
            }
        };

        {
            let mut owners = self.subscription_ownership.lock().await;
            let Some(owner) = owners.get_mut(pubkey) else {
                record_absent();
                return Ok(false);
            };
            if let Some(watch) = watch
                && owner.undelegation_watch() != Some(watch)
            {
                return Ok(false);
            }

            let refs = owner.reasons.get(&reason).copied().unwrap_or_default();
            let releases_cache =
                all && reason == SubscriptionReason::DirectAccount && owner.cached_direct;
            if refs == 0 && !releases_cache {
                record_absent();
                return Ok(false);
            }

            let keeps_watch = (owner.cached_direct && !releases_cache)
                || (!all && refs > 1)
                || owner.reasons.keys().any(|owner_reason| *owner_reason != reason);
            if keeps_watch {
                if all {
                    owner.release_all(reason);
                    if reason == SubscriptionReason::UndelegationTracking
                        && owner.contains(SubscriptionReason::DirectAccount)
                    {
                        owner.recovered_at = Some(Instant::now());
                    }
                    inc_chainlink_subscription_cleanup_accounts(
                        cleanup_source,
                        SubscriptionCleanupOutcome::RetainedIntentionally,
                    );
                } else {
                    owner.release(reason);
                }
                inc_chainlink_subscription_release_accounts(
                    reason.into(),
                    SubscriptionReleaseOutcome::RetainedOtherReasons,
                );
                return Ok(false);
            }
        }

        // Keep the exact final owner until the transport confirms removal.
        // A failed or cancelled unsubscribe must remain repairable.
        let (release_outcome, cleanup_outcome, result) =
            match self.pubsub_client.unsubscribe(*pubkey).await {
                Ok(()) => (
                    SubscriptionReleaseOutcome::Unsubscribed,
                    SubscriptionCleanupOutcome::Unsubscribed,
                    Ok(true),
                ),
                Err(RemoteAccountProviderError::AccountSubscriptionDoesNotExist(_)) => (
                    SubscriptionReleaseOutcome::AlreadyAbsent,
                    SubscriptionCleanupOutcome::AlreadyAbsent,
                    Ok(false),
                ),
                Err(error) => (
                    SubscriptionReleaseOutcome::UnsubscribeFailed,
                    SubscriptionCleanupOutcome::UnsubscribeFailed,
                    Err(error),
                ),
            };
        if result.is_ok() {
            let mut owners = self.subscription_ownership.lock().await;
            self.subscribed_accounts.remove(pubkey);
            owners.remove(pubkey);
        }
        inc_chainlink_subscription_release_accounts(reason.into(), release_outcome);
        inc_chainlink_subscription_cleanup_accounts(cleanup_source, cleanup_outcome);
        result
    }

    /// Subscribe to program account updates
    #[instrument(skip(self))]
    pub async fn subscribe_program(&self, program_id: Pubkey) -> RemoteAccountProviderResult<()> {
        self.pubsub_client.subscribe_program(program_id).await
    }

    /// Unsubscribe from an account
    #[instrument(skip(self))]
    pub async fn unsubscribe(&self, pubkey: &Pubkey) -> RemoteAccountProviderResult<()> {
        let subscription_key_lock = self.subscription_key_lock(pubkey).await;
        let _subscription_guard = subscription_key_lock.lock().await;
        self.unsubscribe_locked(pubkey).await
    }

    async fn unsubscribe_locked(&self, pubkey: &Pubkey) -> RemoteAccountProviderResult<()> {
        if self.subscribed_accounts.is_internally_managed(pubkey) {
            warn!(pubkey = %pubkey, "Tried to unsubscribe an internally managed account");
            inc_chainlink_subscription_cleanup_accounts(
                SubscriptionCleanupSource::ManualUnsubscribe,
                SubscriptionCleanupOutcome::RetainedIntentionally,
            );
            return Ok(());
        }

        if !self.subscribed_accounts.contains(pubkey) {
            trace!(pubkey = %pubkey, "Already unsubscribed from pubsub tracking");
            inc_chainlink_subscription_cleanup_accounts(
                SubscriptionCleanupSource::ManualUnsubscribe,
                SubscriptionCleanupOutcome::AlreadyAbsent,
            );
            return Ok(());
        }

        match self.pubsub_client.unsubscribe(*pubkey).await {
            Ok(()) => {
                inc_chainlink_subscription_cleanup_accounts(
                    SubscriptionCleanupSource::ManualUnsubscribe,
                    SubscriptionCleanupOutcome::Unsubscribed,
                );
            }
            Err(RemoteAccountProviderError::AccountSubscriptionDoesNotExist(_)) => {
                inc_chainlink_subscription_cleanup_accounts(
                    SubscriptionCleanupSource::ManualUnsubscribe,
                    SubscriptionCleanupOutcome::AlreadyAbsent,
                );
            }
            Err(err) => {
                inc_chainlink_subscription_cleanup_accounts(
                    SubscriptionCleanupSource::ManualUnsubscribe,
                    SubscriptionCleanupOutcome::UnsubscribeFailed,
                );
                return Err(err);
            }
        }

        let mut owners = self.subscription_ownership.lock().await;
        self.subscribed_accounts.remove(pubkey);
        owners.remove(pubkey);
        Ok(())
    }

    /// Releases a reason without restoring ownership after an unsubscribe
    /// failure. This is used when a bounded owner has already discarded its
    /// entry and must not leave an orphaned protected subscription behind.
    pub(crate) async fn forget_subscription_reason(
        &self,
        pubkey: &Pubkey,
        reason: SubscriptionReason,
    ) {
        let _subscription = self.lock_subscription(pubkey).await;
        self.forget_ownership_locked(pubkey, |owner| owner.release(reason)).await;
    }

    // Forget desired ownership before trying the transport: if it fails,
    // reconciliation must remove the leftover watch rather than restore it.
    async fn forget_ownership_locked(
        &self,
        pubkey: &Pubkey,
        release: impl FnOnce(&mut SubscriptionOwnership),
    ) {
        let now_unowned = {
            let mut ownership = self.subscription_ownership.lock().await;
            let Some(existing) = ownership.get_mut(pubkey) else {
                return;
            };
            release(existing);
            let empty = existing.is_empty();
            if empty {
                ownership.remove(pubkey);
                self.subscribed_accounts.remove(pubkey);
            }
            empty
        };
        if now_unowned {
            let _ = subscription_reconciler::unsubscribe_account(
                *pubkey,
                &self.pubsub_client,
                SubscriptionCleanupSource::NormalRelease,
            )
            .await;
        }
    }

    /// Prefers gRPC-only coverage while retaining existing coverage if the
    /// transport cannot safely apply that preference.
    pub(crate) async fn prefer_grpc_subscription(&self, pubkey: &Pubkey) {
        if let Err(err) = self.pubsub_client.prefer_grpc_subscription(*pubkey).await {
            debug!(
                pubkey = %pubkey,
                error = ?err,
                "Keeping full subscription coverage; gRPC-only preference not applied"
            );
        }
    }

    /// Fetches a byte range of an account via `dataSlice`, retrying until the
    /// response context reaches `min_context_slot` so the caller never acts on
    /// pre-notification state. Returns `None` if the account does not exist.
    pub(crate) async fn get_account_data_slice(
        &self,
        pubkey: &Pubkey,
        offset: usize,
        length: usize,
        min_context_slot: u64,
    ) -> RemoteAccountProviderResult<Option<Vec<u8>>> {
        let mut last_err = String::new();
        for attempt in 1..=DATA_SLICE_FETCH_MAX_ATTEMPTS {
            let config = RpcAccountInfoConfig {
                commitment: Some(self.rpc_client.commitment()),
                // The context slot is verified locally below; passing
                // min_context_slot would surface provider-specific errors
                // instead of a plain lagging context.
                min_context_slot: None,
                encoding: Some(UiAccountEncoding::Base64),
                data_slice: Some(UiDataSliceConfig { offset, length }),
            };
            match time::timeout(
                RPC_FETCH_TIMEOUT,
                self.rpc_client.get_account_with_config(pubkey, config),
            )
            .await
            {
                Ok(Ok(response)) => {
                    if response.context.slot >= min_context_slot {
                        return Ok(response.value.map(|account| account.data));
                    }
                    last_err = format!(
                        "context slot {} below min {}",
                        response.context.slot, min_context_slot
                    );
                }
                Ok(Err(err)) => last_err = format!("{err:?}"),
                Err(_) => last_err = format!("timeout after {}ms", RPC_FETCH_TIMEOUT.as_millis()),
            }
            if attempt < DATA_SLICE_FETCH_MAX_ATTEMPTS {
                time::sleep(RPC_FETCH_RETRY_DELAY).await;
            }
        }
        Err(RemoteAccountProviderError::AccountDataSliceFetchFailed(
            *pubkey,
            min_context_slot,
            last_err,
        ))
    }

    /// Tries to fetch the given accounts from RPC.
    /// NOTE: if we get an RPC error we just log it and give up since there is no
    ///       obvious way how to handle this even if we were to bubble the error up.
    /// Any action that depends on those accounts to be there will fail.
    /// NOTE: this is not used during subscription updates since we receive the data
    ///       as part of that update, thus we won't have stale data issues.
    #[allow(clippy::too_many_arguments)]
    fn fetch(
        &self,
        pubkeys: Vec<Pubkey>,
        generations: HashMap<Pubkey, FetchingAccountGeneration>,
        mark_empty_if_not_found: Option<&[Pubkey]>,
        min_context_slot: u64,
        fetch_context: AccountFetchContext,
    ) {
        let rpc_client = self.rpc_client.clone();
        let fetching_accounts = self.fetching_accounts.clone();
        let commitment = self.rpc_client.commitment();
        let mark_empty_if_not_found = mark_empty_if_not_found.unwrap_or(&[]).to_vec();
        tokio::spawn(async move {
            use RemoteAccount::*;

            let mut pubkeys = pubkeys;
            let fetch_started_at = Instant::now();
            // Helper to notify all pending requests of fetch failure
            let notify_error = |pubkeys: &[Pubkey], error_msg: &str| {
                let mut fetching = fetching_accounts.lock();
                warn!(
                    pubkey_count = pubkeys.len(),
                    pubkeys = %pubkeys_str(pubkeys),
                    min_context_slot = min_context_slot,
                    commitment = ?commitment,
                    fetch_entrypoint = %fetch_context.entrypoint(),
                    fetch_reason = %fetch_context.reason(),
                    elapsed_ms = fetch_started_at.elapsed().as_millis() as u64,
                    error = %error_msg,
                    "{error_msg}"
                );
                inc_account_fetches_failed(pubkeys.len() as u64);

                for pubkey in pubkeys {
                    // Update metrics
                    // Remove pending requests and send error
                    if let Some(generation) = generations.get(pubkey).copied()
                        && let Some(state) = remove_fetching_account_if_generation_matches(
                            &mut fetching,
                            pubkey,
                            generation,
                        )
                    {
                        observe_chainlink_pending_fetch_owner_duration_seconds_with_context(
                            state.fetch_context,
                            ChainlinkPendingFetchLayer::RemoteAccountProvider,
                            ChainlinkPendingFetchOutcome::OwnerFailed,
                            state.owner_started_at.elapsed().as_secs_f64(),
                        );
                        for sender in state.waiters {
                            let error = RemoteAccountProviderError::AccountResolutionsFailed(
                                format!("{}: {}", pubkey, error_msg),
                            );
                            let _ = sender.send(Err(error));
                        }
                    }
                }
            };

            let mut remaining_retries: u64 = RPC_FETCH_MAX_RETRIES;

            if tracing::enabled!(Level::TRACE) {
                trace!(pubkeys = pubkeys_str(&pubkeys), "Fetching accounts");
            }

            let (response_slot, response_value) = loop {
                {
                    let fetching = fetching_accounts.lock();
                    pubkeys.retain(|pubkey| {
                        fetching
                            .get(pubkey)
                            .is_some_and(|state| generations.get(pubkey) == Some(&state.generation))
                    });
                }
                if pubkeys.is_empty() {
                    return;
                }
                if remaining_retries == 0 {
                    let err_msg = format!(
                        "Max retries {RPC_FETCH_MAX_RETRIES} reached, giving up on fetching accounts: {pubkeys:?}"
                    );
                    notify_error(&pubkeys, &err_msg);
                    return;
                }
                // We provide the min_context slot in order to _force_ the RPC to update
                // its account cache. Otherwise we could just keep fetching the accounts
                // until the context slot is high enough.
                metrics::inc_remote_account_provider_a_count();
                match time::timeout(RPC_FETCH_TIMEOUT, async {
                    let config = RpcAccountInfoConfig {
                        commitment: Some(commitment),
                        min_context_slot: Some(min_context_slot),
                        encoding: Some(UiAccountEncoding::Base64Zstd),
                        data_slice: None,
                    };

                    if pubkeys.len() == 1 {
                        rpc_client
                            .get_account_with_config(&pubkeys[0], config)
                            .await
                            .map(|res| (res.context.slot, vec![res.value]))
                    } else {
                        rpc_client
                            .get_multiple_accounts_with_config(&pubkeys, config)
                            .await
                            .map(|res| (res.context.slot, res.value))
                    }
                })
                .await
                {
                    Ok(Ok((slot, value))) if slot >= min_context_slot => break (slot, value),
                    Ok(Ok((slot, _))) => {
                        trace!("Response slot {slot} < {min_context_slot}. Retrying...");
                    }
                    Ok(Err(err)) if is_min_context_slot_retryable(&err) => {
                        trace!(
                            "Fetching accounts hit lagging context slot {min_context_slot} for {commitment:?}: {err:?}"
                        );
                    }
                    Ok(Err(err)) => {
                        let err_msg = match err.kind.as_ref() {
                            ErrorKind::RpcError(error) => format!(
                                "RpcError fetching accounts {}: {error:?}",
                                pubkeys_str(&pubkeys)
                            ),
                            _ => format!(
                                "RpcError fetching accounts {}: {err:?}",
                                pubkeys_str(&pubkeys)
                            ),
                        };
                        notify_error(&pubkeys, &err_msg);
                        return;
                    }
                    Err(_) => {
                        let attempt = RPC_FETCH_MAX_RETRIES - remaining_retries + 1;
                        warn!(
                            pubkey_count = pubkeys.len(),
                            pubkeys = %pubkeys_str(&pubkeys),
                            attempt,
                            max_retries = RPC_FETCH_MAX_RETRIES,
                            remaining_retries = remaining_retries.saturating_sub(1),
                            timeout_ms = RPC_FETCH_TIMEOUT.as_millis() as u64,
                            elapsed_ms = fetch_started_at.elapsed().as_millis() as u64,
                            min_context_slot,
                            ?commitment,
                            fetch_entrypoint = %fetch_context.entrypoint(),
                            fetch_reason = %fetch_context.reason(),
                            "RPC call timeout. Retrying..."
                        );
                        trace!("RPC call timed out");
                    }
                };
                remaining_retries -= 1;
                if remaining_retries > 0 {
                    time::sleep(RPC_FETCH_RETRY_DELAY).await;
                }
            };

            if response_value.len() != pubkeys.len() {
                let err_msg = format!(
                    "RPC returned {} account results for {} requested accounts: {}",
                    response_value.len(),
                    pubkeys.len(),
                    pubkeys_str(&pubkeys)
                );
                notify_error(&pubkeys, &err_msg);
                return;
            }

            let mut found_count = 0u64;
            let mut not_found_count = 0u64;

            let remote_accounts: Vec<RemoteAccount> = pubkeys
                .iter()
                .zip(response_value)
                .map(|(pubkey, acc)| match acc {
                    Some(value) => {
                        found_count += 1;
                        RemoteAccount::from_fresh_account(
                            value,
                            response_slot,
                            RemoteAccountUpdateSource::Fetch,
                        )
                    }
                    None if mark_empty_if_not_found.contains(pubkey) => {
                        not_found_count += 1;
                        inc_chainlink_empty_placeholder_accounts_total_with_context(
                            fetch_context.clone(),
                            ChainlinkEmptyPlaceholderStage::ConvertedToEmpty,
                            Outcome::Success,
                        );
                        let account = AccountBuilder::default()
                            .mode(AccountMode::Missing)
                            .slot(response_slot);
                        RemoteAccount::from_fresh_account_builder(
                            account,
                            RemoteAccountUpdateSource::Fetch,
                        )
                    }
                    None => {
                        not_found_count += 1;
                        NotFound(response_slot)
                    }
                })
                .collect();

            // Update metrics for successful RPC fetch
            inc_account_fetches_success(pubkeys.len() as u64);
            inc_account_fetches_found_with_context(fetch_context.clone(), found_count);
            inc_account_fetches_not_found_with_context(fetch_context.clone(), not_found_count);

            if tracing::enabled!(Level::TRACE) {
                let pubkeys =
                    pubkeys.iter().map(|pk| pk.to_string()).collect::<Vec<_>>().join(", ");
                trace!(
                    pubkeys = %pubkeys, remote_accounts = ?remote_accounts, "Fetched, notifying pending requests"
                );
            }

            // Notify all pending requests with fetch results (unless subscription override occurred)
            for (pubkey, remote_account) in pubkeys.iter().zip(remote_accounts.iter()) {
                let waiters = {
                    let mut fetching = fetching_accounts.lock();
                    // Remove from fetching and get pending requests
                    // Note: the account might have been resolved by a
                    // subscription update already or replaced by a newer owner.
                    let Some(generation) = generations.get(pubkey).copied() else {
                        continue;
                    };
                    if let Some(state) = remove_fetching_account_if_generation_matches(
                        &mut fetching,
                        pubkey,
                        generation,
                    ) {
                        observe_chainlink_pending_fetch_owner_duration_seconds_with_context(
                            state.fetch_context,
                            ChainlinkPendingFetchLayer::RemoteAccountProvider,
                            ChainlinkPendingFetchOutcome::OwnerSucceeded,
                            state.owner_started_at.elapsed().as_secs_f64(),
                        );
                        state.waiters
                    } else {
                        inc_chainlink_pending_fetch_accounts_with_context(
                            fetch_context.clone(),
                            ChainlinkPendingFetchLayer::RemoteAccountProvider,
                            ChainlinkPendingFetchOutcome::RpcFetchCompletedAfterUpdate,
                            1,
                        );
                        // Account was already resolved or replaced, skip.
                        if tracing::enabled!(Level::TRACE) {
                            trace!(
                                "Account {pubkey} generation {generation} was already resolved or replaced"
                            );
                        }
                        continue;
                    }
                };

                // Send the fetch result to all waiting requests
                for request in waiters {
                    let _ = request.send(Ok(remote_account.clone()));
                }
            }
        });
    }
}

fn is_min_context_slot_retryable(err: &solana_rpc_client_api::client_error::Error) -> bool {
    match err.kind.as_ref() {
        // Providers also report a lagging context as a ForUser error.
        ErrorKind::RpcError(RpcError::ForUser(_)) => true,
        ErrorKind::RpcError(RpcError::RpcResponseError { code, .. }) => {
            *code == JSON_RPC_SERVER_ERROR_MIN_CONTEXT_SLOT_NOT_REACHED
                || *code == HELIUS_CONTEXT_SLOT_NOT_REACHED
        }
        ErrorKind::Custom(message) => message.to_ascii_lowercase().contains("minimum context slot"),
        _ => false,
    }
}

fn remove_fetching_account_if_generation_matches(
    fetching: &mut HashMap<Pubkey, FetchingAccountState>,
    pubkey: &Pubkey,
    generation: FetchingAccountGeneration,
) -> Option<FetchingAccountState> {
    match fetching.entry(*pubkey) {
        Entry::Occupied(entry) if entry.get().generation == generation => Some(entry.remove()),
        _ => None,
    }
}

fn all_slots_match(accs: &[RemoteAccount]) -> bool {
    let Some((first, rest)) = accs.split_first() else {
        return true;
    };
    let slot = first.slot();
    rest.iter().all(|acc| acc.slot() == slot)
}

enum SlotsMatchResult {
    Match,
    Mismatch,
    MatchButBelowMinContextSlot(u64),
}

/// Raises the min-context floor to the highest slot of any found account:
/// state observed at slot S must never be superseded by an older view.
fn raised_min_context_slot(min_context_slot: Option<u64>, accs: &[RemoteAccount]) -> Option<u64> {
    let max_found_slot = accs.iter().filter(|acc| acc.is_found()).map(|acc| acc.slot()).max();
    match (min_context_slot, max_found_slot) {
        (Some(min), Some(found)) => Some(min.max(found)),
        (None, Some(found)) => Some(found),
        (min, None) => min,
    }
}

fn slots_match_and_meet_min_context(
    accs: &[RemoteAccount],
    min_context_slot: Option<u64>,
) -> SlotsMatchResult {
    if !all_slots_match(accs) {
        return SlotsMatchResult::Mismatch;
    }

    if let Some(min_slot) = min_context_slot {
        let respect_slot = accs.first().is_none_or(|first_acc| first_acc.slot() >= min_slot);
        if respect_slot {
            SlotsMatchResult::Match
        } else {
            SlotsMatchResult::MatchButBelowMinContextSlot(min_slot)
        }
    } else {
        SlotsMatchResult::Match
    }
}

fn account_slots(accs: &[RemoteAccount]) -> Vec<u64> {
    accs.iter().map(|acc| acc.slot()).collect()
}

fn pubkeys_str(pubkeys: &[Pubkey]) -> String {
    pubkeys.iter().map(|pk| pk.to_string()).collect::<Vec<_>>().join(", ")
}

#[cfg(any(test, feature = "dev-context"))]
impl<T: ChainRpcClient, U: ChainPubsubClient> RemoteAccountProvider<T, U> {
    /// Get a reference to the pubsub client for tests and dev tooling.
    pub fn pubsub_client(&self) -> &U {
        &self.pubsub_client
    }
}

impl<T: ChainRpcClient, U: ChainPubsubClient> RemoteAccountProvider<T, U> {
    pub(crate) async fn undelegation_watch(&self, pubkey: &Pubkey) -> Option<u64> {
        self.subscription_ownership.lock().await.get(pubkey)?.undelegation_watch()
    }

    pub(crate) async fn has_subscription_reason(
        &self,
        pubkey: &Pubkey,
        reason: SubscriptionReason,
    ) -> bool {
        self.subscription_ownership
            .lock()
            .await
            .get(pubkey)
            .is_some_and(|ownership| ownership.contains(reason))
    }

    pub(crate) async fn has_any_subscription_reason<'a, I>(
        &self,
        pubkeys: I,
        reason: SubscriptionReason,
    ) -> bool
    where
        I: IntoIterator<Item = &'a Pubkey>,
    {
        let subscription_ownership = self.subscription_ownership.lock().await;
        pubkeys.into_iter().any(|pubkey| {
            subscription_ownership
                .get(pubkey)
                .is_some_and(|ownership| ownership.contains(reason))
        })
    }
}

#[cfg(test)]
impl<T: ChainRpcClient, U: ChainPubsubClient> RemoteAccountProvider<T, U> {
    /// Check if an account is currently pending (being fetched).
    pub(crate) fn is_pending(&self, pubkey: &Pubkey) -> bool {
        let fetching = self.fetching_accounts.lock();
        fetching.contains_key(pubkey)
    }
}

#[cfg(any(test, feature = "dev-context"))]
impl RemoteAccountProvider<ChainRpcClientImpl, ChainPubsubClientImpl> {
    pub fn rpc_client(&self) -> &solana_rpc_client::nonblocking::rpc_client::RpcClient {
        &self.rpc_client.rpc_client
    }
}

#[cfg(any(test, feature = "dev-context"))]
impl RemoteAccountProvider<ChainRpcClientImpl, SubMuxClient<ChainPubsubClientImpl>> {
    pub fn rpc_client(&self) -> &solana_rpc_client::nonblocking::rpc_client::RpcClient {
        &self.rpc_client.rpc_client
    }
}

#[cfg(any(test, feature = "dev-context"))]
impl RemoteAccountProvider<ChainRpcClientImpl, SubMuxClient<ChainUpdatesClient>> {
    pub fn rpc_client(&self) -> &solana_rpc_client::nonblocking::rpc_client::RpcClient {
        &self.rpc_client.rpc_client
    }
}
