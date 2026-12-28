use std::{collections::HashSet, sync::atomic::Ordering};

use ::metrics::metrics::{
    self, AccountFetchContext, AccountFetchReason, ChainlinkCloneIntent, ChainlinkCloneOutcome,
    ChainlinkCloneRemoteResult, ChainlinkCompanionFetchKind,
};
use delegation_program_api::pda::delegation_record_pda_from_delegated_account;
use futures_util::future::join_all;
use mbv_core::token_programs::is_ata;
use solana_account::{AccountBuilder, AccountMode, ReadableAccount, StateFlags};
use solana_pubkey::Pubkey;
use solana_sdk_ids::native_loader;
use tokio::task::JoinSet;
use tracing::*;

use super::{
    FetchCloner, delegation,
    subscription::{acquire_subs, release_subs},
    types::{ClassifiedAccounts, ResolvedAccounts, ResolvedPair, ResolvedPrograms},
};
use crate::{
    chainlink::errors::{ChainlinkError, ChainlinkResult},
    cloner::{AccountCloneRequest, ClonePostDelegationMode},
    remote_account_provider::{
        ChainPubsubClient, ChainRpcClient, MAX_MULTIPLE_ACCOUNTS_PER_REQUEST, MatchSlotsConfig,
        RemoteAccount, RemoteAccountProviderResult, SubscriptionReason,
        program_account::{
            LOADER_V3, LoadedProgram, ProgramAccountResolver, get_loaderv3_get_program_data_address,
        },
        pubsub_common::is_internal_dlp_account_data,
    },
};

pub(super) fn classify_remote_accounts(
    accounts: Vec<RemoteAccount>,
    pubkeys: &[Pubkey],
) -> ClassifiedAccounts {
    let mut classified = ClassifiedAccounts::default();
    for (account, &pubkey) in accounts.into_iter().zip(pubkeys) {
        if let Some(request) = classified.classify(pubkey, account) {
            classified.plain.push(request);
        }
    }
    classified
}

impl ClassifiedAccounts {
    /// Returns a dependency-free request and retains companion targets for
    /// resolution by the batch pipeline.
    #[inline]
    pub(super) fn classify(
        &mut self,
        pubkey: Pubkey,
        remote: RemoteAccount,
    ) -> Option<AccountCloneRequest> {
        let account = match remote {
            RemoteAccount::Found(state) => state.account,
            RemoteAccount::NotFound(slot) => {
                self.not_found.push((pubkey, slot));
                return None;
            }
        };
        let slot = account.slot();
        let owner = *account.owner();

        // Only the slot survives a fresh read with a companion.
        if owner == delegation_program_api::id() {
            self.delegation_targets.push((pubkey, slot));
            return None;
        }
        if account.flags().contains(StateFlags::EXECUTABLE) {
            match owner {
                native_loader::ID => warn!("Not cloning native loader program account: {pubkey}"),
                LOADER_V3 => self.loader_v3_programs.push((pubkey, slot)),
                _ => self.single_account_programs.push((pubkey, account.into())),
            }
            return None;
        }
        if let Some(ata) = is_ata(&pubkey, owner, account.data()) {
            self.atas.push((pubkey, ata, slot));
            return None;
        }
        Some(AccountCloneRequest {
            pubkey,
            account: account.into(),
            post_delegation_mode: ClonePostDelegationMode::None,
            delegated_to_other: None,
            source_slots: None,
        })
    }
}

type PairBatch<'a> = (
    &'a [[Pubkey; 2]],
    RemoteAccountProviderResult<Vec<RemoteAccount>>,
);

