use std::{future::Future, ops::ControlFlow, time::Duration};

use metrics::metrics::settlement::SendRetry;
use solana_rpc_client_api::{
    client_error::ErrorKind, custom_error::JSON_RPC_SERVER_ERROR_NODE_UNHEALTHY, request::RpcError,
};
use solana_signature::Signature;
use solana_transaction_error::TransactionError;
use tokio::time::{Instant, sleep};
use tracing::{error, trace};

use crate::{MagicBlockRpcClientError, MagicBlockSendTransactionOutcome};

pub trait SendErrorMapper<E> {
    type ExecutionError;
    fn map(&self, error: E) -> Self::ExecutionError;
    fn decide_flow(&self, mapped_error: &Self::ExecutionError) -> ControlFlow<(), Duration>;

    /// Called after backoff, immediately before another send is attempted.
    fn on_retry(&self, _error: &Self::ExecutionError) {}
}

/// Sends a Solana transaction repeatedly until it succeeds, a stop condition is met,
/// or an unrecoverable error occurs.
///
/// This function encapsulates retry logic for sending a transaction asynchronously.
/// It retries according to the retry strategy defined by the [`SendErrorMapper`] and
/// the user-provided `stop_predicate` predicate.
///
/// # Type Parameters
///
/// - `Map`: A type implementing [`SendErrorMapper`] that maps lower-level send errors
///   (`SendErr`) to higher-level execution errors (`ExecErr`), and determines whether
///   to retry or stop based on the mapped error.
/// - `Stop`: A predicate function used to determine when to give up retrying.
/// - `SendError`: The error type returned by the Solana RPC client or a similar transport layer.
/// - `ExecErr`: The unified execution error type returned to the caller with mapped errors
pub async fn send_transaction_with_retries<F, Fut, Map, SendErr, ExecErr>(
    make_send_fut: F,
    send_error_mapper: Map,
    stop_predicate: impl Fn(usize, Duration) -> bool,
) -> Result<Signature, ExecErr>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<MagicBlockSendTransactionOutcome, SendErr>>,
    Map: SendErrorMapper<SendErr, ExecutionError = ExecErr>,
    SendErr: From<MagicBlockRpcClientError>,
{
    let start = Instant::now();
    let mut i = 0;

    loop {
        i += 1;

        let result = make_send_fut().await;
        let err = match result {
            Ok(outcome) => match outcome.into_result() {
                Ok(signature) => return Ok(signature),
                Err(rpc_err) => SendErr::from(rpc_err),
            },
            Err(err) => err,
        };
        let mapped_error = send_error_mapper.map(err);
        let sleep_duration = match send_error_mapper.decide_flow(&mapped_error) {
            ControlFlow::Continue(value) => value,
            ControlFlow::Break(()) => return Err(mapped_error),
        };

        if stop_predicate(i, start.elapsed()) {
            return Err(mapped_error);
        }

        sleep(sleep_duration).await;
        send_error_mapper.on_retry(&mapped_error);
    }
}

pub async fn get_with_retries<F, Fut, R, Map, RpcError, MappedError>(
    make_get_fut: F,
    error_mapper: Map,
    stop_predicate: impl Fn(usize, Duration) -> bool,
) -> Result<R, MappedError>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<R, RpcError>>,
    Map: SendErrorMapper<RpcError, ExecutionError = MappedError>,
{
    let start = Instant::now();
    let mut i = 0;

    loop {
        i += 1;

        let result = make_get_fut().await;
        let err = match result {
            Ok(value) => return Ok(value),
            Err(err) => err,
        };
        let mapped_error = error_mapper.map(err);
        let sleep_duration = match error_mapper.decide_flow(&mapped_error) {
            ControlFlow::Continue(value) => value,
            ControlFlow::Break(()) => return Err(mapped_error),
        };

        if stop_predicate(i, start.elapsed()) {
            return Err(mapped_error);
        }

        sleep(sleep_duration).await
    }
}

/// Maps Solana `TransactionError`s into a domain-specific execution error.
pub trait TransactionErrorMapper {
    type ExecutionError;

