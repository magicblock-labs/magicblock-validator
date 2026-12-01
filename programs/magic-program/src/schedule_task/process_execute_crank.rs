// The crank signer is deprecated for programs but still executed here.
#![allow(deprecated)]

use std::mem::offset_of;

use hydra_api::{
    CRANK_HEADER_SIZE,
    consts::{MAX_ACCOUNTS, MAX_INSTRUCTIONS, ix::TRIGGER},
    state::Crank,
};
use magic_program_api::{
    CRANK_PROGRAM_ID, instruction::CompiledCrankInstruction, pda::crank_signer_pda,
};
use solana_instruction::{
    AccountMeta, Instruction, TRANSACTION_LEVEL_STACK_HEIGHT, error::InstructionError,
};
use solana_log_collector::ic_msg;
use solana_program_runtime::invoke_context::InvokeContext;
use solana_pubkey::Pubkey;

use crate::{
    crank::{HYDRA_PROGRAM_ID, task_crank_seed},
    schedule_task::validate_cranks_instructions,
    utils::accounts::get_instruction_pubkey_with_idx,
    validator::authority as validator_authority,
};

const CRANK_AUTHORITY: usize = offset_of!(Crank, authority);
const CRANK_SEED: usize = offset_of!(Crank, seed);
const CRANK_AUTHORITY_SIGNER: usize = offset_of!(Crank, authority_signer);

/// Executes a legacy `ScheduleTask` task's compiled instructions via CPI from
/// `CRANK_PROGRAM_ID`, signing for `crank_signer_pda(authority)` only when an
/// inner instruction requests it.
///
/// **Backward-compatibility shim (temporary):** remove together with
/// `CrankEntrypoint`, `CrankInstruction`, and `pda::crank_signer_pda` once all
/// callers migrate off `ScheduleTask` to direct Hydra cranks.
///
/// Authorization comes from the preceding Hydra `Trigger` and crank account:
/// 1. The immediately preceding trace frame is a top-level `hydra-ephemeral`
///    `Trigger` of crank `C`, so unmodified Hydra byte-verified this exact
///    `ExecuteCrank` instruction against `C`'s stored template and advanced `C`.
/// 2. `C` is owned by `hydra-ephemeral`, was created and signed for by the
///    validator authority (`authority_signer == 1`), and has
///    `seed == sha256(authority, task_id)`.
/// 3. `ExecuteCrank` carries no transaction signers, and all decoded inner
///    instructions pass `validate_cranks_instructions`.
pub(crate) fn process_execute_crank(
    invoke_context: &mut InvokeContext<'_, '_>,
    authority: &Pubkey,
    task_id: i64,
    compiled_instructions: Vec<CompiledCrankInstruction>,
) -> Result<(), InstructionError> {
    let instructions =
        validate_and_decode(invoke_context, authority, task_id, compiled_instructions)?;
    let crank_signer = crank_signer_pda(authority);
    validate_cranks_instructions(invoke_context, &crank_signer, &instructions)?;

    let uses_crank_signer =
        instructions.iter().any(|ix| ix.accounts.iter().any(|meta| meta.is_signer));
    let signers: &[Pubkey] =
        if uses_crank_signer { std::slice::from_ref(&crank_signer) } else { &[] };

    let len = instructions.len();
    for ix in instructions {
        invoke_context.native_invoke_as(CRANK_PROGRAM_ID, ix, signers)?;
    }
    ic_msg!(invoke_context, "Executed crank with {} instructions", len);
    Ok(())
}

