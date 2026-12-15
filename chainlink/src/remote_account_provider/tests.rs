use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicU64},
    time::Duration,
};

use ::metrics::metrics::{
    ChainlinkPendingFetchLayer, ChainlinkPendingFetchOutcome,
    chainlink_pending_fetch_accounts_value, chainlink_pending_fetch_waiters_gauge_value,
    chainlink_pending_fetch_waiters_value, chainlink_subscription_cleanup_accounts_value,
    chainlink_subscription_registration_accounts_value,
    chainlink_subscription_release_accounts_value,
};
use solana_account::{Account, AccountSharedData};
use solana_system_interface::program as system_program;
use tokio::sync::mpsc;

use super::*;
use crate::{
    remote_account_provider::{
        chain_pubsub_client::mock::ChainPubsubClientMock, chain_slot::ChainSlot,
    },
    testing::{
        init_logger,
        rpc_client_mock::{AccountAtSlot, ChainRpcClientMock, ChainRpcClientMockBuilder},
        utils::{create_test_subscribed_accounts, random_pubkey},
    },
};

struct ProviderTestCtx {
    provider: Arc<RemoteAccountProvider<ChainRpcClientMock, ChainPubsubClientMock>>,
    rpc_client: ChainRpcClientMock,
    pubsub_client: ChainPubsubClientMock,
    _forward_rx: mpsc::Receiver<ForwardedSubscriptionUpdate>,
}

async fn setup_provider(pubkey: Pubkey, account: Account) -> ProviderTestCtx {
    let rpc_client = ChainRpcClientMockBuilder::new()
        .slot(100)
        .clock_sysvar_for_slot(100)
        .accounts(vec![(pubkey, account)].into_iter().collect())
        .build();

    let (updates_sender, updates_receiver) = mpsc::channel(1_000);
    let pubsub_client = ChainPubsubClientMock::new(updates_sender, updates_receiver);

    let (forward_tx, forward_rx) = mpsc::channel(1_000);
    let (subscribed_accounts, config) = create_test_subscribed_accounts();
    let chain_slot = Arc::<AtomicU64>::default();

    let provider = Arc::new(
        RemoteAccountProvider::new(
            rpc_client.clone(),
            pubsub_client.clone(),
            forward_tx,
            &config,
            subscribed_accounts,
            ChainSlot::new(chain_slot),
        )
        .await
        .unwrap(),
    );

    ProviderTestCtx {
        provider,
        rpc_client,
        pubsub_client,
        _forward_rx: forward_rx,
    }
}

async fn setup_provider_multi(accounts: Vec<(Pubkey, Account)>) -> ProviderTestCtx {
    let rpc_client = ChainRpcClientMockBuilder::new()
        .slot(100)
        .clock_sysvar_for_slot(100)
        .accounts(accounts.into_iter().collect())
        .build();

    let (updates_sender, updates_receiver) = mpsc::channel(1_000);
    let pubsub_client = ChainPubsubClientMock::new(updates_sender, updates_receiver);

    let (forward_tx, forward_rx) = mpsc::channel(1_000);
    let (subscribed_accounts, config) = create_test_subscribed_accounts();
    let chain_slot = Arc::<AtomicU64>::default();

    let provider = Arc::new(
        RemoteAccountProvider::new(
            rpc_client.clone(),
            pubsub_client.clone(),
            forward_tx,
            &config,
            subscribed_accounts,
            ChainSlot::new(chain_slot),
        )
        .await
        .unwrap(),
    );

    ProviderTestCtx {
        provider,
        rpc_client,
        pubsub_client,
        _forward_rx: forward_rx,
    }
}

#[tokio::test]
async fn snapshot_retries_lagging_rpc_without_subscribing() {
    let record = Pubkey::new_unique();
    let metadata = Pubkey::new_unique();
    let ctx = setup_provider_multi(vec![
        (record, Account::default()),
        (metadata, Account::default()),
    ])
    .await;
    let provider = ctx.provider.clone();
    let task = tokio::spawn(async move {
        provider
            .fetch_snapshot_until_slot(
                &[record, metadata],
                101,
                AccountFetchContext::rpc_get_multiple_accounts(),
                Some(ChainlinkCompanionFetchKind::DelegationRecord),
            )
            .await
    });

    let started = time::Instant::now();
    // The second request starts only after the first response failed the slot floor.
    while ctx.rpc_client.multi_account_fetches() < 2 {
        assert!(started.elapsed() < Duration::from_secs(2));
        time::sleep(Duration::from_millis(10)).await;
    }
    ctx.rpc_client.set_slot(101);

    let accounts = task.await.unwrap().unwrap();
    assert_eq!(accounts.len(), 2);
    assert!(accounts.iter().all(|account| account.slot() == 101));
    assert!(ctx.rpc_client.multi_account_fetches() >= 2);
    let subscriptions = ctx.pubsub_client.subscriptions_union();
    assert!(!subscriptions.contains(&record));
    assert!(!subscriptions.contains(&metadata));
    assert!(
        !ctx.provider
            .has_subscription_reason(&record, SubscriptionReason::DirectAccount)
            .await
    );
    assert!(
        !ctx.provider
            .has_subscription_reason(&metadata, SubscriptionReason::DirectAccount)
            .await
    );
}

fn pending_accounts_value(
    origin: impl Into<AccountFetchContext>,
    outcome: ChainlinkPendingFetchOutcome,
) -> u64 {
    chainlink_pending_fetch_accounts_value(
        origin,
        ChainlinkPendingFetchLayer::RemoteAccountProvider,
        outcome,
    )
}

fn pending_waiters_value(origin: impl Into<AccountFetchContext>) -> u64 {
    chainlink_pending_fetch_waiters_value(origin, ChainlinkPendingFetchLayer::RemoteAccountProvider)
}

fn pending_waiters_gauge_value() -> i64 {
    chainlink_pending_fetch_waiters_gauge_value(ChainlinkPendingFetchLayer::RemoteAccountProvider)
}

