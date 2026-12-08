use std::{error::Error, fmt::Display};

use hyper::StatusCode;
use serde::Serialize;
use solana_transaction_error::TransactionError;

pub(crate) const BLOCK_CLEANED_UP: i16 = -32001;
pub(crate) const TRANSACTION_SIMULATION: i16 = -32002;
pub(crate) const TRANSACTION_VERIFICATION: i16 = -32003;
pub(crate) const BLOCK_NOT_FOUND: i16 = -32009;
pub(crate) const SUBSCRIPTION_LIMIT_REACHED: i16 = -32050;
pub(crate) const INVALID_REQUEST: i16 = -32600;
pub(crate) const METHOD_NOT_FOUND: i16 = -32601;
pub(crate) const INVALID_PARAMS: i16 = -32602;
pub(crate) const INTERNAL_ERROR: i16 = -32603;
pub(crate) const PARSE_ERROR: i16 = -32700;

#[derive(thiserror::Error, Debug)]
pub enum ApertureError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Keeper(#[from] keeper::error::KeeperError),
}

#[derive(Serialize, Debug, thiserror::Error)]
#[error("Code: {code}. Message: {message}")]
pub(crate) struct RpcError {
    code: i16,
    message: String,
    // HTTP status to use when rendering this error. Defaults to 200 (the
    // JSON-RPC convention). Set to 503 for transient unavailability so that
    // upstream retry-aware proxies can absorb the failure instead of
    // forwarding a JSON-RPC error body to the client.
    #[serde(skip)]
    http_status: StatusCode,
}

impl From<hyper::Error> for RpcError {
    fn from(value: hyper::Error) -> Self {
        Self::invalid_request(value)
    }
}

impl From<TransactionError> for RpcError {
    fn from(value: TransactionError) -> Self {
        Self {
            http_status: scheduler_status(&value),
            ..Self::transaction_verification(value)
        }
    }
}

impl From<engine::EngineError> for RpcError {
    fn from(value: engine::EngineError) -> Self {
        use engine::EngineError::*;
        match value {
            // Failures attributable to the submitted transaction itself.
            SignatureVerification | Sanitization(_) | Signature(_) | TransactionExecution(_) => {
                Self::transaction_verification(value)
            }
            // Transient shutdown: surface as HTTP 503 so retry-aware proxies
            // can absorb the brief validator restart gap.
            ServiceUnavailable(_) => Self {
                http_status: StatusCode::SERVICE_UNAVAILABLE,
                ..Self::internal(value)
            },
            _ => Self::internal(value),
        }
    }
}

impl RpcError {
    pub(crate) fn http_status(&self) -> StatusCode {
        self.http_status
    }

    pub(crate) fn invalid_params<E: Display>(error: E) -> Self {
        Self::new(INVALID_PARAMS, format!("invalid request params: {error}"))
    }

    pub(crate) fn transaction_simulation_from_scheduler(error: TransactionError) -> Self {
        Self {
            http_status: scheduler_status(&error),
            ..Self::custom(error, TRANSACTION_SIMULATION)
        }
    }

    pub(crate) fn transaction_verification<E: Display>(error: E) -> Self {
        Self::new(
            TRANSACTION_VERIFICATION,
            format!("transaction verification error: {error}"),
        )
    }

    pub(crate) fn invalid_request<E: Display>(error: E) -> Self {
        Self::new(INVALID_REQUEST, format!("invalid request: {error}"))
    }

    pub(crate) fn method_not_found() -> Self {
        Self::new(METHOD_NOT_FOUND, "Method not found".to_owned())
    }

    pub(crate) fn parse_error<E: Error>(error: E) -> Self {
        Self::new(PARSE_ERROR, format!("error parsing request body: {error}"))
    }

    pub(crate) fn internal<E: Display>(error: E) -> Self {
        Self::new(INTERNAL_ERROR, format!("internal server error: {error}"))
    }

    pub(crate) fn custom<E: Display>(error: E, code: i16) -> Self {
        Self::new(code, error.to_string())
    }

    fn new(code: i16, message: String) -> Self {
        Self {
            code,
            message,
            http_status: StatusCode::OK,
        }
    }
}

/// A closed scheduler is retryable for both submission and simulation.
fn scheduler_status(error: &TransactionError) -> StatusCode {
    if matches!(error, TransactionError::ClusterMaintenance) {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    }
}
