use std::collections::HashMap;

use async_trait::async_trait;
use delegation_program_api::{
    delegation_metadata_seeds_from_delegated_account,
    delegation_record_seeds_from_delegated_account,
    state::{DelegationMetadata, DelegationRecord},
};
use metrics::metrics;
use rpc_client::{MagicBlockRpcClientError, MagicblockRpcClient};
use solana_account::Account;
use solana_account_decoder::UiAccountEncoding;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::{
    client_error::ErrorKind, config::RpcAccountInfoConfig,
    custom_error::JSON_RPC_SERVER_ERROR_MIN_CONTEXT_SLOT_NOT_REACHED, request::RpcError,
};
use solana_signature::Signature;

/// A delegated account paired with the base-layer slot of the state
/// snapshot being committed for it (`CommittedAccount::remote_slot`).
/// The slot identifies the delegation session; a different record stamp
/// belongs to another delegation of the same account.
pub type AccountSnapshot = (Pubkey, u64);

#[async_trait]
pub(crate) trait TaskInfoProvider: Send + Sync + 'static {
    /// Fetches delegation metadata keyed by delegated account pubkey.
    async fn fetch_delegation_metadata(
        &self,
        accounts: &[AccountSnapshot],
        min_context_slot: u64,
    ) -> TaskInfoProviderResult<HashMap<Pubkey, DelegationMetadata>>;

    async fn get_base_accounts(
        &self,
        pubkeys: &[Pubkey],
        min_context_slot: u64,
    ) -> TaskInfoProviderResult<HashMap<Pubkey, Account>>;
}

// ---------------------------------------------------------------------------
// RpcTaskInfoProvider
// ---------------------------------------------------------------------------

/// Pure RPC implementation of [`TaskInfoProvider`] — no caching.
pub(crate) struct RpcTaskInfoProvider {
    rpc_client: MagicblockRpcClient,
}

impl RpcTaskInfoProvider {
    pub(crate) fn new(rpc_client: MagicblockRpcClient) -> Self {
        Self { rpc_client }
    }

    pub(crate) async fn fetch_metadata(
        rpc_client: &MagicblockRpcClient,
        accounts: &[AccountSnapshot],
        min_context_slot: u64,
    ) -> TaskInfoProviderResult<Vec<DelegationMetadata>> {
        if accounts.is_empty() {
            return Ok(Vec::new());
        }

        // Fetch the delegation record alongside the metadata to pin the
        // delegation session: a record created after the account's
        // snapshot slot belongs to a newer delegation of the same
        // account, and committing the old snapshot into it must fail
        // terminally.
        let pda_accounts: Vec<Pubkey> = accounts
            .iter()
            .flat_map(|(delegated_account, _)| {
                [
                    Pubkey::find_program_address(
                        delegation_record_seeds_from_delegated_account!(delegated_account),
                        &delegation_program_api::id(),
                    )
                    .0,
                    Pubkey::find_program_address(
                        delegation_metadata_seeds_from_delegated_account!(delegated_account),
                        &delegation_program_api::id(),
                    )
                    .0,
                ]
            })
            .collect();

        let fetched = Self::fetch_accounts(rpc_client, &pda_accounts, min_context_slot).await?;

        let (account_pairs, _) = fetched.as_chunks::<2>();
        let (pda_pairs, _) = pda_accounts.as_chunks::<2>();
        account_pairs
            .iter()
            .zip(pda_pairs)
            .zip(accounts)
            .map(|((pair, pdas), (delegated_account, snapshot_slot))| {
                if pair.iter().any(|account| account.owner != delegation_program_api::id()) {
                    return Err(TaskInfoProviderError::InvalidAccountDataError(pdas[0]));
                }
                let record_data = pair[0]
                    .data
                    .get(..DelegationRecord::size_with_discriminator())
                    .ok_or(TaskInfoProviderError::InvalidAccountDataError(pdas[0]))?;
                let record = DelegationRecord::try_from_bytes_with_discriminator(record_data)
                    .map_err(|_| TaskInfoProviderError::InvalidAccountDataError(pdas[0]))?;
                // Snapshot slot 0 means the intent carries no snapshot
                // provenance (synthetic/test intents); skip the session
                // comparison since there is nothing to compare against.
                if *snapshot_slot > 0 && record.delegation_slot != *snapshot_slot {
                    return Err(TaskInfoProviderError::DelegationSessionChangedError {
                        delegated_account: *delegated_account,
                        delegation_slot: record.delegation_slot,
                        snapshot_slot: *snapshot_slot,
                    });
                }
                DelegationMetadata::try_from_bytes_with_discriminator(&pair[1].data)
                    .map_err(|_| TaskInfoProviderError::InvalidAccountDataError(pdas[1]))
            })
            .collect()
    }

