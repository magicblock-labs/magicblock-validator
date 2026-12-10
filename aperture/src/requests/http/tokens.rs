use solana_account::{AccountSharedData, ReadableAccount};
use solana_account_decoder::parse_token::{is_known_spl_token_id, token_amount_to_ui_amount_v3};
use solana_pubkey::Pubkey;
use solana_rpc_client_api::config::{RpcAccountInfoConfig, RpcTokenAccountsFilter};
use spl_token_2022::{
    extension::StateWithExtensions,
    state::{Account as TokenAccount, AccountState, Mint},
};

use super::{HandlerResult, RpcHandlers};
use crate::{
    RpcResult,
    account::encoding::{AccountEncoder, TokenMint},
    error::RpcError,
    requests::{JsonHttpRequest as JsonRequest, params::Base58, payload::ResponsePayload},
};

#[derive(Clone, Copy)]
pub(crate) enum TokenAccountAuthority {
    Owner,
    Delegate,
}

impl RpcHandlers {
    pub(crate) fn get_token_accounts(
        &self,
        request: &JsonRequest,
        authority: TokenAccountAuthority,
    ) -> HandlerResult {
        let authority_key = request.required::<Base58<Pubkey>>(0)?.0;
        let filter = request.required::<RpcTokenAccountsFilter>(1)?;
        let config = request.optional::<RpcAccountInfoConfig>(2)?.unwrap_or_default();

        let (program, mint) = match filter {
            RpcTokenAccountsFilter::Mint(mint) => {
                let mint: Pubkey = mint.parse().map_err(RpcError::invalid_params)?;
                let reader = |account: &AccountSharedData| {
                    (
                        *account.owner(),
                        is_known_spl_token_id(account.owner())
                            && StateWithExtensions::<Mint>::unpack(account.data()).is_ok(),
                    )
                };
                let (program, valid) = self
                    .engine
                    .accounts()
                    .loader()
                    .read(&mint, reader)
                    .map_err(RpcError::internal)?
                    .ok_or_else(|| RpcError::invalid_params("mint account not found"))?;
                if !valid {
                    return Err(RpcError::invalid_params("invalid mint account"));
                }
                (program, Some(mint))
            }
            RpcTokenAccountsFilter::ProgramId(program) => {
                let program: Pubkey = program.parse().map_err(RpcError::invalid_params)?;
                if !is_known_spl_token_id(&program) {
                    return Err(RpcError::invalid_params("unknown token program id"));
                }
                (program, None)
            }
        };

        let encoder = AccountEncoder::from(config);
        let accounts = encoder.scan_program(&self.engine, &program, |account| {
            let Ok(token) = StateWithExtensions::<TokenAccount>::unpack(account.data()) else {
                return false;
            };
            let token = token.base;
            if mint.is_some_and(|mint| token.mint != mint) {
                return false;
            }
            match authority {
                TokenAccountAuthority::Owner => token.owner == authority_key,
                TokenAccountAuthority::Delegate => token.delegate.contains(&authority_key),
            }
        })?;

        let slot = self.engine.blocks().latest().slot;
        ResponsePayload::encode(&request.id, accounts, slot)
    }

    pub(crate) async fn get_token_account_balance(
        &self,
        request: &JsonRequest,
        fetches: &mut u64,
    ) -> HandlerResult {
        let pubkey = request.required::<Base58<Pubkey>>(0)?.0;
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

        let token_account = self.read_account(&pubkey, fetches, reader).await;
        let (token_owner, mint, amount) =
            token_account.ok_or_else(|| RpcError::invalid_params("token account not found"))??;
        let token_mint = TokenMint::new(token_owner, mint);
        let engine = &self.engine;
        let (additional_data, slot) = match token_mint.native_metadata() {
            Some(additional_data) => (additional_data, engine.blocks().latest().slot),
            None => {
                // Sample the block alongside the mint: a cold read can fetch and materialize
                // the account, and a multiplier that becomes effective in that window must be
                // applied with the slot it belongs to.
                let reader = |account: &AccountSharedData| -> RpcResult<_> {
                    let latest = engine.blocks().latest();
                    Ok((token_mint.decode(account, latest.time)?, latest.slot))
                };

                self.read_account(&mint, fetches, reader)
                    .await
                    .ok_or_else(|| RpcError::invalid_params("mint account not found"))??
            }
        };

        let ui_token_amount = token_amount_to_ui_amount_v3(amount, &additional_data);

        ResponsePayload::encode(&request.id, ui_token_amount, slot)
    }
}
