use magic_program_api::{
    MAGIC_ACCOUNT_PROGRAM_ID, OUTBOX_INTENT_PROGRAM_ID,
    instruction::{
        CallbackInstruction, MagicAccountInstruction, MagicBlockInstruction,
        OutboxIntentInstruction,
    },
};
use solana_instruction::error::InstructionError;
use solana_log_collector::ic_msg;
use solana_program_runtime::{declare_process_instruction, invoke_context::InvokeContext};
use wincode::{SchemaRead, config::DefaultConfig};

use crate::{
    errors::MagicBlockProgramError,
    magic_accounts::{
        process_close_magic_account, process_close_magic_ata, process_create_magic_account,
        process_create_magic_ata, process_resize_magic_account,
    },
    outbox_intent::{
        process_close_outbox_intent::process_close_outbox_intent,
        process_create_outbox_intent::process_create_outbox_intent,
        process_scheduled_commit_sent::process_scheduled_commit_sent,
        process_set_intent_execution_stage::{
            process_remove_action_callbacks, process_update_outbox_intent,
        },
    },
    schedule_task::{process_cancel_task, process_schedule_task},
    schedule_transactions::{
        ProcessScheduleCommitOptions, process_accept_scheduled_commits,
        process_add_action_callback, process_execute_callback, process_schedule_commit,
        process_schedule_intent_bundle,
    },
};

pub const DEFAULT_COMPUTE_UNITS: u64 = 150;

/// Rejects an instruction whose account-composition handler was removed.
///
/// The discriminants are retained so existing clients still deserialize and get
/// a defined error rather than a decode failure, but the engine composes
/// accounts now, so nothing here can service them.
fn composition_removed(
    invoke_context: &InvokeContext<'_, '_>,
    instruction: &str,
) -> Result<(), InstructionError> {
    ic_msg!(
        invoke_context,
        "{} is no longer supported: account composition is handled by the engine",
        instruction
    );
    Err(MagicBlockProgramError::AccountCompositionRemoved.into())
}

fn deserialize_instruction<T>(
    invoke_context: &mut InvokeContext<'_, '_>,
) -> Result<T, InstructionError>
where
    T: for<'de> SchemaRead<'de, DefaultConfig, Dst = T>,
{
    wincode::deserialize(
        invoke_context
            .transaction_context
            .get_current_instruction_context()?
            .get_instruction_data(),
    )
    .map_err(|_| InstructionError::InvalidInstructionData)
}

declare_process_instruction!(Entrypoint, DEFAULT_COMPUTE_UNITS, |invoke_context| {
    use MagicBlockInstruction::*;
    let instruction = deserialize_instruction(invoke_context)?;

    let transaction_context = &invoke_context.transaction_context;
    let instruction_context = transaction_context.get_current_instruction_context()?;
    let signers = instruction_context.get_signers()?;

    match instruction {
        ModifyAccounts { .. } => composition_removed(invoke_context, "ModifyAccounts"),
        ScheduleCommit => process_schedule_commit(
            signers,
            invoke_context,
            ProcessScheduleCommitOptions { request_undelegation: false },
        ),
        ScheduleCommitAndUndelegate => process_schedule_commit(
            signers,
            invoke_context,
            ProcessScheduleCommitOptions { request_undelegation: true },
        ),
        CreateMagicAta { wallet_owner } => {
            process_create_magic_ata(invoke_context, transaction_context, wallet_owner)
        }
        CloseMagicAta => process_close_magic_ata(invoke_context, transaction_context),
        AcceptScheduleCommits => process_accept_scheduled_commits(signers, invoke_context),
        ScheduledCommitSent(_) => {
            ic_msg!(
                invoke_context,
                "Deprecated MagicBlockInstruction::ScheduledCommitSent; migrate to OutboxIntentInstruction::ScheduledCommitSent via program {}",
                OUTBOX_INTENT_PROGRAM_ID
            );
            Err(InstructionError::InvalidInstructionData)
        }
        SetIntentExecutionStage { .. } => {
            ic_msg!(
                invoke_context,
                "Deprecated MagicBlockInstruction::SetIntentExecutionStage; migrate to OutboxIntentInstruction::SetIntentExecutionStage via program {}",
                OUTBOX_INTENT_PROGRAM_ID
            );
            Err(InstructionError::InvalidInstructionData)
        }
        CloseOutboxIntent(_) => {
            ic_msg!(
                invoke_context,
                "Deprecated MagicBlockInstruction::CloseOutboxIntent; migrate to OutboxIntentInstruction::CloseOutboxIntent via program {}",
                OUTBOX_INTENT_PROGRAM_ID
            );
            Err(InstructionError::InvalidInstructionData)
        }
        ScheduleBaseIntent(args) => {
            process_schedule_intent_bundle(signers, invoke_context, args.into(), false)
        }
        ScheduleIntentBundle(args) => {
            process_schedule_intent_bundle(signers, invoke_context, args, true)
        }
        ScheduleTask(args) => process_schedule_task(signers, invoke_context, args),
        CancelTask { task_id } => process_cancel_task(signers, invoke_context, task_id),
        DisableExecutableCheck => Ok(()),
        EnableExecutableCheck => Ok(()),
        CreateMagicAccount { data_len } => {
            ic_msg!(
                invoke_context,
                "Deprecated MagicBlockInstruction::CreateMagicAccount; migrate to MagicAccountInstruction::CreateMagicAccount via program {}",
                MAGIC_ACCOUNT_PROGRAM_ID
            );
            process_create_magic_account(invoke_context, transaction_context, data_len)
        }
        ResizeMagicAccount { new_data_len } => {
            ic_msg!(
                invoke_context,
                "Deprecated MagicBlockInstruction::ResizeMagicAccount; migrate to MagicAccountInstruction::ResizeMagicAccount via program {}",
                MAGIC_ACCOUNT_PROGRAM_ID
            );
            process_resize_magic_account(invoke_context, transaction_context, new_data_len)
        }
        CloseMagicAccount => {
            ic_msg!(
                invoke_context,
                "Deprecated MagicBlockInstruction::CloseMagicAccount; migrate to MagicAccountInstruction::CloseMagicAccount via program {}",
                MAGIC_ACCOUNT_PROGRAM_ID
            );
            process_close_magic_account(invoke_context, transaction_context)
        }
        AddActionCallback(args) => process_add_action_callback(signers, invoke_context, args),
        EvictAccount { .. } => composition_removed(invoke_context, "EvictAccount"),
        _ExecuteCrank => {
            solana_log_collector::ic_msg!(
                invoke_context,
                "ExecuteCrank is no longer supported: crank execution is handled by hydra"
            );
            Err(InstructionError::InvalidInstructionData)
        }
        Noop(_) => Ok(()),
        CloneAccount { .. } => composition_removed(invoke_context, "CloneAccount"),
        CloneAccountInit { .. } => composition_removed(invoke_context, "CloneAccountInit"),
        CloneAccountContinue { .. } => composition_removed(invoke_context, "CloneAccountContinue"),
        CleanupPartialClone { .. } => composition_removed(invoke_context, "CleanupPartialClone"),
        FinalizeProgramFromBuffer { .. } => {
            composition_removed(invoke_context, "FinalizeProgramFromBuffer")
        }
        SetProgramAuthority { .. } => composition_removed(invoke_context, "SetProgramAuthority"),
        FinalizeV1ProgramFromBuffer { .. } => {
            composition_removed(invoke_context, "FinalizeV1ProgramFromBuffer")
        }
    }
});

