use aml::RiskError;
use solana_program::program_error::ProgramError;
use solana_pubkey::Pubkey;
use thiserror::Error;

use crate::{cloner::errors::ClonerError, remote_account_provider::RemoteAccountProviderError};

pub type ChainlinkResult<T> = Result<T, ChainlinkError>;

#[derive(Debug, Error)]
pub enum ChainlinkError {
    #[error("Remote account provider error: {0}")]
    RemoteAccountProviderError(#[from] RemoteAccountProviderError),
    #[error("JoinError: {0}")]
    JoinError(#[from] tokio::task::JoinError),

    #[error(transparent)]
    Keeper(#[from] keeper::error::KeeperError),

    #[error("Engine clone operation failed: {0}")]
    ClonerError(#[source] Box<ClonerError>),

    #[error("Timed out ensuring accounts after {0}s")]
    EnsureAccountsTimeout(u64),

    #[error("Delegation record could not be decoded: {0} ({1:?})")]
    InvalidDelegationRecord(Pubkey, ProgramError),

    #[error(
        "Delegation commit ID {1} for metadata account {0} exceeds the supported sequence range"
    )]
    InvalidDelegationCommitSequence(Pubkey, u64),

    #[error("Delegation actions could not be decoded: {0} ({1})")]
    InvalidDelegationActions(Pubkey, String),

    #[error("Token account could not be decoded while cloning: {0} ({1})")]
    InvalidTokenAccount(Pubkey, String),

    #[error("Failed to resolve one or more accounts {0} when getting delegation records")]
    DelegatedAccountResolutionsFailed(String),

    #[error("Failed to find account that was just resolved {0}")]
    ResolvedAccountCouldNoLongerBeFound(Pubkey),

    #[error("Failed to subscribe to account {0}: {1:?}")]
    FailedToSubscribeToAccount(Pubkey, Box<RemoteAccountProviderError>),

    #[error("Failed to resolve program data account {0} for program {1}")]
    FailedToResolveProgramDataAccount(Pubkey, Pubkey),

    #[error("Failed to resolve/deserialize one or more accounts {0} when getting programs")]
    ProgramAccountResolutionsFailed(String),

    #[error("Unexpected number of accounts returned when fetching account with companion: {0}")]
    UnexpectedAccountCount(String),

    #[error("Missing accounts required by delegation actions: {0:?}")]
    MissingDelegationActionAccounts(Vec<Pubkey>),

    #[error("ATA delegation records are not yet available for: {0:?}")]
    MissingAtaDelegationRecords(Vec<Pubkey>),

    #[error("ATA projection cancelled")]
    AtaProjectionCancelled,

    #[error("Post-delegation dependency depth exceeded for {0}")]
    ActionDependencyDepthExceeded(Pubkey),

    #[error("Failed to perform risk check: {0}")]
    RiskCheckFailed(#[from] RiskError),
}

impl ChainlinkError {
    pub fn is_retryable_session_error(&self) -> bool {
        matches!(
            self,
            Self::RemoteAccountProviderError(
                RemoteAccountProviderError::AccountResolutionsFailed(_)
                    | RemoteAccountProviderError::ConnectionDisrupted
                    | RemoteAccountProviderError::SlotsDidNotMatch(..)
                    | RemoteAccountProviderError::MatchingSlotsNotSatisfyingMinContextSlot(..)
            ) | Self::EnsureAccountsTimeout(_)
                | Self::DelegatedAccountResolutionsFailed(_)
                | Self::UnexpectedAccountCount(_)
        )
    }
}

impl From<ClonerError> for ChainlinkError {
    fn from(error: ClonerError) -> Self {
        Self::ClonerError(Box::new(error))
    }
}
