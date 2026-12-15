use std::{collections::HashSet, sync::atomic::Ordering};

use ::metrics::metrics::{self, ChainlinkCompanionFetchKind};
use delegation_program_api::{
    pda::delegation_record_pda_from_delegated_account, state::DelegationRecord,
};
use futures_util::future::join_all;
use mbv_core::token_programs::{
    AtaInfo, EATA_PROGRAM_ID, EphemeralAta, is_ata, try_derive_eata_address_and_bump,
    try_derive_supported_ata_pubkeys, try_get_magic_ata_info,
};
use solana_account::{
    AccountBuilder, AccountMode, AccountSharedData, ReadableAccount, WritableAccount,
};
use solana_program::{program_option::COption, program_pack::Pack};
use solana_pubkey::Pubkey;
use spl_token::state::Account as SplAccount;
use tracing::*;

use super::{
    CompanionFetchLogContext, FetchCloner, ResolvedSubscriptionAccount, delegation,
    log_companion_fetch_failure,
    subscription::{SubscriptionRelease, acquire_subs, release_subs},
    types::FetchAndCloneResult,
};
use crate::{
    chainlink::errors::{ChainlinkError, ChainlinkResult},
    cloner::{AccountCloneRequest, ClonePostDelegationMode, CloneSourceSlots, DelegationActions},
    remote_account_provider::{
        ChainPubsubClient, ChainRpcClient, MatchSlotsConfig, RemoteAccount, SubscriptionReason,
        pubsub_common::SubscriptionSource,
    },
};

pub(crate) fn derive_eata_pubkey_from_ata_account(
    ata_pubkey: &Pubkey,
    ata_account: &AccountBuilder,
) -> Option<Pubkey> {
    derive_eata_pubkey(is_ata(
        ata_pubkey,
        ata_account.read().owner(),
        ata_account.read().data(),
    )?)
}

pub(crate) fn derive_eata_pubkey_from_ata_layout(
    ata_pubkey: &Pubkey,
    data: &[u8],
) -> Option<Pubkey> {
    derive_eata_pubkey(ata_info_from_layout(ata_pubkey, data)?)
}

pub(crate) fn derive_supported_ata_pubkeys(owner: &Pubkey, mint: &Pubkey) -> Vec<Pubkey> {
    try_derive_supported_ata_pubkeys(owner, mint)
        .token_2022_first()
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
}

pub(crate) fn derive_supported_ata_pubkeys_from_raw_eata(
    eata_pubkey: &Pubkey,
    data: &[u8],
) -> Option<Vec<Pubkey>> {
    let (wallet_owner, mint) = delegation::parse_raw_eata_pda(eata_pubkey, data, EATA_PROGRAM_ID)?;
    Some(derive_supported_ata_pubkeys(&wallet_owner, &mint))
}

fn derive_eata_pubkey(ata_info: AtaInfo) -> Option<Pubkey> {
    let (eata_pubkey, _) = try_derive_eata_address_and_bump(&ata_info.owner, &ata_info.mint)?;
    Some(eata_pubkey)
}

fn ata_info_from_layout(ata_pubkey: &Pubkey, data: &[u8]) -> Option<AtaInfo> {
    if data.len() < 64 {
        return None;
    }

    let mint = Pubkey::new_from_array(data[0..32].try_into().ok()?);
    let wallet_owner = Pubkey::new_from_array(data[32..64].try_into().ok()?);
    let ata_pubkeys = try_derive_supported_ata_pubkeys(&wallet_owner, &mint);
    if ata_pubkeys.contains(ata_pubkey) {
        return Some(AtaInfo { mint, owner: wallet_owner });
    }

    None
}

pub(crate) fn is_known_empty_eata<T, U>(this: &FetchCloner<T, U>, eata_pubkey: &Pubkey) -> bool
where
    T: ChainRpcClient,
    U: ChainPubsubClient,
{
    this.known_empty_eatas.lock().get(eata_pubkey).is_some()
}

pub(crate) fn mark_eata_empty<T, U>(this: &FetchCloner<T, U>, eata_pubkey: Pubkey)
where
    T: ChainRpcClient,
    U: ChainPubsubClient,
{
    this.known_empty_eatas.lock().put(eata_pubkey, ());
}

