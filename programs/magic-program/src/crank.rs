//! Helpers shared by the Crank program and task scheduler for wrapping
//! self-scheduled legacy `ScheduleTask` CPIs in [`CrankInstruction::ExecuteCrank`].
//!
//! **Backward-compatibility shim (temporary):** remove once all callers
//! migrate from `ScheduleTask` to direct Hydra cranks.

use std::collections::HashMap;

use hydra_api::{
    consts::{MAX_ACCOUNTS, MAX_DATA_LEN, MAX_INSTRUCTIONS, SERIALIZED_META_SIZE},
    ephemeral,
    instruction::{CREATE_FIXED_PREFIX_LEN, CREATE_IX_HEADER_LEN, ephemeral as ephemeral_ix},
};
use magic_program_api::{
    CRANK_PROGRAM_ID,
    instruction::{CompiledCrankAccount, CompiledCrankInstruction, CrankInstruction},
};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;
use solana_sdk_ids::sysvar::instructions as instructions_sysvar;
use thiserror::Error;

/// Ephemeral Hydra program ID (`eHyd5...`).
pub const HYDRA_PROGRAM_ID: Pubkey = Pubkey::new_from_array(ephemeral::ID.to_bytes());

/// Legacy Solana transaction wire-size limit (`PACKET_DATA_SIZE`).
pub const MAX_LEGACY_TX_SIZE: usize = 1232;

/// Immutable `Crank.cu_limit` tag on wrapped legacy cranks (matching Solana's
/// 200k/ix default for `[Trigger, ExecuteCrank]`). Pre-deploy and non-legacy
/// cranks always have `cu_limit == 0`, blocking pre-deploy planted cranks
/// without changing the public `crank_pubkey` PDA.
pub const LEGACY_CRANK_CU_LIMIT: u32 = 400_000;

// Fixed wire overhead of the worst-case `[cancel, create, nonce]` legacy tx
// (1 sig + header + 6 static keys + blockhash + 3 ix headers + Hydra Create
// header), excluding `SERIALIZED_META_SIZE * accounts.len() + data.len()`.
const RESCHEDULE_TX_FIXED_OVERHEAD: usize = 65
    + 3
    + (1 + 6 * 32)
    + 32
    + 1
    + 9
    + 8
    + 16
    + 1
    + CREATE_FIXED_PREFIX_LEN
    + CREATE_IX_HEADER_LEN;