async fn wait_for_fetching_waiter_count(
    provider: &RemoteAccountProvider<ChainRpcClientMock, ChainPubsubClientMock>,
    pubkey: Pubkey,
    expected: usize,
) {
    let start = time::Instant::now();
    let timeout = Duration::from_secs(2);
    loop {
        let waiter_count = {
            let fetching = provider.fetching_accounts.lock();
            fetching.get(&pubkey).map(|s| s.waiters.len()).unwrap_or(0)
        };
        if waiter_count == expected {
            break;
        }
        assert!(
            start.elapsed() < timeout,
            "fetching_accounts waiter count for {pubkey} should be \
             {expected} within {timeout:?}; got {waiter_count}"
        );
        time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_direct_subscription(pubsub_client: &ChainPubsubClientMock, pubkey: Pubkey) {
    let start = time::Instant::now();
    let timeout = Duration::from_secs(2);
    loop {
        if pubsub_client.subscriptions_union().contains(&pubkey) {
            break;
        }
        assert!(
            start.elapsed() < timeout,
            "direct subscription for {pubkey} should be registered within {timeout:?}"
        );
        time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_pending_account_delta_at_least(
    origin: AccountFetchContext,
    outcome: ChainlinkPendingFetchOutcome,
    baseline: u64,
    minimum_delta: u64,
) {
    let start = time::Instant::now();
    let timeout = Duration::from_secs(2);
    loop {
        let delta = pending_accounts_value(origin.clone(), outcome).saturating_sub(baseline);
        if delta >= minimum_delta {
            break;
        }
        assert!(
            start.elapsed() < timeout,
            "pending account metric delta for {outcome} should increase by at least \
             {minimum_delta} within {timeout:?}; got {delta}"
        );
        time::sleep(Duration::from_millis(10)).await;
    }
}

struct TestSlotConfig {
    current_slot: u64,
    account1_slot: u64,
    account2_slot: u64,
}

#[tokio::test]
async fn test_try_get_multi_short_multi_account_response_returns_error() {
    let _metrics_guard = crate::testing::pending_metric_test_lock().lock().await;
    init_logger();

    let pubkey1 = Pubkey::new_unique();
    let pubkey2 = Pubkey::new_unique();
    let account1 = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };
    let account2 = Account {
        lamports: 2_000_000,
        data: vec![5, 6, 7, 8],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let rpc_client = ChainRpcClientMockBuilder::new()
        .slot(100)
        .clock_sysvar_for_slot(100)
        .account(pubkey1, account1)
        .account(pubkey2, account2)
        .truncate_multi_account_response_to(1)
        .build();

    let (updates_sender, updates_receiver) = mpsc::channel(1_000);
    let pubsub_client = ChainPubsubClientMock::new(updates_sender, updates_receiver);

    let (forward_tx, _forward_rx) = mpsc::channel(1_000);
    let (subscribed_accounts, config) = create_test_subscribed_accounts();
    let chain_slot = Arc::<AtomicU64>::default();

    let provider = RemoteAccountProvider::new(
        rpc_client,
        pubsub_client,
        forward_tx,
        &config,
        subscribed_accounts,
        ChainSlot::new(chain_slot),
    )
    .await
    .unwrap();

    let result = time::timeout(
        Duration::from_millis(500),
        provider.try_get_multi(
            &[pubkey1, pubkey2],
            None,
            AccountFetchContext::rpc_get_account(),
            None,
        ),
    )
    .await;

    let fetch_result = result.expect("try_get_multi should not hang");
    assert!(fetch_result.is_err());
}

async fn setup_matching_slots(
    config: TestSlotConfig,
    pubkey1: Pubkey,
    pubkey2: Pubkey,
) -> (
    RemoteAccountProvider<ChainRpcClientMock, ChainPubsubClientMock>,
    mpsc::Receiver<ForwardedSubscriptionUpdate>,
) {
    init_logger();

    let rpc_client = ChainRpcClientMockBuilder::new()
        .slot(config.current_slot)
        .account(
            pubkey1,
            Account {
                lamports: 555,
                data: vec![],
                owner: system_program::id(),
                executable: false,
                rent_epoch: 0,
            },
        )
        .account(
            pubkey2,
            Account {
                lamports: 666,
                data: vec![],
                owner: system_program::id(),
                executable: false,
                rent_epoch: 0,
            },
        )
        .account_override_slot(&pubkey1, config.account1_slot)
        .account_override_slot(&pubkey2, config.account2_slot)
        .build();
    let (tx, rx) = mpsc::channel(1);
    let pubsub_client = ChainPubsubClientMock::new(tx, rx);

    let (forward_tx, forward_rx) = mpsc::channel(100);
    let (subscribed_accounts, config) = create_test_subscribed_accounts();
    let chain_slot = Arc::<AtomicU64>::default();

    (
        RemoteAccountProvider::new(
            rpc_client,
            pubsub_client,
            forward_tx,
            &config,
            subscribed_accounts,
            ChainSlot::new(chain_slot),
        )
        .await
        .unwrap(),
        forward_rx,
    )
}

#[tokio::test]
async fn test_try_get_multi_setup_subscriptions_failure_cleans_up_pending_entry() {
    let _metrics_guard = crate::testing::pending_metric_test_lock().lock().await;
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account).await;

    pubsub_client.block_subscribe();

    let task_handle = tokio::spawn({
        let provider = provider.clone();
        async move {
            provider
                .try_get_multi(
                    &[pubkey],
                    None,
                    AccountFetchContext::rpc_get_account(),
                    None,
                )
                .await
        }
    });

    pubsub_client.wait_for_subscribe_attempts(1).await;
    time::sleep(Duration::from_millis(50)).await;
    assert!(provider.is_pending(&pubkey));

    pubsub_client.simulate_disconnect();
    pubsub_client.release_subscribe();

    let result = time::timeout(Duration::from_secs(2), task_handle)
        .await
        .expect("owner task should complete")
        .expect("owner task should not panic");
    let err = result.expect_err("setup_subscriptions should fail");
    assert!(err.to_string().contains("subscription(s) failed"));
    assert!(!provider.is_pending(&pubkey));

    pubsub_client.try_reconnect().await.unwrap();
    let retry = provider
        .try_get_multi(
            &[pubkey],
            None,
            AccountFetchContext::rpc_get_account(),
            None,
        )
        .await
        .expect("retry after cleanup should succeed");
    assert_eq!(retry.len(), 1);
}

#[tokio::test]
async fn test_try_get_multi_waiter_receives_setup_subscriptions_failure() {
    let _metrics_guard = crate::testing::pending_metric_test_lock().lock().await;
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account).await;

    pubsub_client.block_subscribe();

    let first_task_handle = tokio::spawn({
        let provider = provider.clone();
        async move {
            provider
                .try_get_multi(
                    &[pubkey],
                    None,
                    AccountFetchContext::rpc_get_account(),
                    None,
                )
                .await
        }
    });

    pubsub_client.wait_for_subscribe_attempts(1).await;
    time::sleep(Duration::from_millis(50)).await;

    let second_task_handle = tokio::spawn({
        let provider = provider.clone();
        async move {
            provider
                .try_get_multi(
                    &[pubkey],
                    None,
                    AccountFetchContext::rpc_get_account(),
                    None,
                )
                .await
        }
    });

    let waiter_registration_start = time::Instant::now();
    let waiter_registration_timeout = Duration::from_secs(2);
    loop {
        let waiter_count = {
            let fetching = provider.fetching_accounts.lock();
            fetching.get(&pubkey).map(|s| s.waiters.len()).unwrap_or(0)
        };
        if waiter_count >= 2 {
            break;
        }
        assert!(
            waiter_registration_start.elapsed() < waiter_registration_timeout,
            "second_task_handle did not register as a waiter in \
             provider.fetching_accounts for {pubkey} within \
             {waiter_registration_timeout:?}"
        );
        time::sleep(Duration::from_millis(10)).await;
    }

    pubsub_client.simulate_disconnect();
    pubsub_client.release_subscribe();

    let first_result = time::timeout(Duration::from_secs(2), first_task_handle)
        .await
        .expect("owner task should complete")
        .expect("owner task should not panic");
    let second_result = time::timeout(Duration::from_secs(2), second_task_handle)
        .await
        .expect("waiter task should complete")
        .expect("waiter task should not panic");

    let first_err = first_result.expect_err("owner should fail");
    let second_err = second_result.expect_err("waiter should fail");
    assert!(first_err.to_string().contains("subscription(s) failed"));
    assert!(second_err.to_string().contains("subscription(s) failed"));
    assert!(!provider.is_pending(&pubkey));
}

#[tokio::test]
async fn test_ensure_subscription_does_not_duplicate_existing_reason() {
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![],
        owner: system_program::id(),
        executable: false,
        rent_epoch: 0,
    };
    let ProviderTestCtx { provider, .. } = setup_provider(pubkey, account).await;

    provider
        .ensure_subscription(&pubkey, SubscriptionReason::AtaProjection)
        .await
        .unwrap();
    provider
        .ensure_subscription(&pubkey, SubscriptionReason::AtaProjection)
        .await
        .unwrap();

    let unsubscribed = provider
        .release_single_subscription(&pubkey, SubscriptionReason::AtaProjection)
        .await
        .unwrap();

    assert!(unsubscribed);
    assert!(!provider.is_watching(&pubkey));
}

#[tokio::test]
async fn test_release_subscription_reason_keeps_watching_until_last_direct_refcount() {
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account).await;

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();

    let unsubscribed = provider
        .release_single_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();

    assert!(!unsubscribed);
    assert!(provider.is_watching(&pubkey));
    assert!(pubsub_client.subscriptions_union().contains(&pubkey));

    let unsubscribed = provider
        .release_single_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();

    assert!(unsubscribed);
    assert!(!provider.is_watching(&pubkey));
    assert!(!pubsub_client.subscriptions_union().contains(&pubkey));
}

#[tokio::test]
async fn test_release_subscription_reason_all_clears_duplicate_reason_counts() {
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx { provider, _forward_rx, .. } = setup_provider(pubkey, account).await;

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    provider
        .acquire_subscription(&pubkey, SubscriptionReason::UndelegationTracking)
        .await
        .unwrap();

    assert!(provider.is_watching(&pubkey));

    let unsubscribed = provider
        .release_subscription_reason_silently_for_delegated_account(
            &pubkey,
            SubscriptionReason::DirectAccount,
            None,
        )
        .await
        .unwrap();

    assert!(!unsubscribed);
    assert!(provider.is_watching(&pubkey));

    let unsubscribed = provider
        .release_subscription_reason_silently_for_delegated_account(
            &pubkey,
            SubscriptionReason::UndelegationTracking,
            None,
        )
        .await
        .unwrap();

    assert!(unsubscribed);
    assert!(!provider.is_watching(&pubkey));
}

