use std::{sync::Arc, time::Duration};

use ::metrics::metrics::{
    AccountFetchContext, ChainlinkPendingFetchLayer, ChainlinkPendingFetchOutcome,
    inc_account_fetches_failed, inc_account_fetches_found_with_context,
    inc_account_fetches_not_found_with_context, inc_account_fetches_success,
    inc_chainlink_pending_fetch_accounts_with_context, inc_remote_account_provider_a_count,
};
use solana_account::Account;
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_commitment_config::CommitmentConfig;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::{
    client_error::{ErrorKind, reqwest::StatusCode},
    config::RpcAccountInfoConfig,
    custom_error::{
        JSON_RPC_SERVER_ERROR_MIN_CONTEXT_SLOT_NOT_REACHED, JSON_RPC_SERVER_ERROR_NODE_UNHEALTHY,
    },
    request::RpcError,
    response::{Response, RpcResult},
};
use tokio::time::{self, Instant};
use tracing::{debug, warn};

use super::{
    ChainPubsubClient, ChainRpcClient, FetchClaim, FetchingAccounts,
    MAX_MULTIPLE_ACCOUNTS_PER_REQUEST, RPC_FETCH_TIMEOUT, RemoteAccount, RemoteAccountProvider,
    RemoteAccountProviderError, RemoteAccountProviderResult, RemoteAccountUpdateSource,
    pubkeys_str, remove_fetching_account_if_generation_matches,
};

const FETCH_BUDGET: Duration = Duration::from_secs(10);
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(200);
const LAYER: ChainlinkPendingFetchLayer = ChainlinkPendingFetchLayer::RemoteAccountProvider;

impl<T: ChainRpcClient, U: ChainPubsubClient> RemoteAccountProvider<T, U> {
    pub(super) fn fetch(
        &self,
        claims: Vec<FetchClaim>,
        min_context_slot: u64,
        context: AccountFetchContext,
    ) {
        let fetch = PendingFetch {
            rpc: self.rpc_client.clone(),
            fetching: self.fetching_accounts.clone(),
            claims,
            commitment: self.rpc_client.commitment(),
            min_context_slot,
            context,
        };
        tokio::spawn(fetch.run());
    }

    pub(crate) async fn fetch_multi_rpc_only(
        &self,
        pubkeys: &[Pubkey],
        min_context_slot: u64,
        context: AccountFetchContext,
    ) -> RemoteAccountProviderResult<Vec<RemoteAccount>> {
        Self::fetch_multi_rpc_only_with_client(&self.rpc_client, pubkeys, min_context_slot, context)
            .await
    }

    pub(super) async fn fetch_multi_rpc_only_with_client(
        rpc: &T,
        pubkeys: &[Pubkey],
        min_context_slot: u64,
        context: AccountFetchContext,
    ) -> RemoteAccountProviderResult<Vec<RemoteAccount>> {
        use RemoteAccountProviderError::AccountResolutionsFailed;

        // Slot-consistent reads must fit in one batch and share a response context.
        debug_assert!(pubkeys.len() <= MAX_MULTIPLE_ACCOUNTS_PER_REQUEST);
        let config = snapshot_config(rpc.commitment(), min_context_slot);
        inc_remote_account_provider_a_count();
        let response = time::timeout(
            RPC_FETCH_TIMEOUT,
            rpc.get_multiple_accounts_with_config(pubkeys, config),
        )
        .await
        .map_err(|_| {
            AccountResolutionsFailed(format!(
                "RPC call timeout fetching accounts {} after {}ms",
                pubkeys_str(pubkeys),
                RPC_FETCH_TIMEOUT.as_millis(),
            ))
        })?
        .map_err(|err| {
            AccountResolutionsFailed(format!(
                "RpcError fetching accounts {}: {err:?}",
                pubkeys_str(pubkeys)
            ))
        })?;

        let slot = response.context.slot;
        if slot < min_context_slot {
            return Err(AccountResolutionsFailed(format!(
                "Response slot {slot} < {min_context_slot} fetching accounts {}",
                pubkeys_str(pubkeys),
            )));
        }

        snapshot_accounts(response, pubkeys, &context).map_err(AccountResolutionsFailed)
    }
}

