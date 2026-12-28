use std::time::{Duration, Instant};

use ::metrics::metrics::{AccountFetchContext, AccountFetchReason, ChainlinkCompanionFetchKind};
use solana_account::AccountBuilder;
use solana_loader_v3_interface::state::UpgradeableLoaderState;
use solana_pubkey::Pubkey;
use tracing::*;

use super::{
    CompanionFetchLogContext, FetchCloner, ProgramVerifyState, log_companion_fetch_failure,
    subscription::release_subs, types::ResolvedPair,
};
use crate::remote_account_provider::{
    ChainPubsubClient, ChainRpcClient, SubscriptionReason,
    program_account::{
        LOADER_V1, LOADER_V2, LOADER_V3, ProgramAccountResolver,
        get_loaderv3_get_program_data_address,
    },
};

/// Minimum spacing between remote verifications of an already-loaded
/// LoaderV3 program. Providers emit a notification for heavily-invoked
/// program accounts on every mainnet slot without anything changing;
/// this bounds upgrade-detection latency for such programs to roughly
/// the window, at a cost of one ~45-byte header fetch per window.
#[cfg(not(test))]
const PROGRAM_VERIFY_THROTTLE: Duration = Duration::from_secs(60);
#[cfg(test)]
const PROGRAM_VERIFY_THROTTLE: Duration = Duration::from_millis(300);

/// Length of the programdata metadata prefix (tag + deploy slot +
/// authority) the header check compares.
fn programdata_header_len() -> usize {
    UpgradeableLoaderState::size_of_programdata_metadata()
}

/// Schedules a single verification at throttle-window expiry so
/// notifications suppressed within the window are never lost — without
/// this, an upgrade of a rarely-invoked program could go undetected
/// indefinitely because no later notification would re-trigger a check.
fn schedule_deferred_verify<T, U>(
    this: &FetchCloner<T, U>,
    pubkey: Pubkey,
    account: &AccountBuilder,
    log_context: &CompanionFetchLogContext,
    elapsed: Duration,
) where
    T: ChainRpcClient,
    U: ChainPubsubClient,
{
    {
        let mut cache = this.program_verify_cache.lock();
        match cache.get_mut(&pubkey) {
            Some(state) if !state.deferred_verify => {
                state.deferred_verify = true;
            }
            // Already scheduled or state gone: nothing to do.
            _ => return,
        }
    }
    let this = this.clone();
    let account = account.clone();
    let ctx = log_context.clone();
    let delay = PROGRAM_VERIFY_THROTTLE.saturating_sub(elapsed) + Duration::from_millis(10);
    tokio::task::spawn(async move {
        tokio::time::sleep(delay).await;
        if let Some(state) = this.program_verify_cache.lock().get_mut(&pubkey) {
            state.deferred_verify = false;
        }
        // Box-erased to break the async type cycle with the handler.
        let fut: std::pin::Pin<Box<dyn Future<Output = ()> + Send>> =
            Box::pin(handle_update(&this, pubkey, account, &ctx));
        fut.await;
    });
}

/// Resolves a subscription update for a program this validator already
/// loaded without re-pulling the full program data. Returns `true` when
/// the update needs no further handling: immutable programs carry no
/// information, and LoaderV3 programs are verified against a ~45-byte
/// programdata header fetch (throttled, with a deferred check covering
/// suppressed notifications). Any doubt returns `false` so the caller
/// runs the unchanged full-reload path.
async fn resolve_update_for_loaded_program<T, U>(
    this: &FetchCloner<T, U>,
    pubkey: Pubkey,
    account: &AccountBuilder,
    program_data_pubkey: Pubkey,
    log_context: &CompanionFetchLogContext,
) -> bool
where
    T: ChainRpcClient,
    U: ChainPubsubClient,
{
    let Some(state) = this.program_verify_cache.lock().get(&pubkey).cloned() else {
        // Not loaded by this process yet: full load.
        return false;
    };
    if !this.contains_account(&pubkey) {
        // The bank copy was evicted since the load that populated the
        // cache; drop the stale entry (and the persistent programdata
        // watch held for it) and reload.
        this.program_verify_cache.lock().pop(&pubkey);
        // Rechecked under the index lock: a concurrent clone that saw the
        // entry (AlreadyInstalled) may have re-materialized the program
        // after the miss above — its watch must survive. Both sides
        // serialize on this lock and the clone re-asserts its watch after
        // inserting into the bank, so every interleaving keeps a watch.
        let released_watch = {
            let mut index = this.programdata_index.lock();
            if !this.contains_account(&pubkey) {
                index.pop(&program_data_pubkey).is_some()
            } else {
                false
            }
        };
        if released_watch {
            this.remote_account_provider
                .forget_subscription_reason(&program_data_pubkey, SubscriptionReason::ProgramData)
                .await;
        }
        return false;
    }

    if account.read().owner() == LOADER_V2 {
        // LoaderV2 programs are immutable once deployed.
        return true;
    }
    if account.read().owner() != LOADER_V3 {
        return false;
    }
    let elapsed = state.verified_at.elapsed();
    if elapsed < PROGRAM_VERIFY_THROTTLE {
        // Suppressed, but never lost: a single verification covering the
        // window's notifications runs at window expiry.
        schedule_deferred_verify(this, pubkey, account, log_context, elapsed);
        return true;
    }
    let Some(loaded_header) = state.programdata_header else {
        return false;
    };

    match this
        .remote_account_provider
        .get_account_data_slice(
            &program_data_pubkey,
            0,
            programdata_header_len(),
            account.read().slot(),
        )
        .await
    {
        // Comparing the raw metadata prefix catches deploy-slot changes
        // (upgrades) and authority changes alike. Responses are truncated
        // to the prefix in case a provider ignores `dataSlice`.
        Ok(Some(header))
            if header.get(..programdata_header_len()).unwrap_or(&header) == loaded_header =>
        {
            if let Some(state) = this.program_verify_cache.lock().get_mut(&pubkey) {
                state.verified_at = Instant::now();
            }
            true
        }
        // Header changed, or programdata closed: reload so the bank
        // reflects remote state.
        Ok(_) => false,
        Err(err) => {
            warn!(
                pubkey = %pubkey,
                program_data = %program_data_pubkey,
                error = %err,
                "Programdata header check failed; falling back to full program reload"
            );
            false
        }
    }
}

