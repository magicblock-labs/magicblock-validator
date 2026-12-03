use std::collections::BTreeMap;

use delegation_program_api::pda::delegation_record_pda_from_delegated_account;
use engine::{AccountAccessor, EngineError};
use mbv_core::token_programs::{EATA_PROGRAM_ID, EphemeralAta};
use solana_account::{AccountBuilder, AccountMode, AccountSharedData, ReadableAccount};
use solana_pubkey::Pubkey;
use tracing::warn;

use super::Operations;
use crate::{
    AccountProperty, ChainSyncAccount, Error, Result, SyncTarget, ata,
    delegation::{self, Delegation},
    grpc::UndelegatedAccount,
    http,
    metrics::{self, Op},
};

impl<'a> Operations<'a> {
    /// Routes canonical eATAs through projection; other delegations activate directly.
    pub(super) async fn delegated(&self, delegation: Delegation) -> Result<()> {
        let image = delegation.account.read();
        if let Some(backing) = ata::raw_data(delegation.pubkey, image.owner(), image.data()) {
            return self.activate_ata_projection(delegation, backing).await;
        }
        self.activate_delegation(delegation).await
    }

    async fn activate_delegation(&self, delegation: Delegation) -> Result<()> {
        let image = delegation.account.read();
        let accessor = self.sync.engine.account(delegation.pubkey).await?;
        // An older or duplicate observation must not retire current coverage.
        if accessor.skipped(image.mode(), image.slot()).is_some() {
            return Ok(());
        }
        self.unsubscribe_account(delegation.pubkey).await?;
        if image.is(AccountMode::Magic) {
            // Confined accounts have no commit authority: no actions, dependencies, or rescue.
            accessor.materialize(delegation.account, None).await?;
            return Ok(());
        }
        // A nested dependency can need this address. Activation reacquires the
        // lease after dependencies are ready and rechecks the live account.
        drop(accessor);
        let mut dependencies = BTreeMap::new();
        let prepared = self.sync.prepare_delegation(delegation, &mut dependencies)?;
        self.sync
            .ensure(
                dependencies
                    .into_iter()
                    .map(|(pubkey, property)| ChainSyncAccount { pubkey, property }),
            )
            .await?;
        self.sync.materialize_delegation(prepared).await
    }

