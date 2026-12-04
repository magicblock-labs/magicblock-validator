use delegation_program_interface::{
    self as dpi,
    diff::compute_diff,
    legacy::{
        AccountSizeClass,
        args::CommitFinalizeArgs,
        instruction_builder::{
            commit_finalize_from_buffer_size_budget, commit_finalize_size_budget,
        },
    },
};
use mbv_core::intent::types::CommittedAccount;
use solana_account::{Account, ReadableAccount};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use wheels::DataLayoutError;

use crate::shared::{
    account_state::DelegationVersion,
    tasks::{Task, checked_v2_commit_seq, commit_delivery::CommitDelivery},
};

/// A task that commits a delegated account's state to the base layer and finalizes it in the same
/// instruction.
///
/// The delivery strategy ([`CommitDelivery`]) determines how the data reaches
/// the chain (inline args vs buffer, full state vs diff).
#[derive(Clone, Debug)]
pub struct CommitFinalizeTask {
    pub(crate) version: DelegationVersion,
    pub commit_id: u64,
    pub allow_undelegation: bool,
    pub committed_account: CommittedAccount,
    pub(crate) current_data_len: Option<usize>,
    pub delivery: CommitDelivery,
}

#[derive(Clone, Debug)]
pub struct PrepareCommitFinalizeTask {
    pub(crate) cluster: Pubkey,
    pub(crate) delegated_account: Pubkey,
    pub(crate) commit_seq: u32,
    pub(crate) target_data_len: u32,
}

impl CommitFinalizeTask {
    pub(crate) fn preparation_tasks(&self) -> Result<Vec<Task>, DataLayoutError> {
        let DelegationVersion::V2 { cluster } = self.version else {
            return Ok(Vec::new());
        };
        let target_data_len = u32::try_from(self.committed_account.account.data.len())
            .map_err(|_| DataLayoutError::InvalidDataLength)?;
        let step_count = dpi::instruction_builder::prepare_commit_finalize_step_count(
            self.current_data_len.unwrap_or_default(),
            target_data_len as usize,
        );
        let commit_seq = checked_v2_commit_seq(self.commit_id)?;

        Ok((0..step_count)
            .map(|_| {
                PrepareCommitFinalizeTask {
                    cluster,
                    delegated_account: self.committed_account.pubkey,
                    commit_seq,
                    target_data_len,
                }
                .into()
            })
            .collect())
    }

    #[inline(always)]
    fn commit_finalize_ix(
        &self,
        validator: &Pubkey,
        base_account: Option<&Account>,
    ) -> Result<Instruction, DataLayoutError> {
        let (data, data_is_diff) = if let Some(base_account) = base_account {
            (
                compute_diff(base_account.data(), self.committed_account.account.data()).to_vec(),
                true,
            )
        } else {
            (self.committed_account.account.data.clone(), false)
        };

        if let DelegationVersion::V2 { cluster } = self.version {
            let commit_seq = checked_v2_commit_seq(self.commit_id)?;
            return dpi::instruction_builder::commit_finalize(
                *validator,
                cluster,
                self.committed_account.pubkey,
                dpi::CommitFinalizeArgs {
                    commit_seq,
                    delegated_lamports: self.committed_account.account.lamports,
                    allow_undelegation: self.allow_undelegation,
                    payload_kind: if data_is_diff {
                        dpi::CommitPayloadKind::Diff
                    } else {
                        dpi::CommitPayloadKind::FullData
                    }
                    .value(),
                    payload: data,
                },
            );
        }
        let mut args = CommitFinalizeArgs {
            commit_id: self.commit_id,
            lamports: self.committed_account.account.lamports,
            data_is_diff: data_is_diff.into(),
            allow_undelegation: self.allow_undelegation.into(),
            bumps: Default::default(),
            reserved_padding: Default::default(),
        };

        Ok(dpi::legacy::instruction_builder::commit_finalize(
            *validator,
            self.committed_account.pubkey,
            &mut args,
            &data,
        )
        .0)
    }

    #[inline(always)]
    fn commit_finalize_from_buffer_ix(
        &self,
        validator: &Pubkey,
        base_account: Option<&Account>,
    ) -> Result<Instruction, DataLayoutError> {
        if let DelegationVersion::V2 { cluster } = self.version {
            let commit_seq = checked_v2_commit_seq(self.commit_id)?;
            return dpi::instruction_builder::commit_finalize_from_buffer(
                *validator,
                cluster,
                self.committed_account.pubkey,
                dpi::CommitFinalizeFromBufferArgs {
                    commit_seq,
                    delegated_lamports: self.committed_account.account.lamports,
                    allow_undelegation: self.allow_undelegation,
                    payload_kind: if base_account.is_some() {
                        dpi::CommitPayloadKind::Diff
                    } else {
                        dpi::CommitPayloadKind::FullData
                    }
                    .value(),
                },
            );
        }
        let (data_buffer_pubkey, _) = committor_interface::pdas::buffer_pda(
            validator,
            &self.committed_account.pubkey,
            &self.commit_id.to_le_bytes(),
        );

        let mut args = CommitFinalizeArgs {
            commit_id: self.commit_id,
            lamports: self.committed_account.account.lamports,
            data_is_diff: base_account.is_some().into(),
            allow_undelegation: self.allow_undelegation.into(),
            bumps: Default::default(),
            reserved_padding: Default::default(),
        };

        Ok(
            dpi::legacy::instruction_builder::commit_finalize_from_buffer(
                *validator,
                self.committed_account.pubkey,
                data_buffer_pubkey,
                &mut args,
            )
            .0,
        )
    }

