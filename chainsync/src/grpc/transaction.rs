use super::{Error, Result, UndelegatedAccount, pubkey};
use delegation_program_api::{
    consts::EXTERNAL_UNDELEGATE_DISCRIMINATOR,
    discriminator::DlpDiscriminator::{self, Undelegate, UndelegateWithRollbackAfterTimeout},
};
use mbv_core::token_programs::{EATA_PROGRAM_ID, try_derive_eata_address_and_bump};
use smallvec::SmallVec;
use solana_pubkey::Pubkey;
use yellowstone_grpc_proto::prelude::{
    Message, SubscribeUpdateTransactionInfo, TransactionStatusMeta,
};

use crate::metrics;

type UndelegatedAccounts = SmallVec<[UndelegatedAccount; 1]>;

/// Finds distinct undelegated accounts in a successful transaction and its CPIs.
/// Ordinary undelegations must name this authority; timeout rollbacks remain authority-unfiltered.
/// Reference lookup failures abort decoding rather than return a partial target list.
pub(super) fn undelegated_accounts(
    tx: &SubscribeUpdateTransactionInfo,
    authority: Pubkey,
) -> Result<UndelegatedAccounts> {
    let meta = tx.meta.as_ref().ok_or(Error::Protocol("missing transaction metadata"))?;
    let message = tx
        .transaction
        .as_ref()
        .and_then(|transaction| transaction.message.as_ref())
        .ok_or(Error::Protocol("missing transaction message"))?;
    if !message.address_table_lookups.is_empty() {
        return decode_alt_undelegations(message, meta, authority);
    }
    decode_undelegations(message, meta, authority, &[message.account_keys.as_slice()])
}

/// Temporary compatibility with the committor's v0 ALT fallback. Remove this path
/// and its counter when that fallback is retired.
fn decode_alt_undelegations(
    message: &Message,
    meta: &TransactionStatusMeta,
    authority: Pubkey,
) -> Result<UndelegatedAccounts> {
    let (mut writable, mut readonly) = (0, 0);
    for lookup in &message.address_table_lookups {
        writable += lookup.writable_indexes.len();
        readonly += lookup.readonly_indexes.len();
    }
    // Incomplete metadata can shift indices. Do not decode partial results.
    if writable != meta.loaded_writable_addresses.len()
        || readonly != meta.loaded_readonly_addresses.len()
    {
        return Ok(UndelegatedAccounts::new());
    }
    let segments = [
        message.account_keys.as_slice(),
        meta.loaded_writable_addresses.as_slice(),
        meta.loaded_readonly_addresses.as_slice(),
    ];
    let accounts = decode_undelegations(message, meta, authority, &segments)?;
    if !accounts.is_empty() {
        metrics::alt_undelegation_transaction();
    }
    Ok(accounts)
}

/// Decodes undelegations and attaches projection identity using execution-order key segments.
fn decode_undelegations(
    message: &Message,
    meta: &TransactionStatusMeta,
    authority: Pubkey,
    key_segments: &[&[Vec<u8>]],
) -> Result<UndelegatedAccounts> {
    let key = |mut index: usize| {
        for keys in key_segments {
            if let Some(bytes) = keys.get(index) {
                return pubkey(bytes);
            }
            index -= keys.len();
        }
        Err(Error::Protocol("invalid account index"))
    };
    let dlp = delegation_program_api::id();
    let outer = message
        .instructions
        .iter()
        .map(|ix| (ix.program_id_index, &ix.accounts, &ix.data));
    let inner = meta.inner_instructions.iter().flat_map(|group| &group.instructions);
    let mut accounts = UndelegatedAccounts::new();
    for (program_index, account_indices, data) in
        outer.chain(inner.clone().map(|ix| (ix.program_id_index, &ix.accounts, &ix.data)))
    {
        if key(program_index as usize)? != dlp {
            continue;
        }
        // DLP dispatches on the first discriminator byte and ignores the remaining bytes.
        let Some(&tag) = data.first() else { continue };
        let Ok(discriminator) = DlpDiscriminator::try_from(tag) else { continue };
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
    if accounts.is_empty() {
        return Ok(accounts);
    }
    accounts.sort_unstable_by_key(|account| account.pubkey);
    accounts.dedup_by_key(|account| account.pubkey);

    // A callback can supply identity only for an undelegation already accepted above.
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
