use solana_account::{Account, AccountBuilder, AccountMode, ReadableAccount};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;
use solana_system_interface::instruction::{create_account, transfer};

use super::*;

type TestFetchCloner = FetchCloner<ChainRpcClientMock, ChainPubsubClientMock>;

use crate::{
    cloner::{AccountCloneRequest, ClonePostDelegationMode, DelegationActions},
    remote_account_provider::{
        RemoteAccountUpdateSource, chain_pubsub_client::mock::ChainPubsubClientMock,
    },
    testing::{
        context::TestContext,
        deleg::add_delegation_record_for,
        eatas::{create_ata_account, create_eata_account, derive_ata, derive_eata},
        rpc_client_mock::ChainRpcClientMock,
    },
};

fn request(account: AccountBuilder) -> AccountCloneRequest {
    AccountCloneRequest {
        pubkey: Pubkey::new_unique(),
        account,
        post_delegation_mode: ClonePostDelegationMode::None,
        delegated_to_other: None,
        source_slots: None,
    }
}

fn account() -> AccountBuilder {
    AccountBuilder::from(Account {
        lamports: 1_000_000,
        data: vec![1, 2, 3, 4],
        owner: system_program::id(),
        executable: false,
        rent_epoch: 0,
    })
    .mode(AccountMode::Mirrored)
}

#[test]
fn clone_request_classification() {
    let empty = request(AccountBuilder::default());
    assert!(TestFetchCloner::is_empty_placeholder_account(
        &empty.account
    ));
    assert_eq!(
        TestFetchCloner::clone_remote_result_for_request(&empty),
        ChainlinkCloneRemoteResult::NotFound
    );
    assert_eq!(
        TestFetchCloner::clone_intent_for_request(&empty),
        ChainlinkCloneIntent::EmptyPlaceholder
    );

    let normal = request(account());
    assert!(!TestFetchCloner::is_empty_placeholder_account(
        &normal.account
    ));
    assert_eq!(
        TestFetchCloner::clone_remote_result_for_request(&normal),
        ChainlinkCloneRemoteResult::Found
    );
    assert_eq!(
        TestFetchCloner::clone_intent_for_request(&normal),
        ChainlinkCloneIntent::NormalAccount
    );

    let delegated_account = account().mode(AccountMode::Delegated);
    let delegated = request(delegated_account);
    assert_eq!(
        TestFetchCloner::clone_intent_for_request(&delegated),
        ChainlinkCloneIntent::DelegationRecord
    );

    let mut dependency = request(account());
    dependency.post_delegation_mode = ClonePostDelegationMode::from(DelegationActions::new(
        Pubkey::new_unique(),
        vec![Instruction::new_with_bytes(system_program::id(), &[1], vec![])],
    ));
    assert_eq!(
        TestFetchCloner::clone_intent_for_request(&dependency),
        ChainlinkCloneIntent::ActionDependency
    );
}

/// Proves absent dependencies and same-slot writable mirrors are fetched,
/// without refreshing an already active delegation.
#[test]
fn post_delegation_dependency_fetch_policy() {
    assert!(TestFetchCloner::action_dependency_needs_fetch(
        None, 10, true,
    ));
    assert!(TestFetchCloner::action_dependency_needs_fetch(
        None, 10, false,
    ));
    assert!(TestFetchCloner::action_dependency_needs_fetch(
        Some((9, AccountMode::Mirrored)),
        10,
        true,
    ));
    assert!(TestFetchCloner::action_dependency_needs_fetch(
        Some((10, AccountMode::Mirrored)),
        10,
        true,
    ));
    assert!(TestFetchCloner::action_dependency_needs_fetch(
        Some((10, AccountMode::Missing)),
        10,
        true,
    ));
    assert!(!TestFetchCloner::action_dependency_needs_fetch(
        Some((11, AccountMode::Mirrored)),
        10,
        true,
    ));
    assert!(!TestFetchCloner::action_dependency_needs_fetch(
        Some((9, AccountMode::Delegated)),
        10,
        true,
    ));
}

