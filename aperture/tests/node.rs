#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use setup::RpcTestEnv;
use solana_rpc_client_api::{client_error::ErrorKind, request::RpcError};

mod setup;

/// Verifies the `getVersion` RPC method returns valid information.
#[tokio::test]
async fn test_get_version() {
    let env = RpcTestEnv::new().await;
    let version_info = env.rpc.get_version().await.expect("get_version request failed");

    assert!(
        !version_info.solana_core.is_empty(),
        "solana version should not be empty"
    );
    assert!(
        version_info.feature_set.is_some(),
        "feature set info should be present"
    );
}

/// Verifies the `getIdentity` RPC method returns the correct validator public key.
#[tokio::test]
async fn test_get_identity() {
    let env = RpcTestEnv::new().await;
    let identity = env.rpc.get_identity().await.expect("get_identity request failed");

    assert_eq!(
        identity,
        env.engine.authority(),
        "identity should match the validator's public key"
    );
}

/// Verifies `getRecentPerformanceSamples` rejects limits over 720 like Agave.
#[tokio::test]
async fn test_get_recent_performance_samples_limit() {
    let env = RpcTestEnv::new().await;
    assert!(env.rpc.get_recent_performance_samples(Some(720)).await.is_ok());

    let error = env.rpc.get_recent_performance_samples(Some(721)).await.unwrap_err();
    match error.kind() {
        ErrorKind::RpcError(RpcError::RpcResponseError { code, message, .. }) => {
            assert_eq!(*code, -32602);
            assert!(message.ends_with("Invalid limit; max 720"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}
