use std::collections::HashSet;

use magic_program_api::outbox::ExecutionStage;
use mbv_core::intent::outbox::verify_outbox_intent_pda;
use solana_account::{ReadableAccount, WritableAccount};
use solana_instruction::error::InstructionError;
use solana_log_collector::ic_msg;
use solana_program_runtime::invoke_context::InvokeContext;
use solana_pubkey::Pubkey;

use crate::{
    outbox_intent::outbox_intent_bundles::OutboxIntentBundle,
    utils::accounts::{get_instruction_account_with_idx, get_instruction_pubkey_with_idx},
    validator::authority,
};

const VALIDATOR_AUTHORITY_IDX: u16 = 0;
const INTENT_PDA_IDX: u16 = 1;

pub(crate) fn process_set_intent_execution_stage(
    signers: HashSet<Pubkey>,
    invoke_context: &mut InvokeContext<'_, '_>,
    intent_id: u64,
    stage: ExecutionStage,
    recovery_commit_nonces: Vec<(Pubkey, u64)>,
) -> Result<(), InstructionError> {
    let validator_auth = authority();
    let bundle = validate(
        "SetIntentExecutionStage",
        &signers,
        invoke_context,
        &validator_auth,
        intent_id,
    )?;

    set_new_execution_stage(
        invoke_context,
        intent_id,
        stage,
        recovery_commit_nonces,
        bundle,
    )
}

pub(crate) fn process_remove_action_callbacks(
    signers: HashSet<Pubkey>,
    invoke_context: &mut InvokeContext<'_, '_>,
    intent_id: u64,
    action_ids: Vec<u64>,
) -> Result<(), InstructionError> {
    const INSTRUCTION: &str = "RemoveActionCallbacks";
    let mut bundle = validate(
        INSTRUCTION,
        &signers,
        invoke_context,
        &authority(),
        intent_id,
    )?;
    for id in action_ids {
        if let Some(action) = bundle.inner.intent_bundle.get_action_mut(id) {
            action.callback = None;
        }
    }
    write_bundle(invoke_context, INSTRUCTION, intent_id, &bundle)
}

fn validate(
    instruction: &str,
    signers: &HashSet<Pubkey>,
    invoke_context: &InvokeContext<'_, '_>,
    validator_auth: &Pubkey,
    intent_id: u64,
) -> Result<OutboxIntentBundle, InstructionError> {
    let transaction_context = &*invoke_context.transaction_context;

    // Check that validator authority signed the tx
    let provided_validator_auth =
        get_instruction_pubkey_with_idx(transaction_context, VALIDATOR_AUTHORITY_IDX)?;
    if provided_validator_auth != validator_auth {
        ic_msg!(
            invoke_context,
            "{} ERR: invalid validator authority {}, should be {}",
            instruction,
            provided_validator_auth,
            validator_auth
        );
        return Err(InstructionError::InvalidArgument);
    }
    if !signers.contains(validator_auth) {
        ic_msg!(
            invoke_context,
            "{} ERR: validator authority {} not in signers",
            instruction,
            validator_auth
        );
        return Err(InstructionError::MissingRequiredSignature);
    }

    // Deserialize first so the PDA can be validated cheaply against its
    // own stored bump, instead of re-deriving via find_program_address.
    let intent_acc = get_instruction_account_with_idx(transaction_context, INTENT_PDA_IDX)?;
    let bundle = OutboxIntentBundle::try_from_bytes(intent_acc.borrow()?.data()).map_err(|_| {
        ic_msg!(
            invoke_context,
            "{} ERR: failed to deserialize outbox intent {}",
            instruction,
            intent_id
        );
        InstructionError::InvalidAccountData
    })?;

    // Validate pda we about to apply transition to
    let provided_pda = get_instruction_pubkey_with_idx(transaction_context, INTENT_PDA_IDX)?;
    if !verify_outbox_intent_pda(intent_id, bundle.bump(), provided_pda) {
        ic_msg!(
            invoke_context,
            "{} ERR: account at idx {} is {}, invalid PDA for intent {}",
            instruction,
            INTENT_PDA_IDX,
            provided_pda,
            intent_id
        );
        return Err(InstructionError::InvalidArgument);
    }

    Ok(bundle)
}

fn set_new_execution_stage(
    invoke_context: &InvokeContext<'_, '_>,
    intent_id: u64,
    stage: ExecutionStage,
    recovery_commit_nonces: Vec<(Pubkey, u64)>,
    mut bundle: OutboxIntentBundle,
) -> Result<(), InstructionError> {
    bundle.apply_stage_transition(stage, recovery_commit_nonces).map_err(|reason| {
        ic_msg!(
            invoke_context,
            "SetIntentExecutionStage ERR: intent {}: invalid transition: {}",
            intent_id,
            reason
        );
        InstructionError::InvalidArgument
    })?;

    write_bundle(
        invoke_context,
        "SetIntentExecutionStage",
        intent_id,
        &bundle,
    )
}

fn write_bundle(
    invoke_context: &InvokeContext<'_, '_>,
    instruction: &str,
    intent_id: u64,
    bundle: &OutboxIntentBundle,
) -> Result<(), InstructionError> {
    let transaction_context = &*invoke_context.transaction_context;
    let intent_acc = get_instruction_account_with_idx(transaction_context, INTENT_PDA_IDX)?;
    let data = bundle.try_to_bytes().map_err(|_| {
        ic_msg!(
            invoke_context,
            "{} ERR: failed to serialize outbox intent {}",
            instruction,
            intent_id
        );
        InstructionError::InvalidAccountData
    })?;
    let mut account = intent_acc.borrow_mut()?;
    let (written, rest) = account
        .data_as_mut_slice()
        .split_at_mut_checked(data.len())
        .ok_or(InstructionError::InvalidAccountData)?;
    written.copy_from_slice(&data);
    rest.fill(0);

    Ok(())
}
