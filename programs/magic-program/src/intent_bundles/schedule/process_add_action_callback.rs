use std::collections::HashSet;

use magic_program_api::{
    args::{AddActionCallbackArgs, ShortAccountMeta},
    pda::CALLBACK_SIGNER,
};
use mbv_core::intent::BaseActionCallback;
use solana_account::{ReadableAccount, WritableAccount};
use solana_instruction::error::InstructionError;
use solana_log_collector::ic_msg;
use solana_program_runtime::invoke_context::InvokeContext;
use solana_pubkey::Pubkey;

use crate::{
    MagicContext,
    schedule_transactions::{
        MAGIC_CONTEXT_IDX, PAYER_IDX, check_magic_context_id, get_clock, get_parent_program_id,
        try_get_fee_vault, validate_callback_accounts,
    },
    utils::{
        account_actions::charge_delegated_payer,
        accounts::{get_instruction_account_with_idx, get_instruction_pubkey_with_idx},
    },
};

const CALLBACK_FEE_LAMPORTS: u64 = 5_000;

pub(crate) fn process_add_action_callback(
    signers: HashSet<Pubkey>,
    invoke_context: &mut InvokeContext<'_, '_>,
    args: AddActionCallbackArgs,
) -> Result<(), InstructionError> {
    // This function requires vault to be present
    const MAGIC_FEE_VAULT_IDX: u16 = MAGIC_CONTEXT_IDX + 1;

    check_magic_context_id(invoke_context, MAGIC_CONTEXT_IDX)?;

    let clock = get_clock(invoke_context)?;
    let parent_program_id = get_parent_program_id(invoke_context)?;

    let transaction_context = &*invoke_context.transaction_context;
    let ix_ctx = transaction_context.get_current_instruction_context()?;
    // Assert MagicBlock program
    if ix_ctx.get_program_key()? != &crate::id() {
        ic_msg!(
            invoke_context,
            "Schedule ERR: Magic program account not found"
        );
        return Err(InstructionError::UnsupportedProgramId);
    }

    let payer_pubkey = get_instruction_pubkey_with_idx(transaction_context, PAYER_IDX)?;
    let payer_acc = get_instruction_account_with_idx(transaction_context, PAYER_IDX)?;
    if !signers.contains(payer_pubkey) {
        ic_msg!(
            invoke_context,
            "AddActionCallback ERR: payer {} not in signers",
            payer_pubkey
        );
        return Err(InstructionError::MissingRequiredSignature);
    }

    let context_acc = get_instruction_account_with_idx(transaction_context, MAGIC_CONTEXT_IDX)?;
    let magic_fee_vault = try_get_fee_vault(
        transaction_context,
        invoke_context,
        PAYER_IDX,
        MAGIC_FEE_VAULT_IDX,
    )?
    .0
    .ok_or(InstructionError::MissingAccount)
    .inspect_err(|_| {
        ic_msg!(
            invoke_context,
            "AddActionCallback ERR: magic fee vault account required to be passed"
        );
    })?;

    let mut context = MagicContext::deserialize(context_acc.borrow()?.data()).map_err(|err| {
        ic_msg!(
            invoke_context,
            "AddActionCallback ERR: Failed to deserialize MagicContext: {}",
            err
        );
        InstructionError::GenericError
    })?;

    let latest_intent = context.scheduled_base_intents.last_mut().ok_or_else(|| {
        ic_msg!(
            invoke_context,
            "AddActionCallback ERR: no scheduled intents found"
        );
        InstructionError::InvalidAccountData
    })?;

    if latest_intent.payer != *payer_pubkey {
        ic_msg!(
            invoke_context,
            "AddActionCallback ERR: payer {} does not match intent payer {}",
            payer_pubkey,
            latest_intent.payer
        );
        return Err(InstructionError::InvalidAccountData);
    }

    let action = latest_intent
        .intent_bundle
        .get_action_mut(args.action_index as u64)
        .ok_or_else(|| {
            ic_msg!(
                invoke_context,
                "AddActionCallback ERR: action index {} out of range",
                args.action_index
            );
            InstructionError::InvalidInstructionData
        })?;

    // Validate if the caller has right to set callback
    if action.callback.is_some() {
        ic_msg!(
            invoke_context,
            "AddActionCallback ERR: callback already set for action at index {}",
            args.action_index
        );
        return Err(InstructionError::InvalidAccountData);
    }
    let Some(source_program) = action.source_program else {
        ic_msg!(
            invoke_context,
            "AddActionCallback ERR: callbacks requires intent scheduled via ScheduleIntentBundle"
        );
        return Err(InstructionError::InvalidAccountData);
    };
    if Some(source_program) != parent_program_id {
        ic_msg!(
            invoke_context,
            "AddActionCallback ERR: CPI caller {:?} does not match action source_program {}",
            parent_program_id,
            source_program
        );
        return Err(InstructionError::InvalidAccountData);
    }
    if latest_intent.slot != clock.slot
        || latest_intent.blockhash != invoke_context.environment_config.blockhash
    {
        ic_msg!(
            invoke_context,
            "AddActionCallback ERR: intent was scheduled in a different slot or blockhash"
        );
        return Err(InstructionError::InvalidInstructionData);
    }

    action
        .validate_callback_destination(&args.destination_program)
        .inspect_err(|_| {
            ic_msg!(
                invoke_context,
                "AddActionCallback ERR: callback destination {} does not match action source_program {}",
                args.destination_program,
                source_program
            );
        })?;

    // Validate account metas after checking destination provenance above.
    let accounts_meta: Vec<_> = args
        .accounts
        .iter()
        .map(
            |ShortAccountMeta { pubkey, is_writable }| solana_instruction::AccountMeta {
                pubkey: *pubkey,
                is_signer: pubkey == &CALLBACK_SIGNER,
                is_writable: *is_writable,
            },
        )
        .collect();
    validate_callback_accounts(invoke_context, &accounts_meta, "AddActionCallback ERR")?;

    action.callback = Some(BaseActionCallback {
        destination_program: args.destination_program,
        discriminator: args.discriminator,
        payload: args.payload,
        compute_units: args.compute_units,
        account_metas_per_program: args.accounts,
    });

    if !context_acc.is_writable()? {
        return Err(InstructionError::ReadonlyDataModified);
    }
    let mut context_account = context_acc.borrow_mut()?;
    let capacity = context_account.data().len();
    let serialized = context.serialize_for_capacity(capacity)?;
    if serialized.len() > capacity {
        return Err(InstructionError::AccountDataTooSmall);
    }

    // Mutable data access marks the context dirty. Hold the borrow to keep the
    // checked length stable, and take the mutable slice only after payment.
    charge_delegated_payer(&payer_acc, &magic_fee_vault, CALLBACK_FEE_LAMPORTS)?;
    let (destination, padding) = context_account.data_as_mut_slice().split_at_mut(serialized.len());
    destination.copy_from_slice(&serialized);
    padding.fill(0);

    ic_msg!(
        invoke_context,
        "AddActionCallback ERR: Attached callback to action at index {}",
        args.action_index
    );

    Ok(())
}
