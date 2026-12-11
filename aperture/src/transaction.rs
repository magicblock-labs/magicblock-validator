//! Transaction decoding and conversion into Solana RPC metadata.

use base64::{Engine as _, prelude::BASE64_STANDARD};
use nucleus::runtime::{FullTransaction, TransactionView};
use std::{borrow::Cow, sync::Arc};

use agave_transaction_view::{
    transaction_version::TransactionVersion, transaction_view::UnsanitizedTransactionView,
};
use ledger::{
    request::TransactionResponse,
    schema::{Cpis, Execution},
};
use solana_hash::Hash;
use solana_message::{
    SimpleAddressLoader,
    compiled_instruction::CompiledInstruction,
    inner_instruction,
    v0::LoadedAddresses,
    v1::{MAX_TRANSACTION_SIZE as MAX_BASE58_BYTES, V1_PREFIX},
};
use solana_pubkey::Pubkey;
use solana_svm::transaction_processing_result::TransactionProcessingResultExtensions;
use solana_transaction::{
    sanitized::{MessageHash, SanitizedTransaction},
    versioned::VersionedTransaction,
};
use solana_transaction_context::transaction::TransactionReturnData;
use solana_transaction_status::{
    EncodedTransactionWithStatusMeta, InnerInstruction, InnerInstructions, TransactionStatusMeta,
    TransactionWithStatusMeta, UiTransactionEncoding, VersionedTransactionWithStatusMeta,
};

use crate::error::RpcError;

pub(crate) fn encode_retained_transaction(
    response: TransactionResponse,
    encoding: UiTransactionEncoding,
    max_version: Option<u8>,
    show_rewards: bool,
) -> Result<EncodedTransactionWithStatusMeta, RpcError> {
    retained_transaction(response, Some(encoding))?
        .encode(encoding, max_version, show_rewards)
        .map_err(RpcError::internal)
}

pub(crate) fn retained_accounts(
    response: TransactionResponse,
) -> Result<TransactionWithStatusMeta, RpcError> {
    retained_transaction(response, None).map(TransactionWithStatusMeta::Complete)
}

fn retained_transaction(
    response: TransactionResponse,
    encoding: Option<UiTransactionEncoding>,
) -> Result<VersionedTransactionWithStatusMeta, RpcError> {
    let wire_len = response.transaction.len();
    let transaction =
        deserialize_transaction(response.transaction.into(), "invalid engine transaction")?;

    // Instruction data fits within the wire size, so only scan oversized JSON transactions.
    let exceeds_limit = wire_len > MAX_BASE58_BYTES
        && match encoding {
            Some(UiTransactionEncoding::Binary | UiTransactionEncoding::Base58) => true,
            Some(UiTransactionEncoding::Json | UiTransactionEncoding::JsonParsed) => {
                transaction.message.instructions().iter().map(|ix| ix.data.len()).sum::<usize>()
                    > MAX_BASE58_BYTES
            }
            Some(UiTransactionEncoding::Base64) | None => false,
        };
    if exceeds_limit {
        return Err(RpcError::invalid_params(format!(
            "transaction data exceeds the {MAX_BASE58_BYTES}-byte limit for base58 encoding; retry with encoding: \"base64\""
        )));
    }

    let meta = transaction_meta(response.execution, encoding.is_some());
    Ok(VersionedTransactionWithStatusMeta { transaction, meta })
}

/// Projects retained Engine metadata without repairing balances or optional fields.
fn transaction_meta(execution: Execution, full_metadata: bool) -> TransactionStatusMeta {
    let status = execution.header.result;
    let Some(details) = execution.details else {
        return TransactionStatusMeta { status, ..Default::default() };
    };
    let mut meta = TransactionStatusMeta {
        status,
        fee: details.fee,
        pre_balances: details.balances.pre,
        post_balances: details.balances.post,
        ..Default::default()
    };
    // Account-only block responses omit execution traces and return data.
    if full_metadata {
        meta.inner_instructions = details.cpi.map(inner_instructions);
        meta.log_messages = Some(Arc::unwrap_or_clone(details.logs));
        meta.return_data = details.return_data.map(|data| TransactionReturnData {
            program_id: Pubkey::new_from_array(data.program),
            data: Arc::unwrap_or_clone(data.data),
        });
        meta.compute_units_consumed = Some(details.compute_units);
    }
    meta
}

