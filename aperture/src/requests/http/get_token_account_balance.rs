use ::metrics::metrics::AccountFetchEntrypoint;
use solana_account::{AccountSharedData, ReadableAccount};
use solana_account_decoder::parse_token::{is_known_spl_token_id, token_amount_to_ui_amount_v3};
use solana_pubkey::Pubkey;
use spl_token_2022::{
    extension::StateWithExtensions,
    state::{Account as TokenAccount, AccountState, Mint},
};

use super::{HandlerResult, RpcHandlers};
use crate::{
    account::encoding::TokenMint,
    error::RpcError,
    requests::{JsonHttpRequest as JsonRequest, params::Serde32Bytes, payload::ResponsePayload},
};

impl RpcHandlers {
    pub(crate) async fn get_token_account_balance(
        &self,
        request: &JsonRequest,
        claims: &mut u64,
    ) -> HandlerResult {
        let pubkey: Pubkey = request.required::<Serde32Bytes>(0)?.into();
        let reader = |account: &AccountSharedData| {
            if !is_known_spl_token_id(account.owner()) {
                return Err(RpcError::invalid_params("account is not a token account"));
            }
            let token = StateWithExtensions::<TokenAccount>::unpack(account.data())
                .map_err(|_| RpcError::invalid_params("invalid token account data"))?;
            if token.base.state == AccountState::Uninitialized {
                return Err(RpcError::invalid_params("token account is not initialized"));
            }
            Ok((*account.owner(), token.base.mint, token.base.amount))
        };

        let token_account = self
            .accounts
            .read(
                &pubkey,
                AccountFetchEntrypoint::RpcGetAccount,
                claims,
                reader,
            )
            .await;
        let (token_owner, mint, amount) =
            token_account.ok_or_else(|| RpcError::invalid_params("token account not found"))??;
        let token_mint = TokenMint::new(token_owner, mint);
        let latest = self.engine.blocks().latest();
        // A no-op loader lets `resolve` serve mints whose decimals the protocol fixes, like
        // wrapped SOL, without reading an account the validator has no reason to hold.
        let additional_data = match token_mint.resolve(|_| None) {
            Some(additional_data) => additional_data,
            None => {
                let reader = |account: &AccountSharedData| {
                    if account.owner() != &token_owner {
                        return Err(RpcError::invalid_params("invalid mint owner"));
                    }
                    let mint = StateWithExtensions::<Mint>::unpack(account.data())
                        .map_err(|_| RpcError::invalid_params("invalid mint account data"))?;
                    if !mint.base.is_initialized {
                        return Err(RpcError::invalid_params("mint is not initialized"));
                    }
                    token_mint
                        .decode(account, latest.time)
                        .ok_or_else(|| RpcError::invalid_params("invalid mint account data"))
                };

                self.accounts
                    .read(&mint, AccountFetchEntrypoint::RpcGetAccount, claims, reader)
                    .await
                    .ok_or_else(|| RpcError::invalid_params("mint account not found"))??
            }
        };

        let ui_token_amount = token_amount_to_ui_amount_v3(amount, &additional_data);

        let slot = latest.slot;
        ResponsePayload::encode(&request.id, ui_token_amount, slot)
    }
}
