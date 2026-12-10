//! Account work never borrows coverage: checks and retirement go through the responsive worker.

use engine::EngineError;
use nucleus::shutdown::Service;
use solana_account::{AccountBuilder, StateFlags};
use solana_pubkey::Pubkey;
use tokio::sync::{mpsc::UnboundedSender, oneshot};
use tracing::error;

use super::{
    Control,
    coverage::{Ticket, UpdateSource},
};
use crate::{
    AccountProperty, ChainSync, Result, SyncTarget,
    account::mirror,
    delegation::Delegation,
    grpc::UndelegatedAccount,
    metrics::{self, Op},
    program,
};

/// One logical operation occupies one scheduler slot until definitive completion or shutdown.
pub(super) enum Work {
    Update {
        source: UpdateSource,
        ticket: Ticket,
        update: Update,
    },
    Delegated(Delegation),
    UndelegationRequested {
        pubkey: Pubkey,
        slot: u64,
    },
    Undelegated {
        target: UndelegatedAccount,
        slot: u64,
    },
    Evict {
        pubkey: Pubkey,
        reason: Eviction,
    },
}

pub(super) enum Eviction {
    /// Honor a cache eviction only while the image is still outside the recency cache.
    CachePressure,
    /// Delete a mirror only if no other source still tracks it.
    CoverageLost,
    /// Like coverage loss, but preserve images newer than the failed activation.
    ActivationFailed(u64),
}

/// Ordinary images stay in their account lane; raw eATA observations require multi-account acquisition.
pub(super) enum Update {
    Mirror(AccountBuilder),
    Refresh(u64),
}

impl Work {
    /// Multi-account lifecycle and raw-eATA acquisition are barriers; other work has one local lane.
    pub(super) fn lane(&self) -> Option<Pubkey> {
        match self {
            Self::Update {
                ticket,
                update: Update::Mirror(_),
                ..
            } => Some(ticket.sub.local_pubkey()),
            Self::Evict { pubkey, .. } => Some(*pubkey),
            Self::Update { update: Update::Refresh(_), .. }
            | Self::Delegated(_)
            | Self::UndelegationRequested { .. }
            | Self::Undelegated { .. } => None,
        }
    }
}

/// The lane remains occupied even while an operation awaits worker-owned control state.
pub(super) struct Completion {
    pub(super) lane: Option<Pubkey>,
    pub(super) result: Result<()>,
    pub(super) fatal: bool,
}

/// Shared services plus a private control path, with at most one outstanding request per operation.
pub(super) struct Operations<'a> {
    pub(super) sync: &'a ChainSync,
    pub(super) controls: UnboundedSender<Control>,
}

impl Operations<'_> {
    pub(super) async fn execute(&self, work: Work) -> Completion {
        let lane = work.lane();
        let fatal = matches!(work, Work::Evict { .. });
        let (pubkey, message, provider, result) = match work {
            Work::Update { source, ticket, update } => {
                let (message, provider) = match source {
                    UpdateSource::WebSocket => ("WS update failed", None),
                    UpdateSource::Grpc(stream) => {
                        ("gRPC update failed", self.sync.grpc[stream].hostname())
                    }
                };
                (
                    ticket.sub.pubkey,
                    message,
                    provider,
                    self.apply(ticket, update).await,
                )
            }
            Work::Delegated(delegation) => {
                let pubkey = delegation.pubkey;
                let slot = delegation.account.read().slot();
                let result = self.on_delegation(delegation).await;
                if let Err(error) = &result {
                    error!(%pubkey, slot, %error, "Streamed delegation activation failed");
                }
                return Completion { lane, result, fatal };
            }
            Work::UndelegationRequested { pubkey, slot } => (
                pubkey,
                "undelegation scheduling failed",
                None,
                self.on_undelegation_request(pubkey, slot).await,
            ),
            Work::Undelegated { target, slot } => (
                target.pubkey,
                "undelegation failed",
                None,
                self.on_undelegation_confirmed(target, slot).await,
            ),
            Work::Evict { pubkey, reason } => (
                pubkey,
                "eviction failed",
                None,
                self.evict(pubkey, reason).await,
            ),
        };
        if let Err(error) = &result {
            error!(provider, %pubkey, %error, "{message}");
        }
        Completion { lane, result, fatal }
    }

    async fn control<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T>>) -> Control,
    ) -> Result<T> {
        let (reply, result) = oneshot::channel();
        let worker = Service::ChainSyncWorker;
        self.controls
            .send(make(reply))
            .map_err(|_| EngineError::ServiceUnavailable(worker))?;
        result.await.map_err(|_| EngineError::ServiceUnavailable(worker))?
    }

    /// Asks the worker to revoke all routes to a local account and queue transport removal.
    pub(super) async fn retire_tracking(&self, pubkey: Pubkey) -> Result<()> {
        self.control(|reply| Control::Retire { pubkey, reply }).await
    }

    /// Checks the reason-specific cache, freshness and coverage guards under the lease before deletion.
    pub(super) async fn evict(&self, pubkey: Pubkey, reason: Eviction) -> Result<()> {
        let accessor = self.sync.engine.account(pubkey).await?;
        let accessor = match reason {
            Eviction::CachePressure => accessor.into_cached_eviction(),
            Eviction::ActivationFailed(slot)
                if accessor.observed().is_some_and(|(_, observed)| observed > slot) =>
            {
                return Ok(());
            }
            Eviction::CoverageLost | Eviction::ActivationFailed(_) => accessor.into_eviction(),
        };
        let Some(accessor) = accessor else { return Ok(()) };
        if matches!(reason, Eviction::CachePressure) {
            // Keep the lease until removal is queued, before another caller can reacquire.
            self.retire_tracking(pubkey).await?;
        } else if self.control(|reply| Control::Covered { pubkey, reply }).await? {
            return Ok(());
        }
        accessor.delete().await?;
        Ok(())
    }

    /// Recheck the subscription generation after acquiring the lease.
    async fn apply(&self, ticket: Ticket, update: Update) -> Result<()> {
        let _timer = metrics::time(Op::Apply);
        let sub = ticket.sub;
        let accessor = self.sync.engine.account(sub.local_pubkey()).await?;
        if !self.control(|reply| Control::SubscriptionCurrent { ticket, reply }).await? {
            return Ok(());
        }
        let account = match update {
            Update::Mirror(account) => account,
            Update::Refresh(slot) => {
                let target = SyncTarget::new(accessor, AccountProperty::Readonly);
                self.sync.sync_leased(vec![target], Some(slot)).await?;
                return Ok(());
            }
        };
        let account = match sub.program {
            Some(_) => program::normalize_program_data(account, &self.sync.engine.rent())?,
            None if account.read().flags().contains(StateFlags::EXECUTABLE) => {
                program::normalize(account, None, &self.sync.engine.rent())?
            }
            None => mirror(account),
        };
        accessor.materialize(account, None).await?;
        Ok(())
    }
}
