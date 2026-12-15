use std::{pin::pin, sync::Arc, time::Duration};

use ::metrics::metrics::AccountFetchEntrypoint;
use chainlink::{ObservedUndelegationRequest, ProdChainlink, errors::ChainlinkError};
use engine::{Engine, EngineError};
use futures_util::{StreamExt, stream};
use nucleus::shutdown::{ShutdownHandle, ShutdownReason};
use program::instruction_utils::InstructionUtils;
use solana_account::AccountMode;
use solana_transaction_error::TransactionError;
use thiserror::Error;
use tokio::{sync::broadcast, time::MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

const UNDELEGATION_REQUEST_MAX_ATTEMPTS: usize = 3;
const UNDELEGATION_REQUEST_RETRY_BASE_DELAY: Duration = Duration::from_millis(100);

#[derive(Debug, Error)]
enum RequestError {
    #[error("failed to verify requested undelegation account: {0}")]
    Verify(#[source] ChainlinkError),
    #[error("failed to materialize requested undelegation account: {0}")]
    Materialize(#[source] ChainlinkError),
    #[error("failed to verify materialized undelegation account: {0}")]
    VerifyMaterialized(#[source] ChainlinkError),
    #[error("failed to compose undelegation transaction: {0}")]
    Compose(#[source] EngineError),
    #[error("failed to submit undelegation transaction: {0}")]
    Submit(#[source] EngineError),
    #[error("failed to schedule request: {0}")]
    Schedule(#[source] TransactionError),
}

pub struct UndelegationRequestService {
    chainlink: Arc<ProdChainlink>,
    engine: Engine,
    undelegation_request_poll_interval: Duration,
}

impl UndelegationRequestService {
    pub fn new(
        chainlink: Arc<ProdChainlink>,
        engine: Engine,
        undelegation_request_poll_interval: Duration,
    ) -> Self {
        Self {
            chainlink,
            engine,
            undelegation_request_poll_interval,
        }
    }

    pub async fn run(self, shutdown: ShutdownHandle) -> ShutdownReason {
        let stop = shutdown.child();
        let mut updates = self.chainlink.subscribe_undelegation_requests();
        let poll_interval = self.undelegation_request_poll_interval;
        let poll_state = if poll_interval.is_zero() {
            debug!("DLP undelegation request polling is disabled by configuration");
            None
        } else {
            let mut interval = tokio::time::interval(poll_interval);
            interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
            Some((interval, self.chainlink.clone()))
        };
        let mut polled = pin!(
            stream::unfold(poll_state, |state| async {
                let (mut interval, chainlink) = state?;
                interval.tick().await;
                let requests = chainlink
                    .fetch_undelegation_requests()
                    .await
                    .inspect_err(|err| {
                        error!(error = ?err, "Failed to scan DLP undelegation requests");
                    })
                    .unwrap_or_default();
                Some((stream::iter(requests), Some((interval, chainlink))))
            })
            .flatten()
            .fuse()
        );

        // One scheduler owns check-through-submit for both request sources.
        loop {
            let request = tokio::select! {
                _ = stop.cancelled() => return ShutdownReason::Signalled,
                Some(request) = polled.next() => request,
                updated = updates.recv() => match updated {
                    Ok(request) => request,
                    Err(broadcast::error::RecvError::Lagged(skipped_count)) => {
                        error!(
                            skipped_count,
                            skip_reason = "broadcast_receiver_lagged",
                            "Lagged behind undelegation request updates"
                        );
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        error!("Undelegation request subscription closed");
                        return ShutdownReason::Unexpected;
                    }
                }
            };
            if stop.is_cancelled() {
                return ShutdownReason::Signalled;
            }
            self.process_with_retries(&request, &stop).await;
        }
    }

    async fn process_with_retries(
        &self,
        request: &ObservedUndelegationRequest,
        stop: &CancellationToken,
    ) {
        let mut delay = UNDELEGATION_REQUEST_RETRY_BASE_DELAY;
        for attempt in 1..=UNDELEGATION_REQUEST_MAX_ATTEMPTS {
            let Err(err) = self.process(request).await else {
                return;
            };
            if attempt == UNDELEGATION_REQUEST_MAX_ATTEMPTS {
                error!(
                    request_pda = %request.request_pda,
                    delegated_account = %request.delegated_account,
                    attempt,
                    error = %err,
                    "Failed to process observed undelegation request"
                );
                return;
            }
            warn!(
                request_pda = %request.request_pda,
                delegated_account = %request.delegated_account,
                attempt,
                max_attempts = UNDELEGATION_REQUEST_MAX_ATTEMPTS,
                retry_delay_ms = delay.as_millis(),
                error = %err,
                "Retrying observed undelegation request after transient failure"
            );
            tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            delay *= 2;
        }
    }

    async fn process(&self, request: &ObservedUndelegationRequest) -> Result<(), RequestError> {
        let Some(mut status) = self
            .chainlink
            .undelegation_status(request)
            .await
            .map_err(RequestError::Verify)?
        else {
            return Ok(());
        };
        let account = request.delegated_account;
        let materialize = status.delegated_on_base && status.mode_on_er.is_none();
        if materialize {
            self.chainlink
                .ensure_accounts(&[account], AccountFetchEntrypoint::RpcGetAccount)
                .await
                .map_err(RequestError::Materialize)?;

            let Some(verified) = self
                .chainlink
                .undelegation_status(request)
                .await
                .map_err(RequestError::VerifyMaterialized)?
            else {
                return Ok(());
            };
            status = verified;
        }

        let skip_reason = match (status.delegated_on_base, status.mode_on_er) {
            (_, Some(AccountMode::Undelegating)) => return Ok(()),
            (false, _) => Some("not_delegated_on_base"),
            (true, Some(AccountMode::Delegated)) => None,
            (true, None) => Some("delegated_on_base_missing_on_er"),
            // Do not warn on every scan of the same expired, unready request.
            (true, Some(_)) if status.expired => return Ok(()),
            (true, Some(_)) => Some("delegated_on_base_not_delegated_on_er"),
        };
        if let Some(skip_reason) = skip_reason {
            warn!(
                request_pda = %request.request_pda,
                delegated_account = %account,
                delegated_on_base = status.delegated_on_base,
                account_on_er = ?status.mode_on_er,
                skip_reason,
                "Skipping observed undelegation request because delegated account is not ready"
            );
            return Ok(());
        }

        if materialize {
            warn!(
                request_pda = %request.request_pda,
                delegated_account = %account,
                expired = status.expired,
                "Recovered missing ER delegation"
            );
        }

        // A ready request can still complete normally after expiry, preserving ER state.
        if let Err(err) = self.chainlink.undelegation_requested(account).await {
            error!(
                request_pda = %request.request_pda,
                delegated_account = %account,
                error = ?err,
                "Failed to start undelegation tracking"
            );
        }

        let ix = InstructionUtils::validator_schedule_commit_and_undelegate_instruction(
            &self.engine.authority(),
            vec![account],
        );
        self.engine
            .transaction(&[ix])
            .map_err(RequestError::Compose)?
            .execute()
            .await
            .map_err(RequestError::Submit)?
            .map_err(RequestError::Schedule)?;

        debug!(
            request_pda = %request.request_pda,
            delegated_account = %account,
            expired = status.expired,
            "Scheduled undelegation request"
        );
        Ok(())
    }
}
