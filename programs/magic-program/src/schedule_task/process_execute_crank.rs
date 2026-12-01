use std::mem::offset_of;

use hydra_api::{
    CRANK_HEADER_SIZE,
    consts::{MAX_ACCOUNTS, MAX_INSTRUCTIONS, ix::TRIGGER},
    state::Crank,
};
use magic_program_api::{CRANK_PROGRAM_ID, instruction::CompiledCrankInstruction};
use solana_instruction::{
    AccountMeta, Instruction, TRANSACTION_LEVEL_STACK_HEIGHT, error::InstructionError,
};
use solana_log_collector::ic_msg;
use solana_program_runtime::invoke_context::InvokeContext;
use solana_pubkey::Pubkey;

use crate::{
    crank::{HYDRA_PROGRAM_ID, LEGACY_CRANK_CU_LIMIT, task_crank_seed},
    schedule_task::validate_cranks_instructions,
    utils::accounts::get_instruction_pubkey_with_idx,
    validator::authority as validator_authority,
};

const CRANK_AUTHORITY: usize = offset_of!(Crank, authority);
const CRANK_SEED: usize = offset_of!(Crank, seed);
const CRANK_CU_LIMIT: usize = offset_of!(Crank, cu_limit);
const CRANK_AUTHORITY_SIGNER: usize = offset_of!(Crank, authority_signer);

