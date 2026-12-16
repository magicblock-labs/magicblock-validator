use serde::{Deserialize, Serialize};

use crate::types::BindAddress;

/// Configuration for Aperture functionality: RPC, WebSocket, Yellowstone.
#[derive(Deserialize, Serialize, Debug, Clone, Default)]
#[serde(rename_all = "kebab-case", deny_unknown_fields, default)]
pub struct ApertureConfig {
    /// HTTP RPC bind address. WebSocket uses the next port, or a separate ephemeral
    /// port if the configured port is zero.
    pub listen: BindAddress,
    /// Private Yellowstone gRPC bind address. Omit to disable the listener.
    pub yellowstone_listen: Option<BindAddress>,
}
