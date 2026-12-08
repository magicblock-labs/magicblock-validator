use json::{JsonValueTrait, Value};
use serde::Deserialize;

use crate::{RpcResult, error::RpcError};

pub(crate) type SubscriptionId = u64;
pub(crate) type JsonHttpRequest = JsonRequest<JsonRpcHttpMethod>;
pub(crate) type JsonWsRequest = JsonRequest<JsonRpcWsMethod>;

/// Represents a deserialized JSON-RPC 2.0 request object.
#[derive(Deserialize)]
pub(crate) struct JsonRequest<M> {
    /// The request identifier, which can be a string, number, or null.
    pub(crate) id: Value,
    /// The name of the RPC method to be invoked.
    pub(crate) method: M,
    /// An optional array of positional parameter values for the method.
    pub(crate) params: Option<Vec<Value>>,
}
impl<M> JsonRequest<M> {
    pub(crate) fn required<'a, T: Deserialize<'a>>(&'a self, index: usize) -> RpcResult<T> {
        let value = self
            .params
            .as_ref()
            .and_then(|params| params.get(index))
            .ok_or_else(|| RpcError::invalid_params(format!("missing parameter {index}")))?;
        T::deserialize(value).map_err(RpcError::invalid_params)
    }

    pub(crate) fn optional<'a, T: Deserialize<'a>>(&'a self, index: usize) -> RpcResult<Option<T>> {
        self.params
            .as_ref()
            .and_then(|params| params.get(index))
            .filter(|value| !value.is_null())
            .map(T::deserialize)
            .transpose()
            .map_err(RpcError::invalid_params)
    }
}

// Use the same wire name for request decoding and bounded metric labels.
macro_rules! rpc_methods {
    ($(#[$enum_doc:meta])* $name:ident { $($(#[$doc:meta])* $variant:ident => $wire:literal,)* }) => {
        $(#[$enum_doc])*
        #[derive(Deserialize, Debug, Copy, Clone)]
        pub(crate) enum $name {
            $(
                $(#[$doc])*
                #[serde(rename = $wire)]
                $variant,
            )*
            #[serde(other)]
            MethodNotFound,
        }

        impl $name {
            pub(crate) fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire,)*
                    Self::MethodNotFound => "methodNotFound",
                }
            }
        }
    };
}

rpc_methods! {
    /// All supported JSON-RPC HTTP method names.
    JsonRpcHttpMethod {
        GetAccountInfo => "getAccountInfo",
        GetBalance => "getBalance",
        GetBlock => "getBlock",
        GetBlockCommitment => "getBlockCommitment",
        GetBlockHeight => "getBlockHeight",
        GetBlockTime => "getBlockTime",
        GetBlocks => "getBlocks",
        GetBlocksWithLimit => "getBlocksWithLimit",
        GetClusterNodes => "getClusterNodes",
        GetEpochInfo => "getEpochInfo",
        GetEpochSchedule => "getEpochSchedule",
        GetFeeForMessage => "getFeeForMessage",
        GetFirstAvailableBlock => "getFirstAvailableBlock",
        GetGenesisHash => "getGenesisHash",
        GetHealth => "getHealth",
        GetHighestSnapshotSlot => "getHighestSnapshotSlot",
        GetIdentity => "getIdentity",
        GetLargestAccounts => "getLargestAccounts",
        GetLatestBlockhash => "getLatestBlockhash",
        GetMultipleAccounts => "getMultipleAccounts",
        GetProgramAccounts => "getProgramAccounts",
        GetRecentPerformanceSamples => "getRecentPerformanceSamples",
        GetSignatureStatuses => "getSignatureStatuses",
        GetSignaturesForAddress => "getSignaturesForAddress",
        GetSlot => "getSlot",
        GetSlotLeader => "getSlotLeader",
        GetSlotLeaders => "getSlotLeaders",
        GetSupply => "getSupply",
        GetTokenAccountBalance => "getTokenAccountBalance",
        GetTokenAccountsByDelegate => "getTokenAccountsByDelegate",
        GetTokenAccountsByOwner => "getTokenAccountsByOwner",
        GetTokenLargestAccounts => "getTokenLargestAccounts",
        GetTokenSupply => "getTokenSupply",
        GetTransaction => "getTransaction",
        GetTransactionCount => "getTransactionCount",
        GetVersion => "getVersion",
        GetVoteAccounts => "getVoteAccounts",
        IsBlockhashValid => "isBlockhashValid",
        MinimumLedgerSlot => "minimumLedgerSlot",
        RequestAirdrop => "requestAirdrop",
        SendTransaction => "sendTransaction",
        SimulateTransaction => "simulateTransaction",
        /// Custom Magic Router-compatible method: mocked on validator.
        GetRoutes => "getRoutes",
        /// Custom Magic Router-compatible method: alias of `getLatestBlockhash` on validator.
        GetBlockhashForAccounts => "getBlockhashForAccounts",
        /// Custom Magic Router-compatible method: exposes simple delegation flag.
        GetDelegationStatus => "getDelegationStatus",
    }
}

rpc_methods! {
    /// All supported JSON-RPC Websocket method names.
    JsonRpcWsMethod {
        AccountSubscribe => "accountSubscribe",
        AccountUnsubscribe => "accountUnsubscribe",
        LogsSubscribe => "logsSubscribe",
        LogsUnsubscribe => "logsUnsubscribe",
        Ping => "ping",
        ProgramSubscribe => "programSubscribe",
        ProgramUnsubscribe => "programUnsubscribe",
        SignatureSubscribe => "signatureSubscribe",
        SignatureUnsubscribe => "signatureUnsubscribe",
        SlotSubscribe => "slotSubscribe",
        SlotUnsubscribe => "slotUnsubscribe",
        TransactionFailureSubscribe => "transactionFailureSubscribe",
        TransactionFailureUnsubscribe => "transactionFailureUnsubscribe",
    }
}

pub(crate) mod http;
pub(crate) mod params;
pub(crate) mod payload;
pub(crate) mod websocket;
