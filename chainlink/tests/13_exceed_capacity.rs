#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use magicblock_chainlink::{
    AccountFetchEntrypoint, assert_cloned_as_delegated, assert_cloned_as_undelegated,
    assert_not_cloned, assert_not_subscribed,
    testing::{
        context::TestContext, deleg::add_delegation_record_for, init_logger, utils::random_pubkeys,
    },
};
use solana_account::Account;
use solana_pubkey::Pubkey;

#[tokio::test]
async fn delegated_account_survives_readonly_cache_pressure() {
    init_logger();
    let ctx = TestContext::init_with_lru_capacity(100, 8).await;
    let delegated = Pubkey::new_unique();
    let owner = Pubkey::new_unique();
    ctx.rpc_client.add_account(
        delegated,
        Account {
            lamports: 1_000_000,
            owner: delegation_program_api::id(),
            ..Default::default()
        },
    );
    add_delegation_record_for(&ctx.rpc_client, delegated, ctx.validator_pubkey, owner);
    ctx.chainlink
        .ensure_accounts(&[delegated], AccountFetchEntrypoint::RpcGetMultipleAccounts)
        .await
        .unwrap();

    let readonly = random_pubkeys(300);
    for key in &readonly {
        ctx.rpc_client.add_account(
            *key,
            Account {
                lamports: 1_000_000,
                owner,
                ..Default::default()
            },
        );
    }
    for batch in readonly.chunks(20) {
        ctx.chainlink
            .ensure_accounts(batch, AccountFetchEntrypoint::RpcGetMultipleAccounts)
            .await
            .unwrap();
    }

    assert_cloned_as_delegated!(ctx.bank, &[delegated]);
}

/// Proves a flood of non-existent throwaway accounts acquires zero upstream
/// subscriptions, never evicts hot Mirrored accounts from the Engine LRU, and
/// serves repeat lookups from the in-memory negative cache without RPC calls.
#[tokio::test]
async fn missing_accounts_do_not_subscribe_or_evict_mirrored_cache() {
    init_logger();
    let ctx = TestContext::init_with_lru_capacity(100, 8).await;
    let owner = Pubkey::new_unique();
    let mirrored = random_pubkeys(8);
    for key in &mirrored {
        ctx.rpc_client.add_account(
            *key,
            Account {
                lamports: 1_000_000,
                owner,
                ..Default::default()
            },
        );
    }
    ctx.chainlink
        .ensure_accounts(&mirrored, AccountFetchEntrypoint::RpcGetMultipleAccounts)
        .await
        .unwrap();
    assert_cloned_as_undelegated!(ctx.bank, &mirrored, 100);

    let throwaway = random_pubkeys(200);
    let fetches_before_flood = ctx.chainlink.fetch_count().unwrap();
    for batch in throwaway.chunks(20) {
        let claims = ctx
            .chainlink
            .ensure_accounts(batch, AccountFetchEntrypoint::RpcGetMultipleAccounts)
            .await
            .unwrap();
        assert_eq!(claims, batch.len() as u64);
    }
    assert_eq!(
        ctx.chainlink.fetch_count().unwrap(),
        fetches_before_flood + throwaway.len() as u64
    );

    // Zero subscriptions and zero Engine materializations for all 200 misses.
    let throwaway_refs: Vec<&Pubkey> = throwaway.iter().collect();
    assert_not_subscribed!(ctx.chainlink, &throwaway_refs);
    assert_not_cloned!(ctx.bank, &throwaway);

    // Every Mirrored account remains cached in the 8-slot LRU (zero evictions).
    assert_cloned_as_undelegated!(ctx.bank, &mirrored, 100);

    // Re-ensuring all 200 misses within TTL hits the negative cache with zero RPCs.
    let fetches_after_flood = ctx.chainlink.fetch_count().unwrap();
    for batch in throwaway.chunks(20) {
        let claims = ctx
            .chainlink
            .ensure_accounts(batch, AccountFetchEntrypoint::RpcGetMultipleAccounts)
            .await
            .unwrap();
        assert_eq!(claims, 0);
    }
    assert_eq!(ctx.chainlink.fetch_count().unwrap(), fetches_after_flood);

    // Touching the oldest resident Mirrored account promotes it in Engine's LRU
    // so loading 7 newer Mirrored accounts does not evict it.
    let hot = mirrored[0];
    assert_eq!(
        ctx.chainlink
            .ensure_accounts(&[hot], AccountFetchEntrypoint::RpcGetAccount)
            .await
            .unwrap(),
        0
    );
    let newer = random_pubkeys(7);
    for key in &newer {
        ctx.rpc_client.add_account(
            *key,
            Account {
                lamports: 1_000_000,
                owner,
                ..Default::default()
            },
        );
    }
    ctx.chainlink
        .ensure_accounts(&newer, AccountFetchEntrypoint::RpcGetMultipleAccounts)
        .await
        .unwrap();
    assert_cloned_as_undelegated!(ctx.bank, &[hot], 100);
}