pub(crate) async fn maybe_build_projected_ata_clone_request_from_subscription_update<T, U>(
    this: &FetchCloner<T, U>,
    eata_pubkey: Pubkey,
    eata_account: &AccountBuilder,
    update_source: SubscriptionSource,
    deleg_record: Option<&DelegationRecord>,
    delegation_actions: Option<&DelegationActions>,
    companion_fetch_log_context: &CompanionFetchLogContext,
) -> Option<AccountCloneRequest>
where
    T: ChainRpcClient,
    U: ChainPubsubClient,
{
    if let Some(deleg_record) = deleg_record {
        return maybe_build_projected_ata_clone_request_from_eata(
            this,
            eata_pubkey,
            eata_account,
            deleg_record,
            delegation_actions,
            companion_fetch_log_context,
        )
        .await;
    }

    let (wallet_owner, mint) =
        delegation::parse_raw_eata_pda(&eata_pubkey, eata_account.read().data(), EATA_PROGRAM_ID)?;
    let ata_pubkeys = derive_supported_ata_pubkeys(&wallet_owner, &mint);
    if ata_pubkeys.is_empty() {
        return None;
    }

    if matches!(update_source, SubscriptionSource::Program)
        && !this.raw_eata_has_local_projection_interest(&eata_pubkey, &ata_pubkeys).await
    {
        return None;
    }

    let (deleg_record, delegation_actions) = delegation::fetch_and_parse_delegation_record(
        this,
        eata_pubkey,
        eata_account.read().slot(),
        metrics::AccountFetchContext::project_ata(),
        companion_fetch_log_context,
    )
    .await?;
    maybe_build_projected_ata_clone_request_from_eata(
        this,
        eata_pubkey,
        eata_account,
        &deleg_record,
        delegation_actions.as_ref(),
        companion_fetch_log_context,
    )
    .await
}

async fn maybe_build_projected_ata_clone_request_from_eata<T, U>(
    this: &FetchCloner<T, U>,
    eata_pubkey: Pubkey,
    eata_account: &AccountBuilder,
    deleg_record: &DelegationRecord,
    delegation_actions: Option<&DelegationActions>,
    companion_fetch_log_context: &CompanionFetchLogContext,
) -> Option<AccountCloneRequest>
where
    T: ChainRpcClient,
    U: ChainPubsubClient,
{
    if deleg_record.authority != this.validator_pubkey {
        return None;
    }
    let (wallet_owner, mint) = delegation::parse_raw_eata_pda(
        &eata_pubkey,
        eata_account.read().data(),
        deleg_record.owner,
    )?;
    let ata_pubkeys = derive_supported_ata_pubkeys(&wallet_owner, &mint);

    let (ata_pubkey, base_ata) = resolve_ata_layout(
        this,
        &ata_pubkeys,
        eata_account.read().slot(),
        companion_fetch_log_context,
    )
    .await?;

    if base_ata.read().mode().requires_persistence() && !base_ata.read().is(AccountMode::Magic) {
        return None;
    }
    let source_slots =
        CloneSourceSlots::projected(base_ata.read().slot(), eata_account.read().slot());
    let projected_ata = project_delegated_ata(
        &this.validator_pubkey,
        base_ata,
        eata_account.read().data(),
        eata_account.read().slot(),
        deleg_record,
    )?;

    Some(AccountCloneRequest {
        pubkey: ata_pubkey,
        account: projected_ata,
        post_delegation_mode: ClonePostDelegationMode::from(delegation_actions.cloned()),
        delegated_to_other: None,
        source_slots: Some(source_slots),
    })
}

