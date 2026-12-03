//! Synchronizes selected targets, resolving companions before action dependencies.

mod plan;
mod resolve;

use std::collections::{BTreeMap, BTreeSet};

use futures::future;
use solana_account::AccountBuilder;
use solana_pubkey::Pubkey;

use self::{
    plan::FetchPlan,
    resolve::{BatchOutcome, PendingDelegation, prepare_programs},
};
use crate::{
    AccountSubscription, ChainSync, ChainSyncAccount, Error, Result, SyncTarget,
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
    pending: BTreeSet<Pubkey>,
    /// Minimum response context slot, carried monotonically across dependency waves.
    floor: Option<u64>,
    /// HTTP entries fetched, including companions, nulls, and repeated primary fetches.
    count: u64,
}

impl<'engine> Acquisition<'engine> {
    /// Starts with no account-selection policy; every input target is already leased.
    pub(super) fn new(sync: &'engine ChainSync, floor: Option<u64>) -> Self {
        Self {
            sync,
            pending: BTreeSet::new(),
            floor,
            count: 0,
        }
    }

    /// Releases unfinished references on failure without retiring completed mirrors.
    pub(super) async fn run(mut self, targets: Vec<SyncTarget<'engine>>) -> Result<u64> {
        let _timer = metrics::time(Op::ChainSync);
        let result = self.acquire_waves(targets).await;
        self.sync.unsubscribe(self.pending).await;
        result.map(|()| self.count)
    }

    /// Acquires dependency waves in discovery order, then finalizes delegations deepest first.
    async fn acquire_waves(&mut self, mut targets: Vec<SyncTarget<'engine>>) -> Result<()> {
        let mut deferred = Vec::new();
        while !targets.is_empty() {
            // The initial request is depth zero; companion retries don't add a level.
            if deferred.len() > MAX_DEPENDENCY_DEPTH {
                return Err(Error::DependencyDepthExceeded);
            }
            let pending = self.resolve_wave(targets).await?;
            let mut next = BTreeMap::new();
            let mut ready = Vec::with_capacity(pending.len());
            for PendingDelegation { delegation, unsubscribe } in pending {
                let prepared = self.sync.prepare_delegation(delegation, &mut next).await?;
                ready.push((prepared, unsubscribe));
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
                target.subscribed = self.pending.contains(&target.accessor.pubkey());
            }
        }
        // Children must activate before the actions that requested their dependencies.
        for (prepared, unsubscribe) in deferred.into_iter().rev().flatten() {
            let pubkey = prepared.pubkey;
            self.sync.finalize_delegation(prepared).await?;
            if unsubscribe {
                self.release_references(&[pubkey]).await;
            }
        }
        Ok(())
    }

    /// Resolves a single wave, keeping leases across companion retries but not across waves.
    async fn resolve_wave(
        &mut self,
        mut targets: Vec<SyncTarget<'engine>>,
    ) -> Result<Vec<PendingDelegation>> {
        let mut pending = Vec::new();
        let mut raw_companions = BTreeMap::new();
        while !targets.is_empty() {
            let mut inputs = targets.into_iter().peekable();
            let mut next = Vec::new();
            let mut min_context_slot = None;
            while inputs.peek().is_some() {
                let plan = FetchPlan::next(&mut inputs);
                let outcome = self.fetch_batch(plan, &mut raw_companions).await?;
                next.extend(outcome.refetches);
                pending.extend(outcome.delegations);
                min_context_slot = min_context_slot.max(outcome.min_context_slot);
            }
            self.floor = self.floor.max(min_context_slot);
            targets = next;
        }
        // A raw companion may also be a leased primary in this wave. Acquire it
        // only now, before dependencies or actions can observe the projection.
        for (pubkey, account) in raw_companions {
            self.sync.engine.account(pubkey).await?.materialize(account, None).await?;
            self.release_references(&[pubkey]).await;
        }
        Ok(pending)
    }

    /// Subscribes before fetching and resolves one batch, staging raw companions for the wave.
    async fn fetch_batch(
        &mut self,
        plan: FetchPlan<'engine>,
        raw_companions: &mut BTreeMap<Pubkey, AccountBuilder>,
    ) -> Result<BatchOutcome<'engine>> {
        let sync = self.sync;
        self.pending.extend(sync.subscribe(&plan.subscriptions).await?);
        let mut fetched = sync.fetcher.fetch(&plan.keys, self.floor).await?;
        self.count += plan.keys.len() as u64;
        let prune = prepare_programs(&plan, &mut fetched, &sync.engine.rent())?;
        let projected = self.fetch_ata_companions(&plan, &fetched, raw_companions).await?;
        // Retire unused program subscriptions before transferring completed mirrors
        // out of cleanup ownership, including when a later target fails materialization.
        self.release_references(&prune).await;
        self.materialize_batch(plan.accounts, &mut fetched, projected).await
    }

    /// Releases remote references and removes them from failure cleanup.
    async fn release_references(&mut self, keys: &[Pubkey]) {
        self.sync.unsubscribe(keys.iter().copied()).await;
        for key in keys {
            self.pending.remove(key);
        }
    }

    /// Relinquishes failure cleanup for a completed target without sending transport commands.
    fn finish_target(&mut self, pubkey: Pubkey) {
        for sub in AccountSubscription::for_account(pubkey) {
            self.pending.remove(&sub.pubkey);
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
