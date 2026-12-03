use super::{Error, Result, UndelegatedAccount, pubkey};
use delegation_program_api::{
    consts::EXTERNAL_UNDELEGATE_DISCRIMINATOR,
    discriminator::DlpDiscriminator::{self, Undelegate, UndelegateWithRollbackAfterTimeout},
};
use mbv_core::token_programs::{EATA_PROGRAM_ID, try_derive_eata_address_and_bump};
use smallvec::SmallVec;
use solana_pubkey::Pubkey;
use yellowstone_grpc_proto::prelude::SubscribeUpdateTransactionInfo;

/// Finds distinct undelegated accounts in a successful transaction and its CPIs.
/// Ordinary releases must name this authority; timeout rollbacks remain authority-unfiltered.
/// Reference lookup failures abort decoding rather than return a partial target list.
pub(super) fn undelegated_accounts(
    tx: &SubscribeUpdateTransactionInfo,
    authority: Pubkey,
) -> Result<SmallVec<[UndelegatedAccount; 1]>> {
    let meta = tx.meta.as_ref().ok_or(Error::Protocol("missing transaction metadata"))?;
    let transaction =
        tx.transaction.as_ref().ok_or(Error::Protocol("missing transaction message"))?;
    let message = transaction
        .message
        .as_ref()
        .ok_or(Error::Protocol("missing transaction message"))?;
    // Lookup-table transactions are outside the supported contract. Ignore
    // them without attempting partial lifecycle decoding or stopping the feed.
    if !message.address_table_lookups.is_empty() {
        return Ok(SmallVec::new());
    }
    let key = |index: usize| {
        let bytes = message
            .account_keys
            .get(index)
            .ok_or(Error::Protocol("invalid account index"))?;
        pubkey(bytes)
    };
    let dlp = delegation_program_api::id();
    let outer = message
        .instructions
        .iter()
        .map(|ix| (ix.program_id_index, &ix.accounts, &ix.data));
    let inner = meta.inner_instructions.iter().flat_map(|group| &group.instructions);
    let mut accounts = SmallVec::<[UndelegatedAccount; 1]>::new();
    for (program_index, account_indices, data) in
        outer.chain(inner.clone().map(|ix| (ix.program_id_index, &ix.accounts, &ix.data)))
    {
        if key(program_index as usize)? != dlp {
            continue;
        }
        // DLP dispatches on the first discriminator byte and ignores the remaining bytes.
        let Some(&tag) = data.first() else { continue };
        let Ok(discriminator) = DlpDiscriminator::try_from(tag) else { continue };
        // Resolve instruction-account positions through the transaction's static key indices.
        let account = |position, missing| {
            let index = *account_indices.get(position).ok_or(Error::Protocol(missing))?;
            key(usize::from(index))
        };
        let position = match discriminator {
            Undelegate => {
                // DLP validates this validator signer against the delegation record's authority.
                let validator = account(0, "missing undelegation authority")?;
                if validator != authority {
                    continue;
                }
                1
            }
            UndelegateWithRollbackAfterTimeout => 0,
            _ => continue,
        };
        let pubkey = account(position, "missing undelegated account")?;
        accounts.push(UndelegatedAccount { pubkey, eata_seeds: None });
    }
    accounts.sort_unstable_by_key(|account| account.pubkey);
    accounts.dedup_by_key(|account| account.pubkey);
    if accounts.is_empty() {
        return Ok(accounts);
    }

    // A callback can supply identity only for a release already accepted above.
    // Its seeds must derive that exact PDA, so no instruction nesting match is needed.
    for ix in inner {
        let Some(seeds) = ix.data.strip_prefix(&EXTERNAL_UNDELEGATE_DISCRIMINATOR) else {
            continue;
        };
        if key(ix.program_id_index as usize)? != EATA_PROGRAM_ID {
            continue;
        }
        let Some(&target) = ix.accounts.first() else { continue };
        let Ok(eata) = key(usize::from(target)) else { continue };
        let Ok(index) = accounts.binary_search_by_key(&eata, |account| account.pubkey) else {
            continue;
        };
        if let Some(seeds) = callback_eata_seeds(eata, seeds) {
            accounts[index].eata_seeds = Some(seeds);
        }
    }
    Ok(accounts)
}

fn callback_eata_seeds(eata: Pubkey, seeds: &[u8]) -> Option<[Pubkey; 2]> {
    // Decode the Borsh seed vector as exactly two 32-byte seeds, without allocating.
    let (2, 32, wallet, 32, mint) =
        borsh::from_slice::<(u32, u32, [u8; 32], u32, [u8; 32])>(seeds).ok()?
    else {
        return None;
    };
    let wallet = Pubkey::new_from_array(wallet);
    let mint = Pubkey::new_from_array(mint);
    let (derived, _) = try_derive_eata_address_and_bump(&wallet, &mint)?;
    (derived == eata).then_some([wallet, mint])
}