    pub(crate) async fn fetch_accounts(
        rpc_client: &MagicblockRpcClient,
        pubkeys: &[Pubkey],
        min_context_slot: u64,
    ) -> TaskInfoProviderResult<Vec<Account>> {
        match Self::fetch_accounts_at_slot(rpc_client, pubkeys, min_context_slot).await {
            // A single missing row must not retire a confirmed commit's follow-up.
            // Recheck the whole batch without relaxing the snapshot slot.
            Err(TaskInfoProviderError::AccountNotFoundError(_)) => {
                let slot = rpc_client.get_slot().await?.max(min_context_slot);
                Self::fetch_accounts_at_slot(rpc_client, pubkeys, slot).await
            }
            result => result,
        }
    }

    async fn fetch_accounts_at_slot(
        rpc_client: &MagicblockRpcClient,
        pubkeys: &[Pubkey],
        min_context_slot: u64,
    ) -> TaskInfoProviderResult<Vec<Account>> {
        if pubkeys.is_empty() {
            return Ok(Vec::new());
        }

        metrics::inc_task_info_fetcher_a_count();
        let commitment = rpc_client.commitment();
        let accounts = rpc_client
            .get_multiple_accounts_with_config(
                pubkeys,
                RpcAccountInfoConfig {
                    encoding: Some(UiAccountEncoding::Base64Zstd),
                    commitment: Some(commitment),
                    data_slice: None,
                    min_context_slot: Some(min_context_slot),
                },
                None,
            )
            .await
            .map_err(|err| TaskInfoProviderError::map_client_error(min_context_slot, err))?;

        pubkeys
            .iter()
            .zip(accounts)
            .map(|(key, account)| account.ok_or(TaskInfoProviderError::AccountNotFoundError(*key)))
            .collect()
    }
}

#[async_trait]
impl TaskInfoProvider for RpcTaskInfoProvider {
    async fn fetch_delegation_metadata(
        &self,
        accounts: &[AccountSnapshot],
        min_context_slot: u64,
    ) -> TaskInfoProviderResult<HashMap<Pubkey, DelegationMetadata>> {
        Ok(accounts
            .iter()
            .map(|(pk, _)| *pk)
            .zip(Self::fetch_metadata(&self.rpc_client, accounts, min_context_slot).await?)
            .collect())
    }

    async fn get_base_accounts(
        &self,
        pubkeys: &[Pubkey],
        min_context_slot: u64,
    ) -> TaskInfoProviderResult<HashMap<Pubkey, Account>> {
        let accounts = Self::fetch_accounts(&self.rpc_client, pubkeys, min_context_slot).await?;
        Ok(pubkeys.iter().copied().zip(accounts).collect())
    }
}

#[derive(thiserror::Error, Debug)]
pub enum TaskInfoProviderError {
    #[error("Metadata not found for: {0}")]
    AccountNotFoundError(Pubkey),
    #[error("InvalidAccountDataError for: {0}")]
    InvalidAccountDataError(Pubkey),
    #[error(
        "Delegation session changed for {delegated_account}: delegated at slot {delegation_slot}, committed state is from slot {snapshot_slot}"
    )]
    DelegationSessionChangedError {
        delegated_account: Pubkey,
        delegation_slot: u64,
        snapshot_slot: u64,
    },
    #[error("Minimum context slot {0} not reached: {1}")]
    MinContextSlotNotReachedError(u64, Box<MagicBlockRpcClientError>),
    #[error("MagicBlockRpcClientError: {0}")]
    MagicBlockRpcClientError(Box<MagicBlockRpcClientError>),
}

