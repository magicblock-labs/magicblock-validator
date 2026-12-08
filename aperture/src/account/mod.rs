use serde::{Deserialize, Deserializer, de::Error as _};
use solana_rpc_client_api::{
    config::RpcProgramAccountsConfig,
    filter::{Memcmp, MemcmpEncodedBytes, RpcFilterError, RpcFilterType},
};
use spl_token_2022::{generic_token_account::GenericTokenAccount, state::Account as TokenAccount};

pub(crate) mod encoding;

/// The upstream program config, with filters decoded during parameter parsing.
#[derive(Deserialize, Default)]
pub(crate) struct ProgramConfig {
    #[serde(flatten)]
    pub(crate) config: RpcProgramAccountsConfig,
    pub(crate) filters: Option<Vec<PreparedFilter>>,
}

/// A size-checked RPC filter with memcmp bytes decoded once, before scanning or subscribing.
pub(crate) struct PreparedFilter(RpcFilterType);

impl PreparedFilter {
    /// Matches account data without repeating memcmp decoding.
    pub(crate) fn matches(&self, data: &[u8]) -> bool {
        match &self.0 {
            RpcFilterType::DataSize(size) => data.len() as u64 == *size,
            RpcFilterType::Memcmp(memcmp) => memcmp.bytes_match(data),
            RpcFilterType::TokenAccountState => TokenAccount::valid_account_data(data),
        }
    }
}

impl<'de> Deserialize<'de> for PreparedFilter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// Wire variants whose memcmp bytes have not yet been decoded or validated.
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum Filter {
            DataSize(u64),
            Memcmp(Compare),
            TokenAccountState,
        }
        /// Keep Solana's bytes codec so default and explicit encodings retain their semantics.
        #[derive(Deserialize)]
        struct Compare {
            offset: usize,
            #[serde(flatten)]
            bytes: MemcmpEncodedBytes,
        }

        let filter = match Filter::deserialize(deserializer)? {
            Filter::DataSize(size) => RpcFilterType::DataSize(size),
            Filter::TokenAccountState => RpcFilterType::TokenAccountState,
            Filter::Memcmp(compare) => {
                // Bound decoding work using Solana's encoded limits. The upstream
                // verify below enforces the 128-byte limit for all decoded/raw inputs.
                let oversized = match &compare.bytes {
                    MemcmpEncodedBytes::Base58(bytes) => bytes.len() > 175,
                    MemcmpEncodedBytes::Base64(bytes) => bytes.len() > 172,
                    MemcmpEncodedBytes::Bytes(_) => false,
                };
                if oversized {
                    return Err(D::Error::custom(RpcFilterError::DataTooLarge));
                }
                let mut memcmp = Memcmp::new(compare.offset, compare.bytes);
                memcmp.convert_to_raw_bytes().map_err(D::Error::custom)?;
                RpcFilterType::Memcmp(memcmp)
            }
        };
        filter.verify().map_err(D::Error::custom)?;
        Ok(Self(filter))
    }
}

#[cfg(test)]
mod tests {
    use super::ProgramConfig;

    /// Exercises each memcmp wire encoding and verifies matching at a nonzero offset.
    #[test]
    fn program_memcmp_wire_encodings() {
        for filter in [
            json::json!({"offset": 1, "bytes": "2"}),
            json::json!({"offset": 1, "encoding": "base64", "bytes": "AQ=="}),
            json::json!({"offset": 1, "encoding": "bytes", "bytes": [1]}),
        ] {
            let config: ProgramConfig = json::from_value(&json::json!({
                "filters": [{"memcmp": filter}]
            }))
            .expect("parse program filters");
            let filters = config.filters.expect("retain requested filters");
            let [filter] = filters.as_slice() else {
                panic!("expected one prepared filter");
            };
            assert!(filter.matches(&[0, 1]));
            assert!(!filter.matches(&[1, 0]));
        }
    }
}