    /// Uses a resident ATA layout when possible; otherwise acquires it from confirmed state.
    async fn activate_ata_projection(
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
            let Some(base) = self
                .read_account(ata, |account| match account.mode() {
                    // Magic ATA balances and approvals are merged separately at takeover.
                    AccountMode::Magic => None,
                    AccountMode::Missing if account.data().is_empty() => None,
                    _ => Some(AccountBuilder::from(account.clone())),
                })?
                .flatten()
            else {
                if accessor.skipped(AccountMode::Delegated, slot).is_none() {
                    base_layout_keys.push(ata);
                }
                continue;
            };
            let Some(account) =
                delegation_slot.and_then(|slot| ata::project(ata, base, &backing, slot))
            else {
                continue;
            };
            if accessor.skipped(AccountMode::Delegated, slot).is_some() {
                // A delayed event cannot retire coverage or reacquire the other candidate.
                return Ok(());
            }
            drop(accessor);
            // A newer raw image might reflect release or just a later HTTP read
            // of this delegation. Revalidate rather than trusting the old event.
            if !self.retain_raw_eata(eata, delegation.account, true).await? {
                return self.fetch_and_activate_projection(eata, slot, &[ata]).await;
            }
            return self
                .activate_delegation(Delegation {
                    pubkey: ata,
                    account,
                    ..delegation
                })
                .await;
        }
        if base_layout_keys.is_empty() {
            self.retain_raw_eata(eata, delegation.account, false).await?;
            return Ok(());
        }
        self.fetch_and_activate_projection(eata, slot, &base_layout_keys).await
    }

    /// Fetches the projection without acquiring mirror coverage for either candidate.
    async fn fetch_and_activate_projection(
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
        let fetched = self.sync.fetcher.fetch(&keys, Some(slot)).await?;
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
        if self.retain_raw_eata(eata, raw, projection.is_some()).await?
            && let Some(projection) = projection
        {
            self.activate_delegation(projection).await?;
        }
        Ok(())
    }

    /// Installs the readonly backing before actions run. Without a projection,
    /// only an existing raw mirror needs updating. Call without an ATA lease.
    /// Returns false when the snapshot has been superseded locally.
    async fn retain_raw_eata(
        &self,
        eata: Pubkey,
        raw: AccountBuilder,
        has_projection: bool,
    ) -> Result<bool> {
        let accessor = self.sync.engine.account(eata).await?;
        let slot = raw.read().slot();
        if accessor.observed().is_some_and(|(_, observed)| observed > slot) {
            return Ok(false);
        }
        if (has_projection || accessor.exists())
            && accessor.skipped(AccountMode::Mirrored, slot).is_none()
        {
            self.unsubscribe_account(eata).await?;
            accessor.materialize(ata::normalize_raw(raw), None).await?;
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
        let fetched = self.sync.fetcher.fetch(&[pubkey], Some(slot)).await?;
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
    /// The serialized worker and resulting Transient mode suppress repeated observations;
    /// confirmed undelegation, not scheduling success, permits eventual cleanup.
    pub(super) async fn undelegation_requested(&self, pubkey: Pubkey, slot: u64) -> Result<()> {
        let accessor = self.sync.engine.account(pubkey).await?;
        if let Some(candidates) = self.lookup_ata_candidates(pubkey, slot).await? {
            drop(accessor);
            for ata in candidates {
                if let Some(accessor) = self.lease_projected_ata(ata, pubkey).await? {
                    self.request_undelegation(accessor, slot).await?;
                }
            }
            return Ok(());
        }
        self.request_undelegation(accessor, slot).await
    }

    /// Uses only the live delegated image; readonly raw eATAs are never scheduled.
    async fn request_undelegation(&self, accessor: AccountAccessor<'_>, slot: u64) -> Result<()> {
        let Some((AccountMode::Delegated, delegated_at)) = accessor.observed() else {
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
    pub(super) async fn undelegated(&self, target: UndelegatedAccount, slot: u64) -> Result<()> {
        let _timer = metrics::time(Op::Undelegate);
        let UndelegatedAccount { pubkey, eata_seeds } = target;
        let accessor = self.sync.engine.account(pubkey).await?;
        // Without callback seeds, look up the backing before refreshing its mirror.
        let candidates = match eata_seeds {
            Some([wallet, mint]) => Some(ata::candidate_addresses(&wallet, &mint)),
            None => self.lookup_ata_candidates(pubkey, slot).await?,
        };
        let mut result = self.refresh_undelegated(accessor, slot).await;
        // Each refresh consumes its own lease. A failed raw refresh must not
        // prevent reconciliation of the independently protected projection.
        for ata in candidates.into_iter().flatten() {
            let Some(accessor) = self.lease_projected_ata(ata, pubkey).await? else {
                continue;
            };
            let refreshed = self.refresh_undelegated(accessor, slot).await;
            result = result.and(refreshed);
        }
        result
    }

    /// Retains the current image until Readonly acquisition resolves a fresh account image.
    /// Fetch or subscription failures fall back to deletion after rechecking under a new lease.
    async fn refresh_undelegated(&self, accessor: AccountAccessor<'_>, slot: u64) -> Result<()> {
        if !can_apply_undelegation(&accessor, slot) {
            return Ok(());
        }
        let pubkey = accessor.pubkey();
        let target = SyncTarget::new(accessor, AccountProperty::Readonly);
        let result = self.sync.sync(vec![target], Some(slot)).await;
        let Err(error @ (Error::Fetch(_) | Error::Subscribe(_))) = &result else {
            return result.map(|_| ());
        };
        warn!(%pubkey, slot, %error, "undelegation refresh failed; deleting eligible account");
        // Synchronization consumed the original lease. Recheck the current
        // observation before fallback deletion, not the pre-fetch state.
        let accessor = self.sync.engine.account(pubkey).await?;
        if can_apply_undelegation(&accessor, slot) {
            self.unsubscribe_account(pubkey).await?;
            accessor.delete().await?;
        }
        result.map(|_| ())
    }
}

/// A confirmed undelegation can affect a present mirror or Transient account
/// only if the event is not older than the lease's observation.
fn can_apply_undelegation(accessor: &AccountAccessor<'_>, slot: u64) -> bool {
    let Some((mode, observed)) = accessor.observed() else { return false };
    let replaceable = !mode.requires_persistence() || mode == AccountMode::Undelegating;
    observed <= slot && replaceable
}
