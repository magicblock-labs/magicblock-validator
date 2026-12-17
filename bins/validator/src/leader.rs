use std::sync::{Arc, atomic::AtomicU64};

use aperture::Aperture;
use chainlink::{
    ProdChainlink,
    errors::ChainlinkError,
    remote_account_provider::{Endpoints, config::RemoteAccountProviderConfig},
};
use committor::{CommittorConfig, CommittorService, ComputeBudgetConfig, DEFAULT_ACTIONS_TIMEOUT};
use config::LeaderParams;
use engine::Engine;
use metrics::MetricsService;
use nucleus::{
    metrics::EventTimer,
    shutdown::{Service, ShutdownManager, ShutdownReason},
};
use replicator::ReplicationDispatcher;
use runtime::keeper_builder;
use services::{
    actions_callback_service::ActionsCallbackService,
    undelegation_request_service::UndelegationRequestService,
};
use solana_commitment_config::CommitmentConfig;
use solana_program::sysvar;
use solana_rent::Rent;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use task_scheduler::TaskSchedulerService;
use tracing::*;

use crate::errors::{ApiError, ApiResult};

pub(crate) struct Leader {
    shutdown: ShutdownManager,
}

impl Leader {
    /// Moves the Engine into `retained` before starting services so the caller
    /// can keep it alive through runtime teardown even if service startup fails.
    #[instrument(skip_all)]
    pub(crate) async fn start(
        config: LeaderParams,
        retained: &mut Option<Engine>,
    ) -> ApiResult<Self> {
        let mut timer = EventTimer::new("init");

        let mut shutdown = ShutdownManager::default();
        let mut builder = keeper_builder(&config.engine, &config.programs)?;
        builder.rent = Self::fetch_rent_from_base_chain(config.rpc_url()).await?;
        timer.record("Keeper runtime configured");
        let engine = match Engine::new(builder, &mut shutdown).await {
            Ok(engine) => engine,
            Err(error) => {
                shutdown.terminate().await;
                return Err(error.into());
            }
        };
        let engine = retained.insert(engine);
        timer.record("Engine initialized");

        if let Err(error) = Self::start_services(&config, engine, &mut shutdown).await {
            shutdown.terminate().await;
            return Err(error);
        }
        Ok(Self { shutdown })
    }

    async fn start_services(
        config: &LeaderParams,
        engine: &Engine,
        shutdown: &mut ShutdownManager,
    ) -> ApiResult<()> {
        let mut timer = EventTimer::new("init services");
        let allowed = config
            .engine
            .replication
            .allowed_followers
            .iter()
            .map(|follower| follower.0)
            .collect();
        ReplicationDispatcher::spawn(
            config.engine.replication.bind_address.0,
            engine.clone(),
            allowed,
            shutdown,
        )
        .await?;
        timer.record("Replication dispatcher started");

        let shared_chain_slot = Arc::<AtomicU64>::default();

        let chainlink =
            Arc::new(Self::init_chainlink(config, engine, shared_chain_slot.clone()).await?);
        let chain_sync = chainlink.clone();
        shutdown.spawn_async(Service::ChainSyncWorker, |stop| async move {
            stop.signalled().await;
            chain_sync.shutdown().await;
            ShutdownReason::Signalled
        });
        timer.record("Chainlink initialized");

        let committor = Self::init_committor(config, engine, chainlink.clone(), shared_chain_slot);
        timer.record("Committor service initialized");

        let metrics = MetricsService::bind(config.metrics.address.0)
            .await
            .map_err(ApiError::FailedToStartMetricsService)?;
        timer.record("Metrics service bound");

        let undelegation_request_service = UndelegationRequestService::new(
            chainlink.clone(),
            engine.clone(),
            config.chainlink.undelegation_request_poll_interval,
        );
        let rpc = Aperture::bind(
            &config.aperture,
            engine.clone(),
            chainlink,
            config.engine.blockstore.blocktime,
        )
        .await?;
        let rpc_bind = rpc.http_addr();
        let ws_bind = rpc.ws_addr();
        timer.record("RPC service initialized");
        debug!("Initializing task scheduler");
        let task_scheduler = TaskSchedulerService::new(
            engine.clone(),
            config.aperture.listen.http(),
            config.engine.blockstore.blocktime,
            config.legacy_crank_programs.iter().map(|key| key.0).collect(),
        )?;
        timer.record("Task scheduler initialized");
        drop(timer);

        let mut timer = EventTimer::new("startup");
        shutdown.spawn_async(Service::Rpc, |stop| rpc.run(stop));
        shutdown.spawn_async(Service::UndelegationRequests, |stop| {
            undelegation_request_service.run(stop)
        });
        timer.record("Undelegation request service started");
        shutdown.spawn_async(Service::IntentExecution, |stop| committor.run(stop));
        timer.record("Intent execution service started");
        shutdown.spawn_async(Service::TaskScheduler, |stop| task_scheduler.run(stop));
        timer.record("Task scheduler started");
        shutdown.spawn_async(Service::Metrics, |stop| metrics.run(stop));
        timer.record("Metrics service started");
        drop(timer);

        info!(%rpc_bind, %ws_bind, "Leader services started");
        Ok(())
    }