fn resolve_pairs<'a>(
    batches: impl IntoIterator<Item = PairBatch<'a>>,
) -> (Vec<ResolvedPair>, Vec<String>) {
    let mut resolved = Vec::new();
    let mut errors = Vec::new();
    for (keys, result) in batches {
        let accounts = match result {
            Ok(accounts) => accounts,
            Err(error) => {
                errors.push(ChainlinkError::from(error).to_string());
                continue;
            }
        };
        let expected = keys.len() * 2;
        if accounts.len() != expected {
            errors.push(format!(
                "Expected {expected} accounts, got {}",
                accounts.len()
            ));
            continue;
        }
        let mut accounts = accounts.into_iter();
        let snapshots = std::iter::from_fn(|| Some([accounts.next()?, accounts.next()?]));
        for (&keys, snapshot) in keys.iter().zip(snapshots) {
            match ResolvedPair::from_snapshot(keys, snapshot) {
                Ok(pair) => resolved.push(pair),
                Err(error) => errors.push(error.to_string()),
            }
        }
    }
    (resolved, errors)
}

/// Read each account and its record together. The initial fetch and the record
/// watches already cover both keys, so these snapshots need no direct subscriptions.
#[instrument(skip(this, targets, requests), fields(pubkey_count = targets.len()))]
pub(super) async fn resolve_accounts<T: ChainRpcClient, U: ChainPubsubClient>(
    this: &FetchCloner<T, U>,
    targets: Vec<(Pubkey, u64)>,
    mut requests: Vec<AccountCloneRequest>,
    min_context_slot: Option<u64>,
    fetch_context: AccountFetchContext,
) -> ChainlinkResult<ResolvedAccounts> {
    let provider = &this.remote_account_provider;
    let keys = targets
        .iter()
        .map(|(pubkey, _)| [*pubkey, delegation_record_pda_from_delegated_account(pubkey)])
        .collect::<Vec<_>>();
    let record_subs = keys.iter().map(|[_, record]| *record).collect::<Vec<_>>();
    let reason = SubscriptionReason::DelegationRecord;
    acquire_subs(provider, record_subs.iter().copied(), reason).await?;
    let release_records = || release_subs(provider, record_subs.iter().copied(), reason);

    let floor = min_context_slot.unwrap_or_default().max(provider.chain_slot());
    let pairs_per_batch = MAX_MULTIPLE_ACCOUNTS_PER_REQUEST / 2;
    let fetch_context = fetch_context.with_reason(AccountFetchReason::DelegationRecord);
    let batches = keys.chunks(pairs_per_batch).zip(targets.chunks(pairs_per_batch));
    let snapshots = join_all(batches.map(|(keys, targets)| {
        let slot = targets.iter().fold(floor, |slot, (_, observed)| slot.max(*observed));
        let context = fetch_context.clone();
        async move {
            let pubkeys = keys.as_flattened();
            this.fetch_count.fetch_add(pubkeys.len() as u64, Ordering::Relaxed);
            let result = provider
                .fetch_snapshot_until_slot(
                    pubkeys,
                    slot,
                    context,
                    Some(ChainlinkCompanionFetchKind::DelegationRecord),
                )
                .await;
            (keys, result)
        }
    }))
    .await;

    let (pairs, errors) = resolve_pairs(snapshots);
    if !errors.is_empty() {
        release_records().await;
        return Err(ChainlinkError::DelegatedAccountResolutionsFailed(
            errors.join(", "),
        ));
    }

    let first_target = requests.len();
    let mut missing_delegation_record = Vec::new();
    let mut owners = HashSet::new();
    for pair in pairs {
        let pubkey = pair.pubkey;
        let record = pair.companion.as_ref().map(|record| (pair.companion_pubkey, record));
        let resolved = match delegation::resolve_account(this, pubkey, pair.account, record) {
            Ok(resolved) => resolved,
            Err(error) => {
                release_records().await;
                return Err(error);
            }
        };
        if let Some(owner) = resolved.owner_to_watch() {
            owners.insert(owner);
        }
        let (delegated_to_other, actions) = if let Some((record, actions)) = resolved.delegation {
            let other = delegation::delegated_to_other(&this.validator_pubkey, &record);
            let actions =
                if resolved.account.read().is(AccountMode::Delegated) { actions } else { None };
            (other, actions)
        } else {
            let account = resolved.account.read();
            if !is_internal_dlp_account_data(account.data()) {
                missing_delegation_record.push((pubkey, account.slot()));
            }
            (None, None)
        };
        requests.push(AccountCloneRequest {
            pubkey,
            account: resolved.account,
            post_delegation_mode: ClonePostDelegationMode::from(actions),
            delegated_to_other,
            source_slots: resolved.source_slots,
        });
    }

    // A malformed record must not drop the watches for an earlier pair.
    for request in &requests[first_target..] {
        if !request.account.read().is(AccountMode::Delegated) {
            continue;
        }
        let pubkey = request.pubkey;
        if this.account_mode(&pubkey).is_some_and(|mode| mode != AccountMode::Delegated) {
            this.cleanup_undelegation_tracking_for_completed_account(pubkey).await;
        }
        this.cleanup_direct_subscription_for_delegated_account(pubkey, None).await;
    }

    if !owners.is_empty() {
        let provider = provider.clone();
        tokio::spawn(async move {
            join_all(owners.into_iter().map(|owner| {
                let provider = &provider;
                async move {
                    if let Err(error) = provider.subscribe_program(owner).await {
                        warn!(program_id = %owner, %error, "Failed to subscribe to owner program");
                    }
                }
            }))
            .await;
        });
    }

    Ok(ResolvedAccounts {
        requests,
        record_subs,
        missing_delegation_record,
    })
}

