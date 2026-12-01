//! Helpers shared by the Crank program and task scheduler for wrapping
//! self-scheduled legacy `ScheduleTask` CPIs in [`CrankInstruction::ExecuteCrank`].
//!
//! **Backward-compatibility shim (temporary):** remove once all callers
//! migrate from `ScheduleTask` to direct Hydra cranks (`require_hydra_crank`).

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

/// Domain prefix separating wrapped legacy crank seeds from raw Hydra crank seeds.
const LEGACY_CRANK_SEED_PREFIX: &[u8] = b"legacy-crank-v1";

/// Fixed wire overhead of the worst-case `[cancel, create, nonce]` legacy
/// transaction submitted by `TaskSchedulerService`, excluding the variable
/// `SERIALIZED_META_SIZE * accounts.len() + data.len()` template payload.
const RESCHEDULE_TX_FIXED_OVERHEAD: usize = 65 // 1 signature (compact-u16 + 64B)
    + 3 // message header
    + 1 + 6 * 32 // 6 static keys: sponsor, crank, vault, magic, hydra, magic_root
    + 32 // recent blockhash
    + 1 // 3 instructions
    + 9 // cancel_ix (1 prog + 1 len + 5 accs + 1 len + 1 data)
    + 8 // create_ix header (1 prog + 1 len + 4 accs + 2 compact-u16 data len)
    + 16 // nonce_ix (1 prog + 1 len + 1 acc + 1 len + 12 wincode data)
    + 1 // CREATE discriminator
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

/// Exact wire size of the worst-case `[cancel, create, nonce]` legacy
/// transaction that `TaskSchedulerService` submits for `wrapped`.
pub fn create_reschedule_tx_size(wrapped: &Instruction) -> usize {
    RESCHEDULE_TX_FIXED_OVERHEAD
        + SERIALIZED_META_SIZE * wrapped.accounts.len()
        + wrapped.data.len()
}

/// Raw Hydra crank seed for `(authority, task_id)`: `sha256(authority || task_id)`.
pub fn task_crank_seed(authority: &Pubkey, task_id: i64) -> [u8; 32] {
    solana_sha256_hasher::hashv(&[authority.as_ref(), &task_id.to_le_bytes()]).to_bytes()
}

/// Domain-separated Hydra crank seed for wrapped legacy cranks:
/// `sha256(b"legacy-crank-v1" || authority || task_id)`.
pub fn legacy_crank_seed(authority: &Pubkey, task_id: i64) -> [u8; 32] {
    solana_sha256_hasher::hashv(&[
        LEGACY_CRANK_SEED_PREFIX,
        authority.as_ref(),
        &task_id.to_le_bytes(),
    ])
    .to_bytes()
}

/// Derives the deterministic raw Hydra crank PDA for `(authority, task_id)`.
pub fn crank_pubkey(authority: &Pubkey, task_id: i64) -> Pubkey {
    ephemeral_ix::find_crank_pda(&task_crank_seed(authority, task_id)).0
}

/// Derives the deterministic wrapped legacy crank PDA for `(authority, task_id)`.
pub fn legacy_crank_pubkey(authority: &Pubkey, task_id: i64) -> Pubkey {
    ephemeral_ix::find_crank_pda(&legacy_crank_seed(authority, task_id)).0
}