    /// Attempt to map a `TransactionError` into `Self::ExecutionError`.
    ///
    /// * `error` — The raw `TransactionError` produced by Solana.
    /// * `signature` — tx signature
    ///
    /// Return `Ok(mapped)` if you recognize and handle the error.
    /// Return `Err(original_error)` to indicate "not handled" so the caller can fall back.
    fn try_map(
        &self,
        error: TransactionError,
        signature: Option<Signature>,
    ) -> Result<Self::ExecutionError, TransactionError>;
}

/// Convert a `MagicBlockRpcClientError` into the caller’s execution error type using
/// a user-provided [`TransactionErrorMapper`], with safe fallbacks.
pub fn map_magicblock_client_error<TxMap, ExecErr>(
    transaction_error_mapper: &TxMap,
    error: MagicBlockRpcClientError,
) -> ExecErr
where
    TxMap: TransactionErrorMapper<ExecutionError = ExecErr>,
    ExecErr: From<MagicBlockRpcClientError>,
{
    match error {
        MagicBlockRpcClientError::SentTransactionError(transaction_err, signature) => {
            match transaction_error_mapper.try_map(transaction_err, Some(signature)) {
                Ok(mapped_err) => mapped_err,
                Err(original) => {
                    MagicBlockRpcClientError::SentTransactionError(original, signature).into()
                }
            }
        }
        MagicBlockRpcClientError::RpcClientError(err) => {
            match try_map_client_error(transaction_error_mapper, *err) {
                Ok(mapped_err) => mapped_err,
                Err(original) => MagicBlockRpcClientError::RpcClientError(original).into(),
            }
        }
        MagicBlockRpcClientError::SendTransaction(err) => {
            match try_map_client_error(transaction_error_mapper, *err) {
                Ok(mapped_err) => mapped_err,
                Err(original) => MagicBlockRpcClientError::SendTransaction(original).into(),
            }
        }
        err @ (MagicBlockRpcClientError::GetSlot(_)
        | MagicBlockRpcClientError::LookupTableDeserialize(_)) => {
            error!(error = ?err, "Unexpected error during send transaction");
            err.into()
        }
        err @ (MagicBlockRpcClientError::GetLatestBlockhash(_)
        | MagicBlockRpcClientError::CannotGetTransactionSignatureStatus(..)
        | MagicBlockRpcClientError::CannotConfirmTransactionSignatureStatus(..)) => err.into(),
    }
}

pub fn try_map_client_error<TxMap, ExecErr>(
    transaction_error_mapper: &TxMap,
    err: solana_rpc_client_api::client_error::Error,
) -> Result<ExecErr, Box<solana_rpc_client_api::client_error::Error>>
where
    TxMap: TransactionErrorMapper<ExecutionError = ExecErr>,
{
    match *err.kind {
        ErrorKind::TransactionError(transaction_err) => transaction_error_mapper
            .try_map(transaction_err, None)
            .map_err(|transaction_err| {
                Box::new(solana_rpc_client_api::client_error::Error {
                    request: err.request,
                    kind: Box::new(ErrorKind::TransactionError(transaction_err)),
                })
            }),
        err_kind @ (ErrorKind::Reqwest(_)
        | ErrorKind::Middleware(_)
        | ErrorKind::RpcError(_)
        | ErrorKind::SerdeJson(_)
        | ErrorKind::SigningError(_)
        | ErrorKind::Custom(_)
        | ErrorKind::Io(_)) => Err(Box::new(solana_rpc_client_api::client_error::Error {
            request: err.request,
            kind: Box::new(err_kind),
        })),
    }
}