fn validate_and_decode(
    invoke_context: &InvokeContext<'_, '_>,
    authority: &Pubkey,
    task_id: i64,
    compiled_instructions: Vec<CompiledCrankInstruction>,
) -> Result<Vec<Instruction>, InstructionError> {
    let tc = &*invoke_context.transaction_context;
    let current = tc.get_current_instruction_context()?;

    if current.get_program_key()? != &CRANK_PROGRAM_ID {
        return Err(InstructionError::UnsupportedProgramId);
    }
    if current.get_stack_height() != TRANSACTION_LEVEL_STACK_HEIGHT {
        ic_msg!(
            invoke_context,
            "ExecuteCrank ERR: must be a top-level instruction"
        );
        return Err(InstructionError::IncorrectProgramId);
    }

    let num_accounts = current.get_number_of_instruction_accounts();
    for idx in 0..num_accounts {
        if current.is_instruction_account_signer(idx)? {
            ic_msg!(
                invoke_context,
                "ExecuteCrank ERR: ExecuteCrank cannot carry transaction signers"
            );
            return Err(InstructionError::PrivilegeEscalation);
        }
    }

    let previous = current
        .get_index_in_trace()
        .checked_sub(1)
        .ok_or(InstructionError::InvalidInstructionData)?;
    let trigger = tc.get_instruction_context_at_index_in_trace(previous)?;
    if trigger.get_stack_height() != TRANSACTION_LEVEL_STACK_HEIGHT
        || trigger.get_program_key()? != &HYDRA_PROGRAM_ID
        || trigger.get_instruction_data().first() != Some(&TRIGGER)
    {
        ic_msg!(
            invoke_context,
            "ExecuteCrank ERR: must directly follow hydra Trigger"
        );
        return Err(InstructionError::InvalidInstructionData);
    }

    {
        let account = trigger.try_borrow_instruction_account(0)?;
        validate_crank_account(account.get_owner(), account.get_data(), authority, task_id)?;
    }

    decode_instructions(tc, num_accounts, compiled_instructions)
}

fn validate_crank_account(
    owner: &Pubkey,
    data: &[u8],
    authority: &Pubkey,
    task_id: i64,
) -> Result<(), InstructionError> {
    if owner != &HYDRA_PROGRAM_ID {
        return Err(InstructionError::InvalidAccountOwner);
    }
    if data.len() < CRANK_HEADER_SIZE {
        return Err(InstructionError::InvalidAccountData);
    }
    let created_by_validator = data[CRANK_AUTHORITY..CRANK_AUTHORITY + 32]
        == validator_authority().to_bytes()
        && data[CRANK_AUTHORITY_SIGNER] == 1;
    if !created_by_validator {
        return Err(InstructionError::IncorrectAuthority);
    }
    if data[CRANK_SEED..CRANK_SEED + 32] != task_crank_seed(authority, task_id) {
        return Err(InstructionError::InvalidSeeds);
    }
    Ok(())
}

fn decode_instructions(
    tc: &solana_transaction_context::transaction::TransactionContext<'_>,
    num_accounts: u16,
    compiled_instructions: Vec<CompiledCrankInstruction>,
) -> Result<Vec<Instruction>, InstructionError> {
    if compiled_instructions.is_empty() || compiled_instructions.len() > MAX_INSTRUCTIONS {
        return Err(InstructionError::InvalidInstructionData);
    }

    let mut instructions = Vec::with_capacity(compiled_instructions.len());
    for compiled in compiled_instructions {
        if compiled.accounts.len() > MAX_ACCOUNTS {
            return Err(InstructionError::InvalidInstructionData);
        }
        let program_idx = u16::from(compiled.program_id_index);
        if program_idx >= num_accounts {
            return Err(InstructionError::MissingAccount);
        }
        let program_id = *get_instruction_pubkey_with_idx(tc, program_idx)?;

        let mut accounts = Vec::with_capacity(compiled.accounts.len());
        for acc in compiled.accounts {
            let acc_idx = u16::from(acc.index);
            if acc_idx >= num_accounts {
                return Err(InstructionError::MissingAccount);
            }
            accounts.push(AccountMeta {
                pubkey: *get_instruction_pubkey_with_idx(tc, acc_idx)?,
                is_signer: acc.is_signer,
                is_writable: acc.is_writable,
            });
        }
        instructions.push(Instruction {
            program_id,
            accounts,
            data: compiled.data,
        });
    }

    Ok(instructions)
}

