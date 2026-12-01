use std::time::Duration as StdDuration;

use hydra_api::instruction::{CreateArgs, SchedMeta, ScheduledIx, ephemeral};
use program::crank::{execute_crank_instruction, task_crank_seed};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;

use crate::errors::TaskSchedulerResult;

/// Derives the deterministic hydra crank account address for a task.
pub fn crank_pubkey(authority: &Pubkey, task_id: i64) -> Pubkey {
    program::crank::crank_pubkey(authority, task_id)
}

/// Builds the hydra `Create` instruction embedding the task's instructions
/// wrapped in a single [`program::instruction::CrankInstruction::ExecuteCrank`]
/// instruction.
///
/// **Backward-compatibility shim (temporary):** wrapping preserves legacy v1
/// `ScheduleTask` semantics (`Crank1111...` top-level caller and
/// `crank_signer_pda` signing) on unmodified `hydra-ephemeral` and
/// `hydra-cranker`. Remove once all callers migrate to direct Hydra cranks.
#[allow(clippy::too_many_arguments)]
pub fn build_create_ix(
    sponsor: &Pubkey,
    authority: &Pubkey,
    task_id: i64,
    crank: Pubkey,
    start_slot: u64,
    interval_slots: u64,
    iterations: u64,
    instructions: &[Instruction],
) -> TaskSchedulerResult<Instruction> {
    let seed = task_crank_seed(authority, task_id);
    let wrapped = execute_crank_instruction(crank, *authority, task_id, instructions)?;

    let metas: Vec<SchedMeta> = wrapped
        .accounts
        .iter()
        .map(|acc| SchedMeta {
            pubkey: acc.pubkey.to_bytes(),
            is_writable: acc.is_writable,
        })
        .collect();

    let scheduled = [ScheduledIx {
        program_id: wrapped.program_id.to_bytes(),
        metas: metas.as_slice(),
        data: wrapped.data.as_slice(),
    }];

    let args = CreateArgs {
        seed,
        // The sponsor is also the cancel authority for the crank.
        authority: sponsor.to_bytes(),
        start_slot,
        interval_slots,
        remaining: iterations,
        priority_tip: 0,
        cu_limit: 0,
        scheduled: &scheduled,
    };

    Ok(ephemeral::create(*sponsor, crank, &args))
}

pub fn is_valid_task_interval(interval: i64) -> bool {
    interval > 0 && interval < u32::MAX as i64
}

/// Converts a millisecond execution interval into a slot count (rounding up,
/// with a one-slot minimum) for hydra's slot-based cadence.
pub fn interval_slots(interval_millis: i64, slot_interval: StdDuration) -> u64 {
    let slot_millis = (slot_interval.as_millis() as i64).max(1);
    let interval_millis = interval_millis.max(0);
    // Ceiling division without the unstable `i64::div_ceil`.
    let slots = (interval_millis + slot_millis - 1) / slot_millis;
    slots.max(1) as u64
}

#[cfg(test)]
mod tests {
    #![allow(deprecated)]

    use hydra_api::{
        consts::{META_FLAG_SIGNER, META_FLAG_WRITABLE},
        instruction::{CREATE_FIXED_PREFIX_LEN, CREATE_IX_HEADER_LEN},
    };
    use program::{CRANK_PROGRAM_ID, pda::crank_signer_pda};
    use solana_instruction::AccountMeta;

    use super::*;

    /// Parses the single scheduled instruction embedded in a Hydra `Create`
    /// instruction's data: `(program_id, Vec<(flag, pubkey)>, ix_data)`.
    fn parse_single_scheduled_ix(create: &Instruction) -> (Pubkey, Vec<(u8, Pubkey)>, Vec<u8>) {
        // `ephemeral::create` prepends the 1-byte `CREATE` discriminator before
        // `CREATE_FIXED_PREFIX_LEN`.
        let body = &create.data[1..];
        let mut cursor = CREATE_FIXED_PREFIX_LEN;
        let num_accounts = body[cursor] as usize;
        let data_len = u16::from_le_bytes([body[cursor + 1], body[cursor + 2]]) as usize;
        let program_id = Pubkey::new_from_array(
            body[cursor + 3..cursor + CREATE_IX_HEADER_LEN].try_into().unwrap(),
        );
        cursor += CREATE_IX_HEADER_LEN;
        let mut metas = Vec::with_capacity(num_accounts);
        for _ in 0..num_accounts {
            let flag = body[cursor];
            let pk = Pubkey::new_from_array(body[cursor + 1..cursor + 33].try_into().unwrap());
            metas.push((flag, pk));
            cursor += 33;
        }
        let ix_data = body[cursor..cursor + data_len].to_vec();
        assert_eq!(cursor + data_len, body.len());
        (program_id, metas, ix_data)
    }