#[tokio::test]
async fn test_release_subscription_reason_unsubscribes_after_final_release() {
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account).await;

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();

    pubsub_client.fail_next_unsubscriptions(1);
    assert!(
        !provider
            .release_single_subscription(&pubkey, SubscriptionReason::DirectAccount)
            .await
            .unwrap()
    );
    assert!(
        provider
            .has_subscription_reason(&pubkey, SubscriptionReason::DirectAccount)
            .await
    );
    assert!(provider.is_watching(&pubkey));

    let unsubscribed = provider
        .release_single_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();

    assert!(unsubscribed);
    assert!(!provider.is_watching(&pubkey));
    assert!(!pubsub_client.subscriptions_union().contains(&pubkey));

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    pubsub_client.remove_subscription(&pubkey);
    // An already-absent remote watch is not an unsubscribe failure and must
    // not leave desired ownership behind for the reconciler to recreate.
    assert!(
        !provider
            .release_single_subscription(&pubkey, SubscriptionReason::DirectAccount)
            .await
            .unwrap()
    );
    assert!(
        !provider
            .has_subscription_reason(&pubkey, SubscriptionReason::DirectAccount)
            .await
    );
    assert!(!provider.is_watching(&pubkey));
}

#[tokio::test]
async fn test_delegated_direct_cleanup_removes_final_direct_reason_without_notification() {
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account).await;
    let mut removed_rx = provider.try_get_stale_account_rx().unwrap();

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();

    let unsubscribed = provider
        .release_subscription_reason_silently_for_delegated_account(
            &pubkey,
            SubscriptionReason::DirectAccount,
            None,
        )
        .await
        .unwrap();

    assert!(unsubscribed);
    assert!(!provider.is_watching(&pubkey));
    assert!(!pubsub_client.subscriptions_union().contains(&pubkey));
    assert!(matches!(
        removed_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn test_delegated_direct_cleanup_keeps_undelegation_tracking() {
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account).await;

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    provider
        .acquire_subscription(&pubkey, SubscriptionReason::UndelegationTracking)
        .await
        .unwrap();

    let unsubscribed = provider
        .release_subscription_reason_silently_for_delegated_account(
            &pubkey,
            SubscriptionReason::DirectAccount,
            None,
        )
        .await
        .unwrap();

    assert!(!unsubscribed);
    assert!(provider.is_watching(&pubkey));
    assert!(pubsub_client.subscriptions_union().contains(&pubkey));

    let unsubscribed = provider
        .release_subscription_reason_silently_for_delegated_account(
            &pubkey,
            SubscriptionReason::UndelegationTracking,
            None,
        )
        .await
        .unwrap();

    assert!(unsubscribed);
    assert!(!provider.is_watching(&pubkey));
    assert!(!pubsub_client.subscriptions_union().contains(&pubkey));
}

#[tokio::test]
async fn test_undelegation_tracking_refresh_forwards_only_tracked_accounts() {
    let tracked_pubkey = Pubkey::new_unique();
    let tracked_account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };
    let direct_only_pubkey = Pubkey::new_unique();
    let direct_only_account = Account {
        lamports: 2_000_000,
        data: vec![5, 6, 7, 8],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        rpc_client,
        _forward_rx: mut forward_rx,
        ..
    } = setup_provider(tracked_pubkey, tracked_account).await;
    rpc_client.add_account(direct_only_pubkey, direct_only_account);

    provider
        .acquire_subscription(&tracked_pubkey, SubscriptionReason::UndelegationTracking)
        .await
        .unwrap();
    provider
        .acquire_subscription(&direct_only_pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();

    let watch = provider.undelegation_watch(&tracked_pubkey).await.unwrap();

    let fetches_before = rpc_client.multi_account_fetches();
    let pipeline_open = RemoteAccountProvider::<
        ChainRpcClientMock,
        ChainPubsubClientMock,
    >::refresh_undelegation_tracking_accounts_once(
        &rpc_client,
        &provider.subscription_ownership,
        provider.subscription_forwarder.as_ref(),
    )
    .await;

    assert!(pipeline_open);
    assert_eq!(rpc_client.multi_account_fetches(), fetches_before + 1);

    let update = time::timeout(Duration::from_secs(2), async {
        forward_rx.recv().await.expect("forward channel should be open")
    })
    .await
    .expect("refresh should forward the tracked account");
    assert_eq!(update.pubkey, tracked_pubkey);
    assert_eq!(
        update.source,
        SubscriptionSource::UndelegationRefresh(watch)
    );
    assert_eq!(update.account.slot(), 100);
    assert_eq!(update.account.fresh_lamports(), Some(1_000_000));
}

#[tokio::test]
async fn test_subscription_reasons_do_not_release_each_other() {
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account).await;

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DelegationRecord)
        .await
        .unwrap();

    let unsubscribed = provider
        .release_single_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();

    assert!(!unsubscribed);
    assert!(provider.is_watching(&pubkey));
    assert!(pubsub_client.subscriptions_union().contains(&pubkey));

    let unsubscribed = provider
        .release_single_subscription(&pubkey, SubscriptionReason::DelegationRecord)
        .await
        .unwrap();

    assert!(unsubscribed);
    assert!(!provider.is_watching(&pubkey));
    assert!(!pubsub_client.subscriptions_union().contains(&pubkey));
}

#[tokio::test]
async fn test_concurrent_reason_changes_do_not_unsubscribe_until_final_release() {
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account).await;

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();

    let (acquire_result, release_result) = tokio::join!(
        provider.acquire_subscription(&pubkey, SubscriptionReason::DelegationRecord,),
        provider.release_single_subscription(&pubkey, SubscriptionReason::DirectAccount,)
    );
    acquire_result.unwrap();
    let unsubscribed = release_result.unwrap();

    assert!(!unsubscribed);
    assert!(provider.is_watching(&pubkey));
    assert!(pubsub_client.subscriptions_union().contains(&pubkey));

    let unsubscribed = provider
        .release_single_subscription(&pubkey, SubscriptionReason::DelegationRecord)
        .await
        .unwrap();

    assert!(unsubscribed);
    assert!(!provider.is_watching(&pubkey));
    assert!(!pubsub_client.subscriptions_union().contains(&pubkey));
}

#[tokio::test]
async fn test_reconciler_does_not_unsubscribe_registration_before_tracking() {
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account).await;

    pubsub_client.pause_after_subscribe_insert();
    let insertions_before = pubsub_client.subscribe_insertions();

    let provider_for_acquire = provider.clone();
    let acquire = tokio::spawn(async move {
        provider_for_acquire
            .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
            .await
    });

    pubsub_client.wait_for_subscribe_insertions(insertions_before + 1).await;

    assert!(pubsub_client.subscriptions_union().contains(&pubkey));
    assert!(!provider.is_watching(&pubkey));

    let provider_for_reconcile = provider.clone();
    let reconcile = tokio::spawn(async move {
        provider_for_reconcile.reconcile_subscriptions_once_for_test().await
    });

    time::sleep(Duration::from_millis(50)).await;

    assert!(
        pubsub_client.subscriptions_union().contains(&pubkey),
        "reconciler must not unsubscribe a registration that is in pubsub but not yet in the pubsub tracking"
    );

    pubsub_client.resume_after_subscribe_insert();
    acquire
        .await
        .expect("acquire task should not panic")
        .expect("subscription acquire should succeed");
    reconcile.await.expect("reconcile task should not panic");

    assert!(provider.is_watching(&pubkey));
    assert!(pubsub_client.subscriptions_union().contains(&pubkey));
}

#[tokio::test]
async fn test_lock_aware_reconciler_still_removes_truly_stale_pubsub_only_subscription() {
    let setup_pubkey = Pubkey::new_unique();
    let stale_pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(setup_pubkey, account).await;

    pubsub_client.insert_subscription(stale_pubkey);
    assert!(pubsub_client.subscriptions_union().contains(&stale_pubkey));
    assert!(!provider.is_watching(&stale_pubkey));

    provider.reconcile_subscriptions_once_for_test().await;

    assert!(!pubsub_client.subscriptions_union().contains(&stale_pubkey));
}

