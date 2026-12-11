use std::collections::BTreeMap;

use delegation_program_api::pda::delegation_record_pda_from_delegated_account;
use engine::{AccountAccessor, EngineError};
use mbv_core::token_programs::{EATA_PROGRAM_ID, EphemeralAta};
use solana_account::{AccountBuilder, AccountMode, AccountSharedData, ReadableAccount};
use solana_pubkey::Pubkey;
use tracing::warn;

use super::{Eviction, Operations};
use crate::{
    AccountProperty, ChainSyncAccount, Error, Result, SyncTarget, ata,
    delegation::{self, Delegation},
    grpc::UndelegatedAccount,
    http::{self, BatchKind},
    metrics::{self, EnsureCaller, Op},
};

impl<'a> Operations<'a> {
    /// Routes a confirmed event to the local target, projecting canonical eATAs onto an ATA.
    pub(super) async fn on_delegation(&self, delegation: Delegation) -> Result<()> {
        let image = delegation.account.read();
        if let Some(backing) = ata::raw_data(delegation.pubkey, image.owner(), image.data()) {
            return self.project_delegated_eata(delegation, backing).await;
        }
        self.activate_streamed(delegation).await
    }

    /// Retires mirror coverage for the resolved target; evicts only a stale, uncovered mirror on failure.
    async fn activate_streamed(&self, delegation: Delegation) -> Result<()> {
        let pubkey = delegation.pubkey;
        let image = delegation.account.read();
        let slot = image.slot();
        let accessor = self.sync.engine.account(pubkey).await?;
        // An older or duplicate observation must not retire current coverage.
        if delegation::activation_superseded(&accessor, image.mode(), slot) {
            return Ok(());
        }
        self.retire_tracking(pubkey).await?;
        let result = if image.is(AccountMode::Magic) {
            // Confined accounts have no commit authority: no actions, dependencies, or rescue.
            accessor.materialize(delegation.account, None).await.map_err(Into::into)
        } else {
            // A nested dependency can need this address. Reacquire the lease
            // and recheck the live account only once dependencies are ready.
            drop(accessor);
            self.acquire_and_activate(delegation).await
        };
        // Leaving a retired mirror resident would make normal acquisition skip it.
        if result.is_err()
            && let Err(error) = self.evict(pubkey, Eviction::ActivationFailed(slot)).await
        {
            warn!(%pubkey, %error, "Failed to evict mirror after delegation failure");
        }
        result
    }

    /// Runs preparation and dependency acquisition before finalization. The initial lease is gone.
    async fn acquire_and_activate(&self, delegation: Delegation) -> Result<()> {
        let mut dependencies = BTreeMap::new();
        let prepared = self.sync.prepare_delegation(delegation, &mut dependencies).await?;
        self.sync
            .ensure_for(
                EnsureCaller::Lifecycle,
                dependencies
                    .into_iter()
                    .map(|(pubkey, property)| ChainSyncAccount { pubkey, property }),
            )
            .await?;
        self.sync.finalize_delegation(prepared).await
    }

    /// Uses a resident ATA layout when possible; otherwise acquires it from confirmed state.
    async fn project_delegated_eata(
        &self,
        delegation: Delegation,
        backing: EphemeralAta,
    ) -> Result<()> {
        let image = delegation.account.read();
        if !image.is(AccountMode::Delegated) {
            return Ok(());
        }
        let eata = delegation.pubkey;
        let slot = image.slot();
        let authority = self.sync.engine.authority();
        let delegation_slot = delegation::record(&delegation.record)
            .and_then(|record| ata::projection_slot(record, authority));
        let mut base_layout_keys = Vec::new();
        for ata in ata::candidate_addresses(&backing.owner, &backing.mint) {
            let accessor = self.sync.engine.account(ata).await?;
            let superseded =
                delegation::activation_superseded(&accessor, AccountMode::Delegated, slot);
            // During undelegation the projection is DLP-owned, so it cannot supply a base layout.
            if superseded
                && matches!(accessor.observed(), Some((AccountMode::Undelegating, _)))
                && self.read_account(ata, |account| ata::is_projection_of(ata, eata, account))?
                    == Some(true)
            {
                return Ok(());
            }
            let Some(base) = self
                .read_account(ata, |account| match account.mode() {
                    // Magic ATA balances and approvals are merged separately at takeover.
                    AccountMode::Magic => None,
                    AccountMode::Missing if account.data().is_empty() => None,
                    _ => Some(AccountBuilder::from(account.clone())),
                })?
                .flatten()
            else {
                if !superseded {
                    base_layout_keys.push(ata);
                }
                continue;
            };
            let Some(account) =
                delegation_slot.and_then(|slot| ata::project(ata, base, &backing, slot))
            else {
                continue;
            };
            if superseded {
                // A delayed event cannot retire coverage or reacquire the other candidate.
                return Ok(());
            }
            drop(accessor);
            let raw = delegation.account;
            let projection = Delegation {
                pubkey: ata,
                account,
                ..delegation
            };
            if self.apply_ata_projection(eata, raw, Some(projection)).await? {
                return Ok(());
            }
            // A newer raw image may be a release or just a later read of this delegation.
            return self.revalidate_ata_projection(eata, slot, &[ata]).await;
        }
        if base_layout_keys.is_empty() {
            self.apply_ata_projection(eata, delegation.account, None).await?;
            return Ok(());
        }
        self.revalidate_ata_projection(eata, slot, &base_layout_keys).await
    }