    pub fn is_buffer(&self) -> bool {
        matches!(
            self.delivery,
            CommitDelivery::StateInBuffer | CommitDelivery::DiffInBuffer { .. }
        )
    }

    pub fn instruction(&self, validator: &Pubkey) -> Result<Instruction, DataLayoutError> {
        match &self.delivery {
            CommitDelivery::StateInArgs => self.commit_finalize_ix(validator, None),
            CommitDelivery::StateInBuffer => self.commit_finalize_from_buffer_ix(validator, None),
            CommitDelivery::DiffInArgs { base_account } => {
                self.commit_finalize_ix(validator, Some(base_account))
            }
            CommitDelivery::DiffInBuffer { base_account } => {
                self.commit_finalize_from_buffer_ix(validator, Some(base_account))
            }
        }
    }

    pub fn try_use_buffer(&mut self) -> bool {
        // An empty payload is already smaller inline than a buffer reference.
        if matches!(self.version, DelegationVersion::V2 { .. })
            && self.committed_account.account.data.is_empty()
            && matches!(self.delivery, CommitDelivery::StateInArgs)
        {
            return false;
        }
        let delivery = std::mem::replace(&mut self.delivery, CommitDelivery::StateInArgs);
        match delivery {
            CommitDelivery::StateInArgs => {
                self.delivery = CommitDelivery::StateInBuffer;
                true
            }
            CommitDelivery::DiffInArgs { base_account } => {
                self.delivery = CommitDelivery::DiffInBuffer { base_account };
                true
            }
            other @ (CommitDelivery::StateInBuffer | CommitDelivery::DiffInBuffer { .. }) => {
                self.delivery = other;
                false
            }
        }
    }

    pub fn compute_units(&self) -> u32 {
        match &self.delivery {
            // Buffered diffs have consumed over 185,000 CU per commit on devnet.
            // Inline diffs are bounded by the transaction size.
            CommitDelivery::DiffInBuffer { .. } => 300_000,
            _ => 120_000,
        }
    }

    pub fn accounts_size_budget(&self) -> u32 {
        match &self.delivery {
            CommitDelivery::StateInArgs | CommitDelivery::DiffInArgs { .. } => {
                commit_finalize_size_budget(AccountSizeClass::Dynamic(
                    self.committed_account.account.data.len() as u32,
                ))
            }
            CommitDelivery::StateInBuffer | CommitDelivery::DiffInBuffer { .. } => {
                commit_finalize_from_buffer_size_budget(AccountSizeClass::Huge)
            }
        }
    }
}

impl PrepareCommitFinalizeTask {
    pub(crate) const COMPUTE_UNITS: u32 = 30_000;

    pub(crate) fn instruction(&self, validator: &Pubkey) -> Result<Instruction, DataLayoutError> {
        dpi::instruction_builder::prepare_commit_finalize(
            *validator,
            self.cluster,
            self.delegated_account,
            dpi::PrepareCommitFinalizeArgs {
                commit_seq: self.commit_seq,
                target_data_len: self.target_data_len,
            },
        )
    }
}

impl From<CommitFinalizeTask> for Task {
    fn from(value: CommitFinalizeTask) -> Self {
        Self::CommitFinalize(value)
    }
}

impl From<PrepareCommitFinalizeTask> for Task {
    fn from(value: PrepareCommitFinalizeTask) -> Self {
        Self::PrepareCommitFinalize(value)
    }
}

#[cfg(test)]
mod tests {
    use solana_account::Account;

    use super::*;

    #[test]
    fn v2_preparation_funds_rent_for_any_growth() {
        let mut task = CommitFinalizeTask {
            version: DelegationVersion::V2 { cluster: Pubkey::new_unique() },
            commit_id: 1,
            allow_undelegation: false,
            committed_account: CommittedAccount {
                pubkey: Pubkey::new_unique(),
                account: Account {
                    data: vec![0; 20_481],
                    ..Account::default()
                },
                remote_slot: 0,
                commit_id: 1,
            },
            current_data_len: Some(0),
            delivery: CommitDelivery::StateInArgs,
        };

        assert_eq!(task.preparation_tasks().unwrap().len(), 2);

        task.current_data_len = Some(10_241);
        assert_eq!(task.preparation_tasks().unwrap().len(), 1);

        task.current_data_len = Some(30_000);
        assert!(task.preparation_tasks().unwrap().is_empty());
    }
}
