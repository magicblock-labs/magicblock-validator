//! Synchronizes selected targets, resolving companions before action dependencies.

mod plan;
mod resolve;

use std::{
    collections::{BTreeMap, BTreeSet},
    mem::take,
};

use ahash::AHashSet;
use futures::future;
use solana_account::AccountBuilder;
use solana_pubkey::Pubkey;

use self::{plan::FetchPlan, resolve::prepare_programs};
use crate::{
    AccountSubscription, ChainSync, ChainSyncAccount, Error, Result, SyncTarget,
    delegation::Delegation,
    http::BatchKind,
    metrics::{self, Op},
    websocket::{Reference, Retention},
};

const MAX_DEPENDENCY_DEPTH: usize = 2;

/// State shared by primary fetches, companion fetches, and action dependencies.
pub(super) struct Acquisition<'engine> {
    /// Supplies transports, normalization policy, and materialization into Engine.
    sync: &'engine ChainSync,
    /// Newly acquired references still owned by failure cleanup, keyed by remote address.
    /// Reused resident references are excluded; completed mirrors keep their own coverage.
    failure_cleanup: BTreeSet<Pubkey>,
    /// One primary reference to release after activation, even if deferred in multiple waves.
    /// Includes reused subscriptions, unlike failure cleanup.
    release_on_activation: AHashSet<Pubkey>,
    /// Minimum response context slot, carried monotonically across dependency waves.
    floor: Option<u64>,
    /// HTTP entries fetched, including companions, nulls, and repeated primary fetches.
    count: u64,
    /// Primary passes entered across dependency waves, including passes that fail.
    rounds: usize,
}

/// Results accumulated across all batches and companion retries in one dependency wave.
#[derive(Default)]
struct Wave<'engine> {
    /// Leases retained for targets whose newly discovered role requires another fetch.
    refetches: Vec<SyncTarget<'engine>>,
    /// Highest response context slot among the targets to refetch.
    refetch_floor: Option<u64>,
    /// Raw images written after all primary leases in the wave are released.
    raw_companions: BTreeMap<Pubkey, AccountBuilder>,
    /// Delegations whose action dependencies must resolve before activation.
    delegations: Vec<Delegation>,
}

impl<'engine> Acquisition<'engine> {
    /// Starts with no account-selection policy; every input target is already leased.
    pub(super) fn new(sync: &'engine ChainSync, floor: Option<u64>) -> Self {
        Self {
            sync,
            failure_cleanup: BTreeSet::new(),
            release_on_activation: AHashSet::new(),
            floor,
            count: 0,
            rounds: 0,
        }
    }

    /// Releases unfinished references on failure without retiring completed mirrors.
    pub(super) async fn run(mut self, targets: Vec<SyncTarget<'engine>>) -> (Result<u64>, usize) {
        if targets.is_empty() {
            return (Ok(0), 0);
        }
        let _timer = metrics::time(Op::Acquisition);
        let result = self.acquire_waves(targets).await;
        self.sync.unsubscribe(self.failure_cleanup).await;
        (result.map(|()| self.count), self.rounds)
    }

    /// Acquires dependency waves in discovery order, then finalizes delegations deepest first.
    async fn acquire_waves(&mut self, mut targets: Vec<SyncTarget<'engine>>) -> Result<()> {
        let mut deferred = Vec::new();
        while !targets.is_empty() {
            // The initial request is depth zero; companion retries don't add a level.
            if deferred.len() > MAX_DEPENDENCY_DEPTH {
                metrics::activation_failed("dependency_depth_exceeded");
                return Err(Error::DependencyDepthExceeded);
            }
            let delegations = self.resolve_wave(targets).await?;
            let mut next = BTreeMap::new();
            let mut ready = Vec::with_capacity(delegations.len());
            for delegation in delegations {
                ready.push(self.sync.prepare_delegation(delegation, &mut next).await?);
            }
            deferred.push(ready);
            if next.is_empty() {
                break;
            }
            let requests = next
                .into_iter()
                .map(|(pubkey, property)| ChainSyncAccount { pubkey, property })
                .collect();
            targets = self.sync.lease_missing(requests).await?;
            for target in &mut targets {
                // A dependency may revisit a delegation already deferred by this acquisition.
                target.subscribed = self.failure_cleanup.contains(&target.accessor.pubkey());
            }
        }
        // Children must activate before the actions that requested their dependencies.
        for prepared in deferred.into_iter().rev().flatten() {
            let pubkey = prepared.pubkey;
            self.sync.finalize_delegation(prepared).await?;
            if self.release_on_activation.remove(&pubkey) {
                self.release_references(&[pubkey]).await;
            }
        }
        Ok(())
    }