/// An unresolved ATA doesn't block other clones or count as absent. Cancelling
/// the snapshot releases its watches, and activation waits for the projection.
#[tokio::test]
async fn activation_resolves_writable_dependencies_before_actions() {
    let slot = 100;
    let ctx = TestContext::init(slot).await;
    let fetch = ctx.chainlink.fetch_cloner().unwrap();
    let target = Pubkey::new_unique();
    let remote_target = Account {
        lamports: 10_000_000,
        owner: delegation_program_api::id(),
        ..Account::default()
    };
    ctx.rpc_client.add_account(target, remote_target.clone());
    add_delegation_record_for(
        &ctx.rpc_client,
        target,
        ctx.validator_pubkey,
        system_program::ID,
    );

    let owner = Pubkey::new_unique();
    let mut actions = Vec::new();
    let mut destinations: Vec<(Pubkey, u64)> = Vec::new();
    let mut delayed_eata = None;
    for preexisting_mirror in [false, true] {
        let mint = Pubkey::new_unique();
        let ata = derive_ata(&owner, &mint);
        let eata = derive_eata(&owner, &mint);
        let base_ata = create_ata_account(&owner, &mint);
        ctx.rpc_client.add_account(ata, base_ata.clone());
        ctx.rpc_client.add_account(eata, create_eata_account(&owner, &mint, 42, true));
        if preexisting_mirror {
            let ready_ata = destinations[0].0;
            let error = ctx
                .chainlink
                .fetch_accounts(&[ready_ata, ata], AccountFetchEntrypoint::RpcGetAccount)
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                ChainlinkError::MissingAtaDelegationRecords(keys) if keys == [ata]
            ));
            assert_eq!(fetch.account_mode(&ready_ata), Some(AccountMode::Delegated));

            let provider = fetch.remote_account_provider();
            provider
                .acquire_subscription(&ata, SubscriptionReason::DirectAccount)
                .await
                .unwrap();
            let before = ctx.rpc_client.multi_account_fetches();
            ctx.rpc_client.block_fetches();
            let mut summary = FetchAndCloneResult::default();
            tokio::time::timeout(Duration::from_secs(2), async {
                tokio::select! {
                    () = async {
                        while ctx.rpc_client.multi_account_fetches() == before {
                            task::yield_now().await;
                        }
                        assert!(provider.has_subscription_reason(&eata, SubscriptionReason::AtaProjection).await);
                    } => {},
                    _ = ata_projection::resolve_ata_with_eata_projection(
                        fetch,
                        vec![(ata, mbv_core::token_programs::AtaInfo { owner, mint }, slot)],
                        Some(slot),
                        AccountFetchContext::rpc_get_account(),
                        &mut summary,
                    ) => panic!("the blocked projection must not finish"),
                }
                while provider
                    .has_subscription_reason(&eata, SubscriptionReason::AtaProjection)
                    .await
                {
                    task::yield_now().await;
                }
            })
            .await
            .unwrap();
            ctx.rpc_client.allow_fetches();
            assert!(
                provider.has_subscription_reason(&ata, SubscriptionReason::DirectAccount).await
            );
            provider
                .release_single_subscription(&ata, SubscriptionReason::DirectAccount)
                .await
                .unwrap();

            let mirror =
                AccountBuilder::from(base_ata.clone()).mode(AccountMode::Mirrored).slot(slot);
            ctx.bank.accounts().store(&[(ata, mirror.build())]).unwrap();
            delayed_eata = Some(eata);
        } else {
            add_delegation_record_for(&ctx.rpc_client, eata, ctx.validator_pubkey, EATA_PROGRAM_ID);
        }

        actions.push(transfer(&target, &ata, 1));
        destinations.push((ata, base_ata.lamports));
    }
    let activation = || AccountCloneRequest {
        pubkey: target,
        post_delegation_mode: ClonePostDelegationMode::from(DelegationActions::new(
            system_program::ID,
            actions.clone(),
        )),
        ..request(
            AccountBuilder::from(remote_target.clone())
                .owner(system_program::ID)
                .mode(AccountMode::Delegated)
                .slot(slot),
        )
    };

    let error = fetch
        .clone_account(activation(), AccountFetchContext::rpc_get_account(), 0)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ChainlinkError::MissingDelegationActionAccounts(keys) if keys == [destinations[1].0]
    ));
    // An unresolved companion must not schedule rescue or consume the activation.
    assert_eq!(fetch.account_mode(&target), None);
    assert_eq!(
        fetch.account_mode(&destinations[0].0),
        Some(AccountMode::Delegated)
    );
    add_delegation_record_for(
        &ctx.rpc_client,
        delayed_eata.unwrap(),
        ctx.validator_pubkey,
        EATA_PROGRAM_ID,
    );
    fetch
        .clone_account(activation(), AccountFetchContext::rpc_get_account(), 0)
        .await
        .unwrap();

    assert_eq!(fetch.account_mode(&target), Some(AccountMode::Delegated));
    for (ata, base_lamports) in destinations {
        let projected = ctx.test_engine.get_account(ata).unwrap();
        assert!(projected.is(AccountMode::Delegated));
        assert_eq!(projected.slot(), slot);
        // The extra lamport proves the action ran against the projection.
        assert_eq!(projected.lamports(), base_lamports + 1);
    }

    // Dependency acquisition must not install an image at an action's
    // creation target when the base snapshot reports it absent.
    let created = Pubkey::new_unique();
    let creation = DelegationActions::new(
        system_program::ID,
        vec![create_account(&target, &created, 1_000_000, 0, &system_program::ID)],
    )
    .unwrap();
    fetch
        .ensure_delegation_action_dependencies(
            target,
            slot,
            &creation,
            AccountFetchContext::rpc_get_account(),
            0,
        )
        .await
        .unwrap();
    assert_eq!(fetch.account_mode(&created), None);
}

