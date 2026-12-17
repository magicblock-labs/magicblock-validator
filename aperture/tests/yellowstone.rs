#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::{collections::HashMap, time::Duration};

use chainsync::{ChainSync, ChainSyncConfig, GrpcStreamConfig, WebSocketConfig};
use config::config::aperture::ApertureConfig;
use engine::testkit::TestEngine;
use futures::{SinkExt, StreamExt};
use keeper::testkit::{signed_view, store_v42};
use magicblock_aperture::Aperture;
use nucleus::shutdown::{Service, ShutdownManager, ShutdownReason};
use solana_account::{AccountMode, ReadableAccount};
use solana_transaction_error::TransactionError;
use v42_calculator_interface::builder::Expr;
use yellowstone_grpc_client::{GeyserGrpcClient, GeyserStream, SubscribeRequestSink};
use yellowstone_grpc_proto::geyser::{
    SlotStatus, SubscribeRequest, SubscribeRequestAccountsDataSlice,
    SubscribeRequestFilterAccounts, SubscribeRequestFilterBlocksMeta, SubscribeRequestFilterSlots,
    SubscribeRequestFilterTransactions, SubscribeRequestPing, subscribe_update::UpdateOneof,
};

/// Proves the official client filters outcomes, receives native updates, and can replace its filters.
#[tokio::test]
async fn official_client_receives_native_yellowstone_updates() {
    let mut engine = TestEngine::new().await;
    let account = store_v42(&engine, 0, AccountMode::Magic);
    let mut shutdown = ShutdownManager::default();
    let unavailable = "http://127.0.0.1:1";
    let sync_config = ChainSyncConfig {
        aml: None,
        http: vec![unavailable.parse().unwrap()],
        websocket: WebSocketConfig(Vec::new()),
        grpc: vec![GrpcStreamConfig {
            endpoint: unavailable.parse().unwrap(),
            token: None,
            duplication_delay: Duration::from_secs(1),
        }],
    };
    let chainsync = ChainSync::new((*engine).clone(), sync_config, &mut shutdown).unwrap();
    let config = ApertureConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        yellowstone_listen: Some("127.0.0.1:0".parse().unwrap()),
    };
    let aperture = Aperture::bind(
        &config,
        (*engine).clone(),
        chainsync,
        Duration::from_millis(100),
    )
    .await
    .unwrap();
    let endpoint = format!("http://{}", aperture.yellowstone_addr().unwrap());
    shutdown.spawn_async(Service::Rpc, |stop| aperture.run(stop));

    tokio::time::timeout(Duration::from_secs(15), async {
        let mut client =
            GeyserGrpcClient::build_from_shared(endpoint).unwrap().connect().await.unwrap();
        let (mut sink, mut updates) = client
            .subscribe_with_request(Some(SubscribeRequest {
                accounts: HashMap::from([(
                    "account".into(),
                    SubscribeRequestFilterAccounts {
                        account: vec![account.to_string()],
                        ..Default::default()
                    },
                )]),
                transactions: HashMap::from([
                    (
                        "transaction".into(),
                        SubscribeRequestFilterTransactions {
                            account_include: vec![account.to_string()],
                            ..Default::default()
                        },
                    ),
                    (
                        "failed".into(),
                        SubscribeRequestFilterTransactions {
                            failed: Some(true),
                            ..Default::default()
                        },
                    ),
                ]),
                slots: HashMap::from([(
                    "slot".into(),
                    SubscribeRequestFilterSlots {
                        filter_by_commitment: Some(true),
                        ..Default::default()
                    },
                )]),
                blocks_meta: HashMap::from([(
                    "metadata".into(),
                    SubscribeRequestFilterBlocksMeta {},
                )]),
                ..Default::default()
            }))
            .await
            .unwrap();
        confirm_filters(&mut sink, &mut updates, 7).await;

        let (signature, view) = signed_view(&engine, None, Expr::lit(42).compose(account, &[]));
        let slot = engine.blocks().current_slot();
        engine.execute(view).await.unwrap();
        let image = engine.get_account(account).expect("committed v42 account");
        let overflow = (Expr::lit(i64::MIN) - Expr::lit(1)).compose(account, &[]);
        let (failed_signature, failure) = signed_view(&engine, None, overflow);
        let expected = engine.execute(failure).await.expect_err("v42 subtraction overflows");
        engine.advance(1).await;

        let (mut account_seen, mut success_seen, mut failure_seen) = (false, false, false);
        let (mut slot_seen, mut metadata_seen) = (false, false);
        while !(account_seen && success_seen && failure_seen && slot_seen && metadata_seen) {
            let update = updates.next().await.expect("subscription stays open").unwrap();
            match update.update_oneof {
                Some(UpdateOneof::Account(value)) if value.slot == slot => {
                    assert_eq!(update.filters, ["account"]);
                    let info = value.account.unwrap();
                    assert_eq!(info.pubkey, account.as_ref());
                    assert_eq!(info.data, image.data());
                    assert!(!value.is_startup);
                    account_seen = true;
                }
                Some(UpdateOneof::Transaction(value)) if value.slot == slot => {
                    let info = value.transaction.unwrap();
                    let error = info.meta.unwrap().err;
                    if info.signature == failed_signature.as_ref() {
                        let mut labels = update.filters;
                        labels.sort_unstable();
                        assert_eq!(labels, ["failed", "transaction"]);
                        let error: TransactionError =
                            wincode::deserialize(&error.unwrap().err).unwrap();
                        assert_eq!(error, expected);
                        failure_seen = true;
                    } else {
                        assert_eq!(info.signature, signature.as_ref());
                        assert_eq!(update.filters, ["transaction"]);
                        assert!(error.is_none());
                        success_seen = true;
                    }
                }
                Some(UpdateOneof::Slot(value)) if value.slot == slot => {
                    assert_eq!(update.filters, ["slot"]);
                    assert_eq!(value.status, i32::from(SlotStatus::SlotFinalized));
                    assert!(
                        account_seen && success_seen && failure_seen,
                        "slot closes after the write and both transaction updates"
                    );
                    slot_seen = true;
                }
                Some(UpdateOneof::BlockMeta(value)) if value.slot == slot => {
                    assert_eq!(update.filters, ["metadata"]);
                    assert!(!value.blockhash.is_empty());
                    assert_eq!(value.parent_slot, slot - 1);
                    assert_eq!(value.executed_transaction_count, 0);
                    metadata_seen = true;
                }
                _ => {}
            }
        }
        sink.send(SubscribeRequest {
            accounts: HashMap::from([(
                "slice".into(),
                SubscribeRequestFilterAccounts {
                    account: vec![account.to_string()],
                    ..Default::default()
                },
            )]),
            accounts_data_slice: vec![
                SubscribeRequestAccountsDataSlice { offset: 0, length: 1 },
                SubscribeRequestAccountsDataSlice { offset: 2, length: 2 },
            ],
            ..Default::default()
        })
        .await
        .unwrap();
        confirm_filters(&mut sink, &mut updates, 8).await;

        let (_, view) = signed_view(&engine, None, Expr::lit(0x1234_5678).compose(account, &[]));
        engine.execute(view).await.unwrap();
        let update = updates.next().await.unwrap().unwrap();
        assert_eq!(update.filters, ["slice"]);
        let Some(UpdateOneof::Account(value)) = update.update_oneof else {
            panic!("expected an account update from the replacement filter");
        };
        assert_eq!(value.account.unwrap().data.as_ref(), &[0x78, 0x34, 0x12]);

        sink.send(SubscribeRequest {
            from_slot: Some(slot),
            ..Default::default()
        })
        .await
        .unwrap();
        let status = updates.next().await.expect("explicit status for replay").unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unimplemented);
    })
    .await
    .expect("Yellowstone updates within the deadline");

    assert!(matches!(
        shutdown.terminate().await,
        ShutdownReason::Signalled
    ));
    engine.close().await;
}

/// A pong fences the preceding filter change without waiting for a transaction.
async fn confirm_filters(sink: &mut SubscribeRequestSink, updates: &mut GeyserStream, id: i32) {
    sink.send(SubscribeRequest {
        ping: Some(SubscribeRequestPing { id }),
        ..Default::default()
    })
    .await
    .unwrap();
    let pong = updates.next().await.unwrap().unwrap();
    assert!(matches!(pong.update_oneof, Some(UpdateOneof::Pong(pong)) if pong.id == id));
}