#[cfg(test)]
mod engine_tests {
    use engine::testkit::{Pacing, TestEngine};
    use hydra_api::{
        consts::META_FLAG_WRITABLE, instruction::scheduled_ixs_from_crank,
        state::Crank as HydraCrankHeader,
    };
    use keeper::testkit::{Dirs, V42_ID, keeper_builder};
    use magic_program_api::instruction::CrankInstruction;
    use solana_account::{AccountBuilder, AccountMode, AccountSharedData, ReadableAccount};
    use solana_account_info::AccountInfo;
    use solana_instructions_sysvar::{load_current_index_checked, load_instruction_at_checked};
    use solana_program_runtime::{
        declare_process_instruction, solana_sbpf::program::BuiltinFunctionDefinition,
    };
    use solana_sdk_ids::sysvar::instructions as instructions_sysvar;
    use solana_transaction::TransactionError;
    use v42_calculator_interface::builder::transfer;

    use super::*;
    use crate::{
        crank::{crank_pubkey, execute_crank_instruction},
        magicblock_processor::CrankEntrypoint,
        utils::accounts::get_instruction_account_with_idx,
    };

    const CRANK_REGION_LEN: usize = offset_of!(HydraCrankHeader, region_len);
    const CHECK_SIGNER_ID: Pubkey = Pubkey::new_from_array([71; 32]);
    const CHECK_SYSVAR_CRANK_ID: Pubkey = Pubkey::new_from_array([72; 32]);
    const CPI_CALLER_ID: Pubkey = Pubkey::new_from_array([73; 32]);
    const NOOP_ID: Pubkey = Pubkey::new_from_array([74; 32]);
    const SOURCE: Pubkey = Pubkey::from_str_const("Source1111111111111111111111111111111111111");

    // Mirrors unmodified `hydra-ephemeral` `Trigger`'s byte-for-byte
    // `verify_followup` check against `Sysvar1nstructions`.
    declare_process_instruction!(TriggerStub, 1, |invoke_context| {
        let tc = &*invoke_context.transaction_context;
        let crank_acc = get_instruction_account_with_idx(tc, 0)?;
        let sysvar_acc = get_instruction_account_with_idx(tc, 2)?;
        let crank_ref = crank_acc.borrow()?;
        let sysvar_ref = sysvar_acc.borrow()?;
        let (cr, sv) = (crank_ref.data(), sysvar_ref.data());
        if cr.len() < CRANK_HEADER_SIZE || sv.len() < 4 {
            return Err(InstructionError::InvalidAccountData);
        }
        let region_len =
            u16::from_le_bytes([cr[CRANK_REGION_LEN], cr[CRANK_REGION_LEN + 1]]) as usize;
        if region_len == 0 {
            return Ok(());
        }
        let current = u16::from_le_bytes([sv[sv.len() - 2], sv[sv.len() - 1]]) as usize;
        let target = current + 1;
        let num_ix = u16::from_le_bytes([sv[0], sv[1]]) as usize;
        if target >= num_ix {
            return Err(InstructionError::InvalidInstructionData);
        }
        let off = 2 + 2 * target;
        let start = u16::from_le_bytes([sv[off], sv[off + 1]]) as usize;
        let end = start + region_len;
        if end > sv.len() - 2
            || CRANK_HEADER_SIZE + region_len > cr.len()
            || sv[start..end] != cr[CRANK_HEADER_SIZE..CRANK_HEADER_SIZE + region_len]
        {
            return Err(InstructionError::InvalidInstructionData);
        }
        Ok(())
    });

    declare_process_instruction!(CheckSigner, 1, |invoke_context| {
        let ix = invoke_context.transaction_context.get_current_instruction_context()?;
        if !ix.is_instruction_account_signer(0)? {
            return Err(InstructionError::MissingRequiredSignature);
        }
        if ix.is_instruction_account_writable(0)? {
            return Err(InstructionError::Immutable);
        }
        Ok(())
    });

