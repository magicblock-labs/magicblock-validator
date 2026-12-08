#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::time::Duration;

use magicblock_chainlink::{
    AccountFetchEntrypoint, assert_cloned_as_delegated, assert_cloned_as_undelegated,
    assert_not_cloned, assert_not_subscribed, assert_subscribed_without_delegation_record,
    testing::{
        accounts::account_shared_with_owner_and_slot, context::TestContext,
        deleg::add_delegation_record_for,
    },
};
use solana_account::{Account, AccountBuilder, AccountMode, AccountSharedData};
use solana_pubkey::Pubkey;
use tracing::*;

// Implements the following flow:
//
// ## Account missing, then created and fetched after TTL, then delegated
// Materialization rules: ../README.md#materialization-and-ordering

#[tokio::test]
async fn test_deleg_after_subscribe_case2() {
    let mut slot: u64 = 11;
    let ttl = Duration::from_millis(50);

    let ctx = TestContext::init_with_missing_account_ttl(slot, ttl).await;
    let TestContext {
        chainlink,
        bank,
        pubsub_client: _,
        rpc_client,
        ..
    } = ctx.clone();

    let pubkey = Pubkey::new_unique();
    let program_pubkey = Pubkey::new_unique();
    let acc = Account {
        lamports: 1_000_000,
        owner: program_pubkey,
        ..Default::default()
    };

    // 1. Initially the account does not exist: negative-cached in memory without
    //    materializing a placeholder or acquiring an upstream subscription.
    {
        info!("1. Initially the account does not exist");
        assert_not_cloned!(bank, &[pubkey]);

        chainlink
            .ensure_accounts(&[pubkey], AccountFetchEntrypoint::RpcGetMultipleAccounts)
            .await
            .unwrap();
        assert_not_cloned!(bank, &[pubkey]);
        assert_not_subscribed!(&chainlink, &[&pubkey]);
    }

    // 2. Account created on base chain with original owner: once the negative-cache
    //    TTL expires, ensure_accounts clones it as Mirrored and subscribes.
    {
        info!("2. Create account owned by program {program_pubkey}");

        slot = rpc_client.set_slot(slot + 11);
        rpc_client.add_account(pubkey, acc.clone());
        tokio::time::sleep(ttl + Duration::from_millis(20)).await;

        chainlink
            .ensure_accounts(&[pubkey], AccountFetchEntrypoint::RpcGetMultipleAccounts)
            .await
            .unwrap();
        assert_cloned_as_undelegated!(bank, &[pubkey], slot, program_pubkey);
        assert_subscribed_without_delegation_record!(&chainlink, &[&pubkey]);
    }

    // 3. Account delegated to us: the active subscription clones it as Delegated
    //    and releases the direct subscription.
    {
        info!("3. Delegate account to us");

        slot = rpc_client.set_slot(slot + 11);
        let acc = account_shared_with_owner_and_slot(&acc, delegation_program_api::id(), slot);
        let delegation_record =
            add_delegation_record_for(&rpc_client, pubkey, ctx.validator_pubkey, program_pubkey);
        let expected = AccountBuilder::from(AccountSharedData::from(acc.owned()))
            .owner(program_pubkey)
            .mode(AccountMode::Delegated)
            .build();
        let mut local_updates = bank.accounts().subscribe(pubkey).await;
        assert!(ctx.send_and_receive_account_update(pubkey, acc, Some(8_000)).await);
        TestContext::wait_for_local_account(&bank, &pubkey, &mut local_updates, &expected).await;
        assert_cloned_as_delegated!(bank, &[pubkey], slot, program_pubkey);
        assert_not_subscribed!(&chainlink, &[&pubkey, &delegation_record]);
    }
}

