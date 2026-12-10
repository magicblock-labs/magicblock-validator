mod process_add_action_callback;
mod process_schedule_commit;
#[cfg(test)]
mod process_schedule_commit_tests;
mod process_schedule_intent_bundle;
pub(crate) mod transaction_scheduler;

use std::sync::Arc;

use magic_program_api::{MAGIC_CONTEXT_PUBKEY, pda::CALLBACK_SIGNER};
use mbv_core::intent::types::CommittedAccount;
pub(crate) use process_add_action_callback::process_add_action_callback;
pub(crate) use process_schedule_commit::*;
pub(crate) use process_schedule_intent_bundle::process_schedule_intent_bundle;
use solana_account::{AccountFieldPatch, AccountMode};
use solana_clock::Clock;
use solana_instruction::AccountMeta;
use solana_instruction_error::InstructionError;
use solana_log_collector::ic_msg;
use solana_program_runtime::invoke_context::InvokeContext;
use solana_pubkey::Pubkey;
use solana_transaction_context::transaction::TransactionContext;

pub(crate) use crate::intent_bundles::{
    process_accept_scheduled_commits::*, process_execute_callback::*,
};
use crate::{
    metrics,
    utils::accounts::{
        InstructionAccount, get_instruction_account_with_idx, get_instruction_pubkey_with_idx,
        get_writable_with_idx,
    },
    validator::authority,
};

pub(crate) const PAYER_IDX: u16 = 0;
pub(crate) const MAGIC_CONTEXT_IDX: u16 = PAYER_IDX + 1;
fn get_parent_program_id(
    invoke_context: &InvokeContext<'_, '_>,
) -> Result<Option<Pubkey>, InstructionError> {
    let parent_program_id = invoke_context.effective_caller()?;

    ic_msg!(
        invoke_context,
        "ScheduleCommit: parent program id: {}",
        parent_program_id.map_or_else(|| "None".to_string(), |id| id.to_string())
    );

    Ok(parent_program_id)
}

pub(crate) fn get_clock(
    invoke_context: &mut InvokeContext<'_, '_>,
) -> Result<Arc<Clock>, InstructionError> {
    invoke_context.get_sysvar_cache().get_clock().map_err(|err| {
        ic_msg!(invoke_context, "Failed to get clock sysvar: {}", err);
        InstructionError::UnsupportedSysvar
    })
}

pub fn check_magic_context_id(
    invoke_context: &InvokeContext<'_, '_>,
    idx: u16,
) -> Result<(), InstructionError> {
    let provided_magic_context =
        get_instruction_pubkey_with_idx(invoke_context.transaction_context, idx)?;
    if !provided_magic_context.eq(&MAGIC_CONTEXT_PUBKEY) {
        ic_msg!(
            invoke_context,
            "ERR: invalid magic context account {}",
            provided_magic_context
        );
        return Err(InstructionError::MissingAccount);
    }

    Ok(())
}

pub(crate) fn check_commit_limits(
    commits: &[CommittedAccount],
    invoke_context: &InvokeContext<'_, '_>,
) -> Result<(), InstructionError> {
    let mut limit_exceeded = false;
    for account in commits {
        if account.commit_id > COMMIT_LIMIT {
            ic_msg!(
                invoke_context,
                "ScheduleCommit ERR: sponsored commit limit exceeded for account {}: reserved commit ID {} exceeds the limit of {}. Undelegate and re-delegate the account or use a delegated account as the payer",
                account.pubkey,
                account.commit_id,
                COMMIT_LIMIT
            );
            limit_exceeded = true;
        }
    }
    if limit_exceeded {
        metrics::sponsored_limit();
        Err(InstructionError::Custom(COMMIT_LIMIT_ERR))
    } else {
        Ok(())
    }
}

pub(crate) fn magic_fee_vault_pubkey() -> Pubkey {
    // The engine publishes its effective authority through TLS, so replicas
    // validate the primary's fee vault while replaying its transaction.
    let validator_authority = authority();
    Pubkey::find_program_address(
        &[b"magic-fee-vault", validator_authority.as_ref()],
        &crate::utils::DELEGATION_PROGRAM_ID,
    )
    .0
}

