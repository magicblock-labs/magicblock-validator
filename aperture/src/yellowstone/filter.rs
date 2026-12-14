use std::{ops::Range, str::FromStr};

use base64::{Engine as _, prelude::BASE64_STANDARD};
use engine::feed::{AccountSelector, Interest, Memcmp, TransactionCandidates};
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use tonic::Status;
use yellowstone_grpc_proto::geyser::{
    CommitmentLevel, SubscribeRequest, SubscribeRequestAccountsDataSlice,
    SubscribeRequestFilterAccounts, SubscribeRequestFilterTransactions,
    subscribe_request_filter_accounts_filter::Filter,
    subscribe_request_filter_accounts_filter_memcmp::Data,
};

const MAX_FILTERS: usize = 16;
const MAX_FILTER_NAME_BYTES: usize = 128;
const MAX_KEYS: usize = 32;
const MAX_PREDICATES: usize = 4;
const MAX_MEMCMP_BYTES: usize = 128;

/// Validated filters for one client. Account matching is delegated to Engine;
/// transaction filters are checked here after the feed's coarse screening.
pub(super) struct Filters {
    pub(super) accounts: Vec<(String, AccountSelector)>,
    transactions: Vec<(String, TransactionFilter)>,
    pub(super) slots: Vec<String>,
    pub(super) blocks_meta: Vec<String>,
}

impl Filters {
    pub(super) fn parse(request: SubscribeRequest) -> Result<(Self, Vec<Range<usize>>), Status> {
        if request.from_slot.is_some() {
            return Err(Status::unimplemented(
                "Yellowstone only streams live updates; omit from_slot",
            ));
        }
        if !request.blocks.is_empty()
            || !request.transactions_status.is_empty()
            || !request.entry.is_empty()
            || !request.block_footer.is_empty()
            || request.slots.values().any(|filter| filter.interslot_updates == Some(true))
        {
            return Err(Status::unimplemented(
                "only live accounts, transactions, finalized slots, and block metadata are supported",
            ));
        }
        if request
            .commitment
            .is_some_and(|value| CommitmentLevel::try_from(value).is_err())
        {
            return Err(Status::invalid_argument("invalid commitment level"));
        }
        let mut names = request
            .accounts
            .keys()
            .chain(request.transactions.keys())
            .chain(request.slots.keys())
            .chain(request.blocks_meta.keys());
        if names.clone().count() > MAX_FILTERS {
            return Err(Status::invalid_argument(format!(
                "A Yellowstone subscription can have at most {MAX_FILTERS} named filters",
            )));
        }
        if names.any(|name| name.len() > MAX_FILTER_NAME_BYTES) {
            return Err(Status::invalid_argument(format!(
                "Yellowstone filter names must be at most {MAX_FILTER_NAME_BYTES} bytes",
            )));
        }

        let slices = data_slices(request.accounts_data_slice)?;
        let accounts = request
            .accounts
            .into_iter()
            .map(|(name, filter)| Ok((name, account(filter)?)))
            .collect::<Result<_, Status>>()?;
        let mut transactions = Vec::new();
        for (name, filter) in request.transactions {
            // MBV has no consensus votes. Vote-only filters never enter Engine interest.
            let vote_only = filter.vote == Some(true);
            let filter = TransactionFilter::parse(filter)?;
            if !vote_only {
                transactions.push((name, filter));
            }
        }
        let filters = Self {
            accounts,
            transactions,
            slots: request.slots.into_keys().collect(),
            blocks_meta: request.blocks_meta.into_keys().collect(),
        };
        Ok((filters, slices))
    }

    pub(super) fn add_to(&self, interest: &mut Interest, client: u64) {
        interest.accounts.extend(
            self.accounts.iter().enumerate().map(|(index, (_, filter))| AccountSelector {
                id: client * MAX_FILTERS as u64 + index as u64,
                accounts: filter.accounts.clone(),
                owners: filter.owners.clone(),
                data_size: filter.data_size,
                memcmp: filter
                    .memcmp
                    .iter()
                    .map(|cmp| Memcmp {
                        offset: cmp.offset,
                        bytes: cmp.bytes.clone(),
                    })
                    .collect(),
            }),
        );
        for (_, filter) in &self.transactions {
            filter.add_interest(false, &mut interest.transactions.succeeded);
            filter.add_interest(true, &mut interest.transactions.failed);
        }
        interest.slots |= !self.slots.is_empty() || !self.blocks_meta.is_empty();
    }

    pub(super) fn transaction_labels(
        &self,
        failed: bool,
        signature: &Signature,
        keys: &[Pubkey],
    ) -> Vec<String> {
        self.transactions
            .iter()
            .filter(|(_, filter)| filter.matches(failed, signature, keys))
            .map(|(label, _)| label.clone())
            .collect()
    }
}

/// Selector IDs pack the client and its filter position. A replacement can
/// reuse positions because the broker checks the event generation before routing.
pub(super) fn account_route(id: u64) -> (u64, usize) {
    (id / MAX_FILTERS as u64, (id % MAX_FILTERS as u64) as usize)
}

fn data_slices(
    request: Vec<SubscribeRequestAccountsDataSlice>,
) -> Result<Vec<Range<usize>>, Status> {
    if request.len() > MAX_FILTERS {
        return Err(Status::invalid_argument(format!(
            "Specify at most {MAX_FILTERS} account data slices"
        )));
    }
    let mut slices = Vec::with_capacity(request.len());
    let mut end = 0;
    for slice in request {
        let start = size(slice.offset)?;
        if start < end {
            return Err(Status::invalid_argument(
                "account data slices must be ordered and non-overlapping",
            ));
        }
        end = start.checked_add(size(slice.length)?).ok_or_else(|| {
            Status::invalid_argument("The account data slice offset and length are too large")
        })?;
        slices.push(start..end);
    }
    Ok(slices)
}