    /// Resolves a single wave, keeping leases across companion retries but not across waves.
    async fn resolve_wave(
        &mut self,
        mut targets: Vec<SyncTarget<'engine>>,
    ) -> Result<Vec<Delegation>> {
        let mut wave = Wave::default();
        while !targets.is_empty() {
            self.rounds += 1;
            let mut inputs = targets.into_iter().peekable();
            while inputs.peek().is_some() {
                self.fetch_batch(FetchPlan::next(&mut inputs), &mut wave).await?;
            }
            self.floor = self.floor.max(wave.refetch_floor.take());
            targets = take(&mut wave.refetches);
        }
        // A raw companion may also be a leased primary in this wave. Acquire it
        // only now, before dependencies or actions can observe the projection.
        for (pubkey, account) in wave.raw_companions {
            self.sync.engine.account(pubkey).await?.materialize(account, None).await?;
            self.release_references(&[pubkey]).await;
        }
        Ok(wave.delegations)
    }

    /// Subscribes before fetching and resolves one batch, staging raw companions for the wave.
    async fn fetch_batch(
        &mut self,
        plan: FetchPlan<'engine>,
        wave: &mut Wave<'engine>,
    ) -> Result<()> {
        let sync = self.sync;
        self.failure_cleanup.extend(sync.subscribe(&plan.subscriptions).await?);
        let mut fetched = sync.fetcher.fetch(BatchKind::Primary, &plan.keys, self.floor).await?;
        self.count += plan.keys.len() as u64;
        let prune = prepare_programs(&plan, &mut fetched, &sync.engine.rent())?;
        let projected =
            self.fetch_ata_companions(&plan, &fetched, &mut wave.raw_companions).await?;
        // Retire unused program subscriptions before transferring completed mirrors
        // out of cleanup ownership, including when a later target fails materialization.
        self.release_references(&prune).await;
        self.materialize_batch(plan.accounts, &mut fetched, projected, wave).await
    }

    /// Releases remote references and removes them from failure cleanup.
    async fn release_references(&mut self, keys: &[Pubkey]) {
        self.sync.unsubscribe(keys.iter().copied()).await;
        for key in keys {
            self.failure_cleanup.remove(key);
        }
    }

    /// Relinquishes failure cleanup for a completed target without sending transport commands.
    fn finish_target(&mut self, pubkey: Pubkey) {
        for sub in AccountSubscription::for_account(pubkey) {
            self.failure_cleanup.remove(&sub.pubkey);
        }
    }
}

impl ChainSync {
    /// Waits for every request; partial failure releases only references acquired by this batch.
    async fn subscribe(
        &self,
        subscriptions: &[(AccountSubscription, Retention)],
    ) -> Result<Vec<Pubkey>> {
        let requests = subscriptions
            .iter()
            .map(|&(sub, retention)| self.websocket.subscribe(sub, retention));
        let mut subscribed = Vec::with_capacity(subscriptions.len());
        let mut failure = None;
        // Waiting for all results prevents a successful parallel request from going untracked.
        for ((subscription, _), result) in
            subscriptions.iter().zip(future::join_all(requests).await)
        {
            match result {
                Ok(Reference::Acquired) => subscribed.push(subscription.pubkey),
                Ok(Reference::Reused) => {}
                Err(error) => {
                    failure.replace(error);
                }
            }
        }
        if let Some(error) = failure {
            self.unsubscribe(subscribed).await;
            return Err(error.into());
        }
        Ok(subscribed)
    }

    /// Releases one reference per remote address, not per local destination.
    /// Disconnect and pool-shutdown errors are ignored during cleanup.
    pub(super) async fn unsubscribe(&self, keys: impl IntoIterator<Item = Pubkey>) {
        let pending = keys.into_iter().map(|key| self.websocket.unsubscribe(key));
        let _ = future::join_all(pending).await;
    }
}