/// Proves a newer request waiting behind an older materialization re-reads the
/// bank and applies its own image instead of inheriting the older result, while
/// Engine skips an older image without changing the local account.
#[tokio::test]
async fn waiter_applies_newer_account_image() {
    let ctx = TestContext::init(11).await;
    let fetch = ctx.chainlink.fetch_cloner().expect("test Chainlink has a fetch cloner");
    let pubkey = Pubkey::new_unique();
    let build = |slot, byte| AccountCloneRequest {
        pubkey,
        account: AccountBuilder::default()
            .lamports(1_000_000)
            .data(vec![byte])
            .owner(system_program::id())
            .mode(AccountMode::Mirrored)
            .slot(slot),
        post_delegation_mode: ClonePostDelegationMode::None,
        delegated_to_other: None,
        source_slots: None,
    };
    let older = build(11, 1);
    let newer = build(12, 2);
    let accessor = ctx.bank.account(pubkey).await.unwrap();
    let older = fetch.submit_account(
        accessor,
        older,
        AccountFetchContext::rpc_get_multiple_accounts(),
        true,
    );
    let newer = fetch.clone_account(newer, AccountFetchContext::rpc_get_multiple_accounts(), 0);
    let (older, newer) = tokio::join!(older, newer);
    older.expect("older materialization succeeds");
    newer.expect("newer waiter materializes its own image");

    let state = ctx
        .bank
        .accounts()
        .loader()
        .read(&pubkey, |account| (account.slot(), account.data().to_vec()))
        .unwrap()
        .unwrap();
    assert_eq!(state, (12, vec![2]));

    let mut stale = build(10, 3);
    stale.account = stale.account.mode(AccountMode::Delegated);
    fetch
        .clone_account(stale, AccountFetchContext::rpc_get_multiple_accounts(), 0)
        .await
        .expect("stale source is skipped");
    let state = ctx
        .bank
        .accounts()
        .loader()
        .read(&pubkey, |account| {
            (account.mode(), account.slot(), account.data().to_vec())
        })
        .unwrap()
        .unwrap();
    assert_eq!(state, (AccountMode::Mirrored, 12, vec![2]));
}

