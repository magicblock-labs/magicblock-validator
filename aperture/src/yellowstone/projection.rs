use std::{ops::Range, sync::Arc, time::SystemTime};

use agave_transaction_view::transaction_version::TransactionVersion;
use bytes::Bytes;
use ledger::schema::{Block, Execution};
use nucleus::runtime::TransactionView;
use solana_account::{AccountSharedData, ReadableAccount};
use solana_pubkey::Pubkey;
use yellowstone_grpc_proto::{
    geyser::{
        SlotStatus, SubscribeUpdate, SubscribeUpdateAccount, SubscribeUpdateAccountInfo,
        SubscribeUpdateBlockMeta, SubscribeUpdateSlot, SubscribeUpdateTransaction,
        SubscribeUpdateTransactionInfo, subscribe_update::UpdateOneof,
    },
    solana::storage::confirmed_block::{
        BlockHeight, CompiledInstruction, InnerInstruction, InnerInstructions, Message,
        MessageHeader, ReturnData, Transaction, TransactionConfig, TransactionError,
        TransactionStatusMeta, UnixTimestamp,
    },
};

/// A matched update waiting for one client to read it.
pub(super) struct Delivery {
    // The client's filter revision, not the generation of the Engine event.
    pub generation: u64,
    // Stamp once at fanout so all recipients see the same time.
    pub created_at: SystemTime,
    pub labels: Vec<String>,
    pub payload: Payload,
}

impl Delivery {
    /// Slice only the data sent to this client; selectors match the full account.
    pub(super) fn into_update(self, slices: &[Range<usize>]) -> SubscribeUpdate {
        let update = match self.payload {
            Payload::Account(slot, account) => {
                let mut account = Arc::unwrap_or_clone(account);
                if !slices.is_empty() {
                    account.data = slice(&account.data, slices);
                }
                UpdateOneof::Account(SubscribeUpdateAccount {
                    slot,
                    account: Some(account),
                    ..Default::default()
                })
            }
            Payload::Transaction(tx) => UpdateOneof::Transaction(Arc::unwrap_or_clone(tx)),
            Payload::Slot(slot) => UpdateOneof::Slot(finalized_slot(slot)),
            Payload::BlockMeta(block) => UpdateOneof::BlockMeta(Arc::unwrap_or_clone(block)),
        };
        SubscribeUpdate {
            filters: self.labels,
            update_oneof: Some(update),
            created_at: Some(self.created_at.into()),
        }
    }
}

pub(super) enum Payload {
    Account(u64, Arc<SubscribeUpdateAccountInfo>),
    Transaction(Arc<SubscribeUpdateTransaction>),
    Slot(u64),
    BlockMeta(Arc<SubscribeUpdateBlockMeta>),
}

