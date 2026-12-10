use std::{
    sync::{Arc, atomic::AtomicU64},
    time::Duration,
};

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
    shutdown::{Service, ShutdownHandle, ShutdownManager, ShutdownReason},
};
use replicator::ReplicationDispatcher;
use runtime::keeper_builder;
use services::{
    actions_callback_service::ActionsCallbackService,
    undelegation_request_service::UndelegationRequestService,
};
use solana_commitment_config::CommitmentConfig;
use solana_native_token::LAMPORTS_PER_SOL;
use solana_program::{rent::Rent, sysvar};
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_signer::Signer;
use task_scheduler::TaskSchedulerService;
use tracing::*;

use crate::errors::{ApiError, ApiResult};

pub(crate) struct Leader {
    engine: Engine,
    shutdown: ShutdownManager,
}

impl Leader {
    #[instrument(skip_all)]
    pub(crate) async fn start(config: LeaderParams) -> ApiResult<Self> {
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
        timer.record("Engine initialized");

        if let Err(error) = Self::start_services(&config, &engine, &mut shutdown).await {
            shutdown.terminate().await;
            return Err(error);
        }
        Ok(Self { engine, shutdown })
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
        let rpc_url = config.rpc_url().to_owned();
        let engine = engine.clone();
        shutdown.spawn_async(Service::Rpc, |stop| rpc.run(stop));
        shutdown.spawn_async(Service::OnchainSetup, |stop| {
            Self::primary_onchain_setup(engine, rpc_url, stop)
        });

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
        let rent = bincode::deserialize(&account.data)
            .map_err(|err| ApiError::FailedToSyncBaseChainRent(err.to_string()))?;
        info!(?rent, "Fetched rent parameters from base chain");
        Ok(rent)
    }

    async fn ensure_validator_funded_on_chain(rpc_url: String, identity: Pubkey) -> ApiResult<()> {
        // NOTE: 5 SOL seems reasonable, but we may require a different amount in the future
        const MIN_BALANCE_SOL: u64 = 5;

        let lamports = RpcClient::new_with_commitment(rpc_url, CommitmentConfig::confirmed())
            .get_balance(&identity)
            .await
            .map_err(|err| {
                ApiError::FailedToObtainValidatorOnChainBalance(identity, Box::new(err))
            })?;
        if lamports < MIN_BALANCE_SOL * LAMPORTS_PER_SOL {
            Err(ApiError::ValidatorInsufficientlyFunded(
                identity,
                MIN_BALANCE_SOL,
            ))
        } else {
            Ok(())
        }
    }