#[instrument(skip(this, loader_v3, single_account), fields(pubkey_count = loader_v3.len() + single_account.len()))]
pub(super) async fn resolve_programs<T: ChainRpcClient, U: ChainPubsubClient>(
    this: &FetchCloner<T, U>,
    loader_v3: Vec<(Pubkey, u64)>,
    single_account: Vec<(Pubkey, AccountBuilder)>,
    min_context_slot: Option<u64>,
    fetch_context: AccountFetchContext,
) -> ChainlinkResult<ResolvedPrograms> {
    let provider = &this.remote_account_provider;
    let mut keys = Vec::with_capacity(loader_v3.len());
    let mut program_data_subs = HashSet::with_capacity(loader_v3.len());
    // The entire LoaderV3 batch must meet the newest observed program slot.
    let mut floor = min_context_slot.unwrap_or_default();
    for (program_id, slot) in loader_v3 {
        let data = get_loaderv3_get_program_data_address(&program_id);
        keys.push([program_id, data]);
        program_data_subs.insert(data);
        floor = floor.max(slot);
    }

    let reason = SubscriptionReason::ProgramData;
    acquire_subs(provider, program_data_subs.iter().copied(), reason).await?;
    let pubkeys = keys.as_flattened();
    let fetched = if pubkeys.is_empty() {
        Ok(Vec::new())
    } else {
        this.fetch_count.fetch_add(pubkeys.len() as u64, Ordering::Relaxed);
        provider
            .try_get_multi_until_slots_match(
                pubkeys,
                Some(MatchSlotsConfig {
                    min_context_slot: Some(floor),
                    ..MatchSlotsConfig::new(ChainlinkCompanionFetchKind::ProgramData)
                }),
                fetch_context.with_reason(AccountFetchReason::ProgramData),
            )
            .await
    };
    let (pairs, mut errors) = resolve_pairs([(keys.as_slice(), fetched)]);
    let mut loaded_programs = Vec::with_capacity(pairs.len() + single_account.len());
    for pair in pairs {
        let Some(data) = pair.companion else {
            errors.push(
                ChainlinkError::FailedToResolveProgramDataAccount(
                    pair.companion_pubkey,
                    pair.pubkey,
                )
                .to_string(),
            );
            continue;
        };
        let program = ProgramAccountResolver::try_new(
            pair.pubkey,
            *pair.account.owner(),
            None,
            Some(data.into()),
        )?;
        loaded_programs.push(program.into_loaded_program());
    }
    for (program_id, account) in single_account {
        let program = ProgramAccountResolver::try_new(
            program_id,
            account.read().owner(),
            Some(account),
            None,
        )?;
        loaded_programs.push(program.into_loaded_program());
    }
    if !errors.is_empty() {
        release_subs(
            provider,
            pubkeys.iter().copied(),
            SubscriptionReason::DirectAccount,
        )
        .await;
        release_subs(provider, program_data_subs, reason).await;
        return Err(ChainlinkError::ProgramAccountResolutionsFailed(
            errors.join(", "),
        ));
    }

    Ok(ResolvedPrograms {
        loaded_programs,
        program_data_subs,
    })
}

