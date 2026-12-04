use std::collections::HashSet;

use magic_program_api::{
    OUTBOX_INTENT_PROGRAM_ID,
    outbox::{ExecutionStage, OutboxChanges},
};
use mbv_core::intent::{
    BaseAction, CommitType, MagicIntentBundle, UndelegateType, outbox::verify_outbox_intent_pda,
};
use solana_account::{AccountMode, ReadableAccount, WritableAccount};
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

pub(crate) fn process_remove_action_callbacks(
    signers: HashSet<Pubkey>,
    ctx: &mut InvokeContext<'_, '_>,
    intent_id: u64,
    ids: Vec<u64>,
) -> Result<(), InstructionError> {
    let name = "RemoveActionCallbacks";
    let mut bundle = validate(name, &signers, ctx, intent_id)?;
    for id in ids {
        if let Some(action) = bundle.inner.intent_bundle.get_action_mut(id) {
            action.callback = None;
        }
    }
    write_bundle(ctx, name, intent_id, &bundle)
}

pub(crate) fn process_update_outbox_intent(
    signers: HashSet<Pubkey>,
    invoke_context: &mut InvokeContext<'_, '_>,
    intent_id: u64,
    stage: Option<(ExecutionStage, Vec<(Pubkey, u64)>)>,
    changes: Option<OutboxChanges>,
) -> Result<(), InstructionError> {
    let name = if changes.is_some() { "UpdateOutboxIntent" } else { "SetIntentExecutionStage" };
    let mut bundle = validate(name, &signers, invoke_context, intent_id)?;
    if let Some(changes) = changes {
        if stage.is_some() {
            bundle.recovery.stage_actions = Some(changes.stage_actions);
        } else if !changes.stage_actions.is_empty() || !changes.removed_actions.is_empty() {
            return Err(InstructionError::InvalidArgument);
        }
        let intent = &mut bundle.inner.intent_bundle;
        for batch in changes.callbacks {
            if bundle.recovery.callbacks.iter().any(|previous| previous.batch == batch) {
                continue;
            }
            let callbacks = batch
                .action_ids
                .iter()
                .map(|&id| {
                    let action =
                        intent.get_action_mut(id).ok_or(InstructionError::InvalidArgument)?;
                    let callback =
                        action.callback.take().ok_or(InstructionError::InvalidArgument)?;
                    action.validate_callback_destination(&callback.destination_program)?;
                    Ok(callback)
                })
                .collect::<Result<_, InstructionError>>()?;
            bundle
                .recovery
                .callbacks
                .push(mbv_core::traits::RecordedCallbacks { batch, callbacks });
        }
        if !changes.removed_actions.is_empty() {
            remove_actions(intent, &changes.removed_actions);
        }
        for error in changes.patched_errors {
            if bundle.recovery.patched_errors.len()
                < magic_program_api::outbox::MAX_RECORDED_REPAIRS
                && !bundle.recovery.patched_errors.contains(&error)
            {
                bundle.recovery.patched_errors.push(error);
            }
        }
    }
    if let Some((stage, nonces)) = stage {
        bundle.apply_stage_transition(stage, nonces).map_err(|reason| {
            ic_msg!(
                invoke_context,
                "{} ERR: intent {}: invalid transition: {}",
                name,
                intent_id,
                reason
            );
            InstructionError::InvalidArgument
        })?;
    }
    write_bundle(invoke_context, name, intent_id, &bundle)
}

fn remove_actions(intent: &mut MagicIntentBundle, ids: &[u64]) {
    let retain = |actions: &mut Vec<BaseAction>| actions.retain(|action| !ids.contains(&action.id));
    retain(&mut intent.standalone_actions);
    for commit in [&mut intent.commit, &mut intent.commit_finalize].into_iter().flatten() {
        if let CommitType::WithBaseActions { base_actions, .. } = commit {
            retain(base_actions);
        }
    }
    for value in [&mut intent.commit_and_undelegate, &mut intent.commit_finalize_and_undelegate]
        .into_iter()
        .flatten()
    {
        if let CommitType::WithBaseActions { base_actions, .. } = &mut value.commit_action {
            retain(base_actions);
        }
        if let UndelegateType::WithBaseActions(actions) = &mut value.undelegate_action {
            retain(actions);
        }
    }
}

fn validate(
    instruction: &str,
    signers: &HashSet<Pubkey>,
    invoke_context: &InvokeContext<'_, '_>,
    intent_id: u64,
) -> Result<OutboxIntentBundle, InstructionError> {
    let transaction_context = &*invoke_context.transaction_context;

    let validator_auth = authority();
    let provided_validator_auth =
        get_instruction_pubkey_with_idx(transaction_context, VALIDATOR_AUTHORITY_IDX)?;
    if provided_validator_auth != &validator_auth {
        ic_msg!(
            invoke_context,
            "{} ERR: invalid validator authority {}, should be {}",
            instruction,
            provided_validator_auth,
            validator_auth
        );
        return Err(InstructionError::InvalidArgument);
    }
    if !signers.contains(&validator_auth) {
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
    if !intent_acc.is_writable()? {
        return Err(InstructionError::ReadonlyDataModified);
    }
    let account = intent_acc.borrow()?;
    if account.owner() != &OUTBOX_INTENT_PROGRAM_ID || !account.is(AccountMode::Magic) {
        return Err(InstructionError::InvalidAccountOwner);
    }
    let bundle = OutboxIntentBundle::try_from_bytes(account.data()).map_err(|_| {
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
    if bundle.intent_id != intent_id
        || !verify_outbox_intent_pda(intent_id, bundle.bump(), provided_pda)
    {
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
    if account.data().len() < data.len() {
        let added = data.len() - account.data().len();
        if added > solana_account_info::MAX_PERMITTED_DATA_INCREASE
            || data.len() > solana_transaction_context::MAX_ACCOUNT_DATA_LEN as usize
        {
            return Err(InstructionError::InvalidRealloc);
        }
        account.resize(data.len(), 0);
    }
    let (written, rest) = account
        .data_as_mut_slice()
        .split_at_mut_checked(data.len())
        .ok_or(InstructionError::InvalidAccountData)?;
    written.copy_from_slice(&data);
    rest.fill(0);

    Ok(())
}
