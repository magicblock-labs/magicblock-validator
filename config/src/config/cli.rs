use std::path::PathBuf;

use clap::{Args, Parser};
use serde::Serialize;

use crate::types::BindAddress;

/// CLI arguments mirroring the structure of [`crate::LeaderParams`].
/// All fields are optional to allow "overlay" behavior on top of the config file.
#[derive(Parser, Serialize, Debug)]
#[command(author, version, about)]
pub struct CliParams {
    /// Path to the TOML configuration file.
    pub config: Option<PathBuf>,

    /// Metrics-specific arguments
    #[command(flatten)]
    pub metrics: CliMetricsConfig,

    /// Aperture-specific arguments
    #[command(flatten)]
    pub aperture: CliApertureConfig,
}

/// CLI analog of [`crate::config::metrics::MetricsConfig`]
#[derive(Args, Serialize, Debug)]
pub struct CliMetricsConfig {
    /// Listen address for the metrics endpoint.
    #[arg(long = "metrics", short = 'm')]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<BindAddress>,
}

/// CLI options for the Aperture listener configuration.
#[derive(Args, Serialize, Debug)]
#[clap(rename_all = "kebab-case")]
pub struct CliApertureConfig {
    /// Primary listen address for the main RPC service.
    #[arg(long, short)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen: Option<BindAddress>,
}
