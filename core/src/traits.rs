use std::{fmt, future::Future, pin::Pin};

use magic_program_api::outbox::CallbackBatch;
use serde::{Deserialize, Serialize};
use solana_signature::Signature;
use solana_transaction_error::TransactionError;
use wincode::{SchemaRead, SchemaWrite};

use crate::intent::BaseActionCallback;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaRead, SchemaWrite)]
pub struct RecordedCallbacks {
    pub batch: CallbackBatch,
    pub callbacks: Vec<BaseActionCallback>,
}

pub type CallbackSubmission<'a> =
    Pin<Box<dyn Future<Output = Vec<Result<Signature, CallbackScheduleError>>> + Send + 'a>>;

pub trait ActionsCallbackScheduler: Send + Sync + 'static {
    fn submit<'a>(
        &'a self,
        intent_id: u64,
        callbacks: &'a [RecordedCallbacks],
        recovering: bool,
    ) -> CallbackSubmission<'a>;
}

#[derive(Debug)]
pub enum CallbackScheduleError {
    SerializationError(wincode::WriteError),
    SigningError(String),
    Submission(Signature, String),
}

impl fmt::Display for CallbackScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SerializationError(err) => {
                write!(f, "Callback serialization failed: {err}")
            }
            Self::Submission(signature, err) => {
                write!(f, "Callback {signature} submission failed: {err}")
            }
            Self::SigningError(msg) => {
                write!(f, "Callback signing failed: {msg}")
            }
        }
    }
}

impl std::error::Error for CallbackScheduleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SerializationError(err) => Some(err),
            Self::SigningError(_) | Self::Submission(..) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ActionError {
    TimeoutError,
    ActionsError(TransactionError, Option<Signature>),
    IntentFailedError(String),
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimeoutError => write!(f, "Actions expired"),
            Self::ActionsError(err, sig) => {
                write!(f, "User supplied actions are ill-formed: {err}. {sig:?}")
            }
            Self::IntentFailedError(msg) => {
                write!(f, "Intent execution failed: {msg}")
            }
        }
    }
}

impl std::error::Error for ActionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ActionsError(err, _) => Some(err),
            _ => None,
        }
    }
}

pub type ActionResult = Result<(), ActionError>;