    // Unsigned 11-account handler verifying `current_ix.program_id == CRANK_PROGRAM_ID`
    // via `Sysvar1nstructions` at index 10.
    declare_process_instruction!(CheckSysvarCrank, 1, |invoke_context| {
        let tc = &*invoke_context.transaction_context;
        let ix = tc.get_current_instruction_context()?;
        if ix.get_number_of_instruction_accounts() != 11 {
            return Err(InstructionError::NotEnoughAccountKeys);
        }
        for i in 0..11 {
            if ix.is_instruction_account_signer(i)? {
                return Err(InstructionError::PrivilegeEscalation);
            }
        }
        if get_instruction_pubkey_with_idx(tc, 10)? != &instructions_sysvar::ID {
            return Err(InstructionError::UnsupportedSysvar);
        }
        let sysvar_acc = get_instruction_account_with_idx(tc, 10)?;
        let sv = sysvar_acc.borrow()?;
        let mut sv_data = sv.data().to_vec();
        let mut lamports = 0u64;
        let owner = Pubkey::default();
        let sv_info = AccountInfo::new(
            &instructions_sysvar::ID,
            false,
            false,
            &mut lamports,
            &mut sv_data,
            &owner,
            false,
        );
        let cur_idx = load_current_index_checked(&sv_info)
            .map_err(|_| InstructionError::InvalidAccountData)?;
        let cur_ix = load_instruction_at_checked(usize::from(cur_idx), &sv_info)
            .map_err(|_| InstructionError::InvalidAccountData)?;
        if cur_ix.program_id != CRANK_PROGRAM_ID {
            return Err(InstructionError::IncorrectAuthority);
        }
        Ok(())
    });

    declare_process_instruction!(CpiCaller, 1, |invoke_context| {
        let ix = invoke_context.transaction_context.get_current_instruction_context()?;
        let inner: Instruction = wincode::deserialize(ix.get_instruction_data())
            .map_err(|_| InstructionError::InvalidInstructionData)?;
        invoke_context.native_invoke_as(CPI_CALLER_ID, inner, &[])
    });

    declare_process_instruction!(NoopProgram, 1, |_invoke_context| { Ok(()) });

    fn hydra_crank_account(
        authority: Pubkey,
        seed: [u8; 32],
        authority_signer: u8,
        template: Option<&Instruction>,
    ) -> AccountSharedData {
        let mut data = vec![0u8; CRANK_HEADER_SIZE];
        data[CRANK_AUTHORITY..CRANK_AUTHORITY + 32].copy_from_slice(authority.as_ref());
        data[CRANK_SEED..CRANK_SEED + 32].copy_from_slice(&seed);
        data[CRANK_AUTHORITY_SIGNER] = authority_signer;
        if let Some(ix) = template {
            assert!(ix.accounts.iter().all(|m| !m.is_signer));
            let start = data.len();
            data.extend_from_slice(&(ix.accounts.len() as u16).to_le_bytes());
            for meta in &ix.accounts {
                data.push(if meta.is_writable { META_FLAG_WRITABLE } else { 0 });
                data.extend_from_slice(meta.pubkey.as_ref());
            }
            data.extend_from_slice(ix.program_id.as_ref());
            data.extend_from_slice(&(ix.data.len() as u16).to_le_bytes());
            data.extend_from_slice(&ix.data);
            let len = (data.len() - start) as u16;
            data[CRANK_REGION_LEN..CRANK_REGION_LEN + 2].copy_from_slice(&len.to_le_bytes());
        }
        let mut account = AccountSharedData::new(1_000_000, data.len(), &HYDRA_PROGRAM_ID);
        solana_account::WritableAccount::data_as_mut_slice(&mut account).copy_from_slice(&data);
        account
    }