/// Compiles `instructions` into a single [`CrankInstruction::ExecuteCrank`]
/// instruction with deduplicated non-signer outer accounts and `u8`-indexed
/// inner account references.
///
/// Enforces both Hydra's template bounds (`MAX_INSTRUCTIONS`, `MAX_ACCOUNTS`,
/// `MAX_DATA_LEN`) and that the resulting worst-case `[cancel, create, nonce]`
/// legacy transaction fits within [`MAX_LEGACY_TX_SIZE`] (1,232 bytes).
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
    let mut positions: HashMap<Pubkey, u8> = HashMap::new();

    let mut intern = |pubkey: Pubkey, is_writable: bool| -> Result<u8, CrankBuildError> {
        let effective_writable = if pubkey == crank {
            true
        } else {
            is_writable
                && pubkey != instructions_sysvar::ID
                && pubkey != CRANK_PROGRAM_ID
                && pubkey != HYDRA_PROGRAM_ID
        };
        if let Some(&idx) = positions.get(&pubkey) {
            accounts[usize::from(idx)].is_writable |= effective_writable;
            return Ok(idx);
        }
        let next = accounts.len();
        if next >= MAX_ACCOUNTS {
            return Err(CrankBuildError::TooManyAccounts {
                count: next + 1,
                max: MAX_ACCOUNTS,
            });
        }
        let idx = u8::try_from(next).map_err(|_| CrankBuildError::TooManyAccounts {
            count: next + 1,
            max: MAX_ACCOUNTS,
        })?;
        positions.insert(pubkey, idx);
        accounts.push(AccountMeta {
            pubkey,
            is_signer: false,
            is_writable: effective_writable,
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
            let index = intern(meta.pubkey, meta.is_writable)?;
            inner_accounts.push(CompiledCrankAccount {
                index,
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
    fn template_deduplicates_accounts_and_merges_writability() {
        let authority = Pubkey::new_unique();
        let crank = legacy_crank_pubkey(&authority, 7);
        let shared = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let instructions = vec![
            Instruction::new_with_bytes(
                program,
                &[1, 2],
                vec![
                    AccountMeta::new_readonly(shared, false),
                    AccountMeta::new_readonly(instructions_sysvar::ID, false),
                ],
            ),
            Instruction::new_with_bytes(
                program,
                &[3],
                vec![AccountMeta::new(shared, false), AccountMeta::new_readonly(shared, false)],
            ),
        ];

        let wrapped = execute_crank_instruction(crank, authority, 7, &instructions).unwrap();
        assert_eq!(wrapped.program_id, CRANK_PROGRAM_ID);
        assert!(wrapped.accounts.iter().all(|meta| !meta.is_signer));
        assert_eq!(wrapped.accounts.len(), 3);
        assert!(wrapped.accounts.iter().find(|m| m.pubkey == shared).unwrap().is_writable);

        let CrankInstruction::ExecuteCrank {
            authority: dec_auth,
            task_id,
            instructions: compiled,
        } = wincode::deserialize(&wrapped.data).unwrap();
        assert_eq!((dec_auth, task_id, compiled.len()), (authority, 7, 2));
        assert_eq!(compiled[1].accounts[0].index, compiled[1].accounts[1].index);
        assert!(compiled[1].accounts[0].is_writable);
        assert!(!compiled[1].accounts[1].is_writable);
    }

    #[test]
    fn rejects_empty_and_oversized_tasks() {
        let authority = Pubkey::new_unique();
        let crank = legacy_crank_pubkey(&authority, 1);
        assert!(matches!(
            execute_crank_instruction(crank, authority, 1, &[]),
            Err(CrankBuildError::EmptyInstructions)
        ));

        let too_many_ixs = vec![
            Instruction::new_with_bytes(Pubkey::new_unique(), &[], vec![]);
            MAX_INSTRUCTIONS + 1
        ];
        assert!(matches!(
            execute_crank_instruction(crank, authority, 1, &too_many_ixs),
            Err(CrankBuildError::TooManyInstructions { .. })
        ));

        let oversized_data =
            Instruction::new_with_bytes(Pubkey::new_unique(), &vec![0u8; MAX_DATA_LEN], vec![]);
        assert!(matches!(
            execute_crank_instruction(crank, authority, 1, &[oversized_data]),
            Err(CrankBuildError::DataTooLarge { .. })
        ));

        let too_many_accounts = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[],
            (0..MAX_ACCOUNTS)
                .map(|_| AccountMeta::new_readonly(Pubkey::new_unique(), false))
                .collect(),
        );
        assert!(matches!(
            execute_crank_instruction(crank, authority, 1, &[too_many_accounts]),
            Err(CrankBuildError::TooManyAccounts { .. })
        ));

        let exceeds_tx_mtu = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[],
            (0..25)
                .map(|_| AccountMeta::new_readonly(Pubkey::new_unique(), false))
                .collect(),
        );
        assert!(matches!(
            execute_crank_instruction(crank, authority, 1, &[exceeds_tx_mtu]),
            Err(CrankBuildError::TransactionTooLarge { .. })
        ));
    }

    #[test]
    fn legacy_seed_is_domain_separated_from_raw_seed() {
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        assert_ne!(legacy_crank_seed(&a, 1), task_crank_seed(&a, 1));
        assert_ne!(legacy_crank_pubkey(&a, 1), crank_pubkey(&a, 1));
        assert_ne!(legacy_crank_seed(&a, 1), legacy_crank_seed(&a, 2));
        assert_ne!(legacy_crank_seed(&a, 1), legacy_crank_seed(&b, 1));
    }
}
