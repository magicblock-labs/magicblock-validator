#![doc = include_str!("../README.md")]

use account::Accounts;
use chainsync::ChainSync;
use engine::Engine;
use nucleus::shutdown::{ShutdownHandle, ShutdownReason};
use requests::http::RpcHandlers;
use std::{io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::task::JoinSet;

use config::config::aperture::ApertureConfig;
pub use error::ApertureError;
use error::RpcError;
use geyser::GeyserPluginManager;
use server::{http::HttpServer, websocket::WebsocketServer};
use tokio::net::TcpListener;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::info;

type RpcResult<T> = Result<T, RpcError>;
type ApertureResult<T> = Result<T, ApertureError>;

/// Bound HTTP/PubSub service whose consuming run owns background delivery tasks.
pub struct Aperture {
    http: HttpServer,
    websocket: WebsocketServer,
    http_addr: SocketAddr,
    ws_addr: SocketAddr,
    handlers: Arc<RpcHandlers>,
    geyser: Option<geyser::Delivery>,
    cancel: CancellationToken,
}

impl Aperture {
    /// Bind both listeners and prepare delivery without starting background tasks.
    pub async fn bind(
        config: &ApertureConfig,
        engine: Engine,
        chainsync: Arc<ChainSync>,
        blocktime: Duration,
    ) -> ApertureResult<Self> {
        let cancel = CancellationToken::new();
        // try to bind to socket before spawning anything (handy in tests)
        let http = TcpListener::bind(config.listen.0).await?;
        let http_addr = http.local_addr()?;

        let mut ws_addr = http_addr;
        let listen_port = config.listen.0.port();
        if listen_port == 0 {
            // Let OS assign random port for WS
            ws_addr.set_port(0);
        } else {
            let ws_port = listen_port.checked_add(1).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "RPC listen port {listen_port} leaves no room for the \
                     derived WebSocket port (listen + 1)."
                    ),
                )
            })?;
            ws_addr.set_port(ws_port);
        }
        let ws = TcpListener::bind(ws_addr).await?;
        let ws_addr = ws.local_addr()?;

        // Initialize HTTP and Websocket servers before starting any background
        // delivery tasks, so a bind failure cannot leak engine subscriptions.
        let websocket = WebsocketServer::new(ws, engine.clone(), cancel.clone());
        let accounts = Accounts::new(engine.clone(), chainsync);
        let handlers = RpcHandlers::new(engine.clone(), accounts, blocktime);
        let http = HttpServer::new(http, handlers.clone(), cancel.clone());
        let geyser = GeyserPluginManager::load(&config.geyser_plugins).prepare(&engine).await?;
        Ok(Self {
            http,
            websocket,
            http_addr,
            ws_addr,
            handlers,
            geyser,
            cancel,
        })
    }

    pub fn http_addr(&self) -> SocketAddr {
        self.http_addr
    }

    pub fn ws_addr(&self) -> SocketAddr {
        self.ws_addr
    }

    /// Runs until cancellation or any service task exits, then aborts and drains background tasks.
    pub async fn run(self, shutdown: ShutdownHandle) -> ShutdownReason {
        let _cancel_on_drop = self.cancel.clone().drop_guard();
        info!("JSON-RPC server running");
        let connections = TaskTracker::new();
        let mut tasks = JoinSet::new();
        tasks.spawn(self.handlers.run_perf_samples_collector(self.cancel.clone()));
        if let Some(geyser) = self.geyser {
            geyser.spawn(&mut tasks, self.cancel.clone());
        }
        let reason = tokio::select! {
            biased;
            _ = shutdown.signalled() => ShutdownReason::Signalled,
            _ = self.http.run(&connections) => ShutdownReason::Unexpected,
            _ = self.websocket.run(&connections) => ShutdownReason::Unexpected,
            _ = tasks.join_next() => ShutdownReason::Unexpected,
        };
        self.cancel.cancel();
        tasks.shutdown().await;
        connections.close();
        connections.wait().await;
        info!("JSON-RPC server shutdown");
        reason
    }
}

mod account;
mod encoder;
mod error;
mod geyser;
mod requests;
mod server;
mod state;
mod transaction;

mod metrics;

/// Standalone Prometheus scrape server for leaders and verifiers.
pub use server::metrics::MetricsService;