/// Errors produced when compiling a task into [`CrankInstruction::ExecuteCrank`].
#[derive(Error, Debug)]
pub enum CrankBuildError {
    #[error("scheduled task must contain at least one instruction")]
    EmptyInstructions,
    #[error("scheduled task has {count} instructions, exceeding Hydra limit {max}")]
    TooManyInstructions { count: usize, max: usize },
    #[error("scheduled task requires {count} accounts, exceeding Hydra limit {max}")]
    TooManyAccounts { count: usize, max: usize },
    #[error("compiled ExecuteCrank data is {len} bytes, exceeding Hydra limit {max}")]
    DataTooLarge { len: usize, max: usize },
    #[error("wrapped Hydra create/reschedule transaction is {len} bytes, exceeding limit {max}")]
    TransactionTooLarge { len: usize, max: usize },
    #[error("failed to serialize ExecuteCrank instruction: {0}")]
    Serialization(#[from] wincode::WriteError),
}

/// Exact wire size of the worst-case `[cancel, create, nonce]` legacy tx for `wrapped`.
pub fn create_reschedule_tx_size(wrapped: &Instruction) -> usize {
    RESCHEDULE_TX_FIXED_OVERHEAD
        + SERIALIZED_META_SIZE * wrapped.accounts.len()
        + wrapped.data.len()
}

/// Hydra crank seed for `(authority, task_id)`: `sha256(authority || task_id)`.
pub fn task_crank_seed(authority: &Pubkey, task_id: i64) -> [u8; 32] {
    solana_sha256_hasher::hashv(&[authority.as_ref(), &task_id.to_le_bytes()]).to_bytes()
}

/// Derives the deterministic ephemeral Hydra crank PDA for `(authority, task_id)`.
pub fn crank_pubkey(authority: &Pubkey, task_id: i64) -> Pubkey {
    ephemeral_ix::find_crank_pda(&task_crank_seed(authority, task_id)).0
}

/// Compiles `instructions` into a single [`CrankInstruction::ExecuteCrank`]
/// with deduplicated non-signer outer accounts and `u8`-indexed inner metas,
/// enforcing Hydra's template bounds and [`MAX_LEGACY_TX_SIZE`].
pub fn execute_crank_instruction(
    crank: Pubkey,
    authority: Pubkey,
    task_id: i64,
    instructions: &[Instruction],
) -> Result<Instruction, CrankBuildError> {
    if instructions.is_empty() {
        return Err(CrankBuildError::EmptyInstructions);
    }
    if instructions.len() > MAX_INSTRUCTIONS {
        return Err(CrankBuildError::TooManyInstructions {
            count: instructions.len(),
            max: MAX_INSTRUCTIONS,
        });
    }

    let mut accounts: Vec<AccountMeta> = Vec::new();
    let mut positions = HashMap::new();
    let mut intern = |pubkey: Pubkey, is_writable: bool| -> Result<u8, CrankBuildError> {
        let writable = pubkey == crank
            || (is_writable
                && pubkey != instructions_sysvar::ID
                && pubkey != CRANK_PROGRAM_ID
                && pubkey != HYDRA_PROGRAM_ID);
        if let Some(&idx) = positions.get(&pubkey) {
            accounts[usize::from(idx)].is_writable |= writable;
            return Ok(idx);
        }
        let next = accounts.len();
        if next >= MAX_ACCOUNTS {
            return Err(CrankBuildError::TooManyAccounts {
                count: next + 1,
                max: MAX_ACCOUNTS,
            });
        }
        let idx = next as u8;
        positions.insert(pubkey, idx);
        accounts.push(AccountMeta {
            pubkey,
            is_signer: false,
            is_writable: writable,
        });
        Ok(idx)
    };

    let mut compiled = Vec::with_capacity(instructions.len());
    for ix in instructions {
        if ix.accounts.len() > MAX_ACCOUNTS {
            return Err(CrankBuildError::TooManyAccounts {
                count: ix.accounts.len(),
                max: MAX_ACCOUNTS,
            });
        }
        let program_id_index = intern(ix.program_id, false)?;
        let mut inner_accounts = Vec::with_capacity(ix.accounts.len());
        for meta in &ix.accounts {
            inner_accounts.push(CompiledCrankAccount {
                index: intern(meta.pubkey, meta.is_writable)?,
                is_writable: meta.is_writable,
            });
        }
        compiled.push(CompiledCrankInstruction {
            program_id_index,
            accounts: inner_accounts,
            data: ix.data.clone(),
        });
    }

    let data = wincode::serialize(&CrankInstruction::ExecuteCrank {
        authority,
        task_id,
        instructions: compiled,
    })?;
    if data.len() > MAX_DATA_LEN {
        return Err(CrankBuildError::DataTooLarge {
            len: data.len(),
            max: MAX_DATA_LEN,
        });
    }
    let wrapped = Instruction {
        program_id: CRANK_PROGRAM_ID,
        accounts,
        data,
    };
    let tx_len = create_reschedule_tx_size(&wrapped);
    if tx_len > MAX_LEGACY_TX_SIZE {
        return Err(CrankBuildError::TransactionTooLarge {
            len: tx_len,
            max: MAX_LEGACY_TX_SIZE,
        });
    }
    Ok(wrapped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_deduplicates_accounts_and_enforces_bounds() {
        let (auth, prog, shared) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let crank = crank_pubkey(&auth, 7);
        let ixs = vec![
            Instruction::new_with_bytes(
                prog,
                &[1, 2],
                vec![
                    AccountMeta::new_readonly(shared, false),
                    AccountMeta::new_readonly(instructions_sysvar::ID, false),
                ],
            ),
            Instruction::new_with_bytes(
                prog,
                &[3],
                vec![AccountMeta::new(shared, false), AccountMeta::new_readonly(shared, false)],
            ),
        ];
        let wrapped = execute_crank_instruction(crank, auth, 7, &ixs).unwrap();
        assert_eq!(
            (wrapped.program_id, wrapped.accounts.len()),
            (CRANK_PROGRAM_ID, 3)
        );
        assert!(wrapped.accounts.iter().all(|m| !m.is_signer));
        assert!(wrapped.accounts.iter().find(|m| m.pubkey == shared).unwrap().is_writable);

        let CrankInstruction::ExecuteCrank { authority, task_id, instructions } =
            wincode::deserialize(&wrapped.data).unwrap();
        assert_eq!((authority, task_id, instructions.len()), (auth, 7, 2));
        assert_eq!(
            instructions[1].accounts[0].index,
            instructions[1].accounts[1].index
        );

        let ro =
            |n| (0..n).map(|_| AccountMeta::new_readonly(Pubkey::new_unique(), false)).collect();
        assert!(matches!(
            execute_crank_instruction(crank, auth, 1, &[]),
            Err(CrankBuildError::EmptyInstructions)
        ));
        assert!(matches!(
            execute_crank_instruction(
                crank,
                auth,
                1,
                &vec![Instruction::new_with_bytes(prog, &[], vec![]); MAX_INSTRUCTIONS + 1]
            ),
            Err(CrankBuildError::TooManyInstructions { .. })
        ));
        assert!(matches!(
            execute_crank_instruction(
                crank,
                auth,
                1,
                &[Instruction::new_with_bytes(prog, &vec![0; MAX_DATA_LEN], vec![])]
            ),
            Err(CrankBuildError::DataTooLarge { .. })
        ));
        assert!(matches!(
            execute_crank_instruction(
                crank,
                auth,
                1,
                &[Instruction::new_with_bytes(prog, &[], ro(MAX_ACCOUNTS))]
            ),
            Err(CrankBuildError::TooManyAccounts { .. })
        ));
        assert!(matches!(
            execute_crank_instruction(
                crank,
                auth,
                1,
                &[Instruction::new_with_bytes(prog, &[], ro(25))]
            ),
            Err(CrankBuildError::TransactionTooLarge { .. })
        ));
        assert_ne!(task_crank_seed(&auth, 1), task_crank_seed(&auth, 2));
        assert_ne!(
            task_crank_seed(&auth, 1),
            task_crank_seed(&Pubkey::new_unique(), 1)
        );
    }
}