/// Each claim belongs to a particular pending generation, not just a pubkey.
struct PendingFetch<T> {
    rpc: T,
    fetching: Arc<FetchingAccounts>,
    claims: Vec<FetchClaim>,
    commitment: CommitmentConfig,
    min_context_slot: u64,
    context: AccountFetchContext,
}

impl<T: ChainRpcClient> PendingFetch<T> {
    async fn run(mut self) {
        let started = Instant::now();
        match self.read(started + FETCH_BUDGET).await {
            Ok(Some(accounts)) => self.resolve(accounts),
            Ok(None) => {}
            Err(error) => self.fail(&error, started.elapsed()),
        }
    }

    /// Returns `None` if subscriptions have already resolved all the claims.
    async fn read(&mut self, deadline: Instant) -> Result<Option<Vec<RemoteAccount>>, String> {
        let config = snapshot_config(self.commitment, self.min_context_slot);
        let mut pubkeys = Vec::with_capacity(self.claims.len());
        let mut delay = INITIAL_RETRY_DELAY;
        let mut attempts = 0;
        let mut last_failure = None;

        loop {
            // A subscription update or a replacement owner can retire a claim while we wait.
            {
                let fetching = self.fetching.lock();
                self.claims.retain(|claim| {
                    fetching
                        .get(&claim.pubkey)
                        .is_some_and(|state| state.generation == claim.generation)
                });
            }
            if self.claims.is_empty() {
                return Ok(None);
            }

            let now = Instant::now();
            if now >= deadline {
                let reason = last_failure.as_deref().unwrap_or("no RPC response");
                return Err(format!(
                    "RPC account fetch deadline exceeded after {attempts} attempts: {reason}"
                ));
            }

            pubkeys.clear();
            pubkeys.extend(self.claims.iter().map(|claim| claim.pubkey));
            attempts += 1;
            let timeout = RPC_FETCH_TIMEOUT.min(deadline - now);
            inc_remote_account_provider_a_count();
            let failure =
                match time::timeout_at(now + timeout, self.request(&pubkeys, config.clone())).await
                {
                    Ok(Ok(response)) => {
                        let slot = response.context.slot;
                        if slot >= self.min_context_slot {
                            let accounts = snapshot_accounts(response, &pubkeys, &self.context)?;
                            if let Some(reason) = &last_failure {
                                debug!(
                                    pubkey_count = pubkeys.len(),
                                    attempts,
                                    min_context_slot = self.min_context_slot,
                                    response_slot = slot,
                                    last_failure = %reason,
                                    "Account fetch recovered after retries"
                                );
                            }
                            return Ok(Some(accounts));
                        }
                        format!("response slot {slot} below {}", self.min_context_slot)
                    }
                    Ok(Err(error)) if is_retryable(error.kind()) => error.to_string(),
                    Ok(Err(error)) => return Err(format!("RPC error fetching accounts: {error}")),
                    Err(_) => format!("RPC call timed out after {} ms", timeout.as_millis()),
                };

            last_failure = Some(failure);
            time::sleep_until((Instant::now() + delay).min(deadline)).await;
            delay += delay / 2;
        }
    }

    async fn request(
        &self,
        pubkeys: &[Pubkey],
        config: RpcAccountInfoConfig,
    ) -> RpcResult<Vec<Option<Account>>> {
        if let [pubkey] = pubkeys {
            let Response { context, value } =
                self.rpc.get_account_with_config(pubkey, config).await?;
            return Ok(Response { context, value: vec![value] });
        }
        self.rpc.get_multiple_accounts_with_config(pubkeys, config).await
    }

    fn resolve(self, accounts: Vec<RemoteAccount>) {
        for (FetchClaim { pubkey, generation }, account) in self.claims.into_iter().zip(accounts) {
            let state = remove_fetching_account_if_generation_matches(
                &mut self.fetching.lock(),
                &pubkey,
                generation,
            );
            let Some(state) = state else {
                inc_chainlink_pending_fetch_accounts_with_context(
                    self.context.clone(),
                    LAYER,
                    ChainlinkPendingFetchOutcome::RpcFetchCompletedAfterUpdate,
                    1,
                );
                continue;
            };
            let mut waiters = state.finish(ChainlinkPendingFetchOutcome::OwnerSucceeded);
            let Some(last) = waiters.pop() else {
                continue;
            };
            for waiter in waiters {
                let _ = waiter.send(Ok(account.clone()));
            }
            let _ = last.send(Ok(account));
        }
    }