#[tokio::test]
async fn test_lock_aware_reconciler_resubscribes_tracked_missing_pubsub() {
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account).await;

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    assert!(provider.is_watching(&pubkey));
    assert!(pubsub_client.subscriptions_union().contains(&pubkey));

    pubsub_client
        .unsubscribe(pubkey)
        .await
        .expect("mock unsubscribe should remove pubsub state");
    assert!(provider.is_watching(&pubkey));
    assert!(!pubsub_client.subscriptions_union().contains(&pubkey));

    provider.reconcile_subscriptions_once_for_test().await;

    assert!(provider.is_watching(&pubkey));
    assert!(pubsub_client.subscriptions_union().contains(&pubkey));
}

#[tokio::test]
async fn test_reconnect_gap_invalidates_uncovered_direct_subscription() {
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account).await;
    let mut stale_rx = provider.try_get_stale_account_rx().unwrap();

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    assert!(provider.is_watching(&pubkey));
    assert!(pubsub_client.subscriptions_union().contains(&pubkey));

    pubsub_client.remove_subscription(&pubkey);
    let evicted = provider.evict_uncovered_subscriptions_once_for_test(None).await;

    assert_eq!(evicted, 1);
    assert!(!provider.is_watching(&pubkey));
    assert!(!provider.subscribed_accounts.contains(&pubkey));
    assert_eq!(stale_rx.try_recv(), Ok(pubkey));
}

/// Pending undelegation and a completion newer than a queued disconnect retain
/// their watch; a subsequent disconnect still invalidates the ordinary mirror.
#[tokio::test]
async fn test_reconnect_gap_keeps_uncovered_undelegation_tracking() {
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        pubsub_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account).await;
    let mut stale_rx = provider.try_get_stale_account_rx().unwrap();

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::UndelegationTracking)
        .await
        .unwrap();
    assert!(provider.is_watching(&pubkey));
    assert!(pubsub_client.subscriptions_union().contains(&pubkey));

    let watch = provider.undelegation_watch(&pubkey).await.unwrap();
    pubsub_client.remove_subscription(&pubkey);
    let evicted = provider.evict_uncovered_subscriptions_once_for_test(None).await;

    assert_eq!(evicted, 0);
    // Keep watching, but any refresh issued before the gap is obsolete.
    assert_ne!(provider.undelegation_watch(&pubkey).await, Some(watch));
    assert!(provider.is_watching(&pubkey));
    assert!(provider.subscribed_accounts.contains(&pubkey));
    assert!(matches!(
        stale_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    let gap = SubscriptionGap {
        detected_at: Instant::now(),
        pubkeys: HashSet::from([pubkey]),
    };
    provider
        .ensure_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    provider
        .release_subscription_reason_silently_for_delegated_account(
            &pubkey,
            SubscriptionReason::UndelegationTracking,
            None,
        )
        .await
        .unwrap();

    // Process the old disconnect only after the completion handoff.
    let evicted = provider.evict_uncovered_subscriptions_once_for_test(Some(gap)).await;
    assert_eq!(evicted, 0);
    assert!(provider.is_watching(&pubkey));
    assert!(stale_rx.try_recv().is_err());

    let gap = SubscriptionGap {
        detected_at: Instant::now(),
        pubkeys: HashSet::from([pubkey]),
    };
    let evicted = provider.evict_uncovered_subscriptions_once_for_test(Some(gap)).await;
    assert_eq!(evicted, 1);
    assert!(!provider.is_watching(&pubkey));
    assert_eq!(stale_rx.try_recv(), Ok(pubkey));

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::UndelegationTracking)
        .await
        .unwrap();
    let watch = provider.undelegation_watch(&pubkey).await.unwrap();
    let gap = SubscriptionGap {
        detected_at: Instant::now(),
        pubkeys: HashSet::from([pubkey]),
    };
    // Unlike a streamed completion, an RPC handoff does not establish
    // continuous pubsub coverage and cannot suppress a queued gap.
    provider.lock_subscription(&pubkey).await.complete_undelegation(watch).await;
    assert_eq!(
        provider.evict_uncovered_subscriptions_once_for_test(Some(gap)).await,
        1
    );
    assert_eq!(stale_rx.try_recv(), Ok(pubkey));
}

#[tokio::test]
async fn test_try_get_multi_owner_success_cleans_up_pending_entry() {
    let _metrics_guard = crate::testing::pending_metric_test_lock().lock().await;
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        rpc_client,
        _forward_rx,
        ..
    } = setup_provider(pubkey, account.clone()).await;

    rpc_client.block_fetches();
    let task_handle = tokio::spawn({
        let provider = provider.clone();
        async move {
            provider
                .try_get_multi(
                    &[pubkey],
                    None,
                    AccountFetchContext::rpc_get_account(),
                    None,
                )
                .await
        }
    });

    let pending_start = time::Instant::now();
    let pending_timeout = Duration::from_secs(2);
    loop {
        if provider.is_pending(&pubkey) {
            break;
        }
        assert!(
            pending_start.elapsed() < pending_timeout,
            "owner did not claim pending entry for {pubkey} within {pending_timeout:?}"
        );
        time::sleep(Duration::from_millis(10)).await;
    }

    rpc_client.allow_fetches();

    let result = time::timeout(Duration::from_secs(2), task_handle)
        .await
        .expect("owner task should complete")
        .expect("owner task should not panic")
        .expect("fetch should succeed");
    assert_eq!(result.len(), 1);
    assert!(!provider.is_pending(&pubkey));
}

#[tokio::test]
async fn test_remote_account_claims_count_owned_unique_requested_pubkeys() {
    let _metrics_guard = crate::testing::pending_metric_test_lock().lock().await;
    init_logger();

    let pubkey1 = Pubkey::new_unique();
    let pubkey2 = Pubkey::new_unique();
    let account1 = AccountSharedData::new(1, 0, &Pubkey::new_unique()).into();
    let account2 = AccountSharedData::new(2, 0, &Pubkey::new_unique()).into();
    let ctx = setup_provider_multi(vec![(pubkey1, account1), (pubkey2, account2)]).await;
    let fetch_context = AccountFetchContext::rpc_get_multiple_accounts();

    let result = ctx
        .provider
        .try_get_multi(
            &[pubkey1, pubkey1, pubkey2],
            None,
            fetch_context.clone(),
            None,
        )
        .await
        .expect("multi-account fetch should succeed");

    assert_eq!(result.len(), 3);
    assert_eq!(
        fetch_context.remote_account_claims_value(),
        2,
        "duplicate requested pubkeys should count once per owned direct claim"
    );
}

#[tokio::test]
async fn test_remote_account_claims_ignore_companion_fetch_reason() {
    let _metrics_guard = crate::testing::pending_metric_test_lock().lock().await;
    init_logger();

    let pubkey = Pubkey::new_unique();
    let account = AccountSharedData::new(1, 0, &Pubkey::new_unique()).into();
    let ctx = setup_provider_multi(vec![(pubkey, account)]).await;
    let fetch_context =
        AccountFetchContext::rpc_get_account().with_reason(AccountFetchReason::DelegationRecord);

    ctx.provider
        .try_get_multi(&[pubkey], None, fetch_context.clone(), None)
        .await
        .expect("companion-like fetch should succeed");

    assert_eq!(
        fetch_context.remote_account_claims_value(),
        0,
        "companion fetch reasons must not contribute to the response-header count"
    );
}