/// Executes the unsigned compiled instructions of a self-scheduled legacy
/// `ScheduleTask` CPI via CPI from `CRANK_PROGRAM_ID`.
///
/// **Backward-compatibility shim (temporary):** remove together with
/// `CrankEntrypoint` and `CrankInstruction` once all callers migrate to direct
/// Hydra cranks.
pub(crate) fn process_execute_crank(
    invoke_context: &mut InvokeContext<'_, '_>,
    authority: &Pubkey,
    task_id: i64,
    compiled_instructions: Vec<CompiledCrankInstruction>,
) -> Result<(), InstructionError> {
    let instructions =
        validate_and_decode(invoke_context, authority, task_id, compiled_instructions)?;
    validate_cranks_instructions(invoke_context, &instructions)?;

    let len = instructions.len();
    for ix in instructions {
        invoke_context.native_invoke_as(CRANK_PROGRAM_ID, ix, &[])?;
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
        ic_msg!(invoke_context, "ExecuteCrank ERR: must be top-level");
        return Err(InstructionError::IncorrectProgramId);
    }

    let num_accounts = current.get_number_of_instruction_accounts();
    for idx in 0..num_accounts {
        if current.is_instruction_account_signer(idx)? {
            ic_msg!(invoke_context, "ExecuteCrank ERR: cannot carry tx signers");
            return Err(InstructionError::PrivilegeEscalation);
        }
    }

    // Walk back to the preceding top-level instruction so CPIs inside Hydra
    // `Trigger` do not break lookup.
    let trigger = (0..current.get_index_in_trace())
        .rev()
        .find_map(|idx| {
            let ix = tc.get_instruction_context_at_index_in_trace(idx).ok()?;
            (ix.get_stack_height() == TRANSACTION_LEVEL_STACK_HEIGHT).then_some(ix)
        })
        .ok_or(InstructionError::InvalidInstructionData)?;
    if trigger.get_program_key()? != &HYDRA_PROGRAM_ID
        || trigger.get_instruction_data().first() != Some(&TRIGGER)
    {
        ic_msg!(
            invoke_context,
            "ExecuteCrank ERR: must follow hydra Trigger"
        );
        return Err(InstructionError::InvalidInstructionData);
    }

    {
        let account = trigger.try_borrow_instruction_account(0)?;
        let data = account.get_data();
        if account.get_owner() != &HYDRA_PROGRAM_ID {
            return Err(InstructionError::InvalidAccountOwner);
        }
        if data.len() < CRANK_HEADER_SIZE {
            return Err(InstructionError::InvalidAccountData);
        }
        if data[CRANK_AUTHORITY..CRANK_AUTHORITY + 32] != validator_authority().to_bytes()
            || data[CRANK_AUTHORITY_SIGNER] != 1
        {
            return Err(InstructionError::IncorrectAuthority);
        }
        if data[CRANK_CU_LIMIT..CRANK_CU_LIMIT + 4] != LEGACY_CRANK_CU_LIMIT.to_le_bytes() {
            return Err(InstructionError::InvalidAccountData);
        }
        if data[CRANK_SEED..CRANK_SEED + 32] != task_crank_seed(authority, task_id) {
            return Err(InstructionError::InvalidSeeds);
        }
    }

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
                is_signer: false,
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
    use magic_program_api::{
        args::{ScheduleTaskArgs, TaskRequest},
        instruction::CrankInstruction,
    };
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
        magicblock_processor::{CrankEntrypoint, Entrypoint},
        utils::{accounts::get_instruction_account_with_idx, instruction_utils::InstructionUtils},
    };

    const CRANK_REGION_LEN: usize = offset_of!(HydraCrankHeader, region_len);
    const CHECK_SYSVAR_ID: Pubkey = Pubkey::new_from_array([72; 32]);
    const CPI_CALLER_ID: Pubkey = Pubkey::new_from_array([73; 32]);
    const NOOP_ID: Pubkey = Pubkey::new_from_array([74; 32]);
    const SOURCE: Pubkey = Pubkey::from_str_const("Source1111111111111111111111111111111111111");

    // Mirrors `hydra-ephemeral` `Trigger`'s byte-for-byte `verify_followup`
    // check, optionally making a CPI when `data[1] == 1`.
    declare_process_instruction!(TriggerStub, 1, |invoke_context| {
        let do_cpi = {
            let tc = &*invoke_context.transaction_context;
            let cr_acc = get_instruction_account_with_idx(tc, 0)?;
            let sv_acc = get_instruction_account_with_idx(tc, 2)?;
            let (cr, sv) = (cr_acc.borrow()?, sv_acc.borrow()?);
            let (cr, sv) = (cr.data(), sv.data());
            if cr.len() < CRANK_HEADER_SIZE || sv.len() < 4 {
                return Err(InstructionError::InvalidAccountData);
            }
            let len = u16::from_le_bytes([cr[CRANK_REGION_LEN], cr[CRANK_REGION_LEN + 1]]) as usize;
            if len > 0 {
                let target = u16::from_le_bytes([sv[sv.len() - 2], sv[sv.len() - 1]]) as usize + 1;
                if target >= u16::from_le_bytes([sv[0], sv[1]]) as usize {
                    return Err(InstructionError::InvalidInstructionData);
                }
                let start = u16::from_le_bytes([sv[2 + 2 * target], sv[3 + 2 * target]]) as usize;
                if start + len > sv.len() - 2
                    || CRANK_HEADER_SIZE + len > cr.len()
                    || sv[start..start + len] != cr[CRANK_HEADER_SIZE..CRANK_HEADER_SIZE + len]
                {
                    return Err(InstructionError::InvalidInstructionData);
                }
            }
            tc.get_current_instruction_context()?.get_instruction_data().get(1) == Some(&1)
        };
        if do_cpi {
            invoke_context.native_invoke_as(
                HYDRA_PROGRAM_ID,
                Instruction::new_with_bytes(NOOP_ID, &[], vec![]),
                &[],
            )?;
        }
        Ok(())
    });

    // Unsigned callee verifying `current_ix.program_id == CRANK_PROGRAM_ID`.
    declare_process_instruction!(CheckSysvarCrank, 1, |invoke_context| {
        let tc = &*invoke_context.transaction_context;
        let ix = tc.get_current_instruction_context()?;
        for i in 0..ix.get_number_of_instruction_accounts() {
            if ix.is_instruction_account_signer(i)? {
                return Err(InstructionError::PrivilegeEscalation);
            }
        }
        let sv_acc = get_instruction_account_with_idx(tc, 1)?;
        let sv = sv_acc.borrow()?;
        let (mut sv_data, mut lamports, owner) = (sv.data().to_vec(), 0u64, Pubkey::default());
        let sv_info = AccountInfo::new(
            &instructions_sysvar::ID,
            false,
            false,
            &mut lamports,
            &mut sv_data,
            &owner,
            false,
        );
        let cur = load_current_index_checked(&sv_info)
            .and_then(|i| load_instruction_at_checked(usize::from(i), &sv_info))
            .map_err(|_| InstructionError::InvalidAccountData)?;
        if cur.program_id != CRANK_PROGRAM_ID {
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

    declare_process_instruction!(NoopProgram, 1, |_ctx| { Ok(()) });

    fn crank_account(
        authority: Pubkey,
        seed: [u8; 32],
        authority_signer: u8,
        cu_limit: u32,
        template: Option<&Instruction>,
    ) -> AccountSharedData {
        let mut data = vec![0u8; CRANK_HEADER_SIZE];
        data[CRANK_AUTHORITY..CRANK_AUTHORITY + 32].copy_from_slice(authority.as_ref());
        data[CRANK_SEED..CRANK_SEED + 32].copy_from_slice(&seed);
        data[CRANK_CU_LIMIT..CRANK_CU_LIMIT + 4].copy_from_slice(&cu_limit.to_le_bytes());
        data[CRANK_AUTHORITY_SIGNER] = authority_signer;
        if let Some(ix) = template {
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
        let mut acc = AccountSharedData::new(1_000_000, data.len(), &HYDRA_PROGRAM_ID);
        solana_account::WritableAccount::data_as_mut_slice(&mut acc).copy_from_slice(&data);
        acc
    }

    fn trigger(crank: Pubkey, cranker: Pubkey, do_cpi: bool, nonce: u8) -> Instruction {
        let mut accounts = vec![
            AccountMeta::new(crank, false),
            AccountMeta::new(cranker, true),
            AccountMeta::new_readonly(instructions_sysvar::ID, false),
        ];
        if do_cpi {
            accounts.push(AccountMeta::new_readonly(NOOP_ID, false));
        }
        Instruction::new_with_bytes(
            HYDRA_PROGRAM_ID,
            &[TRIGGER, u8::from(do_cpi), nonce],
            accounts,
        )
    }

    fn count(engine: &TestEngine, counter: Pubkey) -> u64 {
        u64::from_le_bytes(engine.get_account(counter).unwrap().data()[..8].try_into().unwrap())
    }

    fn ix_err(result: Result<(), TransactionError>) -> InstructionError {
        match result {
            Err(TransactionError::InstructionError(_, err)) => err,
            other => panic!("expected InstructionError, got {other:?}"),
        }
    }

    async fn start_engine(
        counter: Pubkey,
        build_accounts: impl FnOnce(Pubkey) -> Vec<(Pubkey, AccountSharedData)>,
    ) -> TestEngine {
        let dirs = Dirs::default();
        let mut builder = keeper_builder(&dirs);
        let validator = builder.authority.pubkey();
        builder
            .builtins
            .insert(magic_program_api::ID, (Entrypoint::vm, Entrypoint::codegen));
        builder
            .builtins
            .insert(HYDRA_PROGRAM_ID, (TriggerStub::vm, TriggerStub::codegen));
        builder.builtins.insert(
            CRANK_PROGRAM_ID,
            (CrankEntrypoint::vm, CrankEntrypoint::codegen),
        );
        builder.builtins.insert(
            CHECK_SYSVAR_ID,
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
    async fn unsigned_sysvar_crank_program_check_succeeds_even_after_trigger_cpi() {
        let (payer, task_id, counter, state) = (
            Pubkey::new_unique(),
            42i64,
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let crank = crank_pubkey(&payer, task_id);
        let sysvar_ix = Instruction::new_with_bytes(
            CHECK_SYSVAR_ID,
            &[1, 2, 3, 4],
            vec![
                AccountMeta::new(state, false),
                AccountMeta::new_readonly(instructions_sysvar::ID, false),
            ],
        );
        let wrapped = execute_crank_instruction(
            crank,
            payer,
            task_id,
            &[sysvar_ix.clone(), transfer(SOURCE, counter, 1)],
        )
        .unwrap();

        let mut replayed = Vec::new();
        let engine = start_engine(counter, |validator| {
            let acct = crank_account(
                validator,
                task_crank_seed(&payer, task_id),
                1,
                LEGACY_CRANK_CU_LIMIT,
                Some(&wrapped),
            );
            replayed = scheduled_ixs_from_crank(acct.data()).unwrap();
            vec![
                (
                    state,
                    AccountSharedData::new(1_000_000, 0, &CHECK_SYSVAR_ID),
                ),
                (crank, acct),
            ]
        })
        .await;
        assert_eq!(replayed, vec![wrapped]);
        let cranker = engine.authority();

        assert_eq!(
            ix_err(engine.execute(&[sysvar_ix]).await),
            InstructionError::IncorrectAuthority
        );
        for (nonce, do_cpi) in [(0, false), (1, true)] {
            engine
                .execute(&[trigger(crank, cranker, do_cpi, nonce), replayed[0].clone()])
                .await
                .unwrap();
        }
        assert_eq!(count(&engine, counter), 2);
        engine.close().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn security_gates_and_predeploy_crank_isolation() {
        use InstructionError::*;
        let (user, task_id, counter) = (Pubkey::new_unique(), 7i64, Pubkey::new_unique());
        let crank_good = crank_pubkey(&user, task_id);
        let [c_any, c_unsig, c_foreign, c_owner, c_predeploy, c_other] =
            std::array::from_fn(|_| Pubkey::new_unique());
        let exec =
            execute_crank_instruction(crank_good, user, task_id, &[transfer(SOURCE, counter, 1)])
                .unwrap();

        let engine = start_engine(counter, |v| {
            let seed = task_crank_seed(&user, task_id);
            vec![
                (
                    crank_good,
                    crank_account(v, seed, 1, LEGACY_CRANK_CU_LIMIT, Some(&exec)),
                ),
                (
                    c_any,
                    crank_account(v, seed, 1, LEGACY_CRANK_CU_LIMIT, None),
                ),
                (
                    c_unsig,
                    crank_account(v, seed, 0, LEGACY_CRANK_CU_LIMIT, None),
                ),
                (
                    c_foreign,
                    crank_account(Pubkey::new_unique(), seed, 1, LEGACY_CRANK_CU_LIMIT, None),
                ),
                (
                    c_owner,
                    AccountSharedData::new(1_000_000, CRANK_HEADER_SIZE, &NOOP_ID),
                ),
                // Pre-deploy / non-legacy crank created with `cu_limit == 0`.
                (c_predeploy, crank_account(v, seed, 1, 0, None)),
                (
                    c_other,
                    crank_account(
                        v,
                        task_crank_seed(&user, task_id + 1),
                        1,
                        LEGACY_CRANK_CU_LIMIT,
                        None,
                    ),
                ),
            ]
        })
        .await;
        let cranker = engine.authority();
        let trig = |c, n| trigger(c, cranker, false, n);

        let mut with_signer = exec.clone();
        with_signer.accounts.push(AccountMeta::new(cranker, true));
        let mut cpi_accs = exec.accounts.clone();
        cpi_accs.push(AccountMeta::new_readonly(CRANK_PROGRAM_ID, false));
        let cpi_ix = Instruction::new_with_bytes(
            CPI_CALLER_ID,
            &wincode::serialize(&exec).unwrap(),
            cpi_accs,
        );
        let noop = Instruction::new_with_bytes(NOOP_ID, &[], vec![]);
        let nested = execute_crank_instruction(
            crank_good,
            user,
            task_id,
            &[Instruction::new_with_bytes(CRANK_PROGRAM_ID, &[], vec![])],
        )
        .unwrap();
        let empty = Instruction::new_with_wincode(
            CRANK_PROGRAM_ID,
            &CrankInstruction::ExecuteCrank {
                authority: user,
                task_id,
                instructions: vec![],
            },
            vec![],
        );

        let bad: Vec<(Vec<Instruction>, InstructionError)> = vec![
            (vec![exec.clone()], InvalidInstructionData),
            (vec![noop.clone(), exec.clone()], InvalidInstructionData),
            (
                vec![trig(c_unsig, 0), noop, exec.clone()],
                InvalidInstructionData,
            ),
            (
                vec![trig(crank_good, 9), exec.clone(), exec.clone()],
                InvalidInstructionData,
            ),
            (vec![trig(c_owner, 0), exec.clone()], InvalidAccountOwner),
            (vec![trig(c_unsig, 0), exec.clone()], IncorrectAuthority),
            (vec![trig(c_foreign, 0), exec.clone()], IncorrectAuthority),
            (vec![trig(c_predeploy, 0), exec.clone()], InvalidAccountData),
            (vec![trig(c_other, 0), exec.clone()], InvalidSeeds),
            (vec![trig(c_unsig, 0), with_signer], PrivilegeEscalation),
            (vec![trig(c_unsig, 0), cpi_ix], IncorrectProgramId),
            (vec![trig(c_any, 1), nested], IncorrectProgramId),
            (vec![trig(c_any, 2), empty], InvalidInstructionData),
        ];
        for (ixs, expected) in bad {
            assert_eq!(ix_err(engine.execute(ixs.as_slice()).await), expected);
        }
        assert_eq!(count(&engine, counter), 0);
        engine.close().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn schedule_task_sets_legacy_only_for_self_scheduled_cpi() {
        let engine = start_engine(Pubkey::new_unique(), |_| vec![]).await;
        let payer = engine.authority();
        let mut rx = engine.transactions().subscribe_service_messages().unwrap();

        let sched = |task_id: i64, instructions: Vec<Instruction>| {
            InstructionUtils::schedule_task_instruction(
                &payer,
                ScheduleTaskArgs {
                    task_id,
                    execution_interval_millis: 1000,
                    iterations: 1,
                    instructions,
                },
            )
        };
        let via_cpi = |inner: Instruction| {
            let mut accounts = inner.accounts.clone();
            accounts.push(AccountMeta::new_readonly(magic_program_api::ID, false));
            Instruction::new_with_bytes(
                CPI_CALLER_ID,
                &wincode::serialize(&inner).unwrap(),
                accounts,
            )
        };
        let self_ix = Instruction::new_with_bytes(CPI_CALLER_ID, &[1], vec![]);
        let other_ix = Instruction::new_with_bytes(NOOP_ID, &[2], vec![]);

        for (ix, expected) in [
            (sched(1, vec![self_ix.clone()]), false),
            (via_cpi(sched(2, vec![other_ix.clone()])), false),
            (via_cpi(sched(3, vec![self_ix.clone(), other_ix])), false),
            (via_cpi(sched(4, vec![self_ix])), true),
        ] {
            engine.execute(&[ix]).await.unwrap();
            let TaskRequest::Schedule(req) = wincode::deserialize(&rx.try_recv().unwrap()).unwrap()
            else {
                panic!("expected Schedule");
            };
            assert_eq!(req.legacy, expected, "task {}", req.id);
        }

        let oversized = Instruction::new_with_bytes(
            CPI_CALLER_ID,
            &[],
            (0..25)
                .map(|_| AccountMeta::new_readonly(Pubkey::new_unique(), false))
                .collect(),
        );
        assert_eq!(
            ix_err(engine.execute(&[via_cpi(sched(5, vec![oversized]))]).await),
            InstructionError::InvalidInstructionData
        );
        engine.close().await;
    }
}