    /// Reads the backing and candidate layouts together, then applies only if the event still matches.
    async fn revalidate_ata_projection(
        &self,
        eata: Pubkey,
        slot: u64,
        candidates: &[Pubkey],
    ) -> Result<()> {
        let keys: Vec<_> = [eata, delegation_record_pda_from_delegated_account(&eata)]
            .into_iter()
            .chain(candidates.iter().copied())
            .collect();
        // Read the layout and backing in the same bank. A late notification
        // must not project a delegation that has since ended or changed hands.
        let fetched = self.sync.fetcher.fetch(BatchKind::Lifecycle, &keys, Some(slot)).await?;
        if fetched.context_slot < slot {
            return Err(
                http::Error::Protocol("ATA projection response predates delegation").into(),
            );
        }
        let mut images = fetched.accounts.into_iter();
        let Some(raw) = images.next().flatten() else { return Ok(()) };
        let record_account = images.next().flatten();
        let authority = self.sync.engine.authority();
        let Some((backing, delegation_slot, record)) =
            ata::accepted_backing(eata, &raw, record_account.as_ref(), authority)
        else {
            return Ok(());
        };
        if delegation_slot != slot {
            return Ok(());
        }
        let projection = candidates.iter().zip(images).find_map(|(&pubkey, base)| {
            let account = ata::project(pubkey, base?, &backing, delegation_slot)?;
            Some(Delegation {
                pubkey,
                account,
                record: record.to_vec(),
                source_program: EATA_PROGRAM_ID,
            })
        });
        self.apply_ata_projection(eata, raw, projection).await?;
        Ok(())
    }

    /// Installs the readonly backing before activating an ATA, without holding both leases.
    /// With no projection, only an existing raw mirror is updated. A newer raw image rejects
    /// the snapshot (`Ok(false)`) before either image is changed.
    async fn apply_ata_projection(
        &self,
        eata: Pubkey,
        raw: AccountBuilder,
        projection: Option<Delegation>,
    ) -> Result<bool> {
        {
            let accessor = self.sync.engine.account(eata).await?;
            let slot = raw.read().slot();
            if accessor.observed().is_some_and(|(_, observed)| observed > slot) {
                return Ok(false);
            }
            if (projection.is_some() || accessor.exists())
                && accessor.skipped(AccountMode::Mirrored, slot).is_none()
            {
                self.retire_tracking(eata).await?;
                accessor.materialize(ata::normalize_raw(raw), None).await?;
            }
        }
        if let Some(projection) = projection {
            self.activate_streamed(projection).await?;
        }
        Ok(true)
    }

    /// Reads local state under the caller's lease without letting a borrowed image escape.
    fn read_account<T>(
        &self,
        pubkey: Pubkey,
        reader: impl Fn(&AccountSharedData) -> T,
    ) -> Result<Option<T>> {
        self.sync
            .engine
            .accounts()
            .loader()
            .read(&pubkey, reader)
            .map_err(|error| EngineError::State(error.into()).into())
    }

