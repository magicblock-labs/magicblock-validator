use std::{mem, time::Duration};

use ahash::AHashMap;
use delegation_program_api::{
    pda::undelegation_request_pda_from_delegated_account, state::UndelegationRequest,
};
use engine::Engine;
use futures::{SinkExt, StreamExt};
use nucleus::shutdown::{Service, ShutdownManager, ShutdownReason};
use solana_account::AccountBuilder;
use solana_pubkey::Pubkey;
use solana_sdk_ids::sysvar::clock;
use tokio::{
    sync::mpsc::{self, UnboundedReceiver},
    time::{self, Instant},
};
use tracing::error;
use yellowstone_grpc_client::{
    ClientTlsConfig, GeyserGrpcClient, GeyserGrpcClientError, GeyserStream, SubscribeRequestSink,
};
use yellowstone_grpc_proto::{
    cuckoo::CompressedAccountFilterSet,
    geyser::subscribe_update::UpdateOneof,
    prelude::*,
    tonic::{self, codec::CompressionEncoding},
};

use super::{Error, Event, Result, StreamConfig, matcher::Matcher, transaction};
use crate::metrics::{self, ActiveSession, Transport};
use crate::{AccountSubscription, delegation};

/// Account-subscription changes processed by one Yellowstone stream.
pub(crate) enum Command {
    /// Newly tracked keys wait for the duplication delay before entering the filter.
    Track {
        sub: AccountSubscription,
        /// Identifies the subscription that may accept the filter confirmation.
        generation: u64,
    },
    /// Stops forwarding updates on receipt; filter removal waits for a rebuild.
    Remove(Pubkey),
}

/// Handle for a running session. Commands never wait for the remote stream.
pub(crate) struct Client {
    commands: mpsc::UnboundedSender<Command>,
    hostname: Option<Box<str>>,
}

impl Client {
    pub(crate) fn hostname(&self) -> Option<&str> {
        self.hostname.as_deref()
    }