/// Proves a newer DLP program subscription update immediately invalidates a
/// negative-cache entry (even when it does not materialize locally), while an
/// older pre-miss update is rejected by the cached miss slot.
#[tokio::test]
async fn delegated_account_invalidates_negative_cache_immediately() {
    let mut slot: u64 = 20;
    let ctx = TestContext::init(slot).await;
    let pubkey = Pubkey::new_unique();
    let program_pubkey = Pubkey::new_unique();

    ctx.chainlink
        .ensure_accounts(&[pubkey], AccountFetchEntrypoint::RpcGetMultipleAccounts)
        .await
        .unwrap();
    assert_not_cloned!(ctx.bank, &[pubkey]);
    assert_not_subscribed!(&ctx.chainlink, &[&pubkey]);

    // 1. A delayed update at or below the confirmed miss slot must be dropped
    //    and must not materialize stale state or clear the negative cache.
    let stale_acc = Account {
        lamports: 500_000,
        owner: delegation_program_api::id(),
        ..Default::default()
    };
    let processed_before_stale = ctx.chainlink.fetch_cloner().unwrap().processed_updates_count();
    ctx.pubsub_client.send_program_update(pubkey, slot - 1, &stale_acc).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(8), async {
            while ctx.chainlink.fetch_cloner().unwrap().processed_updates_count()
                <= processed_before_stale
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok(),
        "stale update processing timed out"
    );
    assert_not_cloned!(ctx.bank, &[pubkey]);

    // 2. A newer DLP notification delegated to *another* validator does not
    //    materialize locally, yet still clears the negative cache so an
    //    immediate ensure within TTL performs a real fetch.
    let other_authority = Pubkey::new_unique();
    slot = ctx.rpc_client.set_slot(slot + 5);
    let other_delegated = Account {
        lamports: 1_000_000,
        owner: delegation_program_api::id(),
        ..Default::default()
    };
    ctx.rpc_client.add_account(pubkey, other_delegated.clone());
    add_delegation_record_for(&ctx.rpc_client, pubkey, other_authority, program_pubkey);
    let processed_before_other = ctx.chainlink.fetch_cloner().unwrap().processed_updates_count();
    ctx.pubsub_client.send_program_update(pubkey, slot, &other_delegated).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(8), async {
            while ctx.chainlink.fetch_cloner().unwrap().processed_updates_count()
                <= processed_before_other
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok(),
        "other-validator DLP update processing timed out"
    );
    assert_not_cloned!(ctx.bank, &[pubkey]);

    let claims = ctx
        .chainlink
        .ensure_accounts(&[pubkey], AccountFetchEntrypoint::RpcGetMultipleAccounts)
        .await
        .unwrap();
    assert_eq!(
        claims, 1,
        "negative cache must have been invalidated by the newer DLP update"
    );
    assert_cloned_as_undelegated!(ctx.bank, &[pubkey], slot, program_pubkey);
}

/// Proves transaction preparation always revalidates a cached read miss so a
/// newly created base-chain account is never hidden from `sendTransaction`.
#[tokio::test]
async fn send_transaction_revalidates_cached_read_miss() {
    let mut slot: u64 = 11;
    let ctx = TestContext::init(slot).await;
    let pubkey = Pubkey::new_unique();
    let owner = Pubkey::new_unique();

    // Populate the negative cache via a read RPC miss.
    let claims = ctx
        .chainlink
        .ensure_accounts(&[pubkey], AccountFetchEntrypoint::RpcGetAccount)
        .await
        .unwrap();
    assert_eq!(claims, 1);
    assert_not_cloned!(ctx.bank, &[pubkey]);
    assert_not_subscribed!(&ctx.chainlink, &[&pubkey]);

    // Create the account on base chain while the read negative cache is still warm.
    slot = ctx.rpc_client.set_slot(slot + 1);
    ctx.rpc_client.add_account(
        pubkey,
        Account {
            lamports: 1_000_000,
            owner,
            ..Default::default()
        },
    );

    // A read RPC still hits the TTL negative cache, whereas SendTransaction revalidates.
    let tx_claims = ctx
        .chainlink
        .ensure_accounts(
            &[pubkey],
            AccountFetchEntrypoint::SendTransaction(solana_signature::Signature::from([1u8; 64])),
        )
        .await
        .unwrap();
    assert_eq!(tx_claims, 1);
    assert_cloned_as_undelegated!(ctx.bank, &[pubkey], slot, owner);
    assert_subscribed_without_delegation_record!(&ctx.chainlink, &[&pubkey]);
}
