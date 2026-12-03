use std::sync::Arc;

use engine::Engine;
use futures_util::future::join_all;
use magic_program_api::{
    CALLBACK_PROGRAM_ID,
    instruction::CallbackInstruction,
    outbox::CallbackBatch,
    pda::CALLBACK_SIGNER,
    response::{ActionReceipt, MagicResponse, MagicResponseV1},
};
use mbv_core::{
    intent::BaseActionCallback,
    traits::{
        ActionsCallbackScheduler, CallbackScheduleError, CallbackSubmission, RecordedCallbacks,
    },
};
use solana_instruction::{AccountMeta, Instruction};
use solana_message::{Message, VersionedMessage};
use solana_pubkey::Pubkey;
use solana_rpc_client::{nonblocking::rpc_client::RpcClient, rpc_client::SerializableTransaction};
use solana_signature::Signature;
use solana_signer::Signer;
use solana_transaction::versioned::VersionedTransaction;

pub struct ActionsCallbackService {
    rpc_client: Arc<RpcClient>,
    engine: Engine,
}

impl ActionsCallbackService {
    pub fn new(rpc_client: Arc<RpcClient>, engine: Engine) -> Self {
        Self { rpc_client, engine }
    }

    async fn submit_callback(
        &self,
        intent_id: u64,
        action_id: u64,
        callback: &BaseActionCallback,
        batch: &CallbackBatch,
        recovering: bool,
    ) -> Result<Signature, CallbackScheduleError> {
        let authority = self.engine.signer();
        let ix = Self::build_callback_instruction(
            intent_id,
            action_id,
            callback.clone(),
            &authority.pubkey(),
            batch.base_signature,
            batch.error.clone(),
        )?;
        let message =
            Message::new_with_blockhash(&[ix], Some(&authority.pubkey()), &batch.blockhash);
        let tx = VersionedTransaction::try_new(VersionedMessage::Legacy(message), &[authority])
            .map_err(|err| CallbackScheduleError::SigningError(err.to_string()))?;
        let signature = *tx.get_signature();
        let recorded = async || {
            self.engine
                .transactions()
                .status(signature)
                .await
                .is_ok_and(|status| status.is_some())
        };
        if recovering && recorded().await {
            return Ok(signature);
        }
        match self.rpc_client.send_transaction(&tx).await {
            Ok(sent) => Ok(sent),
            Err(_) if recorded().await => Ok(signature),
            Err(err) => Err(CallbackScheduleError::Submission(
                signature,
                err.to_string(),
            )),
        }
    }

    fn build_callback_instruction(
        intent_id: u64,
        action_id: u64,
        callback: BaseActionCallback,
        authority: &Pubkey,
        signature: Option<Signature>,
        error: Option<String>,
    ) -> Result<Instruction, CallbackScheduleError> {
        let inner_instruction = Self::build_inner_instruction(callback, signature, error)?;

        // Mandatory accounts for magic-program
        let mut account_metas = vec![
            AccountMeta::new_readonly(*authority, true),
            AccountMeta::new_readonly(CALLBACK_SIGNER, false),
            AccountMeta::new_readonly(inner_instruction.program_id, false),
        ];
        account_metas.extend(
            inner_instruction.accounts.clone().into_iter().map(|mut el| {
                // CALLBACK_SIGNER may be set to true in inner_instruction
                // Outer instruction can't have PDA as signer
                el.is_signer = false;
                el
            }),
        );

        let data = CallbackInstruction::ExecuteIntentCallback {
            intent_id,
            action_id,
            instruction: inner_instruction,
        };
        let instruction = Instruction::new_with_wincode(CALLBACK_PROGRAM_ID, &data, account_metas);

        Ok(instruction)
    }

    fn build_inner_instruction(
        callback: BaseActionCallback,
        signature: Option<Signature>,
        error: Option<String>,
    ) -> Result<Instruction, CallbackScheduleError> {
        let response = MagicResponse::V1(MagicResponseV1 {
            ok: error.is_none(),
            data: callback.payload,
            error: error.unwrap_or_default(),
            receipt: signature.map(|signature| ActionReceipt { signature }),
        });
        let mut data = callback.discriminator;
        data.extend(
            wincode::serialize(&response).map_err(CallbackScheduleError::SerializationError)?,
        );

        let account_metas = callback
            .account_metas_per_program
            .into_iter()
            .map(|m| {
                // account invariants checked within magic-program & callback-prpgram
                // here we just propagate
                let is_signer = m.pubkey == CALLBACK_SIGNER;
                AccountMeta {
                    pubkey: m.pubkey,
                    is_writable: m.is_writable,
                    is_signer,
                }
            })
            .collect();
        Ok(Instruction::new_with_bytes(
            callback.destination_program,
            &data,
            account_metas,
        ))
    }
}

impl ActionsCallbackScheduler for ActionsCallbackService {
    fn submit<'a>(
        &'a self,
        intent_id: u64,
        records: &'a [RecordedCallbacks],
        recovering: bool,
    ) -> CallbackSubmission<'a> {
        let calls = records.iter().flat_map(move |record| {
            record
                .batch
                .action_ids
                .iter()
                .zip(&record.callbacks)
                .map(move |(&id, callback)| {
                    self.submit_callback(intent_id, id, callback, &record.batch, recovering)
                })
        });
        Box::pin(join_all(calls))
    }
}