    #[test]
    fn test_build_create_ix_wraps_unsigned_and_signed_tasks_without_outer_signers() {
        let sponsor = Pubkey::new_unique();
        let authority = Pubkey::new_unique();
        let signer = crank_signer_pda(&authority);
        let target = Pubkey::new_unique();

        let inner_prog = Pubkey::new_unique();
        for inner_ix in [
            // Unsigned task (e.g. a callee checking `Sysvar1nstructions`).
            Instruction::new_with_bytes(inner_prog, &[1, 2], vec![AccountMeta::new(target, false)]),
            // Legacy crank-signer PDA task.
            Instruction::new_with_bytes(
                inner_prog,
                &[3, 4],
                vec![AccountMeta::new_readonly(signer, true), AccountMeta::new(target, false)],
            ),
        ] {
            let crank = crank_pubkey(&authority, 1);
            let create =
                build_create_ix(&sponsor, &authority, 1, crank, 0, 1, 1, &[inner_ix]).unwrap();
            let (program_id, metas, _) = parse_single_scheduled_ix(&create);
            assert_eq!(program_id, CRANK_PROGRAM_ID);
            assert!(metas.iter().all(|(flag, _)| flag & META_FLAG_SIGNER == 0));
            assert_eq!(metas[0], (0, inner_prog));
            assert!(metas.contains(&(META_FLAG_WRITABLE, target)));
        }
    }

    #[test]
    fn test_interval_millis_rounds_up_to_slots() {
        let slot = StdDuration::from_millis(50);
        assert_eq!(interval_slots(1, slot), 1);
        assert_eq!(interval_slots(50, slot), 1);
        assert_eq!(interval_slots(51, slot), 2);
        assert_eq!(interval_slots(100, slot), 2);
    }

    #[test]
    fn test_crank_pubkey_namespaced_by_authority_and_id() {
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        // Deterministic.
        assert_eq!(crank_pubkey(&a, 1), crank_pubkey(&a, 1));
        // Different task id -> different crank.
        assert_ne!(crank_pubkey(&a, 1), crank_pubkey(&a, 2));
        // Different authority, same id -> different crank (per-authority namespace).
        assert_ne!(crank_pubkey(&a, 1), crank_pubkey(&b, 1));
    }

    #[test]
    fn test_create_reschedule_tx_size_matches_serialized_transaction() {
        use magic_root_interface::MagicRootInstruction;
        use solana_keypair::Keypair;
        use solana_signer::Signer;
        use solana_transaction::Transaction;

        let sponsor = Keypair::new();
        let authority = Pubkey::new_unique();
        let crank = crank_pubkey(&authority, 42);
        let inner = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1, 2, 3, 4],
            (0..11).map(|_| AccountMeta::new(Pubkey::new_unique(), false)).collect(),
        );
        let wrapped =
            execute_crank_instruction(crank, authority, 42, std::slice::from_ref(&inner)).unwrap();
        let create_ix = build_create_ix(
            &sponsor.pubkey(),
            &authority,
            42,
            crank,
            0,
            1,
            1,
            std::slice::from_ref(&inner),
        )
        .unwrap();
        let cancel_ix = ephemeral::cancel(sponsor.pubkey(), crank, sponsor.pubkey());
        let nonce_ix = MagicRootInstruction::Nonce(7).compose(sponsor.pubkey()).unwrap();
        let tx = Transaction::new_signed_with_payer(
            &[cancel_ix, create_ix, nonce_ix],
            Some(&sponsor.pubkey()),
            &[&sponsor],
            Default::default(),
        );
        let serialized_len = wincode::serialized_size(&tx).unwrap() as usize;
        assert_eq!(
            serialized_len,
            program::crank::create_reschedule_tx_size(&wrapped)
        );
        assert!(serialized_len <= program::crank::MAX_LEGACY_TX_SIZE);
    }
}