    fn init_committor(
        config: &LeaderParams,
        engine: &Engine,
        chainlink: Arc<ProdChainlink>,
        chain_slot: Arc<AtomicU64>,
    ) -> CommittorService {
        let er_rpc = Arc::new(RpcClient::new(config.aperture.listen.http()));
        let callbacks = Arc::new(ActionsCallbackService::new(er_rpc, engine.clone()));
        CommittorService::new(
            CommittorConfig {
                rpc_uri: config.rpc_url().to_owned(),
                commitment: CommitmentConfig::confirmed(),
                websocket_uri: config.websocket_urls().next().map(ToOwned::to_owned),
                compute_budget_config: ComputeBudgetConfig::new(config.commit.compute_unit_price),
                actions_timeout: DEFAULT_ACTIONS_TIMEOUT,
                slot_interval: config.engine.blockstore.blocktime,
            },
            chain_slot,
            engine.clone(),
            chainlink,
            callbacks,
        )
    }

    #[instrument(skip_all)]
    async fn init_chainlink(
        config: &LeaderParams,
        engine: &Engine,
        chain_slot: Arc<AtomicU64>,
    ) -> ApiResult<ProdChainlink> {
        let endpoints =
            Endpoints::try_from(config.remotes.as_slice()).map_err(ChainlinkError::from)?;

        let provider_config = RemoteAccountProviderConfig::default()
            .with_resubscription_delay(config.chainlink.resubscription_delay)
            .map_err(ChainlinkError::from)?
            .with_grpc(config.grpc.clone());
        ProdChainlink::try_new_from_endpoints(
            &endpoints,
            CommitmentConfig::confirmed(),
            engine.clone(),
            provider_config,
            &config.chainlink,
            chain_slot,
        )
        .await
        .map_err(ApiError::from)
    }

    // -----------------
    // Start/Stop
    // -----------------
    async fn fetch_rent_from_base_chain(rpc_url: &str) -> ApiResult<Rent> {
        let account =
            RpcClient::new_with_commitment(rpc_url.to_owned(), CommitmentConfig::confirmed())
                .get_account(&sysvar::rent::ID)
                .await
                .map_err(|err| ApiError::FailedToSyncBaseChainRent(err.to_string()))?;
        let rent = wincode::deserialize(&account.data)
            .map_err(|err| ApiError::FailedToSyncBaseChainRent(err.to_string()))?;
        info!(?rent, "Fetched rent parameters from base chain");
        Ok(rent)
    }

    #[instrument(skip(self))]
    pub(crate) async fn wait(mut self) -> ShutdownReason {
        let trigger = self.shutdown.wait().await;
        let reason = self.shutdown.terminate().await;
        ShutdownReason::from(trigger.map(|_| ())).combine(reason)
    }
}
