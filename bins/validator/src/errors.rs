use std::io;

use aperture::ApertureError;
use chainlink::errors::ChainlinkError;
use engine::EngineError;
use replicator::ReplicationError;
use runtime::Error as RuntimeError;
use solana_transaction_error::TransactionError;
use task_scheduler::TaskSchedulerError;
use thiserror::Error;

pub(crate) type ApiResult<T> = Result<T, ApiError>;

#[derive(Debug, Error)]
pub(crate) enum ApiError {
    #[error("IO error: {0}")]
    IoError(#[from] io::Error),

    #[error("Aperture service error: {0}")]
    Aperture(#[from] ApertureError),

    #[error("Engine error: {0}")]
    Engine(#[from] EngineError),

    #[error("Replication error: {0}")]
    Replication(#[from] ReplicationError),

    #[error("Runtime image error: {0}")]
    Runtime(#[from] RuntimeError),

    #[error("Chainlink error: {0}")]
    ChainlinkError(Box<ChainlinkError>),

    #[error("Failed to sync rent sysvar from base chain: {0}")]
    FailedToSyncBaseChainRent(String),

    #[error("Failed to start metrics service: {0}")]
    FailedToStartMetricsService(io::Error),

    #[error("TaskSchedulerServiceError")]
    TaskSchedulerServiceError(Box<TaskSchedulerError>),

    #[error("Failed to sanitize transaction: {0}")]
    FailedToSanitizeTransaction(#[from] TransactionError),
}

impl From<ChainlinkError> for ApiError {
    fn from(e: ChainlinkError) -> Self {
        Self::ChainlinkError(Box::new(e))
    }
}

impl From<TaskSchedulerError> for ApiError {
    fn from(e: TaskSchedulerError) -> Self {
        Self::TaskSchedulerServiceError(Box::new(e))
    }
}
