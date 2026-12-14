use serde::{Deserialize, Serialize};

use crate::types::BindAddress;

/// Configuration for Aperture functionality: RPC, WebSocket, Yellowstone.
#[derive(Deserialize, Serialize, Debug, Clone, Default)]
#[serde(rename_all = "kebab-case", deny_unknown_fields, default)]
pub struct ApertureConfig {
    /// Primary listen/bind address for RPC service, websocket
    /// bind address is derived by incrementing the port by 1
    pub listen: BindAddress,
    /// Private Yellowstone gRPC bind address. Omit to disable the listener.
    pub yellowstone_listen: Option<BindAddress>,
}