/// Prefers a base ATA image; a Magic layout is usable only after confirmed absence.
async fn resolve_ata_layout<T, U>(
    this: &FetchCloner<T, U>,
    ata_pubkeys: &[Pubkey],
    min_context_slot: u64,
    companion_fetch_log_context: &CompanionFetchLogContext,
) -> Option<(Pubkey, AccountBuilder)>
where
    T: ChainRpcClient,
    U: ChainPubsubClient,
{
    // eATA updates only carry the projected balance fields. The base ATA is
    // required so the clone preserves the actual token program owner and any
    // Token-2022 account layout extensions.
    let mut magic_layout = None;
    {
        let accessor = this.engine.accounts();
        let loader = accessor.loader();
        for candidate_pubkey in ata_pubkeys.iter().copied() {
            let reader = |account: &AccountSharedData| {
                is_ata(&candidate_pubkey, *account.owner(), account.data())
                    .is_some()
                    .then(|| AccountSharedData::from(account.owned()))
            };
            let Some(mut account) = loader.read(&candidate_pubkey, reader).ok().flatten().flatten()
            else {
                continue;
            };
            if try_get_magic_ata_info(&candidate_pubkey, &account).is_some() {
                // The snapshot supplies layout only; approval is read live during takeover.
                let data = account.data_as_mut_slice();
                let mut token = SplAccount::unpack(data.get(..SplAccount::LEN)?).ok()?;
                token.delegate = COption::None;
                token.delegated_amount = 0;
                SplAccount::pack(token, &mut data[..SplAccount::LEN]).ok()?;
                magic_layout = Some((candidate_pubkey, AccountBuilder::from(account)));
            } else {
                return Some((candidate_pubkey, AccountBuilder::from(account)));
            }
        }
    }

    let remote_accounts = match this
        .remote_account_provider
        .try_get_multi_until_slots_match(
            ata_pubkeys,
            Some(MatchSlotsConfig {
                min_context_slot: Some(min_context_slot),
                ..MatchSlotsConfig::new(ChainlinkCompanionFetchKind::AtaProjection)
            }),
            metrics::AccountFetchContext::project_ata(),
        )
        .await
    {
        Ok(accounts) => accounts,
        Err(err) => {
            for ata_pubkey in ata_pubkeys.iter().copied() {
                log_companion_fetch_failure(
                    companion_fetch_log_context,
                    ata_pubkey,
                    ChainlinkCompanionFetchKind::AtaProjection,
                    &err,
                );
            }
            return None;
        }
    };

    let mut all_absent = true;
    for (pubkey, remote) in ata_pubkeys.iter().copied().zip(remote_accounts) {
        match remote {
            RemoteAccount::NotFound(_) => {}
            RemoteAccount::Found(state) => {
                all_absent = false;
                if is_ata(&pubkey, *state.account.owner(), state.account.data()).is_some() {
                    return Some((pubkey, AccountBuilder::from(state.account)));
                }
            }
        }
    }
    if all_absent { magic_layout } else { None }
}

pub(super) async fn maybe_project_ata_from_subscription_update<T, U>(
    this: &FetchCloner<T, U>,
    ata_pubkey: Pubkey,
    ata_account: AccountBuilder,
    companion_fetch_log_context: &CompanionFetchLogContext,
) -> ResolvedSubscriptionAccount
where
    T: ChainRpcClient,
    U: ChainPubsubClient,
{
    let Some(ata_info) = is_ata(
        &ata_pubkey,
        ata_account.read().owner(),
        ata_account.read().data(),
    ) else {
        return ResolvedSubscriptionAccount::plain(ata_account);
    };

    let Some((eata_pubkey, _)) = try_derive_eata_address_and_bump(&ata_info.owner, &ata_info.mint)
    else {
        return ResolvedSubscriptionAccount::plain(ata_account);
    };

    let was_watching = this.remote_account_provider.is_watching(&eata_pubkey);

    // Ensure before cache checks; this keeps the subscription pubsub tracking warm
    // without refcounting the projection reason on every ATA update.
    let subscribed =
        match this.ensure_subscription(&eata_pubkey, SubscriptionReason::AtaProjection).await {
            Ok(()) => true,
            Err(err) => {
                warn!(
                    pubkey = %eata_pubkey,
                    error = ?err,
                    "Failed to subscribe to derived eATA"
                );
                false
            }
        };

    // Known-empty eATAs skip the fetch only if the subscription was already live.
    if was_watching && subscribed && is_known_empty_eata(this, &eata_pubkey) {
        return ResolvedSubscriptionAccount::plain(ata_account);
    }

    let (eata_account, definitively_not_found) = match this
        .remote_account_provider
        .try_get_multi_until_slots_match(
            &[eata_pubkey],
            Some(MatchSlotsConfig {
                min_context_slot: Some(ata_account.read().slot()),
                ..MatchSlotsConfig::new(ChainlinkCompanionFetchKind::AtaProjection)
            }),
            metrics::AccountFetchContext::project_ata(),
        )
        .await
    {
        Ok(mut accounts) => {
            let popped = accounts.pop();
            // Only `NotFound` proves absence; stale, missing, or failed fetches retry later.
            let nf = matches!(popped, Some(RemoteAccount::NotFound(_)));
            let fresh = popped.and_then(RemoteAccount::into_fresh_account);
            (fresh, nf)
        }
        Err(err) => {
            log_companion_fetch_failure(
                companion_fetch_log_context,
                eata_pubkey,
                ChainlinkCompanionFetchKind::AtaProjection,
                &err,
            );
            (None, false)
        }
    };

    let Some(eata_account) = eata_account else {
        // Cache absence only after a confirmed NotFound and live subscription.
        if definitively_not_found && subscribed {
            mark_eata_empty(this, eata_pubkey);
        }
        return ResolvedSubscriptionAccount::plain(ata_account);
    };

    let deleg_record = delegation::fetch_and_parse_delegation_record(
        this,
        eata_pubkey,
        ata_account.read().slot().max(eata_account.slot()),
        metrics::AccountFetchContext::project_ata(),
        companion_fetch_log_context,
    )
    .await;

    let Some(deleg_record) = deleg_record else {
        return ResolvedSubscriptionAccount::plain(ata_account);
    };
    let (deleg_record, delegation_actions) = deleg_record;

    if let Some(projected_ata) = project_delegated_ata(
        &this.validator_pubkey,
        ata_account.clone(),
        eata_account.data(),
        eata_account.slot(),
        &deleg_record,
    ) {
        return ResolvedSubscriptionAccount {
            source_slots: Some(CloneSourceSlots::projected(
                ata_account.read().slot(),
                eata_account.slot(),
            )),
            account: projected_ata,
            delegation: Some((deleg_record, delegation_actions)),
        };
    }
    ResolvedSubscriptionAccount {
        account: ata_account,
        delegation: Some((deleg_record, delegation_actions)),
        source_slots: None,
    }
}

