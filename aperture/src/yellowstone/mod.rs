//! Leader-only Yellowstone subscriptions over a single selective Engine feed.
//!
//! The broker owns filter revisions and fanout. The gRPC service owns the
//! subscription lifecycle and translates delivery failures into client statuses.

use std::{net::SocketAddr, sync::Arc};

use engine::{Engine, feed::Feed};
use tokio::{
    net::TcpListener,
    sync::{Notify, mpsc},
};
use tokio_stream::wrappers::TcpListenerStream;
use tokio_util::sync::CancellationToken;
use tonic::{codec::CompressionEncoding, transport::Server};
use tracing::{info, warn};
use yellowstone_grpc_proto::geyser::geyser_server::GeyserServer;

use self::{broker::Broker, service::Yellowstone};
use crate::ApertureResult;

mod broker;
mod filter;
mod projection;
mod service;
#[cfg(test)]
mod tests;

const MAX_STREAMS: usize = 32;

pub(super) struct Listener {
    socket: TcpListener,
    addr: SocketAddr,
    engine: Engine,
    feed: Feed,
}

impl Listener {
    pub(super) async fn bind(addr: SocketAddr, engine: Engine) -> ApertureResult<Self> {
        let socket = TcpListener::bind(addr).await?;
        let addr = socket.local_addr()?;
        let feed = engine.open_feed()?;
        crate::metrics::yellowstone();
        Ok(Self { socket, addr, engine, feed })
    }

    pub(super) fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub(super) async fn run(self, cancel: CancellationToken) {
        let (commands, requests) = mpsc::channel(MAX_STREAMS);
        let disconnected = Arc::new(Notify::new());
        let service = Yellowstone::new(commands, disconnected.clone(), cancel.clone());
        let server = GeyserServer::new(service)
            .accept_compressed(CompressionEncoding::Gzip)
            .accept_compressed(CompressionEncoding::Zstd)
            .send_compressed(CompressionEncoding::Gzip)
            .send_compressed(CompressionEncoding::Zstd);
        let serve = Server::builder().add_service(server).serve_with_incoming_shutdown(
            TcpListenerStream::new(self.socket),
            cancel.cancelled_owned(),
        );
        info!(addr = %self.addr, "Yellowstone listener running");
        tokio::select! {
            result = serve => {
                if let Err(error) = result {
                    warn!(addr = %self.addr, %error, "Yellowstone listener failed");
                }
            }
            _ = Broker::default().run(self.engine, self.feed, requests, disconnected) => {}
        }
    }
}
