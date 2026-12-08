//! Account RPC encoding, including the mint metadata needed by parsed token balances.

use std::collections::HashMap;

use accountsdb::AccountLoader;
use engine::Engine;
use serde::Serialize;
use solana_account::{AccountMode, AccountSharedData, ReadableAccount};
use solana_account_decoder::{
    MAX_BASE58_BYTES, UiAccount, UiAccountData, UiAccountEncoding, UiDataSliceConfig,
    encode_ui_account,
    parse_account_data::{AccountAdditionalDataV3, SplTokenAdditionalDataV2},
    parse_token::{get_token_account_mint, is_known_spl_token_id},
};
use solana_pubkey::Pubkey;
use solana_rpc_client_api::config::RpcAccountInfoConfig;
use spl_token_2022::{
    extension::{
        BaseStateWithExtensions, StateWithExtensions, interest_bearing_mint::InterestBearingConfig,
        scaled_ui_amount::ScaledUiAmountConfig,
    },
    state::Mint,
};

use crate::{RpcResult, error::RpcError, requests::params::Base58};

pub(crate) struct AccountEncoder {
    encoding: UiAccountEncoding,
    data_slice: Option<UiDataSliceConfig>,
}

impl From<RpcAccountInfoConfig> for AccountEncoder {
    fn from(config: RpcAccountInfoConfig) -> Self {
        Self::new(
            config.encoding.unwrap_or(UiAccountEncoding::Base58),
            config.data_slice,
        )
    }
}

#[derive(Serialize)]
pub(crate) struct KeyedAccount {
    pubkey: Base58<Pubkey>,
    account: UiAccount,
}

/// The referenced mint and its expected owner. Both identify a validated cache entry.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TokenMint {
    pub(crate) address: Pubkey,
    program: Pubkey,
}

impl AccountEncoder {
    pub(crate) fn new(encoding: UiAccountEncoding, data_slice: Option<UiDataSliceConfig>) -> Self {
        Self { encoding, data_slice }
    }

    /// Resolve metadata only for parsed token balances. The decoder handles the
    /// binary fallback when a requested account cannot be parsed.
    pub(crate) fn encode(
        &self,
        pubkey: &Pubkey,
        account: &AccountSharedData,
        load_mint: impl FnOnce(TokenMint) -> Option<SplTokenAdditionalDataV2>,
    ) -> UiAccount {
        let metadata = self.token_mint(account).and_then(|mint| mint.resolve(load_mint));
        self.encode_ui(pubkey, account, metadata)
    }

    pub(crate) fn read_visible(
        &self,
        loader: &AccountLoader<'_>,
        pubkey: &Pubkey,
        unix_timestamp: i64,
    ) -> RpcResult<Option<UiAccount>> {
        // Reuse the loader's LMDB transaction for the mint instead of opening a nested one.
        loader
            .read(pubkey, |account| {
                // Missing images are storage placeholders, not RPC-visible accounts.
                (!account.is(AccountMode::Missing)).then(|| {
                    let metadata = self
                        .token_mint(account)
                        .and_then(|mint| mint.resolve(|mint| mint.read(loader, unix_timestamp)));
                    self.encode_checked(pubkey, account, metadata)
                })
            })
            .ok()
            .flatten()
            .flatten()
            .transpose()
    }

    pub(crate) fn scan_program(
        &self,
        engine: &Engine,
        program: &Pubkey,
        accepts: impl Fn(&AccountSharedData) -> bool,
    ) -> RpcResult<Vec<KeyedAccount>> {
        let accounts = engine.accounts();
        if !self.parses_token_program(program) {
            let rows = accounts
                .program(program, |pubkey, account| {
                    accepts(account).then(|| -> RpcResult<KeyedAccount> {
                        Ok(KeyedAccount {
                            pubkey: Base58(*pubkey),
                            account: self.encode_checked(pubkey, account, None)?,
                        })
                    })
                })
                .map_err(RpcError::internal)?;
            return rows.filter_map(|(_, row)| row).collect();
        }

        enum PendingRow {
            Encoded(UiAccount),
            NeedsMint { account: AccountSharedData, mint: TokenMint },
        }

        // The scan owns an LMDB read transaction. Finish it before reading mints,
        // copying only the matched account images that need mint metadata.
        let rows = accounts
            .program(program, |pubkey, account| {
                if !accepts(account) {
                    return None;
                }
                Some(match self.token_mint(account) {
                    Some(mint) => PendingRow::NeedsMint { account: account.clone(), mint },
                    None => PendingRow::Encoded(self.encode_ui(pubkey, account, None)),
                })
            })
            .map_err(RpcError::internal)?
            .filter_map(|(pubkey, row)| Some((pubkey, row?)))
            .collect::<Vec<_>>();

        let loader = accounts.loader();
        let unix_timestamp = engine.blocks().latest().time;
        let mut mint_cache = HashMap::new();
        Ok(rows
            .into_iter()
            .filter_map(|(pubkey, row)| {
                let account = match row {
                    PendingRow::Encoded(account) => account,
                    PendingRow::NeedsMint { account, mint } => {
                        let metadata = mint.resolve(|mint| {
                            *mint_cache
                                .entry(mint)
                                .or_insert_with(|| mint.read(&loader, unix_timestamp))
                        });
                        self.encode_ui(&pubkey, &account, metadata)
                    }
                };
                self.program_row(program, pubkey, account)
            })
            .collect())
    }

    /// Unlike direct reads, parsed token program results omit rows that fall back to binary.
    pub(crate) fn program_row(
        &self,
        program: &Pubkey,
        pubkey: Pubkey,
        account: UiAccount,
    ) -> Option<KeyedAccount> {
        (!self.parses_token_program(program) || matches!(account.data, UiAccountData::Json(_)))
            .then_some(KeyedAccount { pubkey: Base58(pubkey), account })
    }