pub(super) fn transaction(
    view: &TransactionView,
    execution: &Execution,
) -> SubscribeUpdateTransaction {
    let header = MessageHeader {
        num_required_signatures: view.num_required_signatures().into(),
        num_readonly_signed_accounts: view.num_readonly_signed_static_accounts().into(),
        num_readonly_unsigned_accounts: view.num_readonly_unsigned_static_accounts().into(),
    };
    let message = Message {
        header: Some(header),
        account_keys: view.static_account_keys().iter().map(|key| key.as_ref().to_vec()).collect(),
        recent_blockhash: view.recent_blockhash().as_ref().to_vec(),
        instructions: view
            .instructions_iter()
            .map(|ix| CompiledInstruction {
                program_id_index: ix.program_id_index.into(),
                accounts: ix.accounts.to_vec(),
                data: ix.data.to_vec(),
            })
            .collect(),
        versioned: !matches!(view.version(), TransactionVersion::Legacy),
        // Engine admission rejects address table lookups.
        address_table_lookups: Vec::new(),
        config: view.transaction_config().map(|config| TransactionConfig {
            priority_fee: config.priority_fee_lamports(),
            compute_unit_limit: config.compute_unit_limit(),
            loaded_accounts_data_size_limit: config.loaded_accounts_data_size_limit(),
            heap_size: config.requested_heap_size(),
        }),
    };
    #[expect(
        clippy::expect_used,
        reason = "the error schema contains only fixed-width integers and enum tags"
    )]
    let err = execution.header.result.as_ref().err().map(|err| TransactionError {
        err: wincode::serialize(err).expect("fixed-width transaction error must serialize"),
    });
    let mut meta = TransactionStatusMeta {
        err,
        inner_instructions_none: true,
        log_messages_none: true,
        return_data_none: true,
        ..Default::default()
    };
    if let Some(details) = &execution.details {
        meta.fee = details.fee;
        meta.pre_balances = details.balances.pre.clone();
        meta.post_balances = details.balances.post.clone();
        meta.log_messages.clone_from(&details.logs);
        meta.log_messages_none = false;
        meta.compute_units_consumed = Some(details.compute_units);
        if let Some(cpi) = &details.cpi {
            meta.inner_instructions_none = false;
            meta.inner_instructions = cpi
                .iter()
                .enumerate()
                .filter(|(_, group)| !group.0.is_empty())
                .map(|(index, group)| InnerInstructions {
                    index: index as u32,
                    instructions: group
                        .0
                        .iter()
                        .map(|ix| InnerInstruction {
                            program_id_index: ix.compiled.program_index.into(),
                            accounts: ix.compiled.accounts.clone(),
                            data: ix.compiled.data.clone(),
                            stack_height: Some(ix.stack_height.into()),
                        })
                        .collect(),
                })
                .collect();
        }
        if let Some(data) = &details.return_data {
            meta.return_data_none = false;
            meta.return_data = Some(ReturnData {
                program_id: data.program.to_vec(),
                data: data.data.as_ref().clone(),
            });
        }
    }
    SubscribeUpdateTransaction {
        slot: execution.header.slot,
        transaction: Some(SubscribeUpdateTransactionInfo {
            signature: execution.header.signature.as_ref().to_vec(),
            transaction: Some(Transaction {
                signatures: view.signatures().iter().map(|sig| sig.as_ref().to_vec()).collect(),
                message: Some(message),
            }),
            meta: Some(meta),
            ..Default::default()
        }),
        ..Default::default()
    }
}

// Let protobuf bytes own the snapshot without copying the account data again.
struct AccountData(AccountSharedData);

impl AsRef<[u8]> for AccountData {
    fn as_ref(&self) -> &[u8] {
        self.0.data()
    }
}

pub(super) fn account(
    key: Pubkey,
    image: AccountSharedData,
    write_version: u64,
) -> SubscribeUpdateAccountInfo {
    SubscribeUpdateAccountInfo {
        pubkey: key.as_ref().to_vec(),
        lamports: image.lamports(),
        owner: image.owner().as_ref().to_vec(),
        executable: image.executable(),
        rent_epoch: image.rent_epoch(),
        data: Bytes::from_owner(AccountData(image)),
        write_version,
        ..Default::default()
    }
}

fn finalized_slot(slot: u64) -> SubscribeUpdateSlot {
    SubscribeUpdateSlot {
        slot,
        parent: slot.checked_sub(1),
        status: SlotStatus::SlotFinalized.into(),
        ..Default::default()
    }
}

pub(super) fn block_meta(block: &Block) -> SubscribeUpdateBlockMeta {
    SubscribeUpdateBlockMeta {
        slot: block.slot,
        blockhash: block.hash.to_string(),
        block_time: Some(UnixTimestamp { timestamp: block.time }),
        block_height: Some(BlockHeight { block_height: block.slot }),
        parent_slot: block.slot.saturating_sub(1),
        parent_blockhash: block.parent.to_string(),
        ..Default::default()
    }
}

fn slice(data: &Bytes, slices: &[Range<usize>]) -> Bytes {
    match slices {
        [range] if range.end <= data.len() => data.slice(range.clone()),
        [_] => Bytes::new(),
        [..] => {
            // Yellowstone omits slices that do not fit this account rather than clipping them.
            let ranges = slices.iter().filter(|range| range.end <= data.len());
            let mut bytes = Vec::with_capacity(ranges.clone().map(|range| range.len()).sum());
            for range in ranges {
                bytes.extend_from_slice(&data[range.clone()]);
            }
            bytes.into()
        }
    }
}