/// Proves streamed completion advances the delegation slot without HTTP,
/// while older and same-slot images cannot replace protected ER state.
#[tokio::test]
async fn undelegation_completion_requires_newer_base_slot() {
    let ctx = TestContext::init(10).await;
    let pubkey = Pubkey::new_unique();
    let owner = system_program::id();
    let remote_account = |data| Account {
        lamports: 1_000_000,
        data: vec![data],
        owner,
        executable: false,
        rent_epoch: 0,
    };

    let transient = AccountBuilder::from(remote_account(7))
        .owner(delegation_program_api::id())
        .mode(AccountMode::Undelegating)
        .slot(100)
        .build();
    ctx.bank
        .accounts()
        .store(&[(pubkey, transient)])
        .expect("seed transient account");

    ctx.chainlink
        .undelegation_requested(pubkey)
        .await
        .expect("watch undelegating account");

    let fetch = ctx.chainlink.fetch_cloner().unwrap();
    let provider = fetch.remote_account_provider();
    let watch = provider.undelegation_watch(&pubkey).await.unwrap();
    let activation = |slot| AccountCloneRequest {
        pubkey,
        post_delegation_mode: ClonePostDelegationMode::RescueUndelegate(owner),
        ..request(AccountBuilder::from(remote_account(0)).mode(AccountMode::Delegated).slot(slot))
    };
    ctx.rpc_client.block_fetches();
    for slot in [99, 100] {
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            fetch.clone_account_for_watch(
                activation(slot),
                AccountFetchContext::internal(AccountFetchReason::UndelegatingRefresh),
                Some(watch),
                0,
            ),
        )
        .await
        .expect("duplicate activation must not wait for the commit sequence")
        .unwrap();
        assert!(
            result.is_none(),
            "must not hand off the watch for slot {slot}"
        );
    }
    assert_eq!(provider.undelegation_watch(&pubkey).await, Some(watch));
    assert!(
        cloner::claim_materialization(&ctx.bank, &activation(101))
            .await
            .unwrap()
            .is_some()
    );

    for (slot, byte, expected_mode, expected_slot, expected_byte) in [
        (99, 0, AccountMode::Undelegating, 100, 7),
        (100, 0, AccountMode::Undelegating, 100, 7),
        (101, 8, AccountMode::Mirrored, 101, 8),
        // A replay cannot roll back the completed image.
        (100, 0, AccountMode::Mirrored, 101, 8),
        (102, 9, AccountMode::Mirrored, 102, 9),
    ] {
        ctx.rpc_client.set_slot(slot);
        assert!(
            ctx.send_and_receive_account_update(pubkey, remote_account(byte), None).await,
            "update at slot {slot} should finish while HTTP fetches are blocked"
        );
        assert_eq!(
            ctx.bank
                .accounts()
                .loader()
                .read(&pubkey, |account| {
                    (account.mode(), account.slot(), account.data().to_vec())
                })
                .expect("read local account"),
            Some((expected_mode, expected_slot, vec![expected_byte])),
            "local state after update at slot {slot}"
        );
    }
    ctx.rpc_client.allow_fetches();
}

