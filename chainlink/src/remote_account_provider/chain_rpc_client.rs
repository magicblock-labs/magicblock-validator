use std::{str::FromStr, sync::Arc};

use async_trait::async_trait;
use json::json;
use solana_account::Account;
use solana_account_decoder_client_types::UiAccount;
use solana_commitment_config::CommitmentConfig;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_rpc_client_api::{
    client_error,
    config::{RpcAccountInfoConfig, RpcProgramAccountsConfig},
    request::RpcRequest,
    response::{Response, RpcResult},
};

// -----------------
// Trait
// -----------------
#[async_trait]
pub trait ChainRpcClient: Send + Sync + Clone + 'static {
    fn commitment(&self) -> CommitmentConfig;

    async fn get_slot(&self) -> client_error::Result<u64>;

    async fn get_account_with_config(
        &self,
        pubkey: &Pubkey,
        config: RpcAccountInfoConfig,
    ) -> RpcResult<Option<Account>>;

    async fn get_multiple_accounts_with_config(
        &self,
        pubkeys: &[Pubkey],
        config: RpcAccountInfoConfig,
    ) -> RpcResult<Vec<Option<Account>>>;

    async fn get_program_accounts_with_config(
        &self,
        pubkey: &Pubkey,
        config: RpcProgramAccountsConfig,
    ) -> client_error::Result<Vec<(Pubkey, Account)>>;
}

// -----------------
// Implementation
// -----------------
#[derive(Clone)]
pub struct ChainRpcClientImpl {
    pub(crate) rpc_client: Arc<RpcClient>,
}

impl ChainRpcClientImpl {
    pub fn new(rpc_client: RpcClient) -> Self {
        Self { rpc_client: Arc::new(rpc_client) }
    }

    pub fn new_from_url(rpc_url: &str, commitment: CommitmentConfig) -> Self {
        let client = RpcClient::new_with_commitment(rpc_url.to_string(), commitment);
        Self::new(client)
    }
}

fn decode_account(account: Option<UiAccount>) -> client_error::Result<Option<Account>> {
    account
        .map(|account| {
            account.to_account().ok_or_else(|| {
                client_error::ErrorKind::Custom("Failed to decode RPC account".to_string()).into()
            })
        })
        .transpose()
}

fn strip_rpc_url(mut error: client_error::Error) -> client_error::Error {
    // Provider URLs may contain credentials; keep the error kind and status without the URL.
    if let client_error::ErrorKind::Reqwest(source) = *error.kind {
        *error.kind = source.without_url().into();
    }
    error
}

#[async_trait]
impl ChainRpcClient for ChainRpcClientImpl {
    fn commitment(&self) -> CommitmentConfig {
        self.rpc_client.commitment()
    }

    async fn get_slot(&self) -> client_error::Result<u64> {
        self.rpc_client.get_slot().await
    }

    async fn get_account_with_config(
        &self,
        pubkey: &Pubkey,
        config: RpcAccountInfoConfig,
    ) -> RpcResult<Option<Account>> {
        // The SDK helper wraps upstream errors as AccountNotFound and loses their type.
        let resp: Response<Option<UiAccount>> = self
            .rpc_client
            .send(
                RpcRequest::GetAccountInfo,
                json!([pubkey.to_string(), config]),
            )
            .await
            .map_err(strip_rpc_url)?;
        Ok(Response {
            context: resp.context,
            value: decode_account(resp.value)?,
        })
    }
    async fn get_multiple_accounts_with_config(
        &self,
        pubkeys: &[Pubkey],
        config: RpcAccountInfoConfig,
    ) -> RpcResult<Vec<Option<Account>>> {
        let resp = self
            .rpc_client
            .get_multiple_ui_accounts_with_config(pubkeys, config)
            .await
            .map_err(strip_rpc_url)?;
        Ok(Response {
            context: resp.context,
            value: resp
                .value
                .into_iter()
                .map(decode_account)
                .collect::<client_error::Result<_>>()?,
        })
    }

    async fn get_program_accounts_with_config(
        &self,
        pubkey: &Pubkey,
        config: RpcProgramAccountsConfig,
    ) -> client_error::Result<Vec<(Pubkey, Account)>> {
        self.rpc_client
            .get_program_ui_accounts_with_config(pubkey, config)
            .await?
            .into_iter()
            .map(|(pubkey, account)| {
                let data = account.data.decode().ok_or_else(|| {
                    client_error::ErrorKind::Custom(format!(
                        "failed to decode program account {pubkey} data"
                    ))
                })?;
                let owner = Pubkey::from_str(&account.owner).map_err(|err| {
                    client_error::ErrorKind::Custom(format!(
                        "failed to decode program account {pubkey} owner: {err}"
                    ))
                })?;
                Ok((
                    pubkey,
                    Account {
                        lamports: account.lamports,
                        data,
                        owner,
                        executable: account.executable,
                        rent_epoch: account.rent_epoch,
                    },
                ))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use solana_account_decoder_client_types::UiAccountData;

    use super::*;

    /// An undecodable response must not be used as evidence of base absence.
    #[test]
    fn malformed_rpc_account_is_not_a_missing_account() {
        let malformed = UiAccount {
            lamports: 1,
            data: UiAccountData::LegacyBinary("not base58".to_string()),
            owner: Pubkey::default().to_string(),
            executable: false,
            rent_epoch: 0,
            space: None,
        };
        assert!(decode_account(Some(malformed)).is_err());
        assert!(decode_account(None).unwrap().is_none());
    }
}