/// Joined fetches keep their own placeholder policy and minimum slot while
/// counting as waiters, not new claims.
#[tokio::test]
async fn test_pending_fetch_metrics_count_remote_provider_owner_and_waiter() {
    let _metrics_guard = crate::testing::pending_metric_test_lock().lock().await;
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };

    let ProviderTestCtx {
        provider,
        rpc_client,
        _forward_rx,
        ..
    } = setup_provider_multi(Vec::new()).await;

    let fetch_context = AccountFetchContext::rpc_get_multiple_accounts();
    let owned_baseline =
        pending_accounts_value(fetch_context.clone(), ChainlinkPendingFetchOutcome::Owned);
    let joined_baseline = pending_accounts_value(
        fetch_context.clone(),
        ChainlinkPendingFetchOutcome::JoinedExisting,
    );
    let waiters_baseline = pending_waiters_value(fetch_context.clone());

    rpc_client.block_fetches();

    let owner_task = tokio::spawn({
        let provider = provider.clone();
        let fetch_context = fetch_context.clone();
        async move {
            provider
                .try_get_multi(&[pubkey], Some(&[pubkey]), fetch_context, Some(100))
                .await
        }
    });

    wait_for_fetching_waiter_count(&provider, pubkey, 1).await;

    let spawn_waiter = |floor| {
        let provider = provider.clone();
        let fetch_context = fetch_context.clone();
        tokio::spawn(async move {
            provider.try_get_multi(&[pubkey], None, fetch_context, Some(floor)).await
        })
    };
    let waiter_task = spawn_waiter(100);
    let newer_waiter_task = spawn_waiter(101);

    wait_for_fetching_waiter_count(&provider, pubkey, 3).await;
    assert!(
        pending_waiters_gauge_value() >= 1,
        "remote provider waiter gauge should include this test's joined waiter"
    );

    rpc_client.allow_fetches();

    let owner = time::timeout(Duration::from_secs(2), owner_task)
        .await
        .expect("owner task should complete")
        .expect("owner task should not panic")
        .expect("owner fetch should succeed");
    let waiter = time::timeout(Duration::from_secs(2), waiter_task)
        .await
        .expect("waiter task should complete")
        .expect("waiter task should not panic")
        .expect("waiter fetch should succeed");
    assert_eq!(
        owner[0].fresh_account().unwrap().mode(),
        AccountMode::Missing
    );
    assert_eq!(waiter, vec![RemoteAccount::NotFound(100)]);

    // The higher-floor waiter must not inherit the miss from slot 100.
    rpc_client.add_account(pubkey, account.clone());
    rpc_client.set_slot(101);
    let newer_waiter = time::timeout(Duration::from_secs(2), newer_waiter_task)
        .await
        .expect("higher-floor waiter should complete")
        .expect("higher-floor waiter should not panic")
        .expect("higher-floor fetch should succeed");
    assert_eq!(newer_waiter[0].slot(), 101);
    assert_eq!(newer_waiter[0].fresh_lamports(), Some(account.lamports));

    let owned_delta =
        pending_accounts_value(fetch_context.clone(), ChainlinkPendingFetchOutcome::Owned)
            .saturating_sub(owned_baseline);
    assert!(
        owned_delta >= 1,
        "remote provider owned metric should increase by at least 1; got {owned_delta}"
    );
    let joined_delta = pending_accounts_value(
        fetch_context.clone(),
        ChainlinkPendingFetchOutcome::JoinedExisting,
    )
    .saturating_sub(joined_baseline);
    assert!(
        joined_delta >= 1,
        "remote provider joined-existing metric should increase by at least 1; got {joined_delta}"
    );
    let waiters_delta =
        pending_waiters_value(fetch_context.clone()).saturating_sub(waiters_baseline);
    assert!(
        waiters_delta >= 1,
        "remote provider waiter metric should increase by at least 1; got {waiters_delta}"
    );
}

#[tokio::test]
async fn test_pending_fetch_metrics_count_subscription_update_resolution_and_late_rpc() {
    let _metrics_guard = crate::testing::pending_metric_test_lock().lock().await;
    const CURRENT_SLOT: u64 = 100;
    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    };
    let subscription_account = Account {
        lamports: 2_000_000,
        ..account.clone()
    };

    let rpc_client = ChainRpcClientMockBuilder::new()
        .slot(CURRENT_SLOT)
        .clock_sysvar_for_slot(CURRENT_SLOT)
        .account(pubkey, account)
        .build();
    let (updates_sender, updates_receiver) = mpsc::channel(1_000);
    let pubsub_client = ChainPubsubClientMock::new(updates_sender, updates_receiver);
    let (forward_tx, _forward_rx) = mpsc::channel(1_000);
    let (subscribed_accounts, config) = create_test_subscribed_accounts();
    let provider = Arc::new(
        RemoteAccountProvider::new(
            rpc_client.clone(),
            pubsub_client.clone(),
            forward_tx,
            &config,
            subscribed_accounts,
            ChainSlot::new(Arc::<AtomicU64>::default()),
        )
        .await
        .unwrap(),
    );

    let fetch_context = AccountFetchContext::rpc_get_multiple_accounts();
    let resolved_baseline = pending_accounts_value(
        fetch_context.clone(),
        ChainlinkPendingFetchOutcome::ResolvedBySubscriptionUpdate,
    );
    let late_rpc_baseline = pending_accounts_value(
        fetch_context.clone(),
        ChainlinkPendingFetchOutcome::RpcFetchCompletedAfterUpdate,
    );

    rpc_client.block_fetches();

    let task_handle = tokio::spawn({
        let provider = provider.clone();
        let fetch_context = fetch_context.clone();
        async move { provider.try_get_multi(&[pubkey], None, fetch_context, None).await }
    });

    wait_for_direct_subscription(&pubsub_client, pubkey).await;
    let fetch_start_slot = {
        let fetching = provider.fetching_accounts.lock();
        fetching
            .get(&pubkey)
            .map(|state| state.fetch_start_slot)
            .expect("fetching account state should exist")
    };

    pubsub_client
        .send_account_update(pubkey, fetch_start_slot, &subscription_account)
        .await;

    let remote_accounts = time::timeout(Duration::from_secs(2), task_handle)
        .await
        .expect("subscription-resolved task should complete")
        .expect("subscription-resolved task should not panic")
        .expect("subscription-resolved fetch should succeed");
    assert_eq!(remote_accounts.len(), 1);
    assert_eq!(
        remote_accounts[0].source(),
        Some(RemoteAccountUpdateSource::Subscription)
    );
    let resolved_delta = pending_accounts_value(
        fetch_context.clone(),
        ChainlinkPendingFetchOutcome::ResolvedBySubscriptionUpdate,
    )
    .saturating_sub(resolved_baseline);
    assert!(
        resolved_delta >= 1,
        "remote provider subscription-resolution metric should increase by at least 1; got {resolved_delta}"
    );

    rpc_client.allow_fetches();
    wait_for_pending_account_delta_at_least(
        fetch_context,
        ChainlinkPendingFetchOutcome::RpcFetchCompletedAfterUpdate,
        late_rpc_baseline,
        1,
    )
    .await;
}

#[tokio::test]
async fn test_get_non_existing_account() {
    init_logger();

    let remote_account_provider = {
        let (tx, rx) = mpsc::channel(1);
        let rpc_client = ChainRpcClientMockBuilder::new().slot(1).clock_sysvar_for_slot(1).build();
        let pubsub_client = ChainPubsubClientMock::new(tx, rx);
        let (fwd_tx, _fwd_rx) = mpsc::channel(100);
        let (subscribed_accounts, config) = create_test_subscribed_accounts();
        let chain_slot = Arc::<AtomicU64>::default();

        RemoteAccountProvider::new(
            rpc_client,
            pubsub_client,
            fwd_tx,
            &config,
            subscribed_accounts,
            ChainSlot::new(chain_slot),
        )
        .await
        .unwrap()
    };

    let pubkey = random_pubkey();
    let remote_account = remote_account_provider
        .try_get(pubkey, AccountFetchContext::rpc_get_account())
        .await
        .unwrap();
    assert!(!remote_account.is_found());
}

#[tokio::test]
async fn test_get_existing_account_for_valid_slot() {
    init_logger();

    const CURRENT_SLOT: u64 = 42;
    let pubkey = random_pubkey();

    let (remote_account_provider, rpc_client) = {
        let rpc_client = ChainRpcClientMockBuilder::new()
            .account(
                pubkey,
                Account {
                    lamports: 555,
                    data: vec![],
                    owner: system_program::id(),
                    executable: false,
                    rent_epoch: 0,
                },
            )
            .clock_sysvar_for_slot(CURRENT_SLOT)
            .slot(CURRENT_SLOT)
            .build();
        let (tx, rx) = mpsc::channel(1);
        let pubsub_client = ChainPubsubClientMock::new(tx, rx);
        (
            {
                let (fwd_tx, _fwd_rx) = mpsc::channel(100);
                let (subscribed_accounts, config) = create_test_subscribed_accounts();
                let chain_slot = Arc::<AtomicU64>::default();

                RemoteAccountProvider::new(
                    rpc_client.clone(),
                    pubsub_client,
                    fwd_tx,
                    &config,
                    subscribed_accounts,
                    ChainSlot::new(chain_slot),
                )
                .await
                .unwrap()
            },
            rpc_client,
        )
    };

    let remote_account = remote_account_provider
        .try_get(pubkey, AccountFetchContext::rpc_get_account())
        .await
        .unwrap();
    let AccountAtSlot { account, slot } = rpc_client.get_account_at_slot(&pubkey).unwrap();
    assert_eq!(
        remote_account,
        RemoteAccount::from_fresh_account(account, slot, RemoteAccountUpdateSource::Fetch,)
    );
    assert_eq!(rpc_client.single_account_fetches(), 2);
    assert_eq!(rpc_client.multi_account_fetches(), 0);
}