/// A refresh miss retires only undelegation tracking, after confirming that
/// neither the account nor its delegation record still exists on base.
#[tokio::test]
async fn missing_undelegation_refresh_reconciles_watch() {
    let ctx = TestContext::init(10).await;
    let fetch = ctx.chainlink.fetch_cloner().unwrap();
    let provider = fetch.remote_account_provider();
    let reason = SubscriptionReason::UndelegationTracking;
    let pubkey = Pubkey::new_unique();
    let transient = account().mode(AccountMode::Undelegating).slot(100).build();
    ctx.bank.accounts().store(&[(pubkey, transient)]).unwrap();
    provider.acquire_subscription(&pubkey, reason).await.unwrap();
    ctx.rpc_client.set_slot(101);

    let refresh = |key, watch| {
        fetch.process_subscription_update(
            key,
            ForwardedSubscriptionUpdate {
                pubkey: key,
                account: RemoteAccount::NotFound(101),
                source: SubscriptionSource::UndelegationRefresh(watch),
            },
        )
    };

    // Eviction can hold the subscription lock before claiming the Engine lease.
    let watch = provider.undelegation_watch(&pubkey).await.unwrap();
    let eviction = provider.lock_subscription(&pubkey).await;
    tokio::time::timeout(Duration::from_secs(2), refresh(pubkey, watch))
        .await
        .unwrap();
    drop(eviction);

    // Park an actual RPC request, then renew the watch before letting that
    // older request return. Neither the lease nor the watch may wait on RPC.
    ctx.rpc_client.block_fetches();
    let fetches = ctx.rpc_client.multi_account_fetches();
    let stale = refresh(pubkey, watch);
    tokio::pin!(stale);
    assert!(futures_util::poll!(&mut stale).is_pending());
    assert_eq!(ctx.rpc_client.multi_account_fetches(), fetches + 1);
    let lease = tokio::time::timeout(Duration::from_secs(2), fetch.engine.account(pubkey))
        .await
        .unwrap()
        .unwrap();
    drop(lease);
    tokio::time::timeout(
        Duration::from_secs(2),
        provider.acquire_subscription(&pubkey, reason),
    )
    .await
    .unwrap()
    .unwrap();
    let watch = provider.undelegation_watch(&pubkey).await.unwrap();
    ctx.rpc_client.allow_fetches();
    stale.await;
    assert_eq!(fetch.account_mode(&pubkey), Some(AccountMode::Undelegating));
    assert_eq!(provider.undelegation_watch(&pubkey).await, Some(watch));

    let lease = fetch.engine.account(pubkey).await.unwrap();
    let found = fetch.process_subscription_update(
        pubkey,
        ForwardedSubscriptionUpdate {
            pubkey,
            account: RemoteAccount::from_fresh_account(
                Account {
                    lamports: 1,
                    ..Account::default()
                },
                101,
                RemoteAccountUpdateSource::Fetch,
            ),
            source: SubscriptionSource::UndelegationRefresh(watch),
        },
    );
    tokio::pin!(found);
    assert!(futures_util::poll!(&mut found).is_pending());
    provider.acquire_subscription(&pubkey, reason).await.unwrap();
    drop(lease);
    found.await;
    assert_eq!(fetch.account_mode(&pubkey), Some(AccountMode::Undelegating));
    let watch = provider.undelegation_watch(&pubkey).await.unwrap();

    let record = delegation_record_pda_from_delegated_account(&pubkey);
    ctx.rpc_client.add_account(
        record,
        Account {
            lamports: 1,
            owner: delegation_program_api::id(),
            ..Account::default()
        },
    );
    refresh(pubkey, watch).await;
    assert_eq!(fetch.account_mode(&pubkey), Some(AccountMode::Undelegating));
    assert!(provider.has_subscription_reason(&pubkey, reason).await);

    ctx.rpc_client.remove_account(&record);
    provider
        .acquire_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    refresh(pubkey, watch).await;
    // The direct reference that predated the handoff was temporary.
    provider
        .release_single_subscription(&pubkey, SubscriptionReason::DirectAccount)
        .await
        .unwrap();
    assert_eq!(
        fetch.read_account(&pubkey, |account| (account.mode(), account.slot())),
        Some((AccountMode::Missing, 101))
    );
    assert!(!provider.has_subscription_reason(&pubkey, reason).await);
    assert!(
        provider
            .has_subscription_reason(&pubkey, SubscriptionReason::DirectAccount)
            .await
    );

    // A negative image also fences older refreshes that were already queued
    // when this key had no local image.
    let orphan = Pubkey::new_unique();
    provider.acquire_subscription(&orphan, reason).await.unwrap();
    let watch = provider.undelegation_watch(&orphan).await.unwrap();
    refresh(orphan, watch).await;
    let old_account = |source| ForwardedSubscriptionUpdate {
        pubkey: orphan,
        account: RemoteAccount::from_fresh_account(
            Account {
                lamports: 1,
                ..Account::default()
            },
            100,
            RemoteAccountUpdateSource::Fetch,
        ),
        source,
    };
    fetch
        .process_subscription_update(orphan, old_account(SubscriptionSource::Replay))
        .await;
    assert_eq!(
        fetch.read_account(&orphan, |account| (account.mode(), account.slot())),
        Some((AccountMode::Missing, 101)),
    );
    assert!(!provider.has_subscription_reason(&orphan, reason).await);
    assert!(
        provider
            .has_subscription_reason(&orphan, SubscriptionReason::DirectAccount)
            .await
    );
    provider.unsubscribe(&orphan).await.unwrap();
    cloner::evict_account(&fetch.engine, orphan).await.unwrap();
    fetch
        .process_subscription_update(
            orphan,
            old_account(SubscriptionSource::UndelegationRefresh(watch)),
        )
        .await;
    assert!(!fetch.contains_account(&orphan));
}

