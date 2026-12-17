use committor_interface::{
    Chunks,
    instruction_builder::{
        close_buffer::{CreateCloseIxArgs, create_close_ix},
        init_buffer::{CreateInitIxArgs, create_init_ix},
        realloc_buffer::{CreateReallocBufferIxArgs, create_realloc_buffer_ixs},
        write_buffer::{CreateWriteIxArgs, create_write_ix},
    },
    pdas,
};
use delegation_program_interface::{self as dpi, diff::compute_diff};
use program::Pubkey;
use solana_instruction::Instruction;
use wheels::DataLayoutError;

use crate::shared::{
    account_state::DelegationVersion,
    tasks::{
        checked_v2_commit_seq, commit_delivery::CommitDelivery, commit_many_task::CommitManyTask,
        commit_task::CommitTask,
    },
    transaction::MAX_WRITE_CHUNK_SIZE,
};

#[derive(Debug)]
pub(crate) struct BufferPreparation {
    pub version: DelegationVersion,
    pub commit_id: u64,
    pub pubkey: Pubkey,
    pub chunks: Chunks,
    pub buffer_data: Vec<u8>,
}

impl BufferPreparation {
    pub(crate) fn from_commit(task: &CommitTask) -> Option<Self> {
        let buffer_data = match &task.delivery {
            CommitDelivery::StateInArgs | CommitDelivery::DiffInArgs { .. } => return None,
            CommitDelivery::StateInBuffer => task.committed_account.account.data.clone(),
            CommitDelivery::DiffInBuffer { base_account } => compute_diff(
                base_account.data.as_ref(),
                &task.committed_account.account.data,
            )
            .to_vec(),
        };
        let chunks = Chunks::from_data_length(buffer_data.len(), MAX_WRITE_CHUNK_SIZE);
        Some(Self {
            version: task.version,
            commit_id: task.commit_id,
            pubkey: task.committed_account.pubkey,
            buffer_data,
            chunks,
        })
    }

    pub(crate) fn from_commit_many(
        task: &CommitManyTask,
        authority: &Pubkey,
    ) -> Result<Option<Self>, DataLayoutError> {
        if !task.is_buffer() {
            return Ok(None);
        }
        let buffer_data = task.staged_payload(authority)?;
        let chunks = Chunks::from_data_length(buffer_data.len(), MAX_WRITE_CHUNK_SIZE);
        Ok(Some(Self {
            version: DelegationVersion::V2 { cluster: task.cluster },
            commit_id: task.payload_generation()?,
            pubkey: Pubkey::new_from_array(task.buffer_id()),
            chunks,
            buffer_data,
        }))
    }

    /// Returns initialization [`Instruction`]
    pub(crate) fn init_instruction(&self, authority: &Pubkey) -> Instruction {
        let chunks_account_size = self.chunks.serialized_size() as u64;
        let buffer_account_size = self.buffer_data.len() as u64;

        let (instruction, _, _) = create_init_ix(CreateInitIxArgs {
            authority: *authority,
            pubkey: self.pubkey,
            chunks_account_size,
            buffer_account_size,
            commit_id: self.commit_id,
            chunk_count: self.chunks.count(),
            chunk_size: self.chunks.chunk_size(),
        });

        instruction
    }

    /// Returns realloc instruction required for Buffer preparation
    pub(crate) fn realloc_instructions(&self, authority: &Pubkey) -> Vec<Instruction> {
        let buffer_account_size = self.buffer_data.len() as u64;
        create_realloc_buffer_ixs(CreateReallocBufferIxArgs {
            authority: *authority,
            pubkey: self.pubkey,
            buffer_account_size,
            commit_id: self.commit_id,
        })
    }

    /// Returns instructions that write the buffer data in chunks.
    pub(crate) fn write_instructions(
        &self,
        authority: &Pubkey,
        start_offset: usize,
    ) -> Result<Vec<Instruction>, DataLayoutError> {
        let instruction = |offset: usize, chunk: &[u8]| -> Result<Instruction, DataLayoutError> {
            match self.version {
                DelegationVersion::Legacy => Ok(create_write_ix(CreateWriteIxArgs {
                    authority: *authority,
                    pubkey: self.pubkey,
                    offset: offset as u32,
                    data_chunk: chunk.to_vec(),
                    commit_id: self.commit_id,
                })),
                DelegationVersion::V2 { .. } => {
                    let commit_seq = checked_v2_commit_seq(self.commit_id)?;
                    Ok(dpi::instruction::write_buffer(
                        *authority,
                        *authority,
                        dpi::WriteBufferArgs {
                            buffer_id: self.pubkey.to_bytes(),
                            generation: u64::from(commit_seq),
                            total_len: self.buffer_data.len() as u32,
                            offset: offset as u32,
                            chunk: chunk.to_vec(),
                        },
                    ))
                }
            }
        };
        if self.buffer_data.is_empty() && matches!(self.version, DelegationVersion::V2 { .. }) {
            return Ok(vec![instruction(0, &[])?]);
        }
        self.buffer_data[start_offset..]
            .chunks(MAX_WRITE_CHUNK_SIZE as usize)
            .enumerate()
            .map(|(index, chunk)| {
                instruction(start_offset + index * MAX_WRITE_CHUNK_SIZE as usize, chunk)
            })
            .collect()
    }

