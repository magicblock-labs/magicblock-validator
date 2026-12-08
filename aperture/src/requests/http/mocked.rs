//! # Mocked Solana RPC Method Implementations
//!
//! This module provides mocked or placeholder implementations for a subset of the
//! Solana JSON-RPC API.
//!
//! These handlers are designed for a magicblock validator that does not track the
//! extensive state required to fully answer these queries (e.g., full supply
//! details). They ensure API compatibility with standard tools by
//! returning default or empty responses, rather than 'method not found' errors.

use serde::Serialize;
use solana_account_decoder::parse_token::UiTokenAmount;
use solana_rpc_client_api::response::{
    RpcBlockCommitment, RpcContactInfo, RpcSnapshotSlotInfo, RpcSupply, RpcVoteAccountStatus,
};

use super::{HandlerResult, RpcHandlers};
use crate::requests::{JsonHttpRequest as JsonRequest, params::Base58, payload::ResponsePayload};

impl RpcHandlers {
    /// Handles the `getSlotLeader` RPC request.
    /// This is a **mocked implementation** that always returns the validator's own
    /// identity as the current slot leader.
    pub(crate) fn get_slot_leader(&self, request: &JsonRequest) -> HandlerResult {
        ResponsePayload::encode_no_context(&request.id, Base58(self.engine.authority()))
    }

    pub(crate) fn mock_zero(&self, request: &JsonRequest) -> HandlerResult {
        ResponsePayload::encode_no_context(&request.id, 0u64)
    }

    /// Handles the `getSlotLeaders` RPC request.
    /// This is a **mocked implementation** that always returns a list containing
    /// only the validator's own identity.
    pub(crate) fn get_slot_leaders(&self, request: &JsonRequest) -> HandlerResult {
        ResponsePayload::encode_no_context(&request.id, [Base58(self.engine.authority())])
    }

    pub(crate) fn mock_empty_context(&self, request: &JsonRequest) -> HandlerResult {
        ResponsePayload::encode(
            &request.id,
            Vec::<()>::new(),
            self.engine.blocks().latest().slot,
        )
    }

    /// Handles the `getTokenSupply` RPC request.
    /// This is a **mocked implementation** that returns an empty token supply struct.
    pub(crate) fn get_token_supply(&self, request: &JsonRequest) -> HandlerResult {
        let supply = UiTokenAmount {
            ui_amount: Some(0.0),
            decimals: 0,
            amount: "0".into(),
            ui_amount_string: "0.0".into(),
        };
        ResponsePayload::encode(&request.id, supply, self.engine.blocks().latest().slot)
    }

    /// Handles the `getSupply` RPC request.
    /// This is a **mocked implementation** that returns a
    /// supply struct with all values set to hardcoded values.
    pub(crate) fn get_supply(&self, request: &JsonRequest) -> HandlerResult {
        let supply = RpcSupply {
            total: u64::MAX,
            non_circulating: u64::MAX / 2,
            non_circulating_accounts: vec![],
            circulating: u64::MAX / 2,
        };
        ResponsePayload::encode(&request.id, supply, self.engine.blocks().latest().slot)
    }

    /// Handles the `getHighestSnapshotSlot` RPC request.
    /// This is a **mocked implementation** that returns a default snapshot info struct.
    pub(crate) fn get_highest_snapshot_slot(&self, request: &JsonRequest) -> HandlerResult {
        let info = RpcSnapshotSlotInfo { full: 0, incremental: None };
        ResponsePayload::encode_no_context(&request.id, info)
    }

    /// Handles the `getHealth` RPC request.
    /// Returns a simple `"ok"` status to indicate that the RPC endpoint is reachable.
    pub(crate) fn get_health(&self, request: &JsonRequest) -> HandlerResult {
        ResponsePayload::encode_no_context(&request.id, "ok")
    }

    /// Handles the `getGenesisHash` RPC request.
    /// This is a **placeholder implementation** that returns a default hash.
    pub(crate) fn get_genesis_hash(&self, request: &JsonRequest) -> HandlerResult {
        ResponsePayload::encode_no_context(&request.id, Base58(solana_hash::Hash::default()))
    }

    /// Handles the `getEpochInfo` RPC request.
    /// Derives epoch progress from Engine's schedule at the latest completed slot.
    pub(crate) fn get_epoch_info(&self, request: &JsonRequest) -> HandlerResult {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct EpochInfo {
            epoch: u64,
            slot_index: u64,
            slots_in_epoch: u64,
            absolute_slot: u64,
            block_height: u64,
            transaction_count: u64,
        }

        let slot = self.engine.blocks().latest().slot;
        let schedule = self.engine.epoch_schedule();
        let (epoch, slot_index) = schedule.get_epoch_and_slot_index(slot);
        let info = EpochInfo {
            epoch,
            slot_index,
            slots_in_epoch: schedule.get_slots_in_epoch(epoch),
            absolute_slot: slot,
            block_height: slot,
            transaction_count: 0,
        };
        ResponsePayload::encode_no_context(&request.id, info)
    }

    /// Handles the `getEpochSchedule` RPC request.
    /// Returns the same local schedule used by Engine's runtime sysvars.
    pub(crate) fn get_epoch_schedule(&self, request: &JsonRequest) -> HandlerResult {
        ResponsePayload::encode_no_context(&request.id, self.engine.epoch_schedule())
    }

    /// Handles the `getBlockCommitment` RPC request.
    /// This is a **mocked implementation** that returns a default block commitment object.
    pub(crate) fn get_block_commitment(&self, request: &JsonRequest) -> HandlerResult {
        let response = RpcBlockCommitment {
            commitment: Some([0; 32]),
            total_stake: 0,
        };
        ResponsePayload::encode_no_context(&request.id, response)
    }

    /// Handles the `getClusterNodes` RPC request.
    /// This is a **mocked implementation** that returns a list containing only this
    /// validator's contact information.
    pub(crate) fn get_cluster_nodes(&self, request: &JsonRequest) -> HandlerResult {
        let info = RpcContactInfo {
            pubkey: self.engine.authority().to_string(),
            gossip: None,
            tvu: None,
            tpu: None,
            tpu_quic: None,
            tpu_forwards: None,
            tpu_forwards_quic: None,
            tpu_vote: None,
            serve_repair: None,
            rpc: None,
            pubsub: None,
            version: None,
            client_id: None,
            shred_version: None,
            feature_set: None,
        };
        ResponsePayload::encode_no_context(&request.id, [info])
    }

    pub(crate) fn get_vote_accounts(&self, request: &JsonRequest) -> HandlerResult {
        let status = RpcVoteAccountStatus {
            current: Vec::new(),
            delinquent: Vec::new(),
        };
        ResponsePayload::encode_no_context(&request.id, status)
    }

    pub(crate) fn mock_empty(&self, request: &JsonRequest) -> HandlerResult {
        ResponsePayload::encode_no_context(&request.id, Vec::<()>::new())
    }
}
