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
    CompanionFetchLogContext, FetchCloner, ResolvedAccount, delegation,
    log_companion_fetch_failure,
    subscription::{acquire_subs, release_subs},
    types::FetchAndCloneResult,
};
use crate::{
    chainlink::errors::{ChainlinkError, ChainlinkResult},
    cloner::{AccountCloneRequest, CloneSourceSlots, DelegationActions},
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

pub(super) fn derive_supported_ata_pubkeys(eata: &EphemeralAta) -> Vec<Pubkey> {
    try_derive_supported_ata_pubkeys(&eata.owner, &eata.mint)
        .token_2022_first()
        .into_iter()
        .flatten()
        .collect()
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

pub(super) async fn project_eata_update<T: ChainRpcClient, U: ChainPubsubClient>(
    this: &FetchCloner<T, U>,
    pubkey: Pubkey,
    resolved: &mut ResolvedAccount,
    source: SubscriptionSource,
    log_context: &CompanionFetchLogContext,
) -> Option<AccountCloneRequest> {
    let account = resolved.account.read();
    let eata = delegation::parse_raw_eata_pda(&pubkey, account.data(), account.owner())?;
    this.known_empty_eatas.lock().pop(&pubkey);
    let atas = derive_supported_ata_pubkeys(&eata);
    let delegation = if let Some((record, actions)) = &mut resolved.delegation {
        (*record, actions.take())
    } else {
        if matches!(source, SubscriptionSource::Program)
            && !this.raw_eata_has_local_projection_interest(&pubkey, &atas).await
        {
            return None;
        }
        delegation::fetch_record(
            this,
            pubkey,
            account.slot(),
            metrics::AccountFetchContext::project_ata(),
            log_context,
        )
        .await?
    };
    project_from_eata(this, &eata, &atas, account.slot(), delegation, log_context).await
}

pub(super) async fn project_from_eata<T: ChainRpcClient, U: ChainPubsubClient>(
    this: &FetchCloner<T, U>,
    eata: &EphemeralAta,
    atas: &[Pubkey],
    slot: u64,
    (record, actions): (DelegationRecord, Option<DelegationActions>),
    log_context: &CompanionFetchLogContext,
) -> Option<AccountCloneRequest> {
    if record.authority != this.validator_pubkey || atas.is_empty() {
        return None;
    }
    let (pubkey, base) = resolve_ata_layout(this, atas, slot, log_context).await?;
    if base.read().mode().requires_persistence() && !base.read().is(AccountMode::Magic) {
        return None;
    }
    let projected =
        project_delegated_ata(&this.validator_pubkey, base, eata, slot, (record, actions))?;
    Some(projected.into_request(pubkey, &this.validator_pubkey))
}

/// Prefers a base ATA image; a Magic layout is usable only after confirmed absence.
async fn resolve_ata_layout<T, U>(
    this: &FetchCloner<T, U>,
    ata_pubkeys: &[Pubkey],
    min_context_slot: u64,
    log_context: &CompanionFetchLogContext,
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
                    log_context,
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

pub(super) async fn project_ata_update<T: ChainRpcClient, U: ChainPubsubClient>(
    this: &FetchCloner<T, U>,
    pubkey: Pubkey,
    account: AccountBuilder,
    log_context: &CompanionFetchLogContext,
) -> Option<ResolvedAccount> {
    let Some(eata) = derive_eata_pubkey_from_ata_account(&pubkey, &account) else {
        return Some(ResolvedAccount::plain(account));
    };

    let provider = &this.remote_account_provider;
    let was_watching = provider.is_watching(&eata);
    let subscribed = this
        .ensure_subscription(&eata, SubscriptionReason::AtaProjection)
        .await
        .inspect_err(|error| warn!(pubkey = %eata, ?error, "Failed to subscribe to derived eATA"))
        .is_ok();
    if !was_watching || !subscribed {
        this.known_empty_eatas.lock().pop(&eata);
    } else if this.known_empty_eatas.lock().get(&eata).is_some() {
        return Some(ResolvedAccount::plain(account));
    }

    // The balance and activation instructions must describe the same delegation.
    let record = delegation_record_pda_from_delegated_account(&eata);
    let kind = ChainlinkCompanionFetchKind::AtaProjection;
    this.fetch_count.fetch_add(2, Ordering::Relaxed);
    let snapshot = provider
        .fetch_snapshot_until_slot(
            &[eata, record],
            account.read().slot().max(provider.chain_slot()),
            metrics::AccountFetchContext::project_ata(),
            Some(kind),
        )
        .await
        .inspect_err(|error| log_companion_fetch_failure(log_context, eata, kind, error))
        .ok()?;
    if subscribed && matches!(snapshot.first(), Some(RemoteAccount::NotFound(_))) {
        this.known_empty_eatas.lock().put(eata, ());
    }
    resolve_ata_backing(this, account, (eata, record), &snapshot)
        .inspect_err(|error| error!(%pubkey, %eata, %error, "Failed to resolve ATA projection"))
        .ok()?
}

/// A missing record for DLP-owned backing is unresolved, not a plain ATA.
fn resolve_ata_backing<T: ChainRpcClient, U: ChainPubsubClient>(
    this: &FetchCloner<T, U>,
    account: AccountBuilder,
    (eata, record_pubkey): (Pubkey, Pubkey),
    snapshot: &[RemoteAccount],
) -> ChainlinkResult<Option<ResolvedAccount>> {
    let [backing, companion] = snapshot else {
        return Err(ChainlinkError::UnexpectedAccountCount(format!(
            "expected eATA and record for {eata}, got {}",
            snapshot.len()
        )));
    };
    let mut resolved = ResolvedAccount::plain(account);
    let Some(backing) = backing.fresh_account() else {
        return Ok(Some(resolved));
    };
    this.known_empty_eatas.lock().pop(&eata);
    if backing.owner() != &delegation_program_api::id() {
        return Ok(Some(resolved));
    }
    let Some(eata) = delegation::parse_raw_eata_pda(&eata, backing.data(), EATA_PROGRAM_ID) else {
        return Ok(Some(resolved));
    };
    let Some(record) = companion
        .fresh_account()
        .filter(|record| record.owner() == &delegation_program_api::id())
    else {
        return Ok(None);
    };
    let (record, actions) = this.parse_delegation_record(record.data(), record_pubkey)?;
    if record.delegation_slot > backing.slot() {
        return Ok(None);
    }
    if let Some(projected) = project_delegated_ata(
        &this.validator_pubkey,
        resolved.account.clone(),
        &eata,
        backing.slot(),
        (record, actions),
    ) {
        return Ok(Some(projected));
    }
    resolved.delegation = Some((record, None));
    Ok(Some(resolved))
}

fn project_delegated_ata(
    validator: &Pubkey,
    ata_account: AccountBuilder,
    eata: &EphemeralAta,
    eata_slot: u64,
    (record, actions): (DelegationRecord, Option<DelegationActions>),
) -> Option<ResolvedAccount> {
    if record.authority != *validator
        || record.owner != EATA_PROGRAM_ID
        || record.delegation_slot > eata_slot
    {
        return None;
    }

    // Projecting from eATA must preserve the base ATA's owner and data length.
    // That is what keeps Token-2022 accounts from being rebuilt as legacy SPL
    // Token accounts when the eATA itself only stores owner, mint, and amount.
    let source_slots = CloneSourceSlots::projected(ata_account.read().slot(), eata_slot);
    let projected_ata = eata.project_into_ata_account(ata_account)?;
    // The delegation identifies the stored image; input freshness stays on the request.
    Some(ResolvedAccount {
        account: projected_ata.slot(record.delegation_slot).mode(AccountMode::Delegated),
        delegation: Some((record, actions)),
        source_slots,
    })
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
                    release_subs(&provider, watches, reason).await;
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
    let account = AccountBuilder::from(account);
    let Some(keys) = backing
        .filter(|(eata, _)| derive_eata_pubkey_from_ata_account(&ata, &account) == Some(*eata))
    else {
        return Ok(Some(
            ResolvedAccount::plain(account).into_request(ata, &this.validator_pubkey),
        ));
    };
    let Some(resolved) = resolve_ata_backing(this, account, keys, accounts.as_slice())? else {
        result.missing_delegation_record.push((ata, context_slot));
        return Ok(None);
    };
    Ok(Some(resolved.into_request(ata, &this.validator_pubkey)))
}