pub(super) async fn handle_update<T, U>(
    this: &FetchCloner<T, U>,
    pubkey: Pubkey,
    account: AccountBuilder,
    log_context: &CompanionFetchLogContext,
) where
    T: ChainRpcClient,
    U: ChainPubsubClient,
{
    if !this.is_program_allowed(&pubkey) {
        return;
    }

    let owner = account.read().owner();
    if owner == LOADER_V1 {
        // This is a program deployed on chain with BPFLoader1111111111111111111111111111111111.
        // By definition it cannot be upgraded, hence we should never get a subscription
        // update for it.
        error!(pubkey = %pubkey, "Unexpected subscription update for program loaded with LoaderV1");
        return;
    }

    let program_data_pubkey = get_loaderv3_get_program_data_address(&pubkey);
    if resolve_update_for_loaded_program(this, pubkey, &account, program_data_pubkey, log_context)
        .await
    {
        return;
    }

    let context = AccountFetchContext::subscription_update(AccountFetchReason::ProgramLoad);
    if owner != LOADER_V3 {
        load_program(this, pubkey, account, None, context).await;
        return;
    }

    let reason = SubscriptionReason::ProgramData;
    let acquired = this
        .acquire_subscription_reason(&program_data_pubkey, reason)
        .await
        .inspect_err(|error| {
            warn!(
                pubkey = %program_data_pubkey,
                ?error,
                "Failed to acquire program data subscription reason"
            );
        })
        .is_ok();
    let keys = [pubkey, program_data_pubkey];
    let kind = ChainlinkCompanionFetchKind::ProgramData;
    let snapshot = this
        .fetch_account_pair(
            keys,
            account.read().slot(),
            context.clone().with_reason(AccountFetchReason::ProgramData),
            kind,
        )
        .await
        .and_then(|accounts| ResolvedPair::from_snapshot(keys, accounts));
    match snapshot {
        Ok(pair) => {
            load_program(
                this,
                pubkey,
                pair.account.into(),
                pair.companion.map(AccountBuilder::from),
                context,
            )
            .await;
        }
        Err(error) => log_companion_fetch_failure(log_context, program_data_pubkey, kind, &error),
    }
    if acquired {
        release_subs(
            &this.remote_account_provider,
            [program_data_pubkey],
            SubscriptionReason::DirectAccount,
        )
        .await;
        release_subs(&this.remote_account_provider, [program_data_pubkey], reason).await;
    }
}

async fn load_program<T: ChainRpcClient, U: ChainPubsubClient>(
    this: &FetchCloner<T, U>,
    pubkey: Pubkey,
    account: AccountBuilder,
    program_data: Option<AccountBuilder>,
    context: AccountFetchContext,
) {
    let programdata_header = program_data
        .as_ref()
        .and_then(|pd| pd.read().data().get(..programdata_header_len()).map(<[u8]>::to_vec));
    let program = match ProgramAccountResolver::try_new(
        pubkey,
        account.read().owner(),
        Some(account),
        program_data,
    ) {
        Ok(program) => program.into_loaded_program(),
        Err(error) => {
            warn!(%pubkey, %error, "Failed to resolve program account into bank");
            return;
        }
    };
    if let Err(error) = this.clone_program(program, context).await {
        warn!(%pubkey, %error, "Failed to clone program into bank");
        return;
    }
    // A failed load must be retryable on the next notification.
    this.program_verify_cache.lock().put(
        pubkey,
        ProgramVerifyState {
            programdata_header,
            verified_at: Instant::now(),
            deferred_verify: false,
        },
    );
}
