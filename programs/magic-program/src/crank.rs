//! Helpers shared by the Crank program and the task scheduler for wrapping
//! legacy `ScheduleTask` tasks in [`CrankInstruction::ExecuteCrank`].
//!
//! **Backward-compatibility shim (temporary):** this module exists solely to
//! preserve v1 `ScheduleTask` execution semantics (`Crank1111...` top-level
//! caller and read-only `crank_signer_pda` signing) on unmodified
//! `hydra-ephemeral` and `hydra-cranker`. Remove once all callers migrate to
//! direct Hydra cranks (`CreateCrankCpi` + `require_hydra_crank`).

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

/// Fixed wire overhead of the worst-case `TaskSchedulerService` submission
/// (`[cancel_ix, create_ix, nonce_ix]` with 1 signature, 6 static keys, and the
/// Hydra `Create` fixed header + single-instruction header), excluding the
/// variable `SERIALIZED_META_SIZE * accounts.len() + data.len()` payload.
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

/// Exact wire size in bytes of the worst-case `[cancel, create, nonce]`
/// legacy transaction that `TaskSchedulerService` submits for `wrapped`.
pub fn create_reschedule_tx_size(wrapped: &Instruction) -> usize {
    RESCHEDULE_TX_FIXED_OVERHEAD
        + SERIALIZED_META_SIZE * wrapped.accounts.len()
        + wrapped.data.len()
}

/// Hydra cranks use a 32-byte seed where Magic Program tasks use an `i64` ID.
/// The seed is `sha256(authority, task_id)`, so each authority gets its own
/// crank namespace and the crank of a task can be derived without a lookup.
pub fn task_crank_seed(authority: &Pubkey, task_id: i64) -> [u8; 32] {
    solana_sha256_hasher::hashv(&[authority.as_ref(), &task_id.to_le_bytes()]).to_bytes()
}

/// Derives the deterministic ephemeral Hydra crank PDA for `(authority, task_id)`.
pub fn crank_pubkey(authority: &Pubkey, task_id: i64) -> Pubkey {
    let seed = task_crank_seed(authority, task_id);
    ephemeral_ix::find_crank_pda(&seed).0
}

