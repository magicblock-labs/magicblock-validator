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
use server::{http::HttpServer, websocket::WebsocketServer};
use tokio::net::TcpListener;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::info;

type RpcResult<T> = Result<T, RpcError>;
type ApertureResult<T> = Result<T, ApertureError>;

/// Bound RPC and subscription listeners. Running the service owns their delivery tasks.
pub struct Aperture {
    http: HttpServer,
    websocket: WebsocketServer,
    http_addr: SocketAddr,
    ws_addr: SocketAddr,
    handlers: Arc<RpcHandlers>,
    yellowstone: Option<yellowstone::Listener>,
    cancel: CancellationToken,
}

impl Aperture {
    /// Bind the configured listeners and prepare delivery without starting background tasks.
    pub async fn bind(
        config: &ApertureConfig,
        engine: Engine,
        chainsync: Arc<ChainSync>,
        blocktime: Duration,
    ) -> ApertureResult<Self> {
        let cancel = CancellationToken::new();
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

        let websocket = WebsocketServer::new(ws, engine.clone(), cancel.clone());
        let accounts = Accounts::new(engine.clone(), chainsync);
        let handlers = RpcHandlers::new(engine.clone(), accounts, blocktime);
        let http = HttpServer::new(http, handlers.clone(), cancel.clone());
        let yellowstone = match config.yellowstone_listen {
            Some(addr) => Some(yellowstone::Listener::bind(addr.0, engine).await?),
            None => None,
        };
        Ok(Self {
            http,
            websocket,
            http_addr,
            ws_addr,
            handlers,
            yellowstone,
            cancel,
        })
    }

    pub fn http_addr(&self) -> SocketAddr {
        self.http_addr
    }

    pub fn ws_addr(&self) -> SocketAddr {
        self.ws_addr
    }

    /// The bound Yellowstone address, or `None` when the listener is disabled.
    pub fn yellowstone_addr(&self) -> Option<SocketAddr> {
        self.yellowstone.as_ref().map(yellowstone::Listener::addr)
    }

    /// Runs until cancellation or any service task exits, then aborts and drains background tasks.
    pub async fn run(self, shutdown: ShutdownHandle) -> ShutdownReason {
        let _cancel_on_drop = self.cancel.clone().drop_guard();
        info!("JSON-RPC server running");
        let connections = TaskTracker::new();
        let mut tasks = JoinSet::new();
        tasks.spawn(self.handlers.run_perf_samples_collector(self.cancel.clone()));
        if let Some(yellowstone) = self.yellowstone {
            tasks.spawn(yellowstone.run(self.cancel.clone()));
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
mod requests;
mod server;
mod state;
mod transaction;
mod yellowstone;

mod metrics;

/// Standalone Prometheus scrape server for leaders and verifiers.
pub use server::metrics::MetricsService;