/// A positive refresh keeps the watch locked through the cache handoff, so a
/// concurrent recovery cannot renew the generation after the account is written.
#[tokio::test]
async fn positive_undelegation_refresh_holds_watch_through_handoff() {
    let ctx = TestContext::init(101).await;
    let fetch = ctx.chainlink.fetch_cloner().unwrap();
    let provider = fetch.remote_account_provider();
    let request = request(account().slot(101));
    let pubkey = request.pubkey;
    let reason = SubscriptionReason::UndelegationTracking;
    let transient = account().mode(AccountMode::Undelegating).slot(100).build();
    ctx.bank.accounts().store(&[(pubkey, transient)]).unwrap();
    provider.acquire_subscription(&pubkey, reason).await.unwrap();
    let watch = provider.undelegation_watch(&pubkey).await.unwrap();

    let guard = fetch
        .clone_account_for_watch(
            request,
            AccountFetchContext::internal(AccountFetchReason::UndelegatingRefresh),
            Some(watch),
            0,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetch.account_mode(&pubkey), Some(AccountMode::Mirrored));
    let competing = provider.lock_subscription(&pubkey);
    tokio::pin!(competing);
    assert!(futures_util::poll!(&mut competing).is_pending());
    guard.complete_undelegation(watch).await;
    drop(guard);
    let _competing = competing.await;
    assert_eq!(provider.undelegation_watch(&pubkey).await, None);
    assert!(
        provider
            .has_subscription_reason(&pubkey, SubscriptionReason::DirectAccount)
            .await
    );
}

/// A superseded refresh for an account with no local image cannot write through
/// discovery; a refresh for the replacement watch can still recover delegation.
#[tokio::test]
async fn delegated_undelegation_refresh_fences_discovery() {
    use crate::testing::deleg::add_delegation_record_with_slot_for;

    let ctx = TestContext::init(101).await;
    let fetch = ctx.chainlink.fetch_cloner().unwrap();
    let provider = fetch.remote_account_provider();
    let pubkey = Pubkey::new_unique();
    let reason = SubscriptionReason::UndelegationTracking;
    let remote = Account {
        lamports: 1_000_000,
        data: vec![2],
        owner: delegation_program_api::id(),
        ..Account::default()
    };
    ctx.rpc_client.set_slot(101);
    ctx.rpc_client.add_account(pubkey, remote.clone());
    add_delegation_record_with_slot_for(
        &ctx.rpc_client,
        pubkey,
        fetch.validator_pubkey,
        system_program::id(),
        100,
        remote.lamports,
    );
    provider.acquire_subscription(&pubkey, reason).await.unwrap();
    let watch = provider.undelegation_watch(&pubkey).await.unwrap();
    let refresh = |watch| {
        fetch.process_subscription_update(
            pubkey,
            ForwardedSubscriptionUpdate {
                pubkey,
                account: RemoteAccount::from_fresh_account(
                    remote.clone(),
                    101,
                    RemoteAccountUpdateSource::Fetch,
                ),
                source: SubscriptionSource::UndelegationRefresh(watch),
            },
        )
    };

    ctx.rpc_client.block_fetches();
    let baseline = ctx.rpc_client.multi_account_fetches();
    let stale = refresh(watch);
    tokio::pin!(stale);
    // Wait for actual RPC entry, not a timer, before replacing the watch.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                _ = &mut stale => panic!("refresh finished without waiting for RPC"),
                _ = task::yield_now() => {}
            }
            if ctx.rpc_client.multi_account_fetches() > baseline {
                break;
            }
        }
    })
    .await
    .unwrap();
    provider.acquire_subscription(&pubkey, reason).await.unwrap();
    let watch = provider.undelegation_watch(&pubkey).await.unwrap();
    ctx.rpc_client.allow_fetches();
    stale.await;
    assert!(!fetch.contains_account(&pubkey));
    assert_eq!(provider.undelegation_watch(&pubkey).await, Some(watch));

    refresh(watch).await;
    assert_eq!(fetch.account_mode(&pubkey), Some(AccountMode::Delegated));
    assert_eq!(provider.undelegation_watch(&pubkey).await, None);
}

