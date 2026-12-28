use solana_pubkey::Pubkey;
use tracing::*;

use crate::{
    chainlink::errors::{ChainlinkError, ChainlinkResult},
    remote_account_provider::{
        ChainPubsubClient, ChainRpcClient, RemoteAccountProvider, SubscriptionReason,
    },
};

pub(super) async fn acquire_subs<T: ChainRpcClient, U: ChainPubsubClient>(
    provider: &RemoteAccountProvider<T, U>,
    pubkeys: impl IntoIterator<Item = Pubkey>,
    reason: SubscriptionReason,
) -> ChainlinkResult<()> {
    let mut acquired = Vec::new();

    for pubkey in pubkeys {
        if let Err(err) = provider.acquire_subscription(&pubkey, reason).await {
            release_subs(provider, acquired, reason).await;
            return Err(ChainlinkError::FailedToSubscribeToAccount(
                pubkey,
                Box::new(err),
            ));
        }
        acquired.push(pubkey);
    }

    Ok(())
}

#[instrument(skip(provider, pubkeys))]
pub(super) async fn release_subs<T: ChainRpcClient, U: ChainPubsubClient>(
    provider: &RemoteAccountProvider<T, U>,
    pubkeys: impl IntoIterator<Item = Pubkey>,
    reason: SubscriptionReason,
) {
    for pubkey in pubkeys {
        if let Err(err) = provider.release_single_subscription(&pubkey, reason).await {
            warn!(pubkey = %pubkey, ?reason, error = ?err, "Failed to release subscription reason");
        }
    }
}