    fn unsigned_sysvar_ix() -> (Instruction, Vec<(Pubkey, AccountSharedData)>) {
        let mut writable_accounts = Vec::new();
        let mut metas: Vec<AccountMeta> = (0..10)
            .map(|i| {
                let key = Pubkey::new_unique();
                if matches!(i, 0 | 1 | 3 | 4 | 5 | 6) {
                    writable_accounts.push((
                        key,
                        AccountSharedData::new(1_000_000, 0, &CHECK_SYSVAR_CRANK_ID),
                    ));
                    AccountMeta::new(key, false)
                } else {
                    AccountMeta::new_readonly(key, false)
                }
            })
            .collect();
        metas.push(AccountMeta::new_readonly(instructions_sysvar::ID, false));
        (
            Instruction::new_with_bytes(CHECK_SYSVAR_CRANK_ID, &[1, 2, 3, 4], metas),
            writable_accounts,
        )
    }

    fn trigger(crank: Pubkey, cranker: Pubkey, nonce: u8) -> Instruction {
        Instruction::new_with_bytes(
            HYDRA_PROGRAM_ID,
            &[TRIGGER, nonce],
            vec![
                AccountMeta::new(crank, false),
                AccountMeta::new(cranker, true),
                AccountMeta::new_readonly(instructions_sysvar::ID, false),
            ],
        )
    }

    fn count(engine: &TestEngine, counter: Pubkey) -> u64 {
        let account = engine.get_account(counter).unwrap();
        u64::from_le_bytes(account.data()[..8].try_into().unwrap())
    }

    fn instruction_error(result: Result<(), TransactionError>) -> InstructionError {
        match result {
            Err(TransactionError::InstructionError(_, err)) => err,
            other => panic!("expected an instruction error, got {other:?}"),
        }
    }