mod aml_check_strategy {
    use solana_instruction::AccountMeta;

    use super::*;

    fn action_for_program(program_id: Pubkey) -> Instruction {
        Instruction::new_with_bytes(program_id, &[], vec![])
    }

    fn action_referencing(program_id: Pubkey, account: Pubkey) -> Instruction {
        Instruction::new_with_bytes(
            program_id,
            &[],
            vec![AccountMeta::new_readonly(account, false)],
        )
    }

    #[test]
    fn all_signers_strategy_always_requires_check() {
        // An action that touches no risk-relevant program still gets checked.
        let actions = vec![action_for_program(Pubkey::new_unique())];
        assert!(delegation_actions_require_risk_check(
            AmlCheckStrategy::AllSigners,
            &actions,
        ));
    }

    #[test]
    fn relevant_programs_strategy_skips_unrelated_actions() {
        let actions = vec![
            action_for_program(Pubkey::new_unique()),
            action_for_program(Pubkey::new_unique()),
        ];
        assert!(!delegation_actions_require_risk_check(
            AmlCheckStrategy::RelevantPrograms,
            &actions,
        ));
    }

    #[test]
    fn relevant_programs_strategy_matches_each_relevant_program() {
        // Spelled out rather than iterating RISK_RELEVANT_PROGRAMS, so that
        // dropping a program from that list fails this test.
        for program in [
            TOKEN_PROGRAM_ID,
            TOKEN_2022_PROGRAM_ID,
            EATA_PROGRAM_ID,
            magic_program_api::ID,
            system_program::ID,
            magic_program_api::MAGIC_ACCOUNT_PROGRAM_ID,
        ] {
            let actions = vec![action_for_program(program)];
            assert!(
                delegation_actions_require_risk_check(AmlCheckStrategy::RelevantPrograms, &actions,),
                "program {program} invoked as program_id should require check",
            );

            // Referenced as a CPI target account, not the invoked program.
            let actions = vec![action_referencing(Pubkey::new_unique(), program)];
            assert!(
                delegation_actions_require_risk_check(AmlCheckStrategy::RelevantPrograms, &actions,),
                "program {program} referenced as account should require check",
            );
        }
    }

    #[test]
    fn default_strategy_checks_all_signers() {
        // The narrower strategy must be opted into: defaulting to it would
        // silently drop coverage for deployments that only set `enabled`.
        assert_eq!(AmlCheckStrategy::default(), AmlCheckStrategy::AllSigners);
    }

    #[test]
    fn relevant_programs_strategy_matches_native_sol_transfers() {
        let actions = vec![transfer(&Pubkey::new_unique(), &Pubkey::new_unique(), 1_000)];
        assert!(delegation_actions_require_risk_check(
            AmlCheckStrategy::RelevantPrograms,
            &actions,
        ));
    }

    #[test]
    fn relevant_programs_strategy_matches_when_any_action_is_relevant() {
        let actions =
            vec![action_for_program(Pubkey::new_unique()), action_for_program(EATA_PROGRAM_ID)];
        assert!(delegation_actions_require_risk_check(
            AmlCheckStrategy::RelevantPrograms,
            &actions,
        ));
    }
}