pub(super) fn direct_subscriptions_to_release(
    requested: &[Pubkey],
    accounts: &[AccountCloneRequest],
    programs: &[LoadedProgram],
    program_data_subs: &HashSet<Pubkey>,
) -> HashSet<Pubkey> {
    let mut releases = requested.iter().copied().collect::<HashSet<_>>();
    for program in programs {
        releases.remove(&program.program_id);
    }
    for request in accounts {
        if request.account.read().is(AccountMode::Delegated) {
            releases.insert(request.pubkey);
        } else {
            releases.remove(&request.pubkey);
        }
    }
    releases.extend(program_data_subs);
    releases
}

async fn materialize_accounts<T, U>(
    this: &FetchCloner<T, U>,
    requests: Vec<AccountCloneRequest>,
    fetch_context: &AccountFetchContext,
    dependency_depth: u8,
) -> ChainlinkResult<()>
where
    T: ChainRpcClient,
    U: ChainPubsubClient,
{
    let mut pending = JoinSet::new();
    for request in requests {
        let this = this.clone();
        let fetch_context = fetch_context.clone();
        pending.spawn(
            async move { this.clone_account(request, fetch_context, dependency_depth).await },
        );
    }
    pending.join_all().await.into_iter().collect::<ChainlinkResult<Vec<_>>>()?;
    Ok(())
}

/// Clones accounts and programs into the bank
#[instrument(skip(this, accounts_to_clone, loaded_programs))]
pub(crate) async fn clone_accounts_and_programs<T, U>(
    this: &FetchCloner<T, U>,
    accounts_to_clone: Vec<AccountCloneRequest>,
    loaded_programs: Vec<LoadedProgram>,
    fetch_context: AccountFetchContext,
    dependency_depth: u8,
) -> ChainlinkResult<()>
where
    T: ChainRpcClient,
    U: ChainPubsubClient,
{
    // 1) Clone programs first so embedded post-delegation actions can load
    // their program accounts during account cloning.
    let mut program_join_set = JoinSet::new();
    for acc in loaded_programs {
        if !this.is_program_allowed(&acc.program_id) {
            metrics::inc_chainlink_clone_accounts_total_with_context(
                fetch_context.clone(),
                ChainlinkCloneRemoteResult::Found,
                ChainlinkCloneIntent::ProgramData,
                ChainlinkCloneOutcome::Skipped,
            );

            continue;
        }
        let this_clone = this.clone();
        let fetch_context = fetch_context.clone();
        program_join_set.spawn(async move { this_clone.clone_program(acc, fetch_context).await });
    }
    program_join_set
        .join_all()
        .await
        .into_iter()
        .collect::<ChainlinkResult<Vec<_>>>()?;

    // 2) Clone accounts without post-delegation actions first so common action
    // dependencies are materialized before action-bearing clone instructions.
    let (accounts_with_actions, accounts_without_actions): (Vec<_>, Vec<_>) = accounts_to_clone
        .into_iter()
        .partition(|request| request.post_delegation_mode.has_actions());

    materialize_accounts(
        this,
        accounts_without_actions,
        &fetch_context,
        dependency_depth,
    )
    .await?;

    // 3) Finally clone accounts that carry embedded post-delegation actions.
    materialize_accounts(
        this,
        accounts_with_actions,
        &fetch_context,
        dependency_depth,
    )
    .await?;

    Ok(())
}