    async fn start_engine(
        counter: Pubkey,
        hydra_elf: Option<Vec<u8>>,
        build_accounts: impl FnOnce(Pubkey) -> Vec<(Pubkey, AccountSharedData)>,
    ) -> TestEngine {
        let dirs = Dirs::default();
        let mut builder = keeper_builder(&dirs);
        let validator = builder.authority.pubkey();
        if let Some(elf) = hydra_elf {
            builder.programs.insert(HYDRA_PROGRAM_ID, elf);
            builder.builtins.insert(
                magic_program_api::ID,
                (
                    crate::magicblock_processor::Entrypoint::vm,
                    crate::magicblock_processor::Entrypoint::codegen,
                ),
            );
        } else {
            builder
                .builtins
                .insert(HYDRA_PROGRAM_ID, (TriggerStub::vm, TriggerStub::codegen));
        }
        builder.builtins.insert(
            CRANK_PROGRAM_ID,
            (CrankEntrypoint::vm, CrankEntrypoint::codegen),
        );
        builder
            .builtins
            .insert(CHECK_SIGNER_ID, (CheckSigner::vm, CheckSigner::codegen));
        builder.builtins.insert(
            CHECK_SYSVAR_CRANK_ID,
            (CheckSysvarCrank::vm, CheckSysvarCrank::codegen),
        );
        builder.builtins.insert(CPI_CALLER_ID, (CpiCaller::vm, CpiCaller::codegen));
        builder.builtins.insert(NOOP_ID, (NoopProgram::vm, NoopProgram::codegen));

        let mut accounts = vec![
            (counter, AccountSharedData::new(1_000_000, 8, &V42_ID)),
            (SOURCE, AccountSharedData::new(1_000_000, 8, &V42_ID)),
        ];
        accounts.extend(build_accounts(validator));
        for (key, account) in accounts {
            builder.possibly_missing_accounts.insert(
                key,
                AccountBuilder::from(account).mode(AccountMode::Delegated).build(),
            );
        }
        TestEngine::from_builder(dirs, builder, Pacing::External).await
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unsigned_sysvar_crank_program_check_succeeds() {
        let (payer, task_id, counter) = (Pubkey::new_unique(), 42i64, Pubkey::new_unique());
        let crank = crank_pubkey(&payer, task_id);
        let (sysvar_ix, mut seed_accounts) = unsigned_sysvar_ix();
        let wrapped = execute_crank_instruction(
            crank,
            payer,
            task_id,
            &[sysvar_ix.clone(), transfer(SOURCE, counter, 1)],
        )
        .unwrap();

        let mut replayed = Vec::new();
        let engine = start_engine(counter, None, |validator| {
            let acct = hydra_crank_account(
                validator,
                task_crank_seed(&payer, task_id),
                1,
                Some(&wrapped),
            );
            replayed = scheduled_ixs_from_crank(acct.data()).unwrap();
            seed_accounts.push((crank, acct));
            seed_accounts
        })
        .await;
        assert_eq!(replayed, vec![wrapped]);
        let cranker = engine.authority();

        // Direct top-level replay fails the `CRANK_PROGRAM_ID` sysvar check.
        assert_eq!(
            instruction_error(engine.execute(&[sysvar_ix]).await),
            InstructionError::IncorrectAuthority
        );
        // Wrapped execution via `Trigger` + `ExecuteCrank` succeeds.
        for nonce in 0..2 {
            engine
                .execute(&[trigger(crank, cranker, nonce), replayed[0].clone()])
                .await
                .unwrap();
        }
        assert_eq!(count(&engine, counter), 2);
        engine.close().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn crank_signer_and_security_gates_are_enforced() {
        let (user, task_id, counter) = (Pubkey::new_unique(), 7i64, Pubkey::new_unique());
        let crank_good = crank_pubkey(&user, task_id);
        let (crank_unsigned, crank_foreign, crank_non_hydra) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let crank_other_task = crank_pubkey(&user, task_id + 1);

        let signer = crank_signer_pda(&user);
        let task = vec![
            Instruction::new_with_bytes(
                CHECK_SIGNER_ID,
                &[],
                vec![AccountMeta::new_readonly(signer, true)],
            ),
            transfer(SOURCE, counter, 1),
        ];
        let exec_good = execute_crank_instruction(crank_good, user, task_id, &task).unwrap();

        let mut replayed = Vec::new();
        let engine = start_engine(counter, None, |validator| {
            let good_acct = hydra_crank_account(
                validator,
                task_crank_seed(&user, task_id),
                1,
                Some(&exec_good),
            );
            replayed = scheduled_ixs_from_crank(good_acct.data()).unwrap();
            vec![
                (crank_good, good_acct),
                (
                    crank_unsigned,
                    hydra_crank_account(validator, task_crank_seed(&user, task_id), 0, None),
                ),
                (
                    crank_foreign,
                    hydra_crank_account(
                        Pubkey::new_unique(),
                        task_crank_seed(&user, task_id),
                        1,
                        None,
                    ),
                ),
                (
                    crank_non_hydra,
                    AccountSharedData::new(1_000_000, CRANK_HEADER_SIZE, &NOOP_ID),
                ),
                (
                    crank_other_task,
                    hydra_crank_account(validator, task_crank_seed(&user, task_id + 1), 1, None),
                ),
            ]
        })
        .await;
        assert_eq!(replayed, vec![exec_good.clone()]);
        let cranker = engine.authority();

        for nonce in 0..2 {
            engine
                .execute(&[trigger(crank_good, cranker, nonce), replayed[0].clone()])
                .await
                .unwrap();
        }
        assert_eq!(count(&engine, counter), 2);

        let mut with_tx_signer = exec_good.clone();
        with_tx_signer.accounts.push(AccountMeta::new(cranker, true));
        let mut cpi_accounts = exec_good.accounts.clone();
        cpi_accounts.push(AccountMeta::new_readonly(CRANK_PROGRAM_ID, false));
        let cpi_ix = Instruction::new_with_bytes(
            CPI_CALLER_ID,
            &wincode::serialize(&exec_good).unwrap(),
            cpi_accounts,
        );
        let noop = Instruction::new_with_bytes(NOOP_ID, &[], vec![]);

        let bad_cases: Vec<(Vec<Instruction>, InstructionError)> = vec![
            (
                vec![exec_good.clone()],
                InstructionError::InvalidInstructionData,
            ),
            (
                vec![noop.clone(), exec_good.clone()],
                InstructionError::InvalidInstructionData,
            ),
            (
                vec![trigger(crank_unsigned, cranker, 0), noop, exec_good.clone()],
                InstructionError::InvalidInstructionData,
            ),
            (
                vec![trigger(crank_good, cranker, 9), replayed[0].clone(), replayed[0].clone()],
                InstructionError::InvalidInstructionData,
            ),
            (
                vec![trigger(crank_non_hydra, cranker, 0), exec_good.clone()],
                InstructionError::InvalidAccountOwner,
            ),
            (
                vec![trigger(crank_unsigned, cranker, 0), exec_good.clone()],
                InstructionError::IncorrectAuthority,
            ),
            (
                vec![trigger(crank_foreign, cranker, 0), exec_good.clone()],
                InstructionError::IncorrectAuthority,
            ),
            (
                vec![trigger(crank_other_task, cranker, 0), exec_good.clone()],
                InstructionError::InvalidSeeds,
            ),
            (
                vec![trigger(crank_unsigned, cranker, 0), with_tx_signer],
                InstructionError::PrivilegeEscalation,
            ),
            (
                vec![trigger(crank_unsigned, cranker, 0), cpi_ix],
                InstructionError::IncorrectProgramId,
            ),
        ];
        for (ixs, expected) in bad_cases {
            assert_eq!(
                instruction_error(engine.execute(ixs.as_slice()).await),
                expected
            );
        }
        assert_eq!(count(&engine, counter), 2);
        engine.close().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn execute_crank_rejects_instructions_schedule_task_would_reject() {
        let (user, task_id, counter) = (Pubkey::new_unique(), 99i64, Pubkey::new_unique());
        let crank = crank_pubkey(&user, task_id);
        let engine = start_engine(counter, None, |validator| {
            vec![(
                crank,
                hydra_crank_account(validator, task_crank_seed(&user, task_id), 1, None),
            )]
        })
        .await;
        let cranker = engine.authority();

        let cases = [
            (
                execute_crank_instruction(
                    crank,
                    user,
                    task_id,
                    &[Instruction::new_with_bytes(
                        CHECK_SIGNER_ID,
                        &[],
                        vec![AccountMeta::new(crank_signer_pda(&user), true)],
                    )],
                )
                .unwrap(),
                InstructionError::Immutable,
            ),
            (
                execute_crank_instruction(
                    crank,
                    user,
                    task_id,
                    &[Instruction::new_with_bytes(
                        CHECK_SIGNER_ID,
                        &[],
                        vec![AccountMeta::new_readonly(
                            crank_signer_pda(&Pubkey::new_unique()),
                            true,
                        )],
                    )],
                )
                .unwrap(),
                InstructionError::MissingRequiredSignature,
            ),
            (
                execute_crank_instruction(
                    crank,
                    user,
                    task_id,
                    &[Instruction::new_with_bytes(CRANK_PROGRAM_ID, &[], vec![])],
                )
                .unwrap(),
                InstructionError::IncorrectProgramId,
            ),
            (
                Instruction::new_with_wincode(
                    CRANK_PROGRAM_ID,
                    &CrankInstruction::ExecuteCrank {
                        authority: user,
                        task_id,
                        instructions: vec![],
                    },
                    vec![],
                ),
                InstructionError::InvalidInstructionData,
            ),
        ];
        for (exec, expected) in cases {
            assert_eq!(
                instruction_error(engine.execute(&[trigger(crank, cranker, 0), exec]).await),
                expected
            );
        }
        assert_eq!(count(&engine, counter), 0);
        engine.close().await;
    }

    /// End-to-end test against the real `hydra-ephemeral` ELF (`eHyd5...`):
    /// runs real `Create`, `scheduled_ixs_from_crank`, and `Trigger` + `ExecuteCrank`
    /// for both unsigned `Sysvar1nstructions` tasks and `crank_signer_pda` tasks.
    #[tokio::test]
    #[serial_test::serial]
    #[ignore = "requires HYDRA_EPHEMERAL_SO"]
    async fn real_hydra_ephemeral_create_and_trigger_roundtrip() {
        use hydra_api::instruction::{CreateArgs, SchedMeta, ScheduledIx, ephemeral};
        use magic_program_api::MAGIC_ACCOUNT_VAULT_PUBKEY;
        use solana_sdk_ids::system_program;

        let hydra_elf =
            std::fs::read(std::env::var("HYDRA_EPHEMERAL_SO").expect("HYDRA_EPHEMERAL_SO env var"))
                .expect("read HYDRA_EPHEMERAL_SO");
        let (sysvar_ix, mut seed_accounts) = unsigned_sysvar_ix();
        let (counter_a, counter_b) = (Pubkey::new_unique(), Pubkey::new_unique());
        let mut engine = start_engine(counter_a, Some(hydra_elf), |_| {
            seed_accounts.push((
                MAGIC_ACCOUNT_VAULT_PUBKEY,
                AccountSharedData::new(1_000_000, 0, &system_program::ID),
            ));
            seed_accounts.push((counter_b, AccountSharedData::new(1_000_000, 8, &V42_ID)));
            seed_accounts
        })
        .await;
        let validator = engine.authority();
        let user = Pubkey::new_unique();

        let runs = [
            (
                1001i64,
                vec![sysvar_ix, transfer(SOURCE, counter_a, 1)],
                counter_a,
            ),
            (
                1002i64,
                vec![
                    Instruction::new_with_bytes(
                        CHECK_SIGNER_ID,
                        &[],
                        vec![AccountMeta::new_readonly(crank_signer_pda(&user), true)],
                    ),
                    transfer(SOURCE, counter_b, 1),
                ],
                counter_b,
            ),
        ];

        for (task_id, task, counter) in runs {
            let crank = crank_pubkey(&user, task_id);
            let wrapped = execute_crank_instruction(crank, user, task_id, &task).unwrap();
            let metas: Vec<SchedMeta> = wrapped
                .accounts
                .iter()
                .map(|m| SchedMeta {
                    pubkey: m.pubkey.to_bytes(),
                    is_writable: m.is_writable,
                })
                .collect();
            let scheduled = [ScheduledIx {
                program_id: wrapped.program_id.to_bytes(),
                metas: &metas,
                data: &wrapped.data,
            }];
            let create = ephemeral::create(
                validator,
                crank,
                &CreateArgs {
                    seed: task_crank_seed(&user, task_id),
                    authority: validator.to_bytes(),
                    start_slot: 0,
                    interval_slots: 1,
                    remaining: 1,
                    priority_tip: 0,
                    cu_limit: 0,
                    scheduled: &scheduled,
                },
            );
            engine.execute(&[create]).await.unwrap();

            let crank_acct = engine.get_account(crank).expect("created hydra crank");
            let replayed = scheduled_ixs_from_crank(crank_acct.data()).unwrap();
            assert_eq!(replayed, vec![wrapped]);

            let trig = ephemeral::trigger(crank, validator);
            let mut tampered = replayed[0].clone();
            tampered.data[4] ^= 1;
            assert!(engine.execute(&[trig.clone(), tampered]).await.is_err());

            engine.execute(&[trig.clone(), replayed[0].clone()]).await.unwrap();
            assert_eq!(count(&engine, counter), 1);

            engine.advance(1).await;
            assert_eq!(
                instruction_error(engine.execute(&[trig, replayed[0].clone()]).await),
                InstructionError::Custom(hydra_api::HydraError::Exhausted as u32)
            );
        }
        engine.close().await;
    }
}