    pub(crate) fn command(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

/// Account subscriptions and delegation matching for one Yellowstone provider stream.
pub(crate) struct Session {
    id: usize,
    config: StreamConfig,
    /// Account filter sent to Yellowstone; may retain removed keys until the next rebuild.
    pub(super) retained_filter: CompressedAccountFilterSet,
    /// Accounts to track, including WebSocket subscriptions still waiting for their gRPC copy.
    pub(super) desired: AHashMap<Pubkey, TrackedAccount>,
    /// Shares the latest observed chain slot with HTTP acquisition.
    engine: Engine,
    /// Last confirmed block seen by this provider, seeded once from the persisted watermark.
    replay_slot: u64,
    events: mpsc::Sender<Event>,
    matcher: Matcher,
}

/// WebSocket-acknowledged subscription waiting for or already included in the gRPC filter.
pub(super) struct TrackedAccount {
    pub(super) sub: AccountSubscription,
    /// Generation assigned by the coverage registry to reject stale confirmations.
    pub(super) generation: u64,
    /// Time the track command arrived, which starts the duplication delay.
    pub(super) tracked_at: Instant,
}

impl Session {
    /// Prepares tracking and delegation state without starting a service.
    pub(crate) fn new(
        id: usize,
        config: StreamConfig,
        engine: Engine,
        events: mpsc::Sender<Event>,
    ) -> Result<Self> {
        if config.duplication_delay.is_zero() {
            return Err(Error::InvalidDuplicationDelay);
        }
        Ok(Self {
            id,
            retained_filter: CompressedAccountFilterSet::with_capacity(u16::MAX as usize * 8)?,
            desired: AHashMap::new(),
            matcher: Matcher::new(engine.authority()),
            config,
            replay_slot: engine.accounts().chain_slot(),
            engine,
            events,
        })
    }

    /// Starts the prepared session under coordinated shutdown.
    pub(crate) fn start(self, manager: &mut ShutdownManager) -> Client {
        let (commands, requests) = mpsc::unbounded_channel();
        let hostname = self.config.endpoint.host_str().map(Box::from);
        manager.spawn_async(Service::ChainSyncGrpc(self.id), |shutdown| async move {
            tokio::select! {
                biased;
                _ = shutdown.signalled() => ShutdownReason::Signalled,
                result = self.run(requests) => match result {
                    Ok(()) => ShutdownReason::Unexpected,
                    Err(error) => ShutdownReason::Error(Box::new(error)),
                },
            }
        });
        Client { commands, hostname }
    }

    /// Reports lost coverage before reopening from this session's checkpoint.
    async fn run(mut self, mut commands: UnboundedReceiver<Command>) -> Result<()> {
        let mut backoff = RETRY_MIN;
        #[allow(clippy::disallowed_methods)]
        let retry = time::sleep(Duration::ZERO);
        tokio::pin!(retry);
        loop {
            tokio::select! {
                biased;
                _ = &mut retry => {}
                command = commands.recv() => {
                    let Some(command) = command else { return Ok(()) };
                    self.command(command);
                    continue;
                }
            }

            let result = match self.subscribe().await {
                Ok((sink, stream)) => {
                    let result = self.receive(sink, stream, &mut commands, &mut backoff).await;
                    self.send(Event::Lost(self.id)).await;
                    result
                }
                Err(error) => Err(error),
            };
            let Err(error) = result else { return Ok(()) };
            let retryable = recoverable(&error);
            metrics::transport_failed(Transport::Grpc);
            let provider = self.config.endpoint.host_str();
            error!(provider, retryable, %error, "gRPC session failed");
            if !retryable {
                return Err(error);
            }

            retry.as_mut().reset(Instant::now() + backoff);
            backoff = (backoff * 2).min(RETRY_MAX);
        }
    }

    /// Opens a confirmed stream. Only the opening request carries the replay cursor.
    async fn subscribe(&mut self) -> Result<(SubscribeRequestSink, GeyserStream)> {
        let mut builder = GeyserGrpcClient::build_from_shared(self.config.endpoint.to_string())?
            .x_token(self.config.token.clone())?
            .connect_timeout(TIMEOUT)
            .timeout(TIMEOUT)
            .accept_compressed(CompressionEncoding::Zstd)
            .max_decoding_message_size(MAX_MESSAGE_SIZE);
        if self.config.endpoint.scheme() == "https" {
            builder = builder.tls_config(ClientTlsConfig::new().with_native_roots())?;
        }
        // Defer dialing to the subscribe RPC so connection failures use the same retry path.
        let mut client = builder.connect_lazy()?;
        self.sync_filter()?;
        let from_slot =
            (self.replay_slot != 0).then(|| self.replay_slot.saturating_sub(REPLAY_OVERLAP).max(1));
        let request = self.request(from_slot);
        client.subscribe_with_request(Some(request)).await.map_err(Into::into)
    }

    /// Processes one subscription and reports coverage only for entries sent to Yellowstone.
    async fn receive(
        &mut self,
        mut sink: SubscribeRequestSink,
        mut stream: GeyserStream,
        commands: &mut UnboundedReceiver<Command>,
        backoff: &mut Duration,
    ) -> Result<()> {
        let _active = ActiveSession::start(Transport::Grpc);
        self.matcher.reset();
        let mut tick = time::interval(self.config.duplication_delay);
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        tick.tick().await;
        let mut ready = false;
        loop {
            tokio::select! {
                command = commands.recv() => {
                    let Some(command) = command else { return Ok(()) };
                    if let Some((pubkey, generation)) = self.command(command)
                        && ready && self.retained_filter.contains(pubkey)
                    {
                        self.confirm(pubkey, generation).await;
                    }
                }
                _ = tick.tick(), if ready => {
                    if let Some(added) = self.sync_filter()? {
                        // Confirm coverage only after sending the filter to Yellowstone.
                        self.refresh(&mut sink).await?;
                        for (pubkey, generation) in added {
                            self.confirm(pubkey, generation).await;
                        }
                    }
                }
                update = stream.next() => {
                    let update = update.ok_or(Error::Closed)??;
                    if !ready && self.start_coverage(&update).await {
                        ready = true;
                        *backoff = RETRY_MIN;
                    }
                    self.process(update, &mut sink).await?;
                }
            }
        }
    }

    /// Waits for proof that Yellowstone applied the opening filter before reporting coverage.
    /// Earlier refreshes can replace the opening request and discard its replay cursor.
    async fn start_coverage(&mut self, update: &SubscribeUpdate) -> bool {
        let slot = match &update.update_oneof {
            Some(UpdateOneof::Account(account)) => account.slot,
            Some(UpdateOneof::Transaction(transaction)) => transaction.slot,
            Some(UpdateOneof::BlockMeta(block)) => block.slot,
            _ => return false,
        };
        // A cold stream can disconnect after delivering data but before sending block metadata.
        if self.replay_slot == 0 {
            self.replay_slot = slot;
        }
        for (&pubkey, entry) in &self.desired {
            if self.retained_filter.contains(pubkey) {
                self.confirm(pubkey, entry.generation).await;
            }
        }
        true
    }

    /// Routes relevant updates and answers provider pings; other update kinds are ignored.
    async fn process(
        &mut self,
        update: SubscribeUpdate,
        sink: &mut SubscribeRequestSink,
    ) -> Result<()> {
        match update.update_oneof {
            Some(UpdateOneof::Ping(_)) => self.ping(sink).await,
            Some(UpdateOneof::Account(account)) => {
                metrics::account_update_received(Transport::Grpc);
                self.account(account).await
            }
            Some(UpdateOneof::Transaction(transaction)) => self.transaction(transaction).await,
            Some(UpdateOneof::BlockMeta(block)) => {
                self.replay_slot = self.replay_slot.max(block.slot);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Resends the current filters without restarting replay.
    pub(super) async fn refresh(&mut self, sink: &mut SubscribeRequestSink) -> Result<()> {
        sink.send(self.request(None)).await.map_err(Into::into)
    }

    /// Answers a server ping without replacing the active filter.
    async fn ping(&mut self, sink: &mut SubscribeRequestSink) -> Result<()> {
        let request = SubscribeRequest {
            ping: Some(SubscribeRequestPing { id: PING_ID }),
            ..Default::default()
        };
        sink.send(request).await.map_err(Into::into)
    }

    /// Forwards confirmed DLP undelegations from successful transactions, including CPI.
    /// Ordinary undelegations must name this Engine's authority; timeout rollbacks are unfiltered.
    /// Account indices use static keys and any resolved lookup-table keys from the event metadata.
    async fn transaction(&mut self, update: SubscribeUpdateTransaction) -> Result<()> {
        self.matcher.set_slot(update.slot);
        let transaction = update.transaction.ok_or(Error::Protocol("missing transaction"))?;
        let accounts = transaction::undelegated_accounts(&transaction, self.engine.authority())?;
        if !accounts.is_empty() {
            let event = Event::Undelegated { accounts, slot: update.slot };
            self.send(event).await;
        }
        Ok(())
    }

    /// Updates desired tracking. Only the live subscription can confirm coverage.
    fn command(&mut self, command: Command) -> Option<(Pubkey, u64)> {
        match command {
            Command::Track { sub, generation } => {
                let entry = TrackedAccount {
                    sub,
                    generation,
                    tracked_at: Instant::now(),
                };
                self.desired.insert(sub.pubkey, entry);
                Some((sub.pubkey, generation))
            }
            Command::Remove(pubkey) => {
                self.desired.remove(&pubkey);
                None
            }
        }
    }

    /// Removes untracked keys and adds accounts whose duplication delay has elapsed.
    /// Returns newly added keys if the filter changed, or `None` if it did not.
    pub(super) fn sync_filter(&mut self) -> Result<Option<Vec<(Pubkey, u64)>>> {
        let remove: Vec<_> = self
            .retained_filter
            .iter()
            .map(|bytes| Pubkey::new_from_array(*bytes))
            .filter(|pubkey| !self.desired.contains_key(pubkey))
            .collect();
        for pubkey in &remove {
            self.retained_filter.remove(*pubkey);
        }
        let mut added = Vec::new();
        for (&pubkey, entry) in &self.desired {
            if !self.retained_filter.contains(pubkey)
                && entry.tracked_at.elapsed() >= self.config.duplication_delay
            {
                self.retained_filter.insert(pubkey)?;
                added.push((pubkey, entry.generation));
            }
        }
        Ok((!remove.is_empty() || !added.is_empty()).then_some(added))
    }

    /// Reports an account included in a sent filter; this is not a server acknowledgement.
    async fn confirm(&self, pubkey: Pubkey, generation: u64) {
        self.send(Event::Confirmed {
            stream: self.id,
            pubkey,
            generation,
        })
        .await;
    }

    /// Builds the live filters, including confirmed block metadata for the replay checkpoint.
    pub(super) fn request(&mut self, from_slot: Option<u64>) -> SubscribeRequest {
        let clock = SubscribeRequestFilterAccounts {
            account: vec![clock::ID.to_string()],
            ..Default::default()
        };
        let dlp_id = delegation_program_api::id().to_string();
        // Records are already DLP-owned. The matcher checks their authority before activation.
        let dlp = SubscribeRequestFilterAccounts {
            owner: vec![dlp_id.clone()],
            nonempty_txn_signature: Some(true),
            ..Default::default()
        };
        let releases = SubscribeRequestFilterTransactions {
            vote: Some(false),
            failed: Some(false),
            account_include: vec![dlp_id],
            ..Default::default()
        };
        let mut request = SubscribeRequest {
            commitment: Some(CommitmentLevel::Confirmed as i32),
            from_slot,
            accounts: [(CLOCK_FILTER.into(), clock), (CANDIDATES_FILTER.into(), dlp)].into(),
            blocks_meta: [(CHECKPOINT_FILTER.into(), Default::default())].into(),
            transactions: [(RELEASES_FILTER.into(), releases)].into(),
            ..Default::default()
        };
        if !self.retained_filter.is_empty() {
            self.retained_filter
                .insert_into_subscribe_request(&mut request, RETAINED_FILTER);
        }
        request
    }

    /// Advances the Clock watermark, forwards covered mirrors, and matches DLP lifecycle updates.
    /// Delegation account and record updates must match within the same observed slot.
    pub(super) async fn account(&mut self, update: SubscribeUpdateAccount) -> Result<()> {
        let slot = update.slot;
        self.matcher.set_slot(slot);
        let mut account = update.account.ok_or(Error::Protocol("missing account image"))?;
        let key = super::pubkey(&account.pubkey)?;
        if key == clock::ID {
            // Clock is not transaction-written; its context slot is the confirmed watermark.
            self.engine.accounts().advance_chain_slot(slot);
            metrics::grpc_clock_slot(self.id, slot);
        }
        let candidate = account.owner == delegation_program_api::id().as_ref();
        if let Some(desired) = self.desired.get(&key).filter(|_| self.retained_filter.contains(key))
        {
            let owner = super::pubkey(&account.owner)?;
            // Keep DLP-owned data for delegation matching after forwarding the account update.
            let data = if candidate {
                account.data.to_vec()
            } else {
                Vec::from(mem::take(&mut account.data))
            };
            let image = AccountBuilder::default()
                .owner(owner)
                .lamports(account.lamports)
                .executable(account.executable)
                .slot(slot)
                .data(data);
            let event = Event::Update {
                stream: self.id,
                sub: desired.sub,
                account: image,
            };
            self.send(event).await;
        }
        if !candidate || account.lamports == 0 {
            return Ok(());
        }
        // Yellowstone can borrow an unaligned protobuf field; DLP's zero-copy decoders
        // expect account data in an owned buffer, as provided by HTTP.
        let data = Vec::from(account.data);
        let request = UndelegationRequest::try_from_bytes_with_discriminator(&data)
            .ok()
            .map(|request| request.delegated_account)
            .filter(|pubkey| key == undelegation_request_pda_from_delegated_account(pubkey));
        if let Some(pubkey) = request {
            self.send(Event::UndelegationRequested { pubkey, slot }).await;
        }
        let delegation =
            delegation::record(&data).and_then(|record| self.matcher.record(key, &data, record));
        if let Some(delegation) = delegation {
            self.send(Event::Delegated(delegation)).await;
        }
        // Account data may parse as a record by coincidence. Consider both roles;
        // a match is valid only at the application's derived delegation-record address.
        if let Some(delegation) = self.matcher.account(key, account.lamports, data) {
            self.send(Event::Delegated(delegation)).await;
        }
        Ok(())
    }

    /// Worker shutdown drops delivery; the session is stopped by the same coordinated shutdown.
    async fn send(&self, event: Event) {
        let _ = self.events.send(event).await;
    }
}

const RETAINED_FILTER: &str = "retained";
const CLOCK_FILTER: &str = "clock";
const CHECKPOINT_FILTER: &str = "checkpoint";
const CANDIDATES_FILTER: &str = "candidates";
const RELEASES_FILTER: &str = "releases";
const PING_ID: i32 = 1;
const MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// Yellowstone transport request and connection budget.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Revisit the checkpoint boundary because updates within a block can arrive out of order.
const REPLAY_OVERLAP: u64 = 2;
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// Transport interruptions are retried; invalid configuration and stream data are terminal.
fn recoverable(error: &Error) -> bool {
    match error {
        Error::Client(GeyserGrpcClientError::TonicStatus(status)) | Error::Status(status) => {
            !matches!(
                status.code(),
                tonic::Code::Unauthenticated
                    | tonic::Code::PermissionDenied
                    | tonic::Code::InvalidArgument
            )
        }
        Error::Client(GeyserGrpcClientError::TransportError(_))
        | Error::Send(_)
        | Error::Closed => true,
        _ => false,
    }
}