pub fn decide_rpc_error_flow(error: &MagicBlockRpcClientError) -> ControlFlow<(), Duration> {
    match error {
        MagicBlockRpcClientError::RpcClientError(err)
        | MagicBlockRpcClientError::SendTransaction(err) => decide_rpc_native_flow(err),
        MagicBlockRpcClientError::GetSlot(_)
        | MagicBlockRpcClientError::LookupTableDeserialize(_)
        | MagicBlockRpcClientError::SentTransactionError(_, _) => {
            // This wasn't mapped to any user defined error - break
            // Unexpected error - break
            ControlFlow::Break(())
        }
        MagicBlockRpcClientError::CannotGetTransactionSignatureStatus(..)
        | MagicBlockRpcClientError::CannotConfirmTransactionSignatureStatus(..) => {
            // The transaction was submitted. Retrying would re-sign and send
            // it again with a fresh blockhash.
            ControlFlow::Break(())
        }
        MagicBlockRpcClientError::GetLatestBlockhash(err) => {
            trace!(error = ?err, "Failed to get latest blockhash during sending tx");
            ControlFlow::Continue(Duration::from_millis(100))
        }
    }
}

pub fn decide_rpc_native_flow(
    err: &solana_rpc_client_api::client_error::Error,
) -> ControlFlow<(), Duration> {
    if let ErrorKind::Reqwest(error) = &*err.kind {
        trace!(?error, "HTTP error during sending transaction");
    }
    match native_send_retry(err) {
        Some(SendRetry::ServerError) => ControlFlow::Continue(Duration::from_millis(100)),
        Some(_) => ControlFlow::Continue(Duration::from_millis(500)),
        None => ControlFlow::Break(()),
    }
}

pub fn native_send_retry(err: &solana_rpc_client_api::client_error::Error) -> Option<SendRetry> {
    match &*err.kind {
        ErrorKind::Io(_) => Some(SendRetry::Transport),
        ErrorKind::Reqwest(err) => reqwest_retry(err.status().map(|status| status.as_u16())),
        ErrorKind::RpcError(RpcError::RpcResponseError {
            code: JSON_RPC_SERVER_ERROR_NODE_UNHEALTHY,
            ..
        }) => Some(SendRetry::UnhealthyRpc),
        _ => None,
    }
}

fn reqwest_retry(status: Option<u16>) -> Option<SendRetry> {
    match status {
        None | Some(408 | 425) => Some(SendRetry::Transport),
        Some(500..=599) => Some(SendRetry::ServerError),
        Some(429) => Some(SendRetry::RateLimited),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reqwest_transport_and_transient_statuses_retried() {
        assert!(reqwest_retry(None).is_some());
        assert!(reqwest_retry(Some(500)).is_some());
        assert!(reqwest_retry(Some(503)).is_some());
        assert!(reqwest_retry(Some(408)).is_some());
        assert!(reqwest_retry(Some(425)).is_some());
        assert!(reqwest_retry(Some(429)).is_some());
    }

    #[test]
    fn test_reqwest_client_errors_not_retried() {
        assert!(reqwest_retry(Some(400)).is_none());
        assert!(reqwest_retry(Some(403)).is_none());
        assert!(reqwest_retry(Some(404)).is_none());
    }

    #[test]
    fn test_node_unhealthy_rpc_error_retried() {
        let err = solana_rpc_client_api::client_error::Error {
            request: None,
            kind: Box::new(ErrorKind::RpcError(RpcError::RpcResponseError {
                code: JSON_RPC_SERVER_ERROR_NODE_UNHEALTHY,
                message: "Node is behind".to_string(),
                data: solana_rpc_client_api::request::RpcResponseErrorData::Empty,
            })),
        };
        assert!(decide_rpc_native_flow(&err).is_continue());
        assert!(MagicBlockRpcClientError::from(err).is_transient());
    }

    #[test]
    fn test_other_rpc_errors_not_retried() {
        let err = solana_rpc_client_api::client_error::Error {
            request: None,
            kind: Box::new(ErrorKind::RpcError(RpcError::RpcResponseError {
                code: -32602,
                message: "invalid params".to_string(),
                data: solana_rpc_client_api::request::RpcResponseErrorData::Empty,
            })),
        };
        assert!(decide_rpc_native_flow(&err).is_break());
        assert!(!MagicBlockRpcClientError::from(err).is_transient());
    }
}
