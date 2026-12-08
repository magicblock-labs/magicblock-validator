//! Failure-only diagnostics for the operator monitor, without replay or delivery guarantees.

use base64::{Engine as _, prelude::BASE64_STANDARD};
use nucleus::runtime::FullTransaction;
use serde::Serialize;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_svm::transaction_processing_result::TransactionProcessingResultExtensions;
use solana_transaction_error::TransactionError;

use super::prelude::*;
use crate::requests::payload::NotificationPayload;

/// Diagnostics from one live Engine failure; unavailable recordings serialize as `null`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Failure<'a> {
    signature: Base58<Signature>,
    slot: u64,
    error: TransactionError,
    static_account_keys: Vec<Base58<Pubkey>>,
    resolved_account_keys: Option<Vec<Base58<Pubkey>>>,
    instructions: Vec<Instruction<'a>>,
    logs: Option<&'a [String]>,
}

/// Compiled instruction with a program address, message account indices, and Base64 data.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Instruction<'a> {
    program_id: Base58<Pubkey>,
    accounts: &'a [u8],
    data: String,
}

impl<'a> Failure<'a> {
    /// Borrows shared execution recordings and filters successful transactions without consuming them.
    fn new(transaction: &'a FullTransaction) -> Option<Self> {
        let error = transaction.execution.result.flattened_result().err()?;
        let execution = transaction.execution.result.processed_transaction();
        Some(Self {
            signature: Base58(transaction.transaction.signatures()[0]),
            slot: transaction.execution.slot,
            error,
            static_account_keys: transaction
                .transaction
                .static_account_keys()
                .iter()
                .copied()
                .map(Base58)
                .collect(),
            // Loading failures may not have resolved lookup-table addresses.
            resolved_account_keys: execution.map(|execution| {
                execution
                    .loaded_transaction
                    .accounts
                    .iter()
                    .map(|(key, _)| Base58(*key))
                    .collect()
            }),
            instructions: transaction
                .transaction
                .program_instructions_iter()
                .map(|(program, instruction)| Instruction {
                    program_id: Base58(*program),
                    accounts: instruction.accounts,
                    data: BASE64_STANDARD.encode(instruction.data),
                })
                .collect(),
            logs: execution.and_then(|execution| {
                execution.execution_details.log_messages.as_deref().map(Vec::as_slice)
            }),
        })
    }
}

impl WsDispatcher {
    /// Opens Engine's bounded failure stream without taking the exclusive processed stream.
    /// Stream closure closes the connection so clients can recover.
    pub(crate) async fn transaction_failure_subscribe(&mut self) -> RpcResult<SubResult> {
        let rx = self.engine.transactions().subscribe_failures().await;
        Ok(self.forward(rx, |id, transaction| {
            let Some(failure) = Failure::new(&transaction) else { return Ok(None) };
            NotificationPayload::encode_no_context(failure, "transactionFailureNotification", id)
                .map(Some)
        }))
    }
}