/// A delegated account already in the bank at its delegation slot must not
/// trigger repeated fetches when a released collision candidate carries a
/// later fetch slot.
#[tokio::test]
async fn released_collision_candidate_does_not_retry_settled_delegation() {
    use crate::testing::deleg::add_delegation_record_with_slot_for;

    const DELEGATION_SLOT: u64 = 5;
    const CANDIDATE_SLOT: u64 = 20;

    let ctx = TestContext::init(CANDIDATE_SLOT).await;
    let fetch = ctx.chainlink.fetch_cloner().expect("fetch cloner");
    let pubkey = Pubkey::new_unique();
    let owner = system_program::id();

    ctx.rpc_client.set_slot(CANDIDATE_SLOT);
    ctx.rpc_client.add_account(
        pubkey,
        Account {
            lamports: 1_000_000,
            data: vec![1],
            owner: delegation_program_api::id(),
            executable: false,
            rent_epoch: 0,
        },
    );
    add_delegation_record_with_slot_for(
        &ctx.rpc_client,
        pubkey,
        fetch.validator_pubkey,
        owner,
        DELEGATION_SLOT,
        1_000_000,
    );

    let local = AccountBuilder::from(Account {
        lamports: 1_000_000,
        data: vec![1],
        owner,
        executable: false,
        rent_epoch: 0,
    })
    .mode(AccountMode::Delegated)
    .slot(DELEGATION_SLOT)
    .build();
    ctx.bank.accounts().store(&[(pubkey, local)]).unwrap();

    let before = fetch.fetch_count();
    fetch
        .clone_released_collision_candidate(ParkedCollisionCandidate {
            pubkey,
            slot: CANDIDATE_SLOT,
        })
        .await;
    let delta = fetch.fetch_count() - before;

    assert_eq!(
        fetch.dlp_collision_tracker.lock().parked.len(),
        0,
        "settled candidate must not be preserved"
    );
    assert_eq!(delta, 0, "re-fetched an already delegated account");
}

/// A delegation cloned through the retry loop settles at its delegation slot
/// and is not parked again, although the candidate carries a later fetch slot.
#[tokio::test]
async fn released_collision_candidate_settles_after_successful_clone() {
    use crate::testing::deleg::add_delegation_record_with_slot_for;

    const DELEGATION_SLOT: u64 = 5;
    const CANDIDATE_SLOT: u64 = 20;

    let ctx = TestContext::init(CANDIDATE_SLOT).await;
    let fetch = ctx.chainlink.fetch_cloner().expect("fetch cloner");
    let pubkey = Pubkey::new_unique();
    let owner = system_program::id();

    ctx.rpc_client.set_slot(CANDIDATE_SLOT);
    ctx.rpc_client.add_account(
        pubkey,
        Account {
            lamports: 1_000_000,
            data: vec![2],
            owner: delegation_program_api::id(),
            executable: false,
            rent_epoch: 0,
        },
    );
    add_delegation_record_with_slot_for(
        &ctx.rpc_client,
        pubkey,
        fetch.validator_pubkey,
        owner,
        DELEGATION_SLOT,
        1_000_000,
    );

    let before = fetch.fetch_count();
    fetch
        .clone_released_collision_candidate(ParkedCollisionCandidate {
            pubkey,
            slot: CANDIDATE_SLOT,
        })
        .await;
    let fetches = fetch.fetch_count() - before;

    let state = ctx
        .bank
        .accounts()
        .loader()
        .read(&pubkey, |account| {
            (
                account.mode(),
                account.slot(),
                *account.owner(),
                account.data().to_vec(),
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        state,
        (AccountMode::Delegated, DELEGATION_SLOT, owner, vec![2])
    );
    // One attempt is 3 fetches; without the `settled` condition this is 9.
    assert_eq!(fetches, 3, "expected a single clone attempt");
    assert_eq!(fetch.dlp_collision_tracker.lock().parked.len(), 0);
}

/// A missing primary keeps whether its companion still exists, so the
/// subscription path can tell a closed account from a broken delegation.
#[test]
fn missing_primary_reports_whether_companion_exists() {
    let pubkey = Pubkey::new_unique();
    let record = Pubkey::new_unique();
    let missing = RemoteAccount::NotFound(101);
    let found = RemoteAccount::from_fresh_account_builder(
        account().slot(101),
        RemoteAccountUpdateSource::Fetch,
    );

    let companion_found =
        |companion: &RemoteAccount| match TestFetchCloner::resolve_account_with_companion(
            pubkey, record, &missing, companion,
        ) {
            Err(ChainlinkError::ResolvedAccountCouldNoLongerBeFound {
                pubkey: missing_pubkey,
                companion_found,
            }) => {
                assert_eq!(missing_pubkey, pubkey);
                companion_found
            }
            _ => panic!("expected ResolvedAccountCouldNoLongerBeFound"),
        };

    assert!(!companion_found(&missing));
    assert!(companion_found(&found));
}