/// Compiles `instructions` into a single [`CrankInstruction::ExecuteCrank`]
/// instruction suitable for storage as the template of an ephemeral Hydra crank.
///
/// Hydra's `Trigger` compares the stored template byte-for-byte against
/// `Sysvar1nstructions`, which records each account's transaction-level flags.
/// Therefore:
/// - `ExecuteCrank` reads the preceding `Trigger` and its crank account
///   directly from `TransactionContext`, so neither `crank` nor
///   `Sysvar1nstructions` needs to be added unless an inner instruction uses it.
/// - Every inner program and account is listed once with merged writability
///   (keeping `crank` writable if referenced since `Trigger` writes it, and
///   keeping `Sysvar1nstructions`, `CRANK_PROGRAM_ID`, and `HYDRA_PROGRAM_ID`
///   read-only to match Solana's transaction-level demotion of sysvars and
///   top-level invoked programs).
/// - Every outer account has `is_signer = false` so unmodified `hydra-ephemeral`
///   accepts it at `Create` and replays it verbatim at `Trigger`.
/// - Inner instructions reference outer accounts by `u8` index to avoid
///   duplicating 32-byte pubkeys in instruction data.
/// - Enforces both Hydra's template bounds (`MAX_INSTRUCTIONS`, `MAX_ACCOUNTS`,
///   `MAX_DATA_LEN`) and that the resulting worst-case `[cancel, create, nonce]`
///   legacy transaction fits within [`MAX_LEGACY_TX_SIZE`] (1,232 bytes).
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
                is_signer: meta.is_signer,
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
    #![allow(deprecated)]

    use magic_program_api::pda::crank_signer_pda;

    use super::*;

    #[test]
    fn crank_signer_pda_is_unchanged() {
        let authority = Pubkey::new_unique();
        let (expected, _) = Pubkey::find_program_address(
            &[b"crank-executor", authority.as_ref()],
            &Pubkey::from_str_const("Crank11111111111111111111111111111111111111"),
        );
        assert_eq!(crank_signer_pda(&authority), expected);
    }

    #[test]
    fn template_deduplicates_accounts_merges_writability_and_has_no_outer_signers() {
        let authority = Pubkey::new_unique();
        let crank = crank_pubkey(&authority, 7);
        let signer = crank_signer_pda(&authority);
        let shared = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let instructions = vec![
            Instruction::new_with_bytes(
                program,
                &[1, 2],
                vec![
                    AccountMeta::new_readonly(signer, true),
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
        // program, signer, shared, sysvar (no extra crank account needed)
        assert_eq!(wrapped.accounts.len(), 4);
        assert!(wrapped.accounts.iter().find(|m| m.pubkey == shared).unwrap().is_writable);
        assert!(!wrapped.accounts.iter().find(|m| m.pubkey == signer).unwrap().is_writable);

        let decoded: CrankInstruction = wincode::deserialize(&wrapped.data).unwrap();
        let CrankInstruction::ExecuteCrank {
            authority: dec_auth,
            task_id,
            instructions: compiled,
        } = decoded;
        assert_eq!(dec_auth, authority);
        assert_eq!(task_id, 7);
        assert_eq!(compiled.len(), 2);
        assert!(compiled[0].accounts[0].is_signer);
        assert!(!compiled[0].accounts[1].is_writable);
        // Duplicate account in second ix preserves order and original flags.
        assert_eq!(compiled[1].accounts.len(), 2);
        assert_eq!(compiled[1].accounts[0].index, compiled[1].accounts[1].index);
        assert!(compiled[1].accounts[0].is_writable);
        assert!(!compiled[1].accounts[1].is_writable);
    }

    #[test]
    fn multi_account_unsigned_sysvar_payload_is_compact_and_fits_hydra_limits() {
        let authority = Pubkey::new_unique();
        let crank = crank_pubkey(&authority, 42);
        let program = Pubkey::new_unique();
        let mut metas: Vec<AccountMeta> = (0..10)
            .map(|i| {
                if i < 6 {
                    AccountMeta::new(Pubkey::new_unique(), false)
                } else {
                    AccountMeta::new_readonly(Pubkey::new_unique(), false)
                }
            })
            .collect();
        metas.push(AccountMeta::new_readonly(instructions_sysvar::ID, false));
        let ix = Instruction::new_with_bytes(program, &[0u8; 12], metas);

        let wrapped =
            execute_crank_instruction(crank, authority, 42, std::slice::from_ref(&ix)).unwrap();
        // program + 11 inner accounts = 12 (zero overhead accounts)
        assert_eq!(wrapped.accounts.len(), 12);
        assert!(wrapped.accounts.iter().all(|m| !m.is_signer));
        assert!(
            wrapped.data.len() < 160,
            "compact ExecuteCrank data should stay small, got {} bytes",
            wrapped.data.len()
        );
    }

    #[test]
    fn rejects_empty_and_oversized_tasks() {
        let authority = Pubkey::new_unique();
        let crank = crank_pubkey(&authority, 1);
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

        // Fits Hydra's per-instruction limits (`MAX_ACCOUNTS`, `MAX_DATA_LEN`)
        // but exceeds the 1,232-byte legacy create/reschedule transaction limit.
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
    fn task_crank_seed_is_namespaced_by_authority_and_id() {
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        assert_eq!(task_crank_seed(&a, 1), task_crank_seed(&a, 1));
        assert_ne!(task_crank_seed(&a, 1), task_crank_seed(&a, 2));
        assert_ne!(task_crank_seed(&a, 1), task_crank_seed(&b, 1));
    }
}
