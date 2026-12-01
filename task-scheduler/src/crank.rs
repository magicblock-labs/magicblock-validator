use std::time::Duration as StdDuration;

use hydra_api::instruction::{CreateArgs, SchedMeta, ScheduledIx, ephemeral};
use program::crank::{execute_crank_instruction, legacy_crank_seed, task_crank_seed};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;

use crate::errors::TaskSchedulerResult;

/// Derives the deterministic raw Hydra crank account address for a task.
pub fn crank_pubkey(authority: &Pubkey, task_id: i64) -> Pubkey {
    program::crank::crank_pubkey(authority, task_id)
}

/// Derives the deterministic domain-separated Hydra crank address for a
/// self-scheduled legacy `ScheduleTask` CPI.
pub fn legacy_crank_pubkey(authority: &Pubkey, task_id: i64) -> Pubkey {
    program::crank::legacy_crank_pubkey(authority, task_id)
}

/// Builds the Hydra `Create` instruction for a scheduled task.
///
/// **Backward-compatibility shim (temporary):** when `legacy` is true, wraps
/// `instructions` in [`program::instruction::CrankInstruction::ExecuteCrank`]
/// under [`legacy_crank_seed`]; otherwise keeps plain Hydra replay under
/// [`task_crank_seed`]. Remove the `legacy` branch once callers migrate.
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
    legacy: bool,
) -> TaskSchedulerResult<Instruction> {
    let (seed, ixs) = if legacy {
        let wrapped = execute_crank_instruction(crank, *authority, task_id, instructions)?;
        (legacy_crank_seed(authority, task_id), vec![wrapped])
    } else {
        (task_crank_seed(authority, task_id), instructions.to_vec())
    };

    let metas: Vec<Vec<SchedMeta>> = ixs
        .iter()
        .map(|ix| {
            ix.accounts
                .iter()
                .map(|acc| SchedMeta {
                    pubkey: acc.pubkey.to_bytes(),
                    is_writable: acc.is_writable,
                })
                .collect()
        })
        .collect();
    let scheduled: Vec<ScheduledIx<'_>> = ixs
        .iter()
        .zip(&metas)
        .map(|(ix, metas)| ScheduledIx {
            program_id: ix.program_id.to_bytes(),
            metas: metas.as_slice(),
            data: ix.data.as_slice(),
        })
        .collect();

    Ok(ephemeral::create(
        *sponsor,
        crank,
        &CreateArgs {
            seed,
            authority: sponsor.to_bytes(),
            start_slot,
            interval_slots,
            remaining: iterations,
            priority_tip: 0,
            cu_limit: 0,
            scheduled: &scheduled,
        },
    ))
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
    use hydra_api::instruction::{CREATE_FIXED_PREFIX_LEN, CREATE_IX_HEADER_LEN};
    use magic_root_interface::MagicRootInstruction;
    use program::CRANK_PROGRAM_ID;
    use solana_instruction::AccountMeta;
    use solana_keypair::Keypair;
    use solana_signer::Signer;
    use solana_transaction::Transaction;

    use super::*;

    fn first_scheduled_program(create: &Instruction) -> Pubkey {
        let start = 1 + CREATE_FIXED_PREFIX_LEN + 3;
        Pubkey::new_from_array(
            create.data[start..1 + CREATE_FIXED_PREFIX_LEN + CREATE_IX_HEADER_LEN]
                .try_into()
                .unwrap(),
        )
    }

    #[test]
    fn test_build_create_ix_wraps_legacy_and_preserves_raw() {
        let (sponsor, authority, inner_prog, target) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let inner =
            Instruction::new_with_bytes(inner_prog, &[1, 2], vec![AccountMeta::new(target, false)]);
        let raw = build_create_ix(
            &sponsor,
            &authority,
            1,
            crank_pubkey(&authority, 1),
            0,
            1,
            1,
            std::slice::from_ref(&inner),
            false,
        )
        .unwrap();
        assert_eq!(first_scheduled_program(&raw), inner_prog);

        let legacy = build_create_ix(
            &sponsor,
            &authority,
            1,
            legacy_crank_pubkey(&authority, 1),
            0,
            1,
            1,
            std::slice::from_ref(&inner),
            true,
        )
        .unwrap();
        assert_eq!(first_scheduled_program(&legacy), CRANK_PROGRAM_ID);
    }

    #[test]
    fn test_create_reschedule_tx_size_matches_serialized_transaction() {
        let sponsor = Keypair::new();
        let authority = Pubkey::new_unique();
        let crank = legacy_crank_pubkey(&authority, 42);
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
            true,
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
        let (a, b) = (Pubkey::new_unique(), Pubkey::new_unique());
        assert_eq!(crank_pubkey(&a, 1), crank_pubkey(&a, 1));
        assert_ne!(crank_pubkey(&a, 1), crank_pubkey(&a, 2));
        assert_ne!(crank_pubkey(&a, 1), crank_pubkey(&b, 1));
        assert_ne!(crank_pubkey(&a, 1), legacy_crank_pubkey(&a, 1));
    }
}