    fn parses_token_program(&self, program: &Pubkey) -> bool {
        self.encoding == UiAccountEncoding::JsonParsed && is_known_spl_token_id(program)
    }

    fn token_mint(&self, account: &AccountSharedData) -> Option<TokenMint> {
        let program = *account.owner();
        if !self.parses_token_program(&program) {
            return None;
        }
        let address = get_token_account_mint(account.data())?;
        Some(TokenMint { address, program })
    }

    /// Encode for an HTTP read. Like Agave's RPC, this rejects base58 data over
    /// `MAX_BASE58_BYTES` instead of returning the decoder's placeholder string
    /// "error: data too large for bs58 encoding". Subscriptions go through
    /// [`Self::encode`] and keep the placeholder, matching Agave's pubsub.
    fn encode_checked(
        &self,
        pubkey: &Pubkey,
        account: &AccountSharedData,
        mint: Option<SplTokenAdditionalDataV2>,
    ) -> RpcResult<UiAccount> {
        if matches!(
            self.encoding,
            UiAccountEncoding::Binary | UiAccountEncoding::Base58
        ) {
            let len = account.data().len();
            let len = self.data_slice.map_or(len, |slice| {
                slice.length.min(len.saturating_sub(slice.offset))
            });
            if len > MAX_BASE58_BYTES {
                return Err(RpcError::invalid_request(format!(
                    "Encoded binary (base 58) data should be less than {MAX_BASE58_BYTES} bytes, \
                     please use Base64 encoding."
                )));
            }
        }
        Ok(self.encode_ui(pubkey, account, mint))
    }

    fn encode_ui(
        &self,
        pubkey: &Pubkey,
        account: &AccountSharedData,
        mint: Option<SplTokenAdditionalDataV2>,
    ) -> UiAccount {
        let additional_data = mint.map(|mint| AccountAdditionalDataV3 {
            spl_token_additional_data: Some(mint),
        });
        encode_ui_account(
            pubkey,
            account,
            self.encoding,
            additional_data,
            self.data_slice,
        )
    }
}

impl TokenMint {
    pub(crate) fn new(program: Pubkey, address: Pubkey) -> Self {
        Self { address, program }
    }

    /// Metadata for a mint whose decimals the protocol fixes, so no account is needed
    ///
    /// Only legacy SPL wrapped SOL qualifies. The Token-2022 native mint is a different
    /// address under a different program and is read like any other mint.
    pub(crate) fn native_metadata(self) -> Option<SplTokenAdditionalDataV2> {
        (self.program == spl_token::id() && self.address == spl_token::native_mint::id())
            .then(|| SplTokenAdditionalDataV2::with_decimals(spl_token::native_mint::DECIMALS))
    }

    pub(crate) fn resolve(
        self,
        load: impl FnOnce(Self) -> Option<SplTokenAdditionalDataV2>,
    ) -> Option<SplTokenAdditionalDataV2> {
        self.native_metadata().or_else(|| load(self))
    }

    pub(crate) fn read(
        self,
        loader: &AccountLoader<'_>,
        unix_timestamp: i64,
    ) -> Option<SplTokenAdditionalDataV2> {
        loader
            .read(&self.address, |account| {
                self.decode(account, unix_timestamp).ok()
            })
            .ok()?
            .flatten()
    }

    /// Validates the mint against its expected program and decodes its UI amount extensions
    pub(crate) fn decode(
        self,
        account: &AccountSharedData,
        unix_timestamp: i64,
    ) -> RpcResult<SplTokenAdditionalDataV2> {
        if *account.owner() != self.program {
            return Err(RpcError::invalid_params("invalid mint owner"));
        }
        // `unpack` rejects an uninitialized mint, so no separate check is needed.
        let mint = StateWithExtensions::<Mint>::unpack(account.data())
            .map_err(|_| RpcError::invalid_params("invalid mint account data"))?;
        Ok(SplTokenAdditionalDataV2 {
            decimals: mint.base.decimals,
            interest_bearing_config: mint
                .get_extension::<InterestBearingConfig>()
                .ok()
                .map(|config| (*config, unix_timestamp)),
            scaled_ui_amount_config: mint
                .get_extension::<ScaledUiAmountConfig>()
                .ok()
                .map(|config| (*config, unix_timestamp)),
        })
    }
}

#[cfg(test)]
mod tests {
    use solana_account::AccountBuilder;

    use super::*;
    use crate::error::INVALID_REQUEST;

    /// Rejects oversized base58 HTTP reads but encodes a slice at the byte limit.
    #[test]
    fn base58_limit_applies_to_the_encoded_slice() {
        let data = vec![7; MAX_BASE58_BYTES + 1];
        let expected = bs58::encode(&data[1..]).into_string();
        let account = AccountBuilder::default().data(data).build();
        let pubkey = Pubkey::new_unique();

        let unsliced = AccountEncoder::new(UiAccountEncoding::Base58, None);
        let Err(error) = unsliced.encode_checked(&pubkey, &account, None) else {
            panic!("oversized base58 data should be rejected");
        };
        assert_eq!(
            json::to_value(&error).expect("serialize RPC error")["code"],
            INVALID_REQUEST
        );

        // The slice asks for more bytes than remain after the offset.
        let slice = UiDataSliceConfig {
            offset: 1,
            length: MAX_BASE58_BYTES + 1,
        };
        let sliced = AccountEncoder::new(UiAccountEncoding::Base58, Some(slice));
        let encoded =
            sliced.encode_checked(&pubkey, &account, None).expect("slice at base58 limit");
        assert_eq!(
            encoded.data,
            UiAccountData::Binary(expected, UiAccountEncoding::Base58)
        );
    }
}