#[tokio::test]
async fn test_get_accounts_until_slots_match_finding_matching_slot() {
    const CURRENT_SLOT: u64 = 42;
    let pubkey1 = random_pubkey();
    let pubkey2 = random_pubkey();
    let (remote_account_provider, _) = setup_matching_slots(
        TestSlotConfig {
            current_slot: CURRENT_SLOT,
            account1_slot: CURRENT_SLOT,
            account2_slot: CURRENT_SLOT + 1,
        },
        pubkey1,
        pubkey2,
    )
    .await;

    let remote_accounts = remote_account_provider
        .try_get_multi_until_slots_match(
            &[pubkey1, pubkey2],
            Some(MatchSlotsConfig {
                max_retries: 10,
                retry_interval_ms: 50,
                min_context_slot: None,
                companion_fetch_kind: ChainlinkCompanionFetchKind::DelegationRecord,
            }),
            AccountFetchContext::rpc_get_account(),
        )
        .await
        .unwrap();

    assert_eq!(remote_accounts.len(), 2);
    assert!(remote_accounts[0].is_found());
    assert!(remote_accounts[1].is_found());
    assert_eq!(remote_accounts[0].fresh_lamports(), Some(555));
    assert_eq!(remote_accounts[1].fresh_lamports(), Some(666));
}

#[tokio::test]
async fn test_get_accounts_until_slots_match_refetches_mixed_sources_as_rpc_batch() {
    const CURRENT_SLOT: u64 = 42;
    let pubkey1 = random_pubkey();
    let pubkey2 = random_pubkey();
    let account1 = Account {
        lamports: 555,
        data: vec![],
        owner: system_program::id(),
        executable: false,
        rent_epoch: 0,
    };
    let account2 = Account {
        lamports: 666,
        data: vec![],
        owner: system_program::id(),
        executable: false,
        rent_epoch: 0,
    };
    let subscription_account = Account {
        lamports: 777,
        ..account1.clone()
    };
    let rpc_client = ChainRpcClientMockBuilder::new()
        .slot(CURRENT_SLOT)
        .account(pubkey1, account1)
        .account(pubkey2, account2)
        .build();
    let (updates_tx, updates_rx) = mpsc::channel(100);
    let pubsub_client = ChainPubsubClientMock::new(updates_tx, updates_rx);
    let (forward_tx, _forward_rx) = mpsc::channel(100);
    let (subscribed_accounts, config) = create_test_subscribed_accounts();
    let provider = Arc::new(
        RemoteAccountProvider::new(
            rpc_client.clone(),
            pubsub_client.clone(),
            forward_tx,
            &config,
            subscribed_accounts,
            ChainSlot::new(Arc::<AtomicU64>::default()),
        )
        .await
        .unwrap(),
    );

    rpc_client.block_fetches();
    let task_handle = tokio::spawn({
        let provider = provider.clone();
        async move {
            provider
                .try_get_multi_until_slots_match(
                    &[pubkey1, pubkey2],
                    Some(MatchSlotsConfig {
                        max_retries: 3,
                        retry_interval_ms: 10,
                        min_context_slot: None,
                        companion_fetch_kind: ChainlinkCompanionFetchKind::DelegationRecord,
                    }),
                    AccountFetchContext::rpc_get_account(),
                )
                .await
        }
    });

    let start = time::Instant::now();
    loop {
        let subscriptions = pubsub_client.subscriptions_union();
        if subscriptions.contains(&pubkey1) && subscriptions.contains(&pubkey2) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        time::sleep(Duration::from_millis(10)).await;
    }

    pubsub_client
        .send_account_update(pubkey1, CURRENT_SLOT + 1, &subscription_account)
        .await;
    let start = time::Instant::now();
    loop {
        if !provider.is_pending(&pubkey1) && provider.is_pending(&pubkey2) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        time::sleep(Duration::from_millis(10)).await;
    }
    rpc_client.allow_fetches();

    // The subscription resolved pubkey1 at CURRENT_SLOT + 1, which raises
    // the min-context floor: the RPC-only batch must not regress to the
    // older CURRENT_SLOT view. The first retry fails on min-context until
    // the RPC catches up to the observed slot.
    let start = time::Instant::now();
    loop {
        if rpc_client.multi_account_fetches() >= 2 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        time::sleep(Duration::from_millis(10)).await;
    }
    rpc_client.set_slot(CURRENT_SLOT + 1);

    let remote_accounts = time::timeout(Duration::from_secs(2), task_handle)
        .await
        .expect("slot-match task should complete")
        .expect("slot-match task should not panic")
        .expect("slot-match fetch should succeed");

    assert_eq!(remote_accounts.len(), 2);
    assert_eq!(
        remote_accounts[0].source(),
        Some(RemoteAccountUpdateSource::Fetch)
    );
    assert_eq!(
        remote_accounts[1].source(),
        Some(RemoteAccountUpdateSource::Fetch)
    );
    assert_eq!(remote_accounts[0].slot(), CURRENT_SLOT + 1);
    assert_eq!(remote_accounts[1].slot(), CURRENT_SLOT + 1);
    assert_eq!(remote_accounts[0].fresh_lamports(), Some(555));
    assert_eq!(remote_accounts[1].fresh_lamports(), Some(666));
    assert_eq!(rpc_client.multi_account_fetches(), 3);
}

#[tokio::test]
async fn test_get_accounts_until_slots_match_not_finding_matching_slot() {
    const CURRENT_SLOT: u64 = 42;
    let pubkey1 = random_pubkey();
    let pubkey2 = random_pubkey();
    let (remote_account_provider, _) = setup_matching_slots(
        TestSlotConfig {
            current_slot: CURRENT_SLOT,
            account1_slot: CURRENT_SLOT,
            account2_slot: CURRENT_SLOT - 1,
        },
        pubkey1,
        pubkey2,
    )
    .await;

    let res = remote_account_provider
        .try_get_multi_until_slots_match(
            &[pubkey1, pubkey2],
            Some(MatchSlotsConfig {
                max_retries: 10,
                retry_interval_ms: 50,
                min_context_slot: None,
                companion_fetch_kind: ChainlinkCompanionFetchKind::DelegationRecord,
            }),
            AccountFetchContext::rpc_get_account(),
        )
        .await;

    debug!(result = ?res, "Result");
    assert!(res.is_ok());
    let accs = res.unwrap();

    assert_eq!(accs.len(), 2);
    assert!(accs[0].is_found());
    assert!(!accs[1].is_found());
}

#[tokio::test]
async fn test_get_accounts_until_slots_match_waits_when_chain_slot_smaller_than_min_context_slot() {
    const CURRENT_SLOT: u64 = 42;
    let pubkey1 = random_pubkey();
    let pubkey2 = random_pubkey();
    let (remote_account_provider, _) = setup_matching_slots(
        TestSlotConfig {
            current_slot: CURRENT_SLOT,
            account1_slot: CURRENT_SLOT,
            account2_slot: CURRENT_SLOT,
        },
        pubkey1,
        pubkey2,
    )
    .await;

    let rpc_to_advance = remote_account_provider.rpc_client.clone();
    let advance_handle = tokio::spawn(async move {
        time::sleep(Duration::from_millis(800)).await;
        rpc_to_advance.set_slot(CURRENT_SLOT + 1);
    });

    let remote_accounts = remote_account_provider
        .try_get_multi_until_slots_match(
            &[pubkey1, pubkey2],
            Some(MatchSlotsConfig {
                max_retries: 10,
                retry_interval_ms: 50,
                min_context_slot: Some(CURRENT_SLOT + 1),
                companion_fetch_kind: ChainlinkCompanionFetchKind::DelegationRecord,
            }),
            AccountFetchContext::rpc_get_account(),
        )
        .await
        .unwrap();

    advance_handle.await.unwrap();

    assert_eq!(remote_accounts.len(), 2);
    assert!(remote_accounts[0].is_found());
    assert!(remote_accounts[1].is_found());
    assert_eq!(remote_accounts[0].slot(), CURRENT_SLOT + 1);
    assert_eq!(remote_accounts[1].slot(), CURRENT_SLOT + 1);
}

