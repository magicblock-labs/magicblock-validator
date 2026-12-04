use std::{fmt, ops::Deref};

use magic_program_api::outbox::{
    ExecutionStage, PendingTransaction, StageTransitionError, TwoStageProgress,
};
use mbv_core::{intent::outbox::OUTBOX_INTENT_DISCRIMINATOR, traits::RecordedCallbacks};
use serde::{Deserialize, Serialize};
use solana_hash::Hash;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use wincode::{SchemaRead, SchemaWrite};

use crate::intent_bundles::magic_scheduled_base_intent::ScheduledIntentBundle;

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize, SchemaRead, SchemaWrite)]
pub struct OutboxRecovery {
    pub stage_actions: Option<Vec<u64>>,
    pub callbacks: Vec<RecordedCallbacks>,
    pub patched_errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaRead, SchemaWrite)]
pub struct OutboxIntentBundle {
    pub inner: ScheduledIntentBundle,
    status: OutboxIntentBundleStatus,
    recovery_commit_nonces: Vec<(Pubkey, u64)>,
    bump: u8,
    // Encoded after the original fields so existing padded PDAs remain readable.
    #[wincode(skip)]
    #[serde(default)]
    pub recovery: OutboxRecovery,
}

impl OutboxIntentBundle {
    pub fn accepted(intent_bundle: ScheduledIntentBundle, bump: u8) -> Self {
        Self {
            inner: intent_bundle,
            status: OutboxIntentBundleStatus::Accepted,
            recovery_commit_nonces: Vec::new(),
            bump,
            recovery: OutboxRecovery::default(),
        }
    }

    pub fn status(&self) -> &OutboxIntentBundleStatus {
        &self.status
    }

    pub fn bump(&self) -> u8 {
        self.bump
    }

    pub fn recovery_commit_nonces(&self) -> &[(Pubkey, u64)] {
        &self.recovery_commit_nonces
    }

    /// Whether execution has reached its last stage.
    pub fn is_final_stage(&self) -> bool {
        matches!(
            self.status,
            OutboxIntentBundleStatus::Executing(ExecutionStage::SingleStage(_))
                | OutboxIntentBundleStatus::Executing(ExecutionStage::TwoStage(
                    TwoStageProgress::Finalizing { .. }
                ))
        )
    }

    pub(crate) fn apply_stage_transition(
        &mut self,
        stage: ExecutionStage,
        recovery_commit_nonces: Vec<(Pubkey, u64)>,
    ) -> Result<(), OutboxStageTransitionError> {
        if !recovery_commit_nonces.is_empty() {
            self.recovery_commit_nonces = recovery_commit_nonces;
        }
        self.status.apply_stage_transition(stage)
    }

    #[cfg(not(feature = "dev-context-only-utils"))]
    pub(crate) fn try_to_bytes(&self) -> Result<Vec<u8>, wincode::WriteError> {
        self.try_to_bytes_impl()
    }

    #[cfg(feature = "dev-context-only-utils")]
    pub fn try_to_bytes(&self) -> Result<Vec<u8>, wincode::WriteError> {
        self.try_to_bytes_impl()
    }

    fn try_to_bytes_impl(&self) -> Result<Vec<u8>, wincode::WriteError> {
        const DISCRIMINATOR_LEN: usize = OUTBOX_INTENT_DISCRIMINATOR.len();

        // wincode serializes structs as field concatenation, so max body size
        // is inner size + worst-case status size (TwoStage::Finalizing with 2 sigs)
        // + the bump byte
        let max_body_size = (wincode::serialized_size(&self.inner)?
            + wincode::serialized_size(&OutboxIntentBundleStatus::max_size_variant())?
            + wincode::serialized_size(&vec![
                (Pubkey::default(), u64::default());
                self.inner.get_all_committed_pubkeys().len()
            ])?
            + wincode::serialized_size(&self.bump)?) as usize;

        // Old writers zero-filled any spare capacity. A nonzero version byte
        // immediately after the prefix distinguishes the recovery extension.
        let extension_size = if self.recovery == OutboxRecovery::default() {
            0
        } else {
            1 + wincode::serialized_size(&self.recovery)? as usize
        };
        let mut out = vec![0u8; DISCRIMINATOR_LEN + max_body_size + extension_size];
        out[..DISCRIMINATOR_LEN].copy_from_slice(&OUTBOX_INTENT_DISCRIMINATOR);
        let mut cursor = std::io::Cursor::new(&mut out[DISCRIMINATOR_LEN..]);
        wincode::serialize_into(&mut cursor, self)?;
        if extension_size != 0 {
            wincode::serialize_into(&mut cursor, &1u8)?;
            wincode::serialize_into(cursor, &self.recovery)?;
        }
        Ok(out)
    }

    pub fn try_from_bytes(data: &[u8]) -> Result<Self, wincode::ReadError> {
        let disc_len = OUTBOX_INTENT_DISCRIMINATOR.len();
        if data.len() < disc_len || data[..disc_len] != OUTBOX_INTENT_DISCRIMINATOR {
            return Err(wincode::ReadError::Custom("invalid discriminator"));
        }
        let mut bytes = &data[disc_len..];
        let mut bundle: Self = wincode::deserialize_from(&mut bytes)?;
        match bytes.split_first() {
            None | Some((0, _)) => {}
            Some((1, extension)) => bundle.recovery = wincode::deserialize(extension)?,
            _ => {
                return Err(wincode::ReadError::Custom(
                    "unknown outbox recovery version",
                ));
            }
        }
        Ok(bundle)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaRead, SchemaWrite)]
pub enum OutboxIntentBundleStatus {
    Accepted,
    Executing(ExecutionStage),
}

impl OutboxIntentBundleStatus {
    fn max_size_variant() -> Self {
        Self::Executing(ExecutionStage::TwoStage(TwoStageProgress::Finalizing {
            commit: Signature::default(),
            finalize: PendingTransaction {
                signature: Signature::default(),
                blockhash: Hash::default(),
            },
        }))
    }

    fn apply_stage_transition(
        &mut self,
        stage: ExecutionStage,
    ) -> Result<(), OutboxStageTransitionError> {
        match (self, stage) {
            (this @ Self::Accepted, ExecutionStage::TwoStage(stage)) => {
                match stage {
                    // Transition from Accepted to Committing stage
                    val @ TwoStageProgress::Committing(_) => {
                        *this = Self::Executing(ExecutionStage::TwoStage(val));
                    }
                    // Transition from Accepted state to TwoStage::Finalizing is invalid
                    TwoStageProgress::Finalizing { .. } => {
                        return Err(OutboxStageTransitionError::AcceptedToFinalizingError);
                    }
                }
            }
            (this @ Self::Accepted, val @ ExecutionStage::SingleStage(_)) => {
                *this = Self::Executing(val);
            }
            (Self::Executing(this), stage) => {
                this.apply_stage_transition(stage)?;
            }
        };

        Ok(())
    }
}

impl Deref for OutboxIntentBundle {
    type Target = ScheduledIntentBundle;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// Rejected [`OutboxIntentBundleStatus`] transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxStageTransitionError {
    /// `Accepted` can only advance into `TwoStage::Committing` or `SingleStage`.
    AcceptedToFinalizingError,
    StageError(StageTransitionError),
}

impl From<StageTransitionError> for OutboxStageTransitionError {
    fn from(err: StageTransitionError) -> Self {
        Self::StageError(err)
    }
}

impl fmt::Display for OutboxStageTransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AcceptedToFinalizingError => {
                f.write_str("cannot transition from Accepted to Finalizing")
            }
            Self::StageError(err) => write!(f, "{err}"),
        }
    }
}
