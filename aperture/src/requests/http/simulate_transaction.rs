use std::{collections::HashMap, sync::Arc};

use ::metrics::metrics::AccountFetchEntrypoint;
use engine::Engine;
use solana_account::AccountSharedData;
use solana_account_decoder::{UiAccount, UiAccountEncoding};
use solana_message::AccountKeys;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::{
    config::RpcSimulateTransactionConfig, response::RpcSimulateTransactionResult,
};
use solana_svm::transaction_processing_result::TransactionProcessingResultExtensions;
use solana_transaction_status::{UiTransactionEncoding, parse_ui_inner_instructions};

use super::{HandlerResult, RpcHandlers};
use crate::{
    account::{
        TransactionKind,
        encoding::{AccountEncoder, TokenMint},
    },
    error::RpcError,
    requests::{JsonHttpRequest as JsonRequest, payload::ResponsePayload},
    transaction::{live_inner_instructions, replace_blockhash},
};

impl RpcHandlers {
    pub(crate) async fn simulate_transaction(
        &self,
        request: &JsonRequest,
        claims: &mut u64,
    ) -> HandlerResult {
        let transaction_str = request.required::<&str>(0)?;
        let config = request.optional::<RpcSimulateTransactionConfig>(1)?.unwrap_or_default();
        if config.sig_verify && config.replace_recent_blockhash {
            return Err(RpcError::invalid_params(
                "sigVerify may not be used with replaceRecentBlockhash",
            ));
        }
        let encoding = config.encoding.unwrap_or(UiTransactionEncoding::Base58);

        let mut transaction = self
            .accounts
            .prepare_transaction(transaction_str, encoding, TransactionKind::Simulate, claims)
            .await?;
        let number_of_accounts = transaction.static_account_keys().len();

        let replacement_blockhash = if config.replace_recent_blockhash {
            let block = self.engine.blocks().latest();
            transaction = replace_blockhash(transaction, block.hash)?;
            Some(self.blockhash_response(block))
        } else {
            None
        };

        let record = self
            .engine
            .transaction(transaction)?
            .simulate(config.sig_verify)
            .await?
            .map_err(RpcError::transaction_simulation_from_scheduler)?;

        let result = record.result.flattened_result();
        let (logs, units_consumed, return_data, recorded_inner, post_accounts) = match record.result
        {
            Ok(executed) => {
                let executed = *executed;
                let details = executed.execution_details;
                (
                    details.log_messages.map(Arc::unwrap_or_clone),
                    details.executed_units,
                    details.return_data,
                    details.inner_instructions,
                    executed.loaded_transaction.accounts,
                )
            }
            Err(_) => (None, 0, None, None, Vec::new()),
        };

        let inner_instructions = config.inner_instructions.then(|| {
            // Loaded accounts follow message key order, so CPI indices resolve against them.
            let keys = post_accounts.iter().map(|(pubkey, _)| *pubkey).collect::<Vec<_>>();
            let account_keys = AccountKeys::new(&keys, None);
            live_inner_instructions(recorded_inner.unwrap_or_default())
                .into_iter()
                .map(|group| parse_ui_inner_instructions(group, &account_keys))
                .collect()
        });

        let accounts = if let Some(config_accounts) = config.accounts {
            let accounts_encoding = config_accounts.encoding.unwrap_or(UiAccountEncoding::Base64);

            if accounts_encoding == UiAccountEncoding::Binary
                || accounts_encoding == UiAccountEncoding::Base58
            {
                return Err(RpcError::invalid_params("base58 encoding not supported"));
            }

            if config_accounts.addresses.len() > number_of_accounts {
                return Err(RpcError::invalid_params(format!(
                    "Too many accounts provided; max {number_of_accounts}"
                )));
            }

            if result.is_err() {
                Some(vec![None; config_accounts.addresses.len()])
            } else {
                let pubkeys = config_accounts
                    .addresses
                    .into_iter()
                    .map(|address| address.parse::<Pubkey>().map_err(RpcError::invalid_params))
                    .collect::<Result<Vec<_>, _>>()?;
                // Keep synchronization and claim accounting even for simulated images.
                self.accounts
                    .ensure(
                        &pubkeys,
                        AccountFetchEntrypoint::RpcGetMultipleAccounts,
                        claims,
                    )
                    .await;
                Some(encode_simulated_accounts(
                    &self.engine,
                    accounts_encoding,
                    &pubkeys,
                    post_accounts,
                ))
            }
        } else {
            None
        };

        let result = RpcSimulateTransactionResult {
            logs,
            accounts,
            units_consumed: Some(units_consumed),
            return_data: return_data.map(Into::into),
            err: result.err().map(Into::into),
            loaded_accounts_data_size: None,
            inner_instructions,
            replacement_blockhash,
            fee: None,
            pre_balances: None,
            post_balances: None,
            pre_token_balances: None,
            post_token_balances: None,
            loaded_addresses: None,
        };

        let slot = record.slot;
        ResponsePayload::encode(&request.id, result, slot)
    }
}

/// Prefer post-simulation images for both requested accounts and their mints.
fn encode_simulated_accounts(
    engine: &Engine,
    encoding: UiAccountEncoding,
    pubkeys: &[Pubkey],
    post_accounts: Vec<(Pubkey, AccountSharedData)>,
) -> Vec<Option<UiAccount>> {
    let post_accounts = post_accounts.into_iter().collect::<HashMap<_, _>>();
    let live_accounts = engine.accounts();
    let loader = live_accounts.loader();
    let unix_timestamp = engine.blocks().latest().time;
    let encoder = AccountEncoder::new(encoding, None);
    let load_mint = |mint: TokenMint| match post_accounts.get(&mint.address) {
        Some(account) => mint.decode(account, unix_timestamp).ok(),
        None => mint.read(&loader, unix_timestamp),
    };

    pubkeys
        .iter()
        .map(|pubkey| {
            let encode = |account: &AccountSharedData| encoder.encode(pubkey, account, load_mint);
            match post_accounts.get(pubkey) {
                Some(account) => Some(encode(account)),
                None => loader.read(pubkey, encode).ok().flatten(),
            }
        })
        .collect()
}