#[tokio::test]
async fn test_get_accounts_until_slots_match_finding_matching_slot_but_one_account_slot_smaller_than_min_context_slot()
 {
    const CURRENT_SLOT: u64 = 42;
    let pubkey1 = random_pubkey();
    let pubkey2 = random_pubkey();
    let (remote_account_provider, _) = setup_matching_slots(
        TestSlotConfig {
            current_slot: CURRENT_SLOT,
            account1_slot: CURRENT_SLOT,
            account2_slot: CURRENT_SLOT - 1,
        },
        pubkey1,
        pubkey2,
    )
    .await;

    let res = remote_account_provider
        .try_get_multi_until_slots_match(
            &[pubkey1, pubkey2],
            Some(MatchSlotsConfig {
                max_retries: 10,
                retry_interval_ms: 50,
                min_context_slot: Some(CURRENT_SLOT),
                companion_fetch_kind: ChainlinkCompanionFetchKind::DelegationRecord,
            }),
            AccountFetchContext::rpc_get_account(),
        )
        .await;

    debug!(result = ?res, "Result");

    assert!(res.is_ok());
    let accs = res.unwrap();

    assert_eq!(accs.len(), 2);
    assert!(accs[0].is_found());
    assert!(!accs[1].is_found());
}

#[test]
fn test_match_slots_retry_delay_honors_configured_interval() {
    let config = MatchSlotsRetryConfig {
        retry_interval_ms: 50,
        ..MatchSlotsRetryConfig::default()
    };

    assert_eq!(match_slots_retry_delay(&config), Duration::from_millis(50));
}

// Subscription lifecycle metric readers. Tests read the current counter value
// for one exact label tuple before and after an operation and compare the delta
// so they stay robust to global Prometheus counter state shared across runs.
fn registration_metric_value(
    origin: SubscriptionRegistrationOrigin,
    reason: SubscriptionReasonLabel,
    outcome: SubscriptionRegistrationOutcome,
) -> u64 {
    chainlink_subscription_registration_accounts_value(origin, reason, outcome)
}

fn release_metric_value(
    reason: SubscriptionReasonLabel,
    outcome: SubscriptionReleaseOutcome,
) -> u64 {
    chainlink_subscription_release_accounts_value(reason, outcome)
}

fn cleanup_metric_value(
    source: SubscriptionCleanupSource,
    outcome: SubscriptionCleanupOutcome,
) -> u64 {
    chainlink_subscription_cleanup_accounts_value(source, outcome)
}

static SUBSCRIPTION_LIFECYCLE_METRIC_TEST_GUARD: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn test_registration_metric_added() {
    init_logger();
    let _metric_guard = SUBSCRIPTION_LIFECYCLE_METRIC_TEST_GUARD.lock().await;

    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![],
        owner: system_program::id(),
        executable: false,
        rent_epoch: 0,
    };
    let ProviderTestCtx { provider, .. } = setup_provider(pubkey, account).await;

    let before = registration_metric_value(
        SubscriptionRegistrationOrigin::Internal,
        SubscriptionReasonLabel::DirectAccount,
        SubscriptionRegistrationOutcome::Added,
    );
    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    let after = registration_metric_value(
        SubscriptionRegistrationOrigin::Internal,
        SubscriptionReasonLabel::DirectAccount,
        SubscriptionRegistrationOutcome::Added,
    );
    assert_eq!(after - before, 1);
}

#[tokio::test]
async fn test_registration_metric_already_present_on_duplicate_acquire() {
    init_logger();
    let _metric_guard = SUBSCRIPTION_LIFECYCLE_METRIC_TEST_GUARD.lock().await;

    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![],
        owner: system_program::id(),
        executable: false,
        rent_epoch: 0,
    };
    let ProviderTestCtx { provider, .. } = setup_provider(pubkey, account).await;

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();

    let before = registration_metric_value(
        SubscriptionRegistrationOrigin::Internal,
        SubscriptionReasonLabel::DirectAccount,
        SubscriptionRegistrationOutcome::AlreadyPresent,
    );
    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    let after = registration_metric_value(
        SubscriptionRegistrationOrigin::Internal,
        SubscriptionReasonLabel::DirectAccount,
        SubscriptionRegistrationOutcome::AlreadyPresent,
    );
    assert_eq!(after - before, 1);
}

#[tokio::test]
async fn test_registration_metric_preserves_fetch_context() {
    init_logger();
    let _metric_guard = SUBSCRIPTION_LIFECYCLE_METRIC_TEST_GUARD.lock().await;

    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![],
        owner: system_program::id(),
        executable: false,
        rent_epoch: 0,
    };
    let ProviderTestCtx { provider, .. } = setup_provider(pubkey, account).await;

    let before = registration_metric_value(
        SubscriptionRegistrationOrigin::Fetch(AccountFetchContext::rpc_get_account()),
        SubscriptionReasonLabel::DirectAccount,
        SubscriptionRegistrationOutcome::Added,
    );
    provider.try_get(pubkey, AccountFetchContext::rpc_get_account()).await.unwrap();
    let after = registration_metric_value(
        SubscriptionRegistrationOrigin::Fetch(AccountFetchContext::rpc_get_account()),
        SubscriptionReasonLabel::DirectAccount,
        SubscriptionRegistrationOutcome::Added,
    );
    assert_eq!(after - before, 1);
}

#[tokio::test]
async fn test_release_and_cleanup_metrics_on_successful_release() {
    init_logger();
    let _metric_guard = SUBSCRIPTION_LIFECYCLE_METRIC_TEST_GUARD.lock().await;

    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![],
        owner: system_program::id(),
        executable: false,
        rent_epoch: 0,
    };
    let ProviderTestCtx { provider, .. } = setup_provider(pubkey, account).await;

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();

    let release_before = release_metric_value(
        SubscriptionReasonLabel::DirectAccount,
        SubscriptionReleaseOutcome::Unsubscribed,
    );
    let cleanup_before = cleanup_metric_value(
        SubscriptionCleanupSource::NormalRelease,
        SubscriptionCleanupOutcome::Unsubscribed,
    );
    let unsubscribed = provider
        .release_single_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    assert!(unsubscribed);
    let release_after = release_metric_value(
        SubscriptionReasonLabel::DirectAccount,
        SubscriptionReleaseOutcome::Unsubscribed,
    );
    let cleanup_after = cleanup_metric_value(
        SubscriptionCleanupSource::NormalRelease,
        SubscriptionCleanupOutcome::Unsubscribed,
    );
    assert_eq!(release_after - release_before, 1);
    assert_eq!(cleanup_after - cleanup_before, 1);
}

#[tokio::test]
async fn test_release_metric_already_absent() {
    init_logger();
    let _metric_guard = SUBSCRIPTION_LIFECYCLE_METRIC_TEST_GUARD.lock().await;

    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![],
        owner: system_program::id(),
        executable: false,
        rent_epoch: 0,
    };
    let ProviderTestCtx { provider, .. } = setup_provider(pubkey, account).await;

    // A pubkey that was never subscribed has no ownership to release.
    let absent_pubkey = Pubkey::new_unique();
    let before = release_metric_value(
        SubscriptionReasonLabel::DirectAccount,
        SubscriptionReleaseOutcome::AlreadyAbsent,
    );
    let unsubscribed = provider
        .release_single_subscription(&absent_pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    assert!(!unsubscribed);
    let after = release_metric_value(
        SubscriptionReasonLabel::DirectAccount,
        SubscriptionReleaseOutcome::AlreadyAbsent,
    );
    assert_eq!(after - before, 1);
}

#[tokio::test]
async fn test_cleanup_metric_on_manual_unsubscribe() {
    init_logger();
    let _metric_guard = SUBSCRIPTION_LIFECYCLE_METRIC_TEST_GUARD.lock().await;

    let pubkey = Pubkey::new_unique();
    let account = Account {
        lamports: 1_000_000,
        data: vec![],
        owner: system_program::id(),
        executable: false,
        rent_epoch: 0,
    };
    let ProviderTestCtx { provider, .. } = setup_provider(pubkey, account).await;

    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();

    let unsub_before = cleanup_metric_value(
        SubscriptionCleanupSource::ManualUnsubscribe,
        SubscriptionCleanupOutcome::Unsubscribed,
    );
    provider.unsubscribe(&pubkey).await.unwrap();
    let unsub_after = cleanup_metric_value(
        SubscriptionCleanupSource::ManualUnsubscribe,
        SubscriptionCleanupOutcome::Unsubscribed,
    );
    assert_eq!(unsub_after - unsub_before, 1);

    // A second unsubscribe is a no-op because the pubkey already left the pubsub tracking.
    let absent_before = cleanup_metric_value(
        SubscriptionCleanupSource::ManualUnsubscribe,
        SubscriptionCleanupOutcome::AlreadyAbsent,
    );
    provider.unsubscribe(&pubkey).await.unwrap();
    let absent_after = cleanup_metric_value(
        SubscriptionCleanupSource::ManualUnsubscribe,
        SubscriptionCleanupOutcome::AlreadyAbsent,
    );
    assert_eq!(absent_after - absent_before, 1);
}

