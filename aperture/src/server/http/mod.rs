use std::{future::Future, sync::Arc};

use crate::requests::http::RpcHandlers;
use hyper::{rt::Executor, service::service_fn};
use hyper_util::{rt::TokioIo, server::conn};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub(crate) struct HttpServer {
    socket: TcpListener,
    dispatcher: Arc<RpcHandlers>,
    cancel: CancellationToken,
}

impl HttpServer {
    pub(crate) fn new(
        socket: TcpListener,
        dispatcher: Arc<RpcHandlers>,
        cancel: CancellationToken,
    ) -> Self {
        Self { socket, dispatcher, cancel }
    }

    pub(crate) async fn run(self, connections: &TaskTracker) {
        loop {
            tokio::select! {
                biased;
                Ok((stream, _)) = self.socket.accept() => self.handle(stream, connections),
                _ = self.cancel.cancelled() => break,
            }
        }
    }

    fn handle(&self, stream: TcpStream, connections: &TaskTracker) {
        let cancel = self.cancel.child_token();
        let io = TokioIo::new(stream);
        let dispatcher = self.dispatcher.clone();
        let handler = service_fn(move |request| dispatch::dispatch(dispatcher.clone(), request));
        let executor = StreamExecutor {
            tasks: connections.clone(),
            cancel: cancel.clone(),
        };

        connections.spawn(async move {
            let builder = conn::auto::Builder::new(executor);
            let connection = builder.serve_connection(io, handler);
            tokio::pin!(connection);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                _ = connection => {},
            }
        });
    }
}

/// HTTP/2 request tasks can outlive their connection future. Join them with the listener.
#[derive(Clone)]
struct StreamExecutor {
    tasks: TaskTracker,
    cancel: CancellationToken,
}

impl<F: Future + Send + 'static> Executor<F> for StreamExecutor {
    fn execute(&self, stream: F) {
        let cancel = self.cancel.clone();
        self.tasks.spawn(async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                _ = stream => {},
            }
        });
    }
}

pub(crate) mod dispatch;