fn account(filter: SubscribeRequestFilterAccounts) -> Result<AccountSelector, Status> {
    if filter.cuckoo_accounts_filter.is_some() || filter.nonempty_txn_signature.is_some() {
        return Err(Status::unimplemented(
            "Yellowstone account filters support account, owner, datasize, and memcmp",
        ));
    }
    let accounts = keys(filter.account, "account")?;
    let owners = keys(filter.owner, "owner")?;
    if accounts.is_empty() && owners.is_empty() {
        return Err(Status::unimplemented(
            "Specify at least one account or owner public key in each Yellowstone account filter",
        ));
    }
    if filter.filters.len() > MAX_PREDICATES {
        return Err(Status::invalid_argument(format!(
            "Specify at most {MAX_PREDICATES} conditions per Yellowstone account filter"
        )));
    }
    let mut data_size = None;
    let mut memcmp = Vec::new();
    for predicate in filter.filters {
        match predicate.filter {
            Some(Filter::Datasize(value)) if data_size.is_none() => data_size = Some(size(value)?),
            Some(Filter::Datasize(_)) => {
                return Err(Status::invalid_argument(
                    "Specify datasize only once per Yellowstone account filter",
                ));
            }
            Some(Filter::Memcmp(cmp)) => {
                // Bound the encoded inputs before decoding; check the actual byte count below.
                let bytes = match cmp.data {
                    Some(Data::Bytes(bytes)) => bytes,
                    Some(Data::Base58(value)) if value.len() <= 175 => bs58::decode(value)
                        .into_vec()
                        .map_err(|_| Status::invalid_argument("invalid base58 memcmp"))?,
                    Some(Data::Base64(value)) if value.len() <= 172 => BASE64_STANDARD
                        .decode(value)
                        .map_err(|_| Status::invalid_argument("invalid base64 memcmp"))?,
                    _ => return Err(Status::invalid_argument("invalid memcmp data")),
                };
                let offset = size(cmp.offset)?;
                if bytes.len() > MAX_MEMCMP_BYTES || offset.checked_add(bytes.len()).is_none() {
                    return Err(Status::invalid_argument(format!(
                        "memcmp needs a valid offset and at most {MAX_MEMCMP_BYTES} bytes"
                    )));
                }
                memcmp.push(Memcmp { offset, bytes });
            }
            None => {
                return Err(Status::invalid_argument(
                    "Specify memcmp or datasize for the Yellowstone account filter condition",
                ));
            }
            _ => {
                return Err(Status::unimplemented(
                    "Yellowstone account filter conditions support only memcmp and datasize",
                ));
            }
        }
    }
    Ok(AccountSelector {
        id: 0,
        accounts,
        owners,
        data_size,
        memcmp,
    })
}

struct TransactionFilter {
    failed: Option<bool>,
    signature: Option<Signature>,
    include: Vec<Pubkey>,
    exclude: Vec<Pubkey>,
    required: Vec<Pubkey>,
}

impl TransactionFilter {
    fn parse(filter: SubscribeRequestFilterTransactions) -> Result<Self, Status> {
        if filter.cuckoo_account_include.is_some() || filter.token_accounts.is_some() {
            return Err(Status::unimplemented(
                "Yellowstone transaction filters do not support cuckoo_account_include or token_accounts",
            ));
        }
        let signature = filter
            .signature
            .map(|value| Signature::from_str(&value))
            .transpose()
            .map_err(|_| Status::invalid_argument("invalid transaction signature"))?;
        Ok(Self {
            failed: filter.failed,
            signature,
            include: keys(filter.account_include, "account_include")?,
            exclude: keys(filter.account_exclude, "account_exclude")?,
            required: keys(filter.account_required, "account_required")?,
        })
    }

    fn matches(&self, failed: bool, signature: &Signature, keys: &[Pubkey]) -> bool {
        self.failed.is_none_or(|flag| flag == failed)
            && self.signature.as_ref().is_none_or(|value| value == signature)
            && (self.include.is_empty() || self.include.iter().any(|key| keys.contains(key)))
            && !self.exclude.iter().any(|key| keys.contains(key))
            && self.required.iter().all(|key| keys.contains(key))
    }

    fn add_interest(&self, failed: bool, candidates: &mut TransactionCandidates) {
        if self.failed.is_some_and(|flag| flag != failed) {
            return;
        }

        // One mandatory condition is enough for the Engine's coarse gate.
        let keys = if self.signature.is_some() {
            &[]
        } else {
            self.required.get(..1).unwrap_or(&self.include)
        };
        if self.signature.is_none() && keys.is_empty() {
            *candidates = TransactionCandidates::All;
            return;
        }

        match candidates {
            TransactionCandidates::Any { signatures, accounts } => {
                signatures.extend(self.signature);
                accounts.extend_from_slice(keys);
            }
            TransactionCandidates::None => {
                *candidates = TransactionCandidates::Any {
                    signatures: self.signature.into_iter().collect(),
                    accounts: keys.to_vec(),
                };
            }
            TransactionCandidates::All => {}
        }
    }
}

fn keys(values: Vec<String>, field: &str) -> Result<Vec<Pubkey>, Status> {
    if values.len() > MAX_KEYS {
        return Err(Status::invalid_argument(format!(
            "Specify at most {MAX_KEYS} public keys in {field}",
        )));
    }
    values
        .iter()
        .map(|key| {
            key.parse()
                .map_err(|_| Status::invalid_argument(format!("Invalid public key in {field}")))
        })
        .collect()
}

fn size(value: u64) -> Result<usize, Status> {
    usize::try_from(value).map_err(|_| Status::invalid_argument("account data range is too large"))
}
