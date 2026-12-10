#![doc = include_str!("../README.md")]

use std::process::ExitCode;

use anyhow::{Context, Result};
use config::{ConfigError, VerifierParams};
use engine::Engine;
use nucleus::shutdown::{Service, ShutdownManager, ShutdownReason, ShutdownTrigger};
use replicator::{ReplicationClient, ReplicationDispatcher};
use tracing::{error, info};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn init_logger() {
    use mbv_core::logger::{LogStyle, LoggingConfig, init_with_config};
    init_with_config(LoggingConfig { style: LogStyle::from_env() });
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    init_logger();
    let reason = run().await.unwrap_or_else(|error| ShutdownReason::Error(error.into()));
    exit(reason)
}

async fn run() -> Result<ShutdownReason> {
    let Some(config) = load_config()? else {
        return Ok(ShutdownReason::Signalled);
    };
    info!(config = ?config, "starting verifier");

    let metrics = metrics::MetricsService::bind(config.metrics.address.0)
        .await
        .context("failed to bind metrics service")?;
    let mut metrics_shutdown = ShutdownManager::default();
    metrics_shutdown.spawn_async(Service::Metrics, |stop| metrics.run(stop));

    let result = loop {
        match run_engine(&config, &mut metrics_shutdown).await {
            Ok((_, true)) => info!("restarting the verifier"),
            Ok((reason, false)) => break Ok(reason),
            Err(error) => break Err(error),
        }
    };
    let metrics_reason = metrics_shutdown.terminate().await;
    result.map(|reason| reason.combine(metrics_reason))
}

fn load_config() -> Result<Option<VerifierParams>> {
    match VerifierParams::try_new(std::env::args_os()) {
        Ok(config) => Ok(Some(config)),
        Err(ConfigError::Cli(error)) if error.exit_code() == 0 => {
            error.print().context("failed to print verifier help")?;
            Ok(None)
        }
        Err(error) => Err(error).context("failed to load verifier config"),
    }
}

async fn run_engine(
    config: &VerifierParams,
    metrics_shutdown: &mut ShutdownManager,
) -> Result<(ShutdownReason, bool)> {
    let mut shutdown = ShutdownManager::default();
    let builder = runtime::keeper_builder(&config.engine, &config.programs)
        .context("failed to build verifier runtime image")?;
    let engine = Engine::new_external(builder, &mut shutdown)
        .await
        .context("failed to open verifier engine")?;
    let replication = &config.engine.replication;
    let lifecycle: Result<_> = async {
        ReplicationClient::spawn(replication.upstream_address, engine.clone(), &mut shutdown)
            .context("failed to start replication client")?;
        if !replication.allowed_followers.is_empty() {
            let allowed = replication
                .allowed_followers
                .iter()
                .map(|follower| follower.0)
                .collect::<Vec<_>>()
                .into();
            ReplicationDispatcher::spawn(
                replication.bind_address.0,
                Engine::clone(&engine),
                allowed,
                &mut shutdown,
            )
            .await
            .context("failed to start replication dispatcher")?;
        }
        Ok(tokio::select! {
            biased;
            trigger = metrics_shutdown.wait() => { trigger?; false },
            trigger = shutdown.wait() => {
                matches!(trigger?, ShutdownTrigger::ServiceExited(Service::ReplicationClient))
            }
        })
    }
    .await;
    let shutdown_reason = shutdown.terminate().await;
    drop(engine);
    let restart = lifecycle? && matches!(shutdown_reason, ShutdownReason::RestartRequired);
    Ok((shutdown_reason, restart))
}

fn exit(reason: ShutdownReason) -> ExitCode {
    let code = reason.exit_code();
    if code == 0 {
        info!(exit_code = code, "process terminated cleanly");
    } else {
        error!(?reason, exit_code = code, "process terminated");
    }
    ExitCode::from(code)
}
