use futures_util::future::join_all;
use mbv_core::token_programs::{
    ASSOCIATED_TOKEN_PROGRAM_ID, TOKEN_2022_PROGRAM_ID, TOKEN_PROGRAM_ID,
};
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;
use tracing::*;

use super::FetchCloner;
use crate::{
    chainlink::errors::{ChainlinkError, ChainlinkResult},
    remote_account_provider::{
        ChainPubsubClient, ChainRpcClient, RemoteAccountProvider, SubscriptionReason,
    },
};

impl<T: ChainRpcClient, U: ChainPubsubClient> FetchCloner<T, U> {
    /// Providers send every owner update before we can filter by account.
    /// For high-volume programs, rely on the per-account undelegation watch.
    pub(super) fn watch_owners(&self, owners: impl Iterator<Item = Pubkey> + Send + 'static) {
        let mut owners = owners
            .filter(|owner| {
                !matches!(
                    *owner,
                    system_program::ID
                        | TOKEN_PROGRAM_ID
                        | TOKEN_2022_PROGRAM_ID
                        | ASSOCIATED_TOKEN_PROGRAM_ID
                )
            })
            .peekable();
        if owners.peek().is_none() {
            return;
        }

        let provider = self.remote_account_provider.clone();
        tokio::spawn(async move {
            join_all(owners.map(async |owner| {
                if let Err(error) = provider.subscribe_program(owner).await {
                    warn!(program_id = %owner, %error, "Failed to subscribe to owner program");
                }
            }))
            .await;
        });
    }
}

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
