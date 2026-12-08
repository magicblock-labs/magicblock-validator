use serde::{Deserialize, Serialize};
use solana_account::{Account, AccountSharedData, ReadableAccount};
use solana_message::Address as Pubkey;
use wincode::{SchemaRead, SchemaWrite};

use crate::token_programs::{
    EATA_PROGRAM_ID, EphemeralAta, try_derive_eata_address_and_bump,
    try_derive_supported_ata_pubkeys, try_remap_ata_to_eata,
};

pub type CommittedAccountRef = (Pubkey, AccountSharedData);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite)]
pub struct CommittedAccount {
    pub pubkey: Pubkey,
    pub account: Account,
    pub remote_slot: u64,
    /// Commit ID reserved atomically when this intent was scheduled.
    pub commit_id: u64,
}

impl From<CommittedAccountRef> for CommittedAccount {
    fn from(value: CommittedAccountRef) -> Self {
        let remote_slot = value.1.slot();
        let commit_id = u64::from(value.1.commit_seq());
        Self {
            pubkey: value.0,
            account: value.1.into(),
            remote_slot,
            commit_id,
        }
    }
}

impl CommittedAccount {
    /// Build a CommittedAccount from an AccountSharedData reference, remapping
    /// ATA -> eATA if applicable.
    pub fn from_account_shared(pubkey: Pubkey, account_shared: &AccountSharedData) -> Self {
        let remote_slot = account_shared.slot();
        let commit_id = u64::from(account_shared.commit_seq());
        if let Some((eata_pubkey, eata)) = try_remap_ata_to_eata(&pubkey, account_shared) {
            return CommittedAccount {
                pubkey: eata_pubkey,
                account: eata.into(),
                remote_slot,
                commit_id,
            };
        }

        let account = Account {
            lamports: account_shared.lamports(),
            data: account_shared.data().to_vec(),
            owner: *account_shared.owner(),
            executable: account_shared.executable(),
            rent_epoch: account_shared.rent_epoch(),
        };
        CommittedAccount {
            pubkey,
            account,
            remote_slot,
            commit_id,
        }
    }

    /// Candidate ATA addresses this committed eATA may have been remapped from
    /// by `from_account_shared`, or `None` for non-eATA accounts.
    pub fn projected_ata_pubkeys(&self) -> Option<Vec<Pubkey>> {
        if self.account.owner != EATA_PROGRAM_ID {
            return None;
        }
        let eata = EphemeralAta::try_from_account_data(&self.account.data)?;
        let (eata_pubkey, bump) = try_derive_eata_address_and_bump(&eata.owner, &eata.mint)?;
        if eata_pubkey != self.pubkey || bump != eata.bump {
            return None;
        }
        Some(
            try_derive_supported_ata_pubkeys(&eata.owner, &eata.mint)
                .token_2022_first()
                .into_iter()
                .flatten()
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use solana_account::{AccountBuilder, AccountMode, AccountSharedData, WritableAccount};

    use super::*;
    use crate::token_programs::{
        TOKEN_2022_PROGRAM_ID, TOKEN_PROGRAM_ID, derive_ata_with_token_program, derive_eata,
    };

    /// Proves commit serialization retains account-state ownership without
    /// substituting invocation-frame provenance.
    #[test]
    fn committed_account_preserves_account_owner() {
        let owner = Pubkey::new_unique();
        let mut account = AccountSharedData::default();
        account.set_owner(owner);

        let committed = CommittedAccount::from_account_shared(Pubkey::new_unique(), &account);

        assert_eq!(committed.account.owner, owner);
    }

    /// Proves a committed eATA maps back to its candidate projected ATAs,
    /// while non-eATA accounts and mismatched eATA PDAs return `None`.
    #[test]
    fn projected_ata_pubkeys_lead_back_to_the_remapped_ata() {
        let (wallet_owner, mint) = (Pubkey::new_unique(), Pubkey::new_unique());
        let ata = derive_ata_with_token_program(&wallet_owner, &mint, &TOKEN_PROGRAM_ID);
        let mut data = vec![0; 165];
        data[..32].copy_from_slice(mint.as_ref());
        data[32..64].copy_from_slice(wallet_owner.as_ref());
        let account = Account {
            lamports: 1,
            data,
            owner: TOKEN_PROGRAM_ID,
            ..Default::default()
        };
        let account = AccountBuilder::from(AccountSharedData::from(account))
            .mode(AccountMode::Delegated)
            .build();

        let eata = CommittedAccount::from_account_shared(ata, &account);

        assert_eq!(eata.pubkey, derive_eata(&wallet_owner, &mint));
        let ata_2022 = derive_ata_with_token_program(&wallet_owner, &mint, &TOKEN_2022_PROGRAM_ID);
        assert_eq!(eata.projected_ata_pubkeys(), Some(vec![ata_2022, ata]));

        let elsewhere = CommittedAccount {
            pubkey: Pubkey::new_unique(),
            ..eata.clone()
        };
        assert_eq!(elsewhere.projected_ata_pubkeys(), None);

        let mut bad_bump = eata.clone();
        bad_bump.account.data[72] = bad_bump.account.data[72].wrapping_add(1);
        assert_eq!(bad_bump.projected_ata_pubkeys(), None);

        let plain = CommittedAccount::from_account_shared(ata, &AccountSharedData::default());
        assert_eq!(plain.projected_ata_pubkeys(), None);
    }
}
