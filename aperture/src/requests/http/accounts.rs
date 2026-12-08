use chainsync::{AccountProperty, ChainSyncAccount, Result as ChainSyncResult};
use serde::Serialize;
use solana_account::{AccountMode, AccountSharedData, ReadableAccount};
use solana_account_decoder::UiAccountEncoding;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::{config::RpcAccountInfoConfig, request::MAX_MULTIPLE_ACCOUNTS};
use tracing::warn;

use super::{HandlerResult, RpcHandlers};
use crate::{
    account::{ProgramConfig, encoding::AccountEncoder},
    error::RpcError,
    requests::{JsonHttpRequest as JsonRequest, params::Base58, payload::ResponsePayload},
};

impl RpcHandlers {
    pub(crate) async fn get_account_info(
        &self,
        request: &JsonRequest,
        fetches: &mut u64,
    ) -> HandlerResult {
        let pubkey = request.required::<Base58<Pubkey>>(0)?.0;
        let config = request.optional::<RpcAccountInfoConfig>(1)?.unwrap_or_default();
        let _ = self.sync_accounts(&[pubkey], fetches).await;
        let block = self.engine.blocks().latest();
        let account = AccountEncoder::from(config).read_visible(
            &self.engine.accounts().loader(),
            &pubkey,
            block.time,
        )?;
        ResponsePayload::encode(&request.id, account, block.slot)
    }

    pub(crate) async fn get_multiple_accounts(
        &self,
        request: &JsonRequest,
        fetches: &mut u64,
    ) -> HandlerResult {
        let pubkeys = request.required::<Vec<Base58<Pubkey>>>(0)?;
        if pubkeys.len() > MAX_MULTIPLE_ACCOUNTS {
            return Err(RpcError::invalid_params(format!(
                "Too many accounts provided; max {MAX_MULTIPLE_ACCOUNTS}"
            )));
        }
        let pubkeys: Vec<_> = pubkeys.into_iter().map(|key| key.0).collect();

        let config = request.optional::<RpcAccountInfoConfig>(1)?.unwrap_or_default();
        self.ensure_accounts(&pubkeys, fetches).await;
        let block = self.engine.blocks().latest();
        // Agave defaults this method to base64, unlike the single-account reads.
        let encoder = AccountEncoder::new(
            config.encoding.unwrap_or(UiAccountEncoding::Base64),
            config.data_slice,
        );
        let accounts = self.engine.accounts();
        let loader = accounts.loader();
        let accounts = pubkeys
            .iter()
            .map(|pubkey| encoder.read_visible(&loader, pubkey, block.time))
            .collect::<Result<Vec<_>, _>>()?;
        ResponsePayload::encode(&request.id, accounts, block.slot)
    }

    pub(crate) async fn get_balance(
        &self,
        request: &JsonRequest,
        fetches: &mut u64,
    ) -> HandlerResult {
        let pubkey = request.required::<Base58<Pubkey>>(0)?.0;

        let account = self.read_account(&pubkey, fetches, |account| account.lamports()).await;
        let balance = account.unwrap_or_default();

        let slot = self.engine.blocks().latest().slot;
        ResponsePayload::encode(&request.id, balance, slot)
    }

    pub(crate) async fn get_delegation_status(
        &self,
        request: &JsonRequest,
        fetches: &mut u64,
    ) -> HandlerResult {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct DelegationStatus {
            is_delegated: bool,
        }

        let pubkey = request.required::<Base58<Pubkey>>(0)?.0;
        let is_delegated = self
            .read_account(&pubkey, fetches, |account| {
                account.is(AccountMode::Delegated)
            })
            .await
            .unwrap_or_default();
        let payload = DelegationStatus { is_delegated };
        ResponsePayload::encode_no_context(&request.id, payload)
    }

    pub(crate) fn get_program_accounts(&self, request: &JsonRequest) -> HandlerResult {
        let program = request.required::<Base58<Pubkey>>(0)?.0;
        let ProgramConfig { config, filters } =
            request.optional::<ProgramConfig>(1)?.unwrap_or_default();
        let filters = filters.unwrap_or_default();

        let encoder = AccountEncoder::from(config.account_config);
        let accounts = encoder.scan_program(&self.engine, &program, |account| {
            filters.iter().all(|filter| filter.matches(account.data()))
        })?;

        if config.with_context.unwrap_or_default() {
            let slot = self.engine.blocks().latest().slot;
            ResponsePayload::encode(&request.id, accounts, slot)
        } else {
            ResponsePayload::encode_no_context(&request.id, accounts)
        }
    }

    /// Single-account reads tolerate sync errors and use any locally available image.
    pub(super) async fn read_account<R>(
        &self,
        pubkey: &Pubkey,
        fetches: &mut u64,
        reader: impl Fn(&AccountSharedData) -> R,
    ) -> Option<R> {
        let _ = self.sync_accounts(&[*pubkey], fetches).await;
        self.engine.accounts().loader().read(pubkey, reader).ok().flatten()
    }

    /// Batch account reads log sync errors but continue with locally available images.
    pub(super) async fn ensure_accounts(&self, pubkeys: &[Pubkey], fetches: &mut u64) {
        if let Err(error) = self.sync_accounts(pubkeys, fetches).await {
            warn!(?error, "failed to ensure accounts");
        }
    }

    async fn sync_accounts(&self, pubkeys: &[Pubkey], fetches: &mut u64) -> ChainSyncResult<()> {
        let requests = pubkeys.iter().map(|&pubkey| ChainSyncAccount {
            pubkey,
            property: AccountProperty::Readonly,
        });
        *fetches += self.chainsync.ensure(requests).await?;
        Ok(())
    }
}