declare_process_instruction!(
    CallbackEntrypoint,
    DEFAULT_COMPUTE_UNITS,
    |invoke_context| {
        let instruction: CallbackInstruction = deserialize_instruction(invoke_context)?;
        let transaction_context = &invoke_context.transaction_context;
        let instruction_context = transaction_context.get_current_instruction_context()?;
        let signers = instruction_context.get_signers()?;

        match instruction {
            CallbackInstruction::ExecuteCallback { instruction }
            | CallbackInstruction::ExecuteIntentCallback { instruction, .. } => {
                process_execute_callback(signers, invoke_context, instruction)
            }
        }
    }
);

declare_process_instruction!(
    MagicAccountEntrypoint,
    DEFAULT_COMPUTE_UNITS,
    |invoke_context| {
        let instruction: MagicAccountInstruction = deserialize_instruction(invoke_context)?;
        let transaction_context = &invoke_context.transaction_context;

        match instruction {
            MagicAccountInstruction::CreateMagicAccount { data_len } => {
                process_create_magic_account(invoke_context, transaction_context, data_len)
            }
            MagicAccountInstruction::ResizeMagicAccount { new_data_len } => {
                process_resize_magic_account(invoke_context, transaction_context, new_data_len)
            }
            MagicAccountInstruction::CloseMagicAccount => {
                process_close_magic_account(invoke_context, transaction_context)
            }
        }
    }
);

declare_process_instruction!(
    OutboxIntentEntrypoint,
    DEFAULT_COMPUTE_UNITS,
    |invoke_context| {
        let instruction: OutboxIntentInstruction = deserialize_instruction(invoke_context)?;

        let transaction_context = &invoke_context.transaction_context;
        let instruction_context = transaction_context.get_current_instruction_context()?;
        let signers = instruction_context.get_signers()?;

        match instruction {
            OutboxIntentInstruction::CreateOutboxIntent { data } => {
                process_create_outbox_intent(signers, invoke_context, data)
            }
            OutboxIntentInstruction::CloseOutboxIntent(id) => {
                process_close_outbox_intent(signers, invoke_context, id)
            }
            OutboxIntentInstruction::SetIntentExecutionStage {
                intent_id,
                stage,
                recovery_commit_nonces,
            } => process_update_outbox_intent(
                signers,
                invoke_context,
                intent_id,
                Some((stage, recovery_commit_nonces)),
                None,
            ),
            OutboxIntentInstruction::ScheduledCommitSent(receipt) => {
                process_scheduled_commit_sent(signers, invoke_context, receipt)
            }
            OutboxIntentInstruction::RemoveActionCallbacks { intent_id, action_ids } => {
                process_remove_action_callbacks(signers, invoke_context, intent_id, action_ids)
            }
            OutboxIntentInstruction::UpdateOutboxIntent { intent_id, stage, changes } => {
                process_update_outbox_intent(
                    signers,
                    invoke_context,
                    intent_id,
                    stage,
                    Some(changes),
                )
            }
        }
    }
);

#[cfg(test)]
mod test {
    use solana_instruction::AccountMeta;
    use solana_program_runtime::{
        invoke_context::mock_process_instruction, solana_sbpf::program::BuiltinFunctionDefinition,
    };

    use super::*;

    #[test]
    fn callback_entrypoint_rejects_invalid_instruction_data() {
        let data = vec![0xFF, 0xFF, 0xFF, 0xFF];

        mock_process_instruction(
            &crate::CALLBACK_PROGRAM_ID,
            None,
            &data,
            Vec::new(),
            vec![AccountMeta::new_readonly(crate::CALLBACK_PROGRAM_ID, false)],
            Err(InstructionError::InvalidInstructionData),
            (CallbackEntrypoint::vm, CallbackEntrypoint::codegen),
            |_invoke_context| {},
            |_invoke_context| {},
        );
    }
}
