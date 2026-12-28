use std::{collections::HashSet, fmt};

use delegation_program_api::state::DelegationRecord;
use mbv_core::token_programs::{
    ASSOCIATED_TOKEN_PROGRAM_ID, TOKEN_2022_PROGRAM_ID, TOKEN_PROGRAM_ID,
};
use solana_account::{AccountBuilder, AccountMode, AccountSharedData};
use solana_pubkey::Pubkey;

use crate::{
    chainlink::errors::{ChainlinkError, ChainlinkResult},
    cloner::{AccountCloneRequest, CloneSourceSlots, DelegationActions},
    remote_account_provider::{RemoteAccount, program_account::LoadedProgram},
};

/// A batch or program load requires the primary even when the companion is absent.
pub(super) struct ResolvedPair {
    pub(super) pubkey: Pubkey,
    pub(super) account: AccountSharedData,
    pub(super) companion_pubkey: Pubkey,
    pub(super) companion: Option<AccountSharedData>,
}

impl ResolvedPair {
    pub(super) fn from_snapshot(
        [pubkey, companion_pubkey]: [Pubkey; 2],
        [primary, companion]: [RemoteAccount; 2],
    ) -> ChainlinkResult<Self> {
        let account = primary
            .into_fresh_account()
            .ok_or(ChainlinkError::ResolvedAccountCouldNoLongerBeFound(pubkey))?;
        Ok(Self {
            pubkey,
            account,
            companion_pubkey,
            companion: companion.into_fresh_account(),
        })
    }
}

/// The source slot can differ from the delegation slot stored in the account.
pub(super) struct ResolvedAccount {
    pub(super) account: AccountBuilder,
    pub(super) delegation: Option<(DelegationRecord, Option<DelegationActions>)>,
    pub(super) source_slots: Option<CloneSourceSlots>,
}

impl ResolvedAccount {
    pub(super) fn plain(account: AccountBuilder) -> Self {
        Self {
            source_slots: Some(CloneSourceSlots::single(account.read().slot())),
            account,
            delegation: None,
        }
    }

    /// Owner updates track undelegation after the direct watch is released.
    /// Token program subscriptions are too broad for this purpose.
    pub(super) fn owner_to_watch(&self) -> Option<Pubkey> {
        let (record, _) = self.delegation.as_ref()?;
        let owner = record.owner;
        (self.account.read().is(AccountMode::Delegated)
            && !matches!(
                owner,
                TOKEN_PROGRAM_ID | TOKEN_2022_PROGRAM_ID | ASSOCIATED_TOKEN_PROGRAM_ID
            ))
        .then_some(owner)
    }
}

pub(crate) enum RefreshDecision {
    No,
    Yes,
    YesAndMarkEmptyIfNotFound,
}

#[derive(Default)]
pub(super) struct ClassifiedAccounts {
    pub(super) not_found: Vec<(Pubkey, u64)>,
    pub(super) plain: Vec<AccountCloneRequest>,
    pub(super) delegation_targets: Vec<(Pubkey, u64)>,
    pub(super) loader_v3_programs: Vec<(Pubkey, u64)>,
    pub(super) single_account_programs: Vec<(Pubkey, AccountBuilder)>,
    pub(super) atas: Vec<(Pubkey, mbv_core::token_programs::AtaInfo, u64)>,
}

pub(super) struct ResolvedAccounts {
    pub(super) requests: Vec<AccountCloneRequest>,
    pub(super) record_subs: Vec<Pubkey>,
    pub(super) missing_delegation_record: Vec<(Pubkey, u64)>,
}

pub(super) struct ResolvedPrograms {
    pub(super) loaded_programs: Vec<LoadedProgram>,
    pub(super) program_data_subs: HashSet<Pubkey>,
}

#[derive(Debug, Default, Clone)]
pub struct FetchAndCloneResult {
    pub not_found_on_chain: Vec<(Pubkey, u64)>,
    pub missing_delegation_record: Vec<(Pubkey, u64)>,
}

impl FetchAndCloneResult {
    pub fn pubkeys_not_found_on_chain(&self) -> Vec<Pubkey> {
        self.not_found_on_chain.iter().map(|(p, _)| *p).collect()
    }

    pub fn pubkeys_missing_delegation_record(&self) -> Vec<Pubkey> {
        self.missing_delegation_record.iter().map(|(p, _)| *p).collect()
    }

    pub fn is_ok(&self) -> bool {
        self.not_found_on_chain.is_empty() && self.missing_delegation_record.is_empty()
    }
}

impl fmt::Display for FetchAndCloneResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_ok() {
            write!(f, "All accounts fetched and cloned successfully")
        } else {
            if !self.not_found_on_chain.is_empty() {
                writeln!(
                    f,
                    "Accounts not found on chain: {:?}",
                    self.not_found_on_chain.iter().map(|(p, _)| p.to_string()).collect::<Vec<_>>()
                )?;
            }
            if !self.missing_delegation_record.is_empty() {
                writeln!(
                    f,
                    "Accounts missing delegation record: {:?}",
                    self.missing_delegation_record
                        .iter()
                        .map(|(p, _)| p.to_string())
                        .collect::<Vec<_>>()
                )?;
            }
            Ok(())
        }
    }
}