/// Returns the fee vault account and the next instruction-account index.
///
/// The account at `fee_vault_idx` is optional unless the payer is in
/// `AccountMode::Delegated`. When that optional account is the expected magic
/// fee vault, it is validated as writable and delegated even if fee charging is
/// not needed, so callers can still skip over it deterministically.
pub(crate) fn try_get_fee_vault<'a, 'ix_data>(
    transaction_context: &'a TransactionContext<'ix_data>,
    invoke_context: &InvokeContext<'_, '_>,
    payer_idx: u16,
    fee_vault_idx: u16,
) -> Result<(Option<InstructionAccount<'a, 'ix_data>>, usize), InstructionError> {
    let payer_account = get_instruction_account_with_idx(transaction_context, payer_idx)?;
    // Confined payers use Magic mode in the engine's exclusive account modes.
    let payer_requires_fee_vault = payer_account.borrow()?.is(AccountMode::Delegated);

    let fee_vault = match get_instruction_pubkey_with_idx(transaction_context, fee_vault_idx) {
        Ok(vault_pubkey) if vault_pubkey == &magic_fee_vault_pubkey() => {
            let vault_account =
                get_instruction_account_with_idx(transaction_context, fee_vault_idx)?;
            let is_vault_writable = get_writable_with_idx(transaction_context, fee_vault_idx)?;
            if !vault_account.borrow()?.is(AccountMode::Delegated) || !is_vault_writable {
                ic_msg!(
                    invoke_context,
                    "ScheduleTransaction ERR: magic fee vault must be writable and delegated"
                );
                return Err(InstructionError::IllegalOwner);
            }
            Some(vault_account)
        }
        Ok(_) | Err(InstructionError::MissingAccount) => None,
        Err(err) => return Err(err),
    };

    let next_account_idx = fee_vault_idx as usize + usize::from(fee_vault.is_some());

    Ok(if payer_requires_fee_vault {
        if fee_vault.is_none() {
            return Err(InstructionError::MissingAccount);
        }
        (fee_vault, next_account_idx)
    } else {
        (None, next_account_idx)
    })
}

/// Restricts callback signers to the callback PDA and excludes validator authority.
/// Engine enforces MagicRoot authorization independently at every CPI depth.
pub(crate) fn validate_callback_accounts(
    invoke_context: &InvokeContext<'_, '_>,
    accounts_meta: &[AccountMeta],
    err_prefix: &str,
) -> Result<(), InstructionError> {
    for AccountMeta { pubkey, is_signer, is_writable } in accounts_meta {
        if *is_writable && pubkey == &CALLBACK_SIGNER {
            ic_msg!(
                invoke_context,
                "{}: the callback signer PDA cannot be a writable account in callbacks",
                err_prefix,
            );
            return Err(InstructionError::Immutable);
        }

        if *is_signer && pubkey != &CALLBACK_SIGNER {
            ic_msg!(
                invoke_context,
                "{}: only the callback signer PDA can be a signer in callbacks (invalid signer: '{}')",
                err_prefix,
                pubkey,
            );
            return Err(InstructionError::IncorrectAuthority);
        }

        if pubkey == &authority() {
            ic_msg!(
                invoke_context,
                "{}: the validator authority cannot be used in callbacks",
                err_prefix,
            );
            return Err(InstructionError::IncorrectAuthority);
        }
    }
    Ok(())
}

/// Sponsored commits are limited separately from the delegated-payer allowance.
pub const COMMIT_LIMIT: u64 = 10;
pub const COMMIT_LIMIT_ERR: u32 = 0xA000_0000;
pub const INTENT_TOO_LARGE_ERR: u32 = 0xA000_0002;

pub(crate) fn validate_intent_size(
    intent: &mbv_core::intent::MagicIntentBundle,
    invoke_context: &InvokeContext<'_, '_>,
) -> Result<(), InstructionError> {
    match mbv_core::intent::limits::validate_intent_within_limits(intent, &authority()) {
        Ok(()) => Ok(()),
        Err(error) => {
            ic_msg!(invoke_context, "ScheduleCommit ERR: {}", error);
            Err(if error.is_fit_limit() {
                InstructionError::Custom(INTENT_TOO_LARGE_ERR)
            } else {
                InstructionError::GenericError
            })
        }
    }
}

/// Called only after scheduling permissions have been checked. The engine
/// persists this transaction-local patch only if the whole transaction succeeds.
pub(crate) fn reserve_commit_id(
    account: &InstructionAccount<'_, '_>,
) -> Result<u64, InstructionError> {
    if !account.is_writable()? {
        return Err(InstructionError::ReadonlyDataModified);
    }
    let mut account = account.borrow_mut()?;
    let commit_seq = account
        .commit_seq()
        .checked_add(1)
        .ok_or(InstructionError::ArithmeticOverflow)?;
    AccountFieldPatch::CommitSeq(commit_seq)
        .apply(&mut account)
        .map_err(|_| InstructionError::InvalidAccountData)?;
    Ok(u64::from(commit_seq))
}