    pub(crate) fn cleanup_task(&self) -> BufferCleanup {
        BufferCleanup {
            version: self.version,
            pubkey: self.pubkey,
            commit_id: self.commit_id,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct BufferCleanup {
    pub version: DelegationVersion,
    pub pubkey: Pubkey,
    /// Legacy buffer PDA seed or the v2 buffer generation to close.
    pub commit_id: u64,
}

impl BufferCleanup {
    pub(crate) fn from_commit(task: &CommitTask) -> Option<Self> {
        if matches!(task.version, DelegationVersion::V2 { .. }) {
            return None;
        }
        match &task.delivery {
            CommitDelivery::StateInBuffer | CommitDelivery::DiffInBuffer { .. } => Some(Self {
                version: task.version,
                commit_id: task.commit_id,
                pubkey: task.committed_account.pubkey,
            }),
            _ => None,
        }
    }

    pub(crate) fn from_undelegate(
        task: &crate::shared::tasks::UndelegateTask,
        generation: u64,
    ) -> Self {
        Self {
            version: task.version,
            pubkey: task.delegated_account,
            commit_id: generation,
        }
    }

    pub(crate) fn instruction(&self, authority: &Pubkey) -> Result<Instruction, DataLayoutError> {
        if matches!(self.version, DelegationVersion::V2 { .. }) {
            // The committor funds its own buffers, so it is also the stored rent payer.
            return dpi::instruction::close_buffer(
                *authority,
                self.pubkey.to_bytes(),
                *authority,
                self.commit_id,
            );
        }
        Ok(create_close_ix(CreateCloseIxArgs {
            authority: *authority,
            pubkey: self.pubkey,
            commit_id: self.commit_id,
        }))
    }

    /// Compute units required to close a buffer and its chunks account.
    pub(crate) const COMPUTE_UNITS: u32 = 30_000;

    /// Fits legacy, v2, and mixed cleanup batches, including a uniqueness nonce.
    pub(crate) const MAX_PER_TRANSACTION: usize = 8;

    pub(crate) fn buffer_pda(&self, authority: &Pubkey) -> Result<Pubkey, DataLayoutError> {
        if matches!(self.version, DelegationVersion::V2 { .. }) {
            return Ok(dpi::payload_buffer_pda(authority, &self.pubkey.to_bytes()));
        }
        Ok(pdas::buffer_pda(
            authority,
            &self.pubkey,
            self.commit_id.to_le_bytes().as_slice(),
        )
        .0)
    }
}

#[cfg(test)]
mod tests {
    use solana_hash::Hash;
    use solana_keypair::Keypair;
    use solana_message::{VersionedMessage, v0::Message};
    use solana_pubkey::Pubkey;
    use solana_signer::Signer;
    use solana_transaction::versioned::VersionedTransaction;
    use tracing::info;

    use super::*;
    use crate::{
        ComputeBudgetConfig,
        shared::{
            tasks::utils::TransactionUtils,
            transaction::{MAX_TRANSACTION_WIRE_SIZE, serialized_transaction_size},
        },
        test_utils,
    };

    #[test]
    fn test_max_write_with_uniqueness_nonce_fits() {
        test_utils::init_test_logger();

        for version in [
            DelegationVersion::Legacy,
            DelegationVersion::V2 { cluster: Pubkey::new_unique() },
        ] {
            let authority = Keypair::new();
            let data = vec![0; MAX_WRITE_CHUNK_SIZE as usize];
            let preparation_task = BufferPreparation {
                version,
                commit_id: 1,
                pubkey: Pubkey::new_unique(),
                chunks: Chunks::from_data_length(data.len(), MAX_WRITE_CHUNK_SIZE),
                buffer_data: data,
            };
            let write_instruction = preparation_task
                .write_instructions(&authority.pubkey(), 0)
                .unwrap()
                .into_iter()
                .next()
                .expect("write instruction");
            let mut instructions = ComputeBudgetConfig::new(1_000_000)
                .buffer_write
                .instructions(write_instruction.data.len());
            instructions.push(write_instruction);
            instructions.push(TransactionUtils::uniqueness_noop_instruction(42));

            let message =
                Message::try_compile(&authority.pubkey(), &instructions, &[], Hash::new_unique())
                    .expect("compile write transaction");
            let transaction =
                VersionedTransaction::try_new(VersionedMessage::V0(message), &[&authority])
                    .expect("sign write transaction");
            let transaction_size = serialized_transaction_size(&transaction);
            info!(transaction_size, "Buffer write transaction size");
            assert!(
                transaction_size <= MAX_TRANSACTION_WIRE_SIZE,
                "{version:?}: {transaction_size}"
            );
        }
    }
}