    async fn ensure_magic_fee_vault_on_chain(engine: &Engine, rpc_url: String) -> ApiResult<()> {
        let validator_keypair = engine.signer();
        let validator_pubkey = validator_keypair.pubkey();
        let vault_pubkey =
            delegation_program_api::pda::magic_fee_vault_pda_from_validator(&validator_pubkey);
        let delegation_record_pubkey =
            delegation_program_api::pda::delegation_record_pda_from_delegated_account(
                &vault_pubkey,
            );

        let rpc = RpcClient::new_with_commitment(rpc_url, CommitmentConfig::confirmed());

        let accounts = rpc
            .get_multiple_accounts(&[vault_pubkey, delegation_record_pubkey])
            .await
            .map_err(|err| {
            ApiError::FailedToInitMagicFeeVault(validator_pubkey, Box::new(err))
        })?;

        let vault_exists = accounts[0].is_some();
        let delegation_record_exists = accounts[1].is_some();

        if !vault_exists {
            info!(%validator_pubkey, "Magic fee vault absent, initializing");
            let ix = delegation_program_api::instruction_builder::init_magic_fee_vault(
                validator_pubkey,
                validator_pubkey,
            );
            let blockhash = rpc.get_latest_blockhash().await.map_err(|err| {
                ApiError::FailedToInitMagicFeeVault(validator_pubkey, Box::new(err))
            })?;
            let tx = solana_transaction::Transaction::new_signed_with_payer(
                &[ix],
                Some(&validator_pubkey),
                &[validator_keypair],
                blockhash,
            );
            rpc.send_and_confirm_transaction(&tx).await.map_err(|err| {
                match err.get_transaction_error() {
                    Some(tx_err) => {
                        ApiError::OnchainSetupTransactionRejected(validator_pubkey, tx_err)
                    }
                    None => ApiError::FailedToInitMagicFeeVault(validator_pubkey, Box::new(err)),
                }
            })?;
            info!(%validator_pubkey, "Magic fee vault initialized");
        } else {
            info!(%validator_pubkey, "Magic fee vault already exists, skipping init");
        }

        if !delegation_record_exists {
            info!(%validator_pubkey, "Magic fee vault not delegated, delegating");
            let ix = delegation_program_api::instruction_builder::delegate_magic_fee_vault(
                validator_pubkey,
                validator_pubkey,
            );
            let blockhash = rpc.get_latest_blockhash().await.map_err(|err| {
                ApiError::FailedToDelegateMagicFeeVault(validator_pubkey, Box::new(err))
            })?;
            let tx = solana_transaction::Transaction::new_signed_with_payer(
                &[ix],
                Some(&validator_pubkey),
                &[validator_keypair],
                blockhash,
            );
            rpc.send_and_confirm_transaction(&tx).await.map_err(|err| {
                match err.get_transaction_error() {
                    Some(tx_err) => {
                        ApiError::OnchainSetupTransactionRejected(validator_pubkey, tx_err)
                    }
                    None => {
                        ApiError::FailedToDelegateMagicFeeVault(validator_pubkey, Box::new(err))
                    }
                }
            })?;
            info!(%validator_pubkey, "Magic fee vault delegated");
        } else {
            info!(%validator_pubkey, "Magic fee vault already delegated, skipping");
        }

        Ok(())
    }

    /// Retries a transient on-chain setup failure with backoff; definitive
    /// outcomes like insufficient funds surface immediately.
    async fn with_onchain_setup_retries<F, Fut>(step: &str, op: F) -> ApiResult<()>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = ApiResult<()>>,
    {
        const MAX_ATTEMPTS: u32 = 5;
        let mut delay = Duration::from_secs(2);
        let mut attempt = 0;
        loop {
            attempt += 1;
            match op().await {
                Ok(()) => return Ok(()),
                Err(
                    err @ (ApiError::ValidatorInsufficientlyFunded(..)
                    | ApiError::OnchainSetupTransactionRejected(..)),
                ) => return Err(err),
                Err(err) if attempt < MAX_ATTEMPTS => {
                    warn!(
                        step,
                        attempt,
                        max_attempts = MAX_ATTEMPTS,
                        retry_in_secs = delay.as_secs(),
                        error = ?err,
                        "On-chain setup step failed; retrying"
                    );
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn primary_onchain_setup(
        engine: Engine,
        rpc_url: String,
        shutdown: ShutdownHandle,
    ) -> ShutdownReason {
        let identity = engine.authority();
        // Ephemeral mode does a non-blocking startup balance check.
        let setup = async move {
            let mut timer = EventTimer::new("onchain-setup");
            Self::with_onchain_setup_retries("ensure_funded_on_chain", || {
                Self::ensure_validator_funded_on_chain(rpc_url.clone(), identity)
            })
            .await?;
            timer.record("Validator balance checked");

            Self::with_onchain_setup_retries("ensure_magic_fee_vault_on_chain", || {
                Self::ensure_magic_fee_vault_on_chain(&engine, rpc_url.clone())
            })
            .await?;
            timer.record("Magic fee vault setup attempt completed");

            ApiResult::Ok(())
        };
        tokio::select! {
            biased;
            _ = shutdown.signalled() => {
                debug!("On-chain setup cancelled by shutdown");
            }
            result = setup => {
                if let Err(error) = result {
                    return ShutdownReason::Error(Box::new(error));
                }
                // Success is not a service exit: leave the validator running.
                shutdown.signalled().await;
            }
        }
        ShutdownReason::Signalled
    }

    #[instrument(skip(self))]
    pub(crate) async fn wait(mut self) -> ShutdownReason {
        let trigger = self.shutdown.wait().await;
        let reason = self.shutdown.terminate().await;
        drop(self.engine);
        ShutdownReason::from(trigger.map(|_| ())).combine(reason)
    }
}