#[test]
fn test_removed_stuck_pubkey_symbols_are_absent_from_production_code() {
    // Audit command kept here for manual spot checks:
    // rg -n 'pending_request_guard|PendingRequestGuard|PendingRequestClaim|PendingRequestCompletion|claim_pending_request|finish_pending_request|PENDING_REQUEST_STALE_AFTER|PENDING_REQUEST_TIMEOUT|waiter_reconciliation_check|subscription_rollback_owners|try_unsubscribe_if_sole_owner|CancelStrategy|existing_subs|new_subs|is_pending\(&pubkey\)|FETCHING_ACCOUNT_STALE_AFTER|FetchingAccountGuard' chainlink/src --glob '!**/tests.rs'
    fn visit_rs_files(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read_dir should succeed") {
            let entry = entry.expect("dir entry should succeed");
            let path = entry.path();
            if path.is_dir() {
                visit_rs_files(&path, files);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs")
                && path.file_name().and_then(|name| name.to_str()) != Some("tests.rs")
            {
                files.push(path);
            }
        }
    }

    fn is_ident_char(ch: char) -> bool {
        ch.is_ascii_alphanumeric() || ch == '_'
    }

    fn contains_ident(content: &str, ident: &str) -> bool {
        content.match_indices(ident).any(|(idx, _)| {
            let before = content[..idx].chars().next_back();
            let after = content[idx + ident.len()..].chars().next();
            !before.is_some_and(is_ident_char) && !after.is_some_and(is_ident_char)
        })
    }

    let ident_symbols = [
        "pending_request_guard",
        "PendingRequestGuard",
        "PendingRequestClaim",
        "PendingRequestCompletion",
        "claim_pending_request",
        "finish_pending_request",
        "PENDING_REQUEST_STALE_AFTER",
        "PENDING_REQUEST_TIMEOUT",
        "waiter_reconciliation_check",
        "subscription_rollback_owners",
        "try_unsubscribe_if_sole_owner",
        "CancelStrategy",
        "existing_subs",
        "new_subs",
        "FETCHING_ACCOUNT_STALE_AFTER",
        "FetchingAccountGuard",
    ];
    let exact_symbols = ["is_pending(&pubkey)"];

    let mut files = Vec::new();
    visit_rs_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );

    let mut hits = Vec::new();
    for path in files {
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
        for symbol in ident_symbols {
            if contains_ident(&content, symbol) {
                hits.push(format!("{} contains {symbol}", path.display()));
            }
        }
        for symbol in exact_symbols {
            if content.contains(symbol) {
                hits.push(format!("{} contains {symbol}", path.display()));
            }
        }
    }

    assert!(
        hits.is_empty(),
        "forbidden production symbols remain:\n{}",
        hits.join("\n")
    );
}

impl<T: ChainRpcClient, U: ChainPubsubClient> RemoteAccountProvider<T, U> {
    async fn reconcile_subscriptions_once_for_test(&self) -> usize {
        let internally_managed = self.subscribed_accounts.internally_managed();
        subscription_reconciler::reconcile_subscriptions(
            &self.subscribed_accounts,
            &self.pubsub_client,
            &internally_managed,
            &self.stale_account_tx,
            Some(&self.subscription_key_locks),
            Some(&self.subscription_ownership),
        )
        .await
    }

    async fn evict_uncovered_subscriptions_once_for_test(
        &self,
        gap: Option<SubscriptionGap>,
    ) -> usize {
        subscription_reconciler::evict_uncovered_subscriptions(
            &self.subscribed_accounts,
            &self.pubsub_client,
            gap,
            &self.stale_account_tx,
            Some(&self.subscription_key_locks),
            Some(&self.subscription_ownership),
        )
        .await
    }
}

/// A found result consumed from the subscription pipeline to resolve a
/// pending fetch must not be lost when the fetch fails: if the RPC view
/// cannot catch up to the consumed slot within the retry budget, the
/// result is re-forwarded into the update pipeline so downstream
/// processing retries with the freshest state.
#[tokio::test]
async fn test_get_accounts_until_slots_match_reforwards_consumed_update_on_failure() {
    const CURRENT_SLOT: u64 = 42;
    let pubkey1 = random_pubkey();
    let pubkey2 = random_pubkey();
    let account1 = Account {
        lamports: 555,
        data: vec![],
        owner: system_program::id(),
        executable: false,
        rent_epoch: 0,
    };
    let account2 = Account {
        lamports: 666,
        ..account1.clone()
    };
    let subscription_account = Account {
        lamports: 777,
        ..account1.clone()
    };
    // The RPC view stays at CURRENT_SLOT and never reaches the slot of the
    // consumed subscription update.
    let rpc_client = ChainRpcClientMockBuilder::new()
        .slot(CURRENT_SLOT)
        .account(pubkey1, account1)
        .account(pubkey2, account2)
        .build();
    let (updates_tx, updates_rx) = mpsc::channel(100);
    let pubsub_client = ChainPubsubClientMock::new(updates_tx, updates_rx);
    let (forward_tx, mut forward_rx) = mpsc::channel(100);
    let (subscribed_accounts, config) = create_test_subscribed_accounts();
    let provider = Arc::new(
        RemoteAccountProvider::new(
            rpc_client.clone(),
            pubsub_client.clone(),
            forward_tx,
            &config,
            subscribed_accounts,
            ChainSlot::new(Arc::<AtomicU64>::default()),
        )
        .await
        .unwrap(),
    );

    rpc_client.block_fetches();
    let task_handle = tokio::spawn({
        let provider = provider.clone();
        async move {
            provider
                .try_get_multi_until_slots_match(
                    &[pubkey1, pubkey2],
                    Some(MatchSlotsConfig {
                        max_retries: 3,
                        retry_interval_ms: 10,
                        min_context_slot: None,
                        companion_fetch_kind: ChainlinkCompanionFetchKind::ProgramData,
                    }),
                    AccountFetchContext::rpc_get_account(),
                )
                .await
        }
    });

    let start = time::Instant::now();
    loop {
        let subscriptions = pubsub_client.subscriptions_union();
        if subscriptions.contains(&pubkey1) && subscriptions.contains(&pubkey2) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        time::sleep(Duration::from_millis(10)).await;
    }

    // The subscription update resolves pubkey1 ahead of the RPC view and is
    // consumed by the pending fetch.
    pubsub_client
        .send_account_update(pubkey1, CURRENT_SLOT + 1, &subscription_account)
        .await;
    let start = time::Instant::now();
    loop {
        if !provider.is_pending(&pubkey1) && provider.is_pending(&pubkey2) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        time::sleep(Duration::from_millis(10)).await;
    }
    rpc_client.allow_fetches();

    // The retry budget exhausts below the consumed slot and the call fails.
    let result = time::timeout(Duration::from_secs(5), task_handle)
        .await
        .expect("slot-match task should complete")
        .expect("slot-match task should not panic");
    assert!(
        result.is_err(),
        "fetch should fail while the RPC lags the consumed slot"
    );

    // The consumed update re-enters the pipeline instead of being lost.
    let reforwarded = time::timeout(Duration::from_secs(2), async {
        loop {
            let update = forward_rx.recv().await.expect("forward channel should be open");
            if update.source == SubscriptionSource::Replay {
                break update;
            }
        }
    })
    .await
    .expect("consumed update should be re-forwarded");
    assert_eq!(reforwarded.pubkey, pubkey1);
    assert_eq!(reforwarded.account.slot(), CURRENT_SLOT + 1);
    assert!(reforwarded.account.is_found());
    assert_eq!(reforwarded.account.fresh_lamports(), Some(777));
    assert_eq!(reforwarded.source, SubscriptionSource::Replay);
}
