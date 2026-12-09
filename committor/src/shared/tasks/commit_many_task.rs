use delegation_program_interface::{
    self as dpi, diff::compute_diff, instruction::CommitManyEntry,
    legacy::DLP_PROGRAM_DATA_SIZE_CLASS,
};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use solana_sha256_hasher::Hasher;
use wheels::DataLayoutError;

use super::{checked_v2_commit_seq, commit_delivery::CommitDelivery, commit_task::CommitTask};

/// A single DLP v2 commit instruction for several accounts in one cluster.
#[derive(Clone, Debug)]
pub struct CommitManyTask {
    pub(crate) cluster: Pubkey,
    pub(crate) commits: Vec<CommitTask>,
    staged: bool,
}

impl CommitManyTask {
    pub(crate) fn new(cluster: Pubkey, commits: Vec<CommitTask>) -> Result<Self, DataLayoutError> {
        if commits.len() < 2 {
            return Err(DataLayoutError::InvalidDataLength);
        }
        Ok(Self {
            cluster,
            staged: commits.iter().any(CommitTask::is_buffer),
            commits,
        })
    }

    pub(crate) fn instruction(&self, validator: &Pubkey) -> Result<Instruction, DataLayoutError> {
        let payloads = self.payloads();
        let entries = self.entries(&payloads)?;
        if self.staged {
            return Ok(dpi::instruction::commit_many_staged(
                *validator,
                self.cluster,
                dpi::payload_buffer_pda(validator, &self.buffer_id()),
                self.payload_generation()?,
                &entries,
            )?
            .instruction);
        }
        dpi::instruction::commit_many_inline(*validator, self.cluster, &entries)
    }

    pub(crate) fn staged_payload(&self, validator: &Pubkey) -> Result<Vec<u8>, DataLayoutError> {
        let payloads = self.payloads();
        let entries = self.entries(&payloads)?;
        Ok(dpi::instruction::commit_many_staged(
            *validator,
            self.cluster,
            dpi::payload_buffer_pda(validator, &self.buffer_id()),
            self.payload_generation()?,
            &entries,
        )?
        .payload)
    }

    pub(crate) fn is_buffer(&self) -> bool {
        self.staged
    }

    pub(crate) fn try_use_buffer(&mut self) -> bool {
        if self.staged {
            return false;
        }
        self.staged = true;
        true
    }

    pub(crate) fn buffer_id(&self) -> [u8; 32] {
        let mut hasher = Hasher::default();
        hasher.hash(b"dlp-v2-commit-many");
        hasher.hash(self.cluster.as_ref());
        for commit in &self.commits {
            hasher.hash(commit.committed_account.pubkey.as_ref());
        }
        hasher.result().to_bytes()
    }

    pub(crate) fn payload_generation(&self) -> Result<u64, DataLayoutError> {
        self.commits
            .iter()
            .map(|commit| checked_v2_commit_seq(commit.commit_id).map(u64::from))
            .try_fold(0, |generation, commit_seq| {
                commit_seq.map(|commit_seq| generation.max(commit_seq))
            })
    }

    pub(crate) fn compute_units(&self) -> u32 {
        self.commits
            .iter()
            .fold(0, |sum, commit| sum.saturating_add(commit.compute_units()))
    }

    pub(crate) fn accounts_size_budget(&self) -> u32 {
        let total = self.commits.iter().fold(0_u32, |sum, commit| {
            sum.saturating_add(commit.accounts_size_budget())
        });
        let duplicate_program_budget = (self.commits.len() as u32)
            .saturating_sub(1)
            .saturating_mul(DLP_PROGRAM_DATA_SIZE_CLASS.size_budget());
        total.saturating_sub(duplicate_program_budget)
    }

    fn payloads(&self) -> Vec<(dpi::CommitPayloadKind, Vec<u8>)> {
        self.commits
            .iter()
            .map(|commit| match &commit.delivery {
                CommitDelivery::StateInArgs | CommitDelivery::StateInBuffer => (
                    dpi::CommitPayloadKind::FullData,
                    commit.committed_account.account.data.clone(),
                ),
                CommitDelivery::DiffInArgs { base_account }
                | CommitDelivery::DiffInBuffer { base_account } => (
                    dpi::CommitPayloadKind::Diff,
                    compute_diff(&base_account.data, &commit.committed_account.account.data)
                        .to_vec(),
                ),
            })
            .collect()
    }

    fn entries<'a>(
        &self,
        payloads: &'a [(dpi::CommitPayloadKind, Vec<u8>)],
    ) -> Result<Vec<CommitManyEntry<'a>>, DataLayoutError> {
        self.commits
            .iter()
            .zip(payloads)
            .map(|(commit, (payload_kind, payload))| {
                Ok(CommitManyEntry {
                    delegated_account: commit.committed_account.pubkey,
                    commit_seq: checked_v2_commit_seq(commit.commit_id)?,
                    allow_undelegation: commit.allow_undelegation,
                    payload_kind: *payload_kind,
                    payload,
                })
            })
            .collect()
    }
}
