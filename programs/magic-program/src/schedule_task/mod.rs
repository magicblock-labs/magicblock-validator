mod process_cancel_task;
mod process_execute_crank;
mod process_schedule_task;

use magic_program_api::{CRANK_PROGRAM_ID, instruction::MagicBlockInstruction};
pub(crate) use process_cancel_task::*;
pub(crate) use process_execute_crank::*;
pub(crate) use process_schedule_task::*;
use solana_instruction::{Instruction, error::InstructionError};
use solana_log_collector::ic_msg;
use solana_program_runtime::invoke_context::InvokeContext;

use crate::validator::authority as engine_authority;

// Assert that the task instructions do not have signers,
// do not invoke the Crank program, do not use the validator authority,
// and are not privileged MagicBlock instructions.
pub(crate) fn validate_cranks_instructions(
    invoke_context: &mut InvokeContext<'_, '_>,
    instructions: &[Instruction],
) -> Result<(), InstructionError> {
    for instruction in instructions {
        if instruction.program_id == CRANK_PROGRAM_ID {
            ic_msg!(
                invoke_context,
                "Crank ERR: scheduled crank instructions cannot invoke the Crank program",
            );
            return Err(InstructionError::IncorrectProgramId);
        }
        for account in &instruction.accounts {
            if account.is_signer {
                ic_msg!(
                    invoke_context,
                    "Crank ERR: scheduled crank instructions cannot include signer accounts (invalid signer: '{}')",
                    account.pubkey,
                );
                return Err(InstructionError::MissingRequiredSignature);
            } else if account.pubkey.eq(&engine_authority()) {
                ic_msg!(
                    invoke_context,
                    "Crank ERR: the validator authority cannot be used in cranks",
                );
                return Err(InstructionError::IncorrectAuthority);
            }
        }

        if !instruction.program_id.eq(&crate::ID) {
            continue;
        }

        let Ok(decoded_instruction) =
            wincode::deserialize::<MagicBlockInstruction>(&instruction.data)
        else {
            // Not a MagicBlock instruction, skip
            continue;
        };

        use MagicBlockInstruction::*;
        match decoded_instruction {
            ModifyAccounts { .. }
            | CloneAccount { .. }
            | CloneAccountInit { .. }
            | CloneAccountContinue { .. }
            | SetProgramAuthority { .. }
            | DisableExecutableCheck
            | EnableExecutableCheck
            | FinalizeProgramFromBuffer { .. }
            | FinalizeV1ProgramFromBuffer { .. }
            | CleanupPartialClone { .. } => {
                ic_msg!(
                    invoke_context,
                    "Crank ERR: privileged instruction is not allowed in cranks",
                );
                return Err(InstructionError::InvalidInstructionData);
            }
            _ => continue,
        }
    }
    Ok(())
}