/// Projects shared live metadata into owned Geyser output without consuming recordings.
pub(crate) fn processed_transaction(
    transaction: &FullTransaction,
) -> Result<(SanitizedTransaction, TransactionStatusMeta), RpcError> {
    let versioned = deserialize_transaction(
        transaction.transaction.inner_data().as_slice().into(),
        "invalid processed engine transaction",
    )?;
    let sanitized = SanitizedTransaction::try_create(
        versioned,
        MessageHash::Compute,
        // MBV does not produce consensus votes.
        Some(false),
        // Solana invokes the loader even for v0 messages without lookups.
        // The sanitized Engine view rejects lookup tables at admission.
        SimpleAddressLoader::Enabled(LoadedAddresses::default()),
        &Default::default(),
    )
    .map_err(|error| RpcError::internal(format!("invalid processed transaction: {error}")))?;

    let status = transaction.execution.result.flattened_result();
    let Some(execution) = transaction.execution.result.as_ref().ok() else {
        return Ok((
            sanitized,
            TransactionStatusMeta { status, ..Default::default() },
        ));
    };
    let details = &execution.execution_details;
    let (pre_balances, post_balances) = transaction
        .execution
        .balances
        .clone()
        .map(|balances| balances.into_vecs())
        .unwrap_or_default();
    let inner_instructions = details
        .inner_instructions
        .as_ref()
        .map(|groups| live_inner_instructions(groups.iter().map(|group| group.iter().cloned())));
    let meta = TransactionStatusMeta {
        status,
        fee: execution.loaded_transaction.fee_details.total_fee(),
        pre_balances,
        post_balances,
        inner_instructions,
        log_messages: details.log_messages.as_deref().cloned(),
        pre_token_balances: None,
        post_token_balances: None,
        rewards: None,
        loaded_addresses: LoadedAddresses::default(),
        return_data: details.return_data.clone(),
        compute_units_consumed: Some(details.executed_units),
        cost_units: None,
    };
    Ok((sanitized, meta))
}

/// Decodes Solana wire bytes, adapting only the Magicblock version prefix.
fn deserialize_transaction(
    mut bytes: Cow<'_, [u8]>,
    error_context: &str,
) -> Result<VersionedTransaction, RpcError> {
    let view = UnsanitizedTransactionView::try_new_unsanitized(bytes.as_ref())
        .map_err(|error| RpcError::internal(format!("{error_context}: {error:?}")))?;
    if matches!(view.version(), TransactionVersion::Magicblock) {
        // Solana understands V1 but not Engine's equivalent Magicblock prefix.
        bytes.to_mut()[0] = V1_PREFIX;
    }
    wincode::deserialize(&bytes)
        .map_err(|error| RpcError::internal(format!("{error_context}: {error}")))
}

/// Group CPI instructions with the original top-level instruction index.
/// Like Solana, omit top-level instructions that made no CPI.
fn group_inner_instructions(
    groups: impl IntoIterator<Item = impl IntoIterator<Item = InnerInstruction>>,
) -> Vec<InnerInstructions> {
    groups
        .into_iter()
        .enumerate()
        .map(|(index, instructions)| InnerInstructions {
            index: u8::try_from(index).unwrap_or(u8::MAX),
            instructions: instructions.into_iter().collect(),
        })
        .filter(|group| !group.instructions.is_empty())
        .collect()
}

/// Adapts retained CPI records to the shared Solana instruction grouping.
fn inner_instructions(groups: Vec<Cpis>) -> Vec<InnerInstructions> {
    group_inner_instructions(groups.into_iter().map(|group| {
        group.0.into_iter().map(|instruction| InnerInstruction {
            instruction: CompiledInstruction {
                program_id_index: instruction.compiled.program_index,
                accounts: instruction.compiled.accounts,
                data: instruction.compiled.data,
            },
            stack_height: Some(instruction.stack_height.into()),
        })
    }))
}

/// Adapts SVM CPI records directly into their output groups.
pub(crate) fn live_inner_instructions(
    groups: impl IntoIterator<Item = impl IntoIterator<Item = inner_instruction::InnerInstruction>>,
) -> Vec<InnerInstructions> {
    group_inner_instructions(groups.into_iter().map(|group| {
        group.into_iter().map(|instruction| InnerInstruction {
            instruction: instruction.instruction,
            stack_height: Some(instruction.stack_height.into()),
        })
    }))
}

/// Decodes supported RPC wire encodings and sanitizes the Engine transaction view.
/// Engine verifies signatures on execution submission or when requested for simulation.
pub(crate) fn decode_transaction(
    transaction: &str,
    encoding: UiTransactionEncoding,
) -> Result<TransactionView, RpcError> {
    let bytes = match encoding {
        UiTransactionEncoding::Base58 => {
            bs58::decode(transaction).into_vec().map_err(RpcError::parse_error)?
        }
        UiTransactionEncoding::Base64 => {
            BASE64_STANDARD.decode(transaction).map_err(RpcError::parse_error)?
        }
        _ => return Err(RpcError::invalid_params("unsupported transaction encoding")),
    };
    sanitize_transaction(bytes)
}

/// Replaces the simulation blockhash while preserving the original wire version.
pub(crate) fn replace_blockhash(
    transaction: TransactionView,
    blockhash: Hash,
) -> Result<TransactionView, RpcError> {
    let mut versioned =
        deserialize_transaction(transaction.data().into(), "invalid simulation transaction")?;
    versioned.message.set_recent_blockhash(blockhash);
    let mut bytes = wincode::serialize(&versioned).map_err(RpcError::internal)?;
    if matches!(transaction.version(), TransactionVersion::Magicblock) {
        bytes[0] = transaction.data()[0];
    }
    sanitize_transaction(bytes)
}

fn sanitize_transaction(bytes: Vec<u8>) -> Result<TransactionView, RpcError> {
    TransactionView::try_new_sanitized(Arc::new(bytes), true)
        .map_err(|error| RpcError::invalid_params(format!("{error:?}")))
}