fn project_delegated_ata(
    validator: &Pubkey,
    ata_account: AccountBuilder,
    eata_data: &[u8],
    eata_slot: u64,
    deleg_record: &DelegationRecord,
) -> Option<AccountBuilder> {
    if deleg_record.authority != *validator
        || deleg_record.owner != EATA_PROGRAM_ID
        || deleg_record.delegation_slot > eata_slot
    {
        return None;
    }

    // Projecting from eATA must preserve the base ATA's owner and data length.
    // That is what keeps Token-2022 accounts from being rebuilt as legacy SPL
    // Token accounts when the eATA itself only stores owner, mint, and amount.
    let projected_ata =
        EphemeralAta::try_from_account_data(eata_data)?.project_into_ata_account(ata_account)?;
    // The delegation identifies the stored image; input freshness stays on the request.
    Some(projected_ata.slot(deleg_record.delegation_slot).mode(AccountMode::Delegated))
}

/// Resolves the ATA, its backing eATA, and the delegation record from one base snapshot.
#[instrument(skip(this, atas, result))]
pub(crate) async fn resolve_ata_with_eata_projection<T, U>(
    this: &FetchCloner<T, U>,
    atas: Vec<(Pubkey, AtaInfo, u64)>,
    min_context_slot: Option<u64>,
    fetch_context: metrics::AccountFetchContext,
    result: &mut FetchAndCloneResult,
) -> ChainlinkResult<Vec<AccountCloneRequest>>
where
    T: ChainRpcClient,
    U: ChainPubsubClient,
{
    if atas.is_empty() {
        return Ok(Vec::new());
    }
    let provider = this.remote_account_provider.clone();
    let fetch_count = this.fetch_count.clone();
    let stop = this.background.stop.child_token();
    let _cancel_on_drop = stop.clone().drop_guard();
    let fetch_context = fetch_context.with_reason(metrics::AccountFetchReason::AtaProjection);

    // The task owns the watches so cancelling its caller only interrupts the RPC reads.
    let snapshots = this
        .background
        .tasks
        .spawn(
            async move {
                let targets: Vec<_> = atas
                    .into_iter()
                    .map(|(ata, info, slot)| {
                        let backing = derive_eata_pubkey(info).map(|eata| {
                            (eata, delegation_record_pda_from_delegated_account(&eata))
                        });
                        (ata, backing, slot)
                    })
                    .collect();
                let watches: HashSet<_> = targets
                    .iter()
                    .flat_map(|(ata, backing, _)| {
                        std::iter::once(*ata).chain(backing.map(|(eata, _)| eata))
                    })
                    .collect();
                let reason = SubscriptionReason::AtaProjection;
                let acquired = acquire_subs(&provider, watches.iter().copied(), reason)
                    .await
                    .inspect_err(|error| warn!(?error, "Failed to subscribe to ATA/eATA account"))
                    .is_ok();

                let snapshots = join_all(targets.into_iter().map(|(ata, backing, slot)| {
                    let provider = &provider;
                    let fetch_count = &fetch_count;
                    let fetch_context = fetch_context.clone();
                    async move {
                        let mut keys = vec![ata];
                        if let Some((eata, record)) = backing {
                            keys.extend([eata, record]);
                        }
                        let floor = slot
                            .max(min_context_slot.unwrap_or_default())
                            .max(provider.chain_slot());
                        let kind = ChainlinkCompanionFetchKind::AtaProjection;
                        fetch_count.fetch_add(keys.len() as u64, Ordering::Relaxed);
                        let accounts = provider
                            .fetch_snapshot_until_slot(
                                &keys,
                                floor,
                                fetch_context.clone(),
                                Some(kind),
                            )
                            .await
                            .inspect_err(|error| {
                                log_companion_fetch_failure(
                                    &CompanionFetchLogContext {
                                        origin: fetch_context,
                                        primary_pubkey: ata,
                                        context_slot: floor,
                                    },
                                    backing.map_or(ata, |(eata, _)| eata),
                                    kind,
                                    error,
                                );
                            })?;
                        Ok::<_, ChainlinkError>((ata, backing, accounts))
                    }
                }));
                let snapshots = stop.run_until_cancelled(snapshots).await;
                if acquired {
                    release_subs(
                        &provider,
                        watches
                            .into_iter()
                            .map(|pubkey| SubscriptionRelease::Pubkey { pubkey, reason }),
                    )
                    .await;
                }
                snapshots.ok_or(ChainlinkError::AtaProjectionCancelled)
            }
            .in_current_span(),
        )
        .await??;

    let mut clones = Vec::new();
    for snapshot in snapshots {
        let (ata, backing, accounts) = snapshot?;
        if let Some(request) = resolve_ata_snapshot(this, ata, backing, accounts, result)? {
            clones.push(request);
        }
    }
    Ok(clones)
}