    /// Returns a matching projection with its identity check protected by the returned lease.
    /// The lease borrows the shared Engine, not coverage, so the worker can retire tracking while held.
    async fn lease_projected_ata(
        &self,
        pubkey: Pubkey,
        eata: Pubkey,
    ) -> Result<Option<AccountAccessor<'a>>> {
        let accessor = self.sync.engine.account(pubkey).await?;
        let matches = self
            .read_account(pubkey, |account| {
                ata::is_projection_of(pubkey, eata, account)
            })?
            .unwrap_or(false);
        Ok(matches.then_some(accessor))
    }

    /// Keeps resident backing identity available even when completion closes the remote eATA.
    /// A resident non-eATA image is decisive too; only absence falls back to HTTP.
    async fn lookup_ata_candidates(
        &self,
        pubkey: Pubkey,
        slot: u64,
    ) -> Result<Option<[Pubkey; 2]>> {
        let resident = self.read_account(pubkey, |account| {
            ata::candidates_from_raw(pubkey, *account.owner(), account.data())
        })?;
        if let Some(candidates) = resident {
            return Ok(candidates);
        }
        let fetched = self.sync.fetcher.fetch(BatchKind::Lifecycle, &[pubkey], Some(slot)).await?;
        let Some(account) = fetched.accounts.into_iter().next().flatten() else {
            return Ok(None);
        };
        let image = account.read();
        Ok(ata::candidates_from_raw(
            pubkey,
            image.owner(),
            image.data(),
        ))
    }

    /// Schedules current local state only for a request at or after its delegation slot.
    /// The serialized worker and resulting `Undelegating` mode suppress repeated observations;
    /// confirmed undelegation, not scheduling success, permits eventual cleanup.
    pub(super) async fn on_undelegation_request(&self, pubkey: Pubkey, slot: u64) -> Result<()> {
        let accessor = self.sync.engine.account(pubkey).await?;
        let Some(candidates) = self.lookup_ata_candidates(pubkey, slot).await? else {
            return self.schedule_undelegation(accessor, slot).await;
        };
        let raw_is_newer = accessor.observed().is_some_and(|(_, observed)| observed > slot);
        drop(accessor);
        let mut found_projection = false;
        for ata in candidates {
            if let Some(accessor) = self.lease_projected_ata(ata, pubkey).await? {
                found_projection = true;
                self.schedule_undelegation(accessor, slot).await?;
            }
        }
        if !found_projection && !raw_is_newer {
            warn!(%pubkey, slot, "Undelegation request has no ATA projection");
        }
        Ok(())
    }

    /// Schedules one leased delegated target; this does not refresh or remove its image.
    async fn schedule_undelegation(&self, accessor: AccountAccessor<'_>, slot: u64) -> Result<()> {
        let local = accessor.observed();
        let Some((AccountMode::Delegated, delegated_at)) = local else {
            if local.is_none_or(|(mode, observed)| mode == AccountMode::Missing && observed <= slot)
            {
                warn!(pubkey = %accessor.pubkey(), slot, "Undelegation target is missing locally");
            }
            return Ok(());
        };
        if slot < delegated_at {
            return Ok(());
        }
        let action =
            delegation::undelegation_action(self.sync.engine.authority(), accessor.pubkey());
        // Hold the lease through completion to serialize ChainSync lifecycle mutations.
        self.sync
            .engine
            .transaction(&[action])?
            .execute()
            .await?
            .map_err(EngineError::from)?;
        drop(accessor);
        Ok(())
    }

    /// Refreshes an eligible local account or its projected ATAs after confirmed undelegation.
    pub(super) async fn on_undelegation_confirmed(
        &self,
        target: UndelegatedAccount,
        slot: u64,
    ) -> Result<()> {
        let _timer = metrics::time(Op::Undelegate);
        let UndelegatedAccount { pubkey, eata_seeds } = target;
        let accessor = self.sync.engine.account(pubkey).await?;
        // Without callback seeds, look up the backing before refreshing its mirror.
        let candidates = match eata_seeds {
            Some([wallet, mint]) => Some(ata::candidate_addresses(&wallet, &mint)),
            None => self.lookup_ata_candidates(pubkey, slot).await?,
        };
        let mut result = self.restore_base_image(accessor, slot).await;
        // Each refresh consumes its own lease. A failed raw refresh must not
        // prevent reconciliation of the independently protected projection.
        for ata in candidates.into_iter().flatten() {
            let Some(accessor) = self.lease_projected_ata(ata, pubkey).await? else {
                continue;
            };
            let refreshed = self.restore_base_image(accessor, slot).await;
            result = result.and(refreshed);
        }
        result
    }

    /// Retains the current image until Readonly acquisition resolves a fresh account image.
    /// Fetch or subscription failures fall back to deletion after rechecking under a new lease.
    async fn restore_base_image(&self, accessor: AccountAccessor<'_>, slot: u64) -> Result<()> {
        if !can_apply_undelegation(&accessor, slot) {
            return Ok(());
        }
        let pubkey = accessor.pubkey();
        let target = SyncTarget::new(accessor, AccountProperty::Readonly);
        let result = self.sync.sync_leased(vec![target], Some(slot)).await;
        let Err(error @ (Error::Fetch(_) | Error::Subscribe(_))) = &result else {
            return result.map(|_| ());
        };
        // Synchronization consumed the original lease. Recheck the current
        // observation before fallback deletion, not the pre-fetch state.
        let accessor = self.sync.engine.account(pubkey).await?;
        if can_apply_undelegation(&accessor, slot) {
            self.retire_tracking(pubkey).await?;
            accessor.delete().await?;
        }
        warn!(%pubkey, slot, %error, "undelegation refresh failed");
        result.map(|_| ())
    }
}

/// A confirmed undelegation can affect a present mirror or `Undelegating` account
/// only if the event is not older than the lease's observation.
fn can_apply_undelegation(accessor: &AccountAccessor<'_>, slot: u64) -> bool {
    let Some((mode, observed)) = accessor.observed() else { return false };
    let replaceable = !mode.requires_persistence() || mode == AccountMode::Undelegating;
    observed <= slot && replaceable
}