impl TaskInfoProviderError {
    /// Base reports a lagging node separately when the request sets min_context_slot.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::AccountNotFoundError(_) => false,
            Self::MinContextSlotNotReachedError(_, _) => true,
            Self::MagicBlockRpcClientError(err) => err.is_transient(),
            Self::InvalidAccountDataError(_) => false,
            Self::DelegationSessionChangedError { .. } => false,
        }
    }

    pub fn map_client_error(min_context_slot: u64, e: MagicBlockRpcClientError) -> Self {
        const MIN_CONTEXT_SLOT_MSG1: &str = "Minimum context slot has not been reached";
        const MIN_CONTEXT_SLOT_MSG2: &str = "Min context slot not reached";
        fn is_min_context_slot_msg(msg: &str) -> bool {
            msg.contains(MIN_CONTEXT_SLOT_MSG1) || msg.contains(MIN_CONTEXT_SLOT_MSG2)
        }

        let orig = e;
        let err = match &orig {
            MagicBlockRpcClientError::RpcClientError(err)
            | MagicBlockRpcClientError::SendTransaction(err) => Some(err),
            _ => None,
        };
        let Some(err) = err else {
            return Self::MagicBlockRpcClientError(Box::new(orig));
        };

        match &*err.kind {
            ErrorKind::RpcError(rpc_err) => match rpc_err {
                RpcError::ForUser(msg) if is_min_context_slot_msg(msg) => {
                    Self::MinContextSlotNotReachedError(min_context_slot, Box::new(orig))
                }
                RpcError::RpcResponseError {
                    code: JSON_RPC_SERVER_ERROR_MIN_CONTEXT_SLOT_NOT_REACHED,
                    ..
                } => Self::MinContextSlotNotReachedError(min_context_slot, Box::new(orig)),
                RpcError::RpcResponseError { message, .. } if is_min_context_slot_msg(message) => {
                    Self::MinContextSlotNotReachedError(min_context_slot, Box::new(orig))
                }
                _ => Self::MagicBlockRpcClientError(Box::new(orig)),
            },
            _ => Self::MagicBlockRpcClientError(Box::new(orig)),
        }
    }
}

impl From<MagicBlockRpcClientError> for TaskInfoProviderError {
    fn from(e: MagicBlockRpcClientError) -> Self {
        Self::MagicBlockRpcClientError(Box::new(e))
    }
}

impl TaskInfoProviderError {
    pub fn signature(&self) -> Option<Signature> {
        match self {
            Self::AccountNotFoundError(_) => None,
            Self::InvalidAccountDataError(_) => None,
            Self::DelegationSessionChangedError { .. } => None,
            Self::MinContextSlotNotReachedError(_, err) => err.signature(),
            Self::MagicBlockRpcClientError(err) => err.signature(),
        }
    }
}

pub type TaskInfoProviderResult<T, E = TaskInfoProviderError> = Result<T, E>;

#[tokio::test]
async fn missing_metadata_rechecks_the_delegation_session() {
    use delegation_program_api::state::UndelegationRequester;
    use solana_account_decoder::encode_ui_account;
    use solana_rpc_client::{mock_sender::MocksMap, nonblocking::rpc_client::RpcClient};
    use solana_rpc_client_api::request::RpcRequest;

    let key = Pubkey::new_unique();
    let record = DelegationRecord {
        authority: key,
        owner: key,
        delegation_slot: 42,
        lamports: 1,
        commit_frequency_ms: 0,
    };
    let metadata = DelegationMetadata {
        last_commit_id: 1,
        undelegation_requester: UndelegationRequester::None,
        seeds: vec![],
        rent_payer: key,
    };
    let mut record_data = vec![0; DelegationRecord::size_with_discriminator()];
    record.to_bytes_with_discriminator(&mut record_data).unwrap();
    let mut metadata_data = vec![];
    metadata.to_bytes_with_discriminator(&mut metadata_data).unwrap();
    let encode = |data| {
        let account = Account {
            owner: delegation_program_api::id(),
            data,
            ..Account::default()
        };
        encode_ui_account(&key, &account, UiAccountEncoding::Base64, None, None)
    };
    let record = encode(record_data);
    let entry = encode(metadata_data);

    for snapshot in [42, 41] {
        let mut mocks = MocksMap::default();
        mocks.insert(RpcRequest::GetSlot, json::json!(44));
        for (slot, value) in [(43, None), (44, Some(&entry))] {
            mocks.insert(
                RpcRequest::GetMultipleAccounts,
                json::json!({
                    "context": { "slot": slot }, "value": [record, value]
                }),
            );
        }
        let rpc = RpcClient::new_mock_with_mocks_map("succeeds", mocks).into();
        let result = RpcTaskInfoProvider::fetch_metadata(&rpc, &[(key, snapshot)], snapshot).await;
        if snapshot == 42 {
            assert_eq!(result.unwrap()[0], metadata);
        } else {
            assert!(matches!(
                result,
                Err(TaskInfoProviderError::DelegationSessionChangedError { .. })
            ));
        }
    }
}