fn resolve_ata_snapshot<T: ChainRpcClient, U: ChainPubsubClient>(
    this: &FetchCloner<T, U>,
    ata: Pubkey,
    backing: Option<(Pubkey, Pubkey)>,
    accounts: Vec<RemoteAccount>,
    result: &mut FetchAndCloneResult,
) -> ChainlinkResult<Option<AccountCloneRequest>> {
    let mut accounts = accounts.into_iter();
    let primary = accounts.next().ok_or_else(|| {
        ChainlinkError::UnexpectedAccountCount(format!("empty ATA snapshot for {ata}"))
    })?;
    let account = match primary {
        RemoteAccount::Found(state) => state.account,
        RemoteAccount::NotFound(slot) => {
            result.not_found_on_chain.push((ata, slot));
            return Ok(None);
        }
    };
    let context_slot = account.slot();
    let mut request = AccountCloneRequest {
        pubkey: ata,
        account: AccountBuilder::from(account),
        post_delegation_mode: ClonePostDelegationMode::None,
        delegated_to_other: None,
        source_slots: None,
    };
    let Some((eata, record_pubkey)) = backing else {
        return Ok(Some(request));
    };
    let Some(backing) = accounts.next().and_then(RemoteAccount::into_fresh_account) else {
        return Ok(Some(request));
    };
    if backing.owner() != &delegation_program_api::id()
        || delegation::parse_raw_eata_pda(&eata, backing.data(), EATA_PROGRAM_ID).is_none()
        || derive_eata_pubkey_from_ata_account(&ata, &request.account) != Some(eata)
    {
        return Ok(Some(request));
    }

    let Some(record_account) = accounts
        .next()
        .and_then(RemoteAccount::into_fresh_account)
        .filter(|account| account.owner() == &delegation_program_api::id())
    else {
        result.missing_delegation_record.push((ata, context_slot));
        return Ok(None);
    };
    let (record, actions) = this.parse_delegation_record(record_account.data(), record_pubkey)?;
    if record.delegation_slot > context_slot {
        result.missing_delegation_record.push((ata, context_slot));
        return Ok(None);
    }

    request.delegated_to_other = delegation::delegated_to_other(&this.validator_pubkey, &record);
    if let Some(projected) = project_delegated_ata(
        &this.validator_pubkey,
        request.account.clone(),
        backing.data(),
        backing.slot(),
        &record,
    ) {
        request.account = projected;
        request.post_delegation_mode = ClonePostDelegationMode::from(actions);
        request.source_slots = Some(CloneSourceSlots::single(context_slot));
    }
    Ok(Some(request))
}