    fn fail(self, error: &str, elapsed: Duration) {
        let pubkeys = self.claims.iter().map(|claim| claim.pubkey).collect::<Vec<_>>();
        warn!(
            pubkey_count = pubkeys.len(),
            pubkeys = %pubkeys_str(&pubkeys),
            min_context_slot = self.min_context_slot,
            commitment = ?self.commitment,
            fetch_entrypoint = %self.context.entrypoint(),
            fetch_reason = %self.context.reason(),
            elapsed_ms = elapsed.as_millis() as u64,
            %error,
            "{error}"
        );
        inc_account_fetches_failed(pubkeys.len() as u64);

        let mut fetching = self.fetching.lock();
        for FetchClaim { pubkey, generation } in self.claims {
            let Some(state) =
                remove_fetching_account_if_generation_matches(&mut fetching, &pubkey, generation)
            else {
                continue;
            };
            let error = format!("{pubkey}: {error}");
            for waiter in state.finish(ChainlinkPendingFetchOutcome::OwnerFailed) {
                let _ = waiter.send(Err(RemoteAccountProviderError::AccountResolutionsFailed(
                    error.clone(),
                )));
            }
        }
    }
}

fn snapshot_config(commitment: CommitmentConfig, min_context_slot: u64) -> RpcAccountInfoConfig {
    RpcAccountInfoConfig {
        commitment: Some(commitment),
        min_context_slot: Some(min_context_slot),
        encoding: Some(UiAccountEncoding::Base64Zstd),
        data_slice: None,
    }
}

fn snapshot_accounts(
    response: Response<Vec<Option<Account>>>,
    pubkeys: &[Pubkey],
    context: &AccountFetchContext,
) -> Result<Vec<RemoteAccount>, String> {
    let count = response.value.len();
    if count != pubkeys.len() {
        return Err(format!(
            "RPC returned {count} account results for {} requested accounts: {}",
            pubkeys.len(),
            pubkeys_str(pubkeys),
        ));
    }

    let slot = response.context.slot;
    let mut found = 0;
    let accounts = response
        .value
        .into_iter()
        .map(|account| match account {
            Some(account) => {
                found += 1;
                RemoteAccount::from_fresh_account(account, slot, RemoteAccountUpdateSource::Fetch)
            }
            None => RemoteAccount::NotFound(slot),
        })
        .collect();

    inc_account_fetches_success(count as u64);
    inc_account_fetches_found_with_context(context.clone(), found);
    inc_account_fetches_not_found_with_context(context.clone(), count as u64 - found);
    Ok(accounts)
}

fn is_retryable(error: &ErrorKind) -> bool {
    match error {
        ErrorKind::RpcError(RpcError::RpcResponseError { code, .. })
            if matches!(
                *code,
                JSON_RPC_SERVER_ERROR_MIN_CONTEXT_SLOT_NOT_REACHED
                    | JSON_RPC_SERVER_ERROR_NODE_UNHEALTHY
            ) =>
        {
            true
        }
        ErrorKind::RpcError(
            RpcError::RpcResponseError { message, .. } | RpcError::ForUser(message),
        )
        | ErrorKind::Custom(message) => {
            message.to_ascii_lowercase().contains("minimum context slot")
        }
        ErrorKind::Reqwest(error) => {
            error.is_connect()
                || error.is_timeout()
                || matches!(
                    error.status(),
                    Some(
                        StatusCode::REQUEST_TIMEOUT
                            | StatusCode::TOO_MANY_REQUESTS
                            | StatusCode::INTERNAL_SERVER_ERROR
                            | StatusCode::BAD_GATEWAY
                            | StatusCode::SERVICE_UNAVAILABLE
                            | StatusCode::GATEWAY_TIMEOUT
                    )
                )
        }
        _ => false,
    }
}
