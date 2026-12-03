use mbv_core::traits::ActionError;
use metrics::metrics;
use rpc_client::{
    MagicBlockRpcClientError,
    utils::{TransactionErrorMapper, decide_rpc_native_flow},
};
use solana_instruction::error::InstructionError;
use solana_signature::Signature;
use solana_transaction_error::TransactionError;
use tracing::error;

use crate::{
    execution::error::InternalError,
    shared::tasks::{Task, task_strategist::TransactionStrategy},
};

/// Errors from a settlement transaction on the base layer.
#[derive(thiserror::Error, Debug)]
pub enum TransactionExecutionError {
    #[error("User supplied actions are ill-formed: {0}. {1:?}")]
    ActionsError(#[source] TransactionError, Option<Signature>),
    #[error("Invalid undelegation: {0}. {1:?}")]
    UndelegationError(#[source] TransactionError, Option<Signature>),
    #[error("Accounts committed with an invalid Commit id: {0}. {1:?}")]
    CommitIDError(#[source] TransactionError, Option<Signature>),
    #[error("Max instruction trace length exceeded: {0}. {1:?}")]
    CpiLimitError(#[source] TransactionError, Option<Signature>),
    #[error("Loaded accounts data size exceeded: {0}. {1:?}")]
    LoadedAccountsDataSizeExceeded(#[source] TransactionError, Option<Signature>),
    #[error("Insufficient funds for rent: {0}. {1:?}")]
    InsufficientFundsForRent(#[source] TransactionError, Option<Signature>),
    #[error("Unfinalized account error: {0}, {1:?}")]
    UnfinalizedAccountError(#[source] TransactionError, Option<Signature>),
    #[error("Transaction too large to send over the wire: {0}")]
    TransactionTooLargeError(#[source] InternalError),
    #[error("InternalError: {0}")]
    InternalError(#[from] InternalError),
}

impl From<MagicBlockRpcClientError> for TransactionExecutionError {
    fn from(value: MagicBlockRpcClientError) -> Self {
        Self::InternalError(InternalError::from(value))
    }
}

impl TransactionExecutionError {
    pub(in crate::execution) fn landed(
        err: TransactionError,
        signature: Signature,
        sent: Option<&TransactionStrategy>,
    ) -> Self {
        let (tasks, offset) = sent.map_or((&[][..], 0), |s| {
            (s.tasks.as_slice(), s.task_instruction_offset())
        });
        Self::try_from_transaction_error(err, Some(signature), tasks, offset).unwrap_or_else(
            |err| MagicBlockRpcClientError::SentTransactionError(err, signature).into(),
        )
    }

    /// Domain errors and reported on-chain failures have a definitive outcome.
    /// A transport error alone does not establish whether the transaction landed.
    pub fn is_rejected(&self) -> bool {
        match self {
            Self::InternalError(InternalError::MagicBlockRpcClientError(err)) => {
                matches!(
                    err.as_ref(),
                    MagicBlockRpcClientError::SentTransactionError(..)
                )
            }
            Self::InternalError(_) => false,
            _ => true,
        }
    }

    /// On-chain domain errors are deterministic (and already have dedicated
    /// recovery paths); only internal transport failures are transient.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::InternalError(err) => err.is_transient(),
            _ => false,
        }
    }

    pub fn is_unconfirmed(&self) -> bool {
        let Self::InternalError(InternalError::MagicBlockRpcClientError(err)) = self else {
            return false;
        };
        match err.as_ref() {
            MagicBlockRpcClientError::CannotGetTransactionSignatureStatus(..)
            | MagicBlockRpcClientError::CannotConfirmTransactionSignatureStatus(..) => true,
            MagicBlockRpcClientError::SendTransaction(err) => {
                decide_rpc_native_flow(err).is_continue()
            }
            _ => false,
        }
    }

    pub fn is_recoverable_by_splitting(&self) -> bool {
        matches!(
            self,
            Self::CpiLimitError(_, _)
                | Self::LoadedAccountsDataSizeExceeded(_, _)
                | Self::TransactionTooLargeError(_)
                | Self::UndelegationError(_, _)
        )
    }

    pub fn task_index(&self, task_instruction_offset: u8) -> Option<u8> {
        match self {
            Self::CommitIDError(TransactionError::InstructionError(index, _), _)
            | Self::ActionsError(TransactionError::InstructionError(index, _), _)
            | Self::UndelegationError(TransactionError::InstructionError(index, _), _)
            | Self::UnfinalizedAccountError(TransactionError::InstructionError(index, _), _)
            | Self::CpiLimitError(TransactionError::InstructionError(index, _), _) => {
                index.checked_sub(task_instruction_offset)
            }
            _ => None,
        }
    }

    pub fn signature(&self) -> Option<Signature> {
        match self {
            Self::InternalError(err) => err.signature(),
            Self::TransactionTooLargeError(err) => err.signature(),
            Self::CommitIDError(_, signature)
            | Self::ActionsError(_, signature)
            | Self::UndelegationError(_, signature)
            | Self::UnfinalizedAccountError(_, signature)
            | Self::CpiLimitError(_, signature)
            | Self::LoadedAccountsDataSizeExceeded(_, signature)
            | Self::InsufficientFundsForRent(_, signature) => *signature,
        }
    }

    /// Convert [`TransactionError`] into known errors that can be handled
    /// Otherwise return original [`TransactionError`]
    /// [`TransactionExecutionError`]
    pub fn try_from_transaction_error(
        err: TransactionError,
        signature: Option<Signature>,
        tasks: &[Task],
        task_instruction_offset: u8,
    ) -> Result<Self, TransactionError> {
        // Commit Nonce order error
        const NONCE_OUT_OF_ORDER: u32 =
            delegation_program_api::error::DlpError::NonceOutOfOrder as u32;
        // Errors when commit state already exists
        const COMMIT_STATE_INVALID_ACCOUNT_OWNER: u32 =
            delegation_program_api::error::DlpError::CommitStateInvalidAccountOwner as u32;
        const COMMIT_STATE_ALREADY_INITIALIZED: u32 =
            delegation_program_api::error::DlpError::CommitStateAlreadyInitialized as u32;
        const COMMIT_RECORD_INVALID_ACCOUNT_OWNER: u32 =
            delegation_program_api::error::DlpError::CommitRecordInvalidAccountOwner as u32;
        const COMMIT_RECORD_ALREADY_INITIALIZED: u32 =
            delegation_program_api::error::DlpError::CommitRecordAlreadyInitialized as u32;

        match err {
            // Some tx may use too much CPIs and we can handle it in certain cases
            transaction_err @ TransactionError::InstructionError(
                _,
                InstructionError::MaxInstructionTraceLengthExceeded,
            ) => Ok(TransactionExecutionError::CpiLimitError(
                transaction_err,
                signature,
            )),
            err @ TransactionError::MaxLoadedAccountsDataSizeExceeded => Ok(
                TransactionExecutionError::LoadedAccountsDataSizeExceeded(err, signature),
            ),
            err @ TransactionError::InsufficientFundsForRent { .. } => Ok(
                TransactionExecutionError::InsufficientFundsForRent(err, signature),
            ),
            // Map per-task InstructionError into CommitID / Actions / Undelegation errors when possible
            TransactionError::InstructionError(index, instruction_err) => {
                let tx_err_helper = |instruction_err| -> TransactionError {
                    TransactionError::InstructionError(index, instruction_err)
                };
                let Some(action_index) = index.checked_sub(task_instruction_offset) else {
                    return Err(tx_err_helper(instruction_err));
                };

                let Some(task) = tasks.get(action_index as usize) else {
                    return Err(tx_err_helper(instruction_err));
                };

                match (task, instruction_err) {
                    (Task::CommitFinalize(_), instruction_err) => match instruction_err {
                        InstructionError::Custom(NONCE_OUT_OF_ORDER) => {
                            Ok(TransactionExecutionError::CommitIDError(
                                tx_err_helper(InstructionError::Custom(NONCE_OUT_OF_ORDER)),
                                signature,
                            ))
                        }
                        instruction_err @ (InstructionError::Custom(
                            COMMIT_STATE_INVALID_ACCOUNT_OWNER,
                        )
                        | InstructionError::Custom(
                            COMMIT_STATE_ALREADY_INITIALIZED,
                        )
                        | InstructionError::Custom(
                            COMMIT_RECORD_INVALID_ACCOUNT_OWNER,
                        )
                        | InstructionError::Custom(
                            COMMIT_RECORD_ALREADY_INITIALIZED,
                        )) => Ok(TransactionExecutionError::UnfinalizedAccountError(
                            tx_err_helper(instruction_err),
                            signature,
                        )),
                        err => Err(tx_err_helper(err)),
                    },
                    (Task::BaseAction(_), instruction_err) => {
                        Ok(TransactionExecutionError::ActionsError(
                            tx_err_helper(instruction_err),
                            signature,
                        ))
                    }
                    (Task::Undelegate(_), instruction_err) => {
                        Ok(TransactionExecutionError::UndelegationError(
                            tx_err_helper(instruction_err),
                            signature,
                        ))
                    }
                }
            }
            // This means transaction failed to other reasons that we don't handle - propagate
            err => {
                error!(error = ?err, "Message execution failed");
                Err(err)
            }
        }
    }
}

impl metrics::LabelValue for TransactionExecutionError {
    fn value(&self) -> &str {
        match self {
            Self::ActionsError(_, _) => "actions_failed",
            Self::CpiLimitError(_, _) => "cpi_limit_failed",
            Self::LoadedAccountsDataSizeExceeded(_, _) => "loaded_accounts_data_limit_exceeded",
            Self::InsufficientFundsForRent(_, _) => "insufficient_funds_for_rent",
            Self::CommitIDError(_, _) => "commit_nonce_failed",
            Self::UndelegationError(_, _) => "undelegation_failed",
            Self::UnfinalizedAccountError(_, _) => "unfinalized_account_failed",
            Self::TransactionTooLargeError(_) => "transaction_too_large",
            _ => "failed",
        }
    }
}

pub(crate) struct IntentTransactionErrorMapper<'a> {
    pub tasks: &'a [Task],
    pub task_instruction_offset: u8,
}

impl TransactionErrorMapper for IntentTransactionErrorMapper<'_> {
    type ExecutionError = TransactionExecutionError;
    fn try_map(
        &self,
        error: TransactionError,
        signature: Option<Signature>,
    ) -> Result<Self::ExecutionError, TransactionError> {
        TransactionExecutionError::try_from_transaction_error(
            error,
            signature,
            self.tasks,
            self.task_instruction_offset,
        )
    }
}

impl From<&TransactionExecutionError> for ActionError {
    fn from(value: &TransactionExecutionError) -> Self {
        if let TransactionExecutionError::ActionsError(err, signature) = value {
            Self::ActionsError(err.clone(), *signature)
        } else {
            Self::IntentFailedError(value.to_string())
        }
    }
}
