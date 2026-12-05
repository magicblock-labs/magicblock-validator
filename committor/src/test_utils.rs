//! Test utilities for magicblock-committor-service tests

use std::collections::HashMap;

use delegation_program_interface::UndelegationRequester;
use solana_account::Account;
use solana_pubkey::Pubkey;

use crate::shared::account_state::{
    AccountSnapshot, DelegationInfo, DelegationVersion, TaskInfoProvider, TaskInfoProviderResult,
};

#[derive(Default)]
pub(crate) struct MockInfoProvider {
    pub delegation_info: HashMap<Pubkey, (UndelegationRequester, Pubkey)>,
    pub delegation_versions: HashMap<Pubkey, DelegationVersion>,
    /// `None` allows a lookup that intentionally returns no account.
    pub base_accounts: HashMap<Pubkey, Option<Account>>,
}

#[async_trait::async_trait]
impl TaskInfoProvider for MockInfoProvider {
    async fn fetch_delegation_info(
        &self,
        accounts: &[AccountSnapshot],
        _: u64,
    ) -> TaskInfoProviderResult<HashMap<Pubkey, DelegationInfo>> {
        Ok(accounts
            .iter()
            .map(|(pubkey, _)| {
                let (undelegation_requester, rent_payer) = self
                    .delegation_info
                    .get(pubkey)
                    .copied()
                    .unwrap_or((UndelegationRequester::None, *pubkey));
                (
                    *pubkey,
                    DelegationInfo {
                        undelegation_requester,
                        version: self
                            .delegation_versions
                            .get(pubkey)
                            .copied()
                            .unwrap_or(DelegationVersion::Legacy),
                        rent_payer,
                    },
                )
            })
            .collect())
    }

    async fn get_base_accounts(
        &self,
        pubkeys: &[Pubkey],
        _: u64,
    ) -> TaskInfoProviderResult<HashMap<Pubkey, Account>> {
        Ok(pubkeys
            .iter()
            .filter_map(|pubkey| {
                self.base_accounts
                    .get(pubkey)
                    .cloned()
                    .flatten()
                    .map(|account| (*pubkey, account))
            })
            .collect())
    }
}

/// Initialize logging for tests. Call this at the start of each test
/// to enable structured logging via tracing.
///
/// This respects the RUST_LOG environment variable.
/// Example: `RUST_LOG=trace cargo test`
pub(crate) fn init_test_logger() {
    // Repeated across tests in a process, so failures to install are expected
    // and ignored: the first caller wins.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_test_writer()
        .try_init();
}
