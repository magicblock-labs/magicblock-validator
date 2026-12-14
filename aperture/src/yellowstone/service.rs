use std::{
    ops::Range,
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime},
};

use async_stream::try_stream;
use futures::{
    Stream, StreamExt,
    stream::{Fuse, FusedStream},
};
use metrics::metrics::YELLOWSTONE_ACTIVE_SUBSCRIPTIONS;
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    time::{Instant, MissedTickBehavior, interval_at},
};
use tokio_util::sync::CancellationToken;
use tonic::{Code, Request, Response, Status, Streaming};
use tracing::debug;
use yellowstone_grpc_proto::geyser::{
    GetBlockHeightRequest, GetBlockHeightResponse, GetLatestBlockhashRequest,
    GetLatestBlockhashResponse, GetSlotRequest, GetSlotResponse, GetVersionRequest,
    GetVersionResponse, IsBlockhashValidRequest, IsBlockhashValidResponse, PingRequest,
    PongResponse, SubscribeDeshredRequest, SubscribeGossipRequest, SubscribeReplayInfoRequest,
    SubscribeReplayInfoResponse, SubscribeRequest, SubscribeUpdate, SubscribeUpdateDeshred,
    SubscribeUpdateGossip, SubscribeUpdatePing, SubscribeUpdatePong, geyser_server::Geyser,
    subscribe_update::UpdateOneof,
};

use super::{
    MAX_STREAMS,
    broker::{Client, ClientId, Command, Disconnect},
    filter::Filters,
    projection::Delivery,
};

const PING_INTERVAL: Duration = Duration::from_secs(10);

type StreamResponse<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

#[derive(Clone)]
pub(super) struct Yellowstone {
    commands: mpsc::Sender<Command>,
    disconnected: Arc<Notify>,
    streams: Arc<Semaphore>,
    cancel: CancellationToken,
}

impl Yellowstone {
    pub(super) fn new(
        commands: mpsc::Sender<Command>,
        disconnected: Arc<Notify>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            commands,
            disconnected,
            streams: Arc::new(Semaphore::new(MAX_STREAMS)),
            cancel,
        }
    }
}

#[tonic::async_trait]
impl Geyser for Yellowstone {
    type SubscribeStream = StreamResponse<SubscribeUpdate>;
    type SubscribeDeshredStream = StreamResponse<SubscribeUpdateDeshred>;
    type SubscribeGossipStream = StreamResponse<SubscribeUpdateGossip>;

    /// Open a live-only stream. A request replaces its filters unless it is a ping.
    async fn subscribe(
        &self,
        request: Request<Streaming<SubscribeRequest>>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        if request
            .metadata()
            .get("x-request-snapshot")
            .is_some_and(|value| value == "true")
        {
            return Err(Status::unimplemented("startup snapshots are not supported"));
        }
        let permit = self.streams.clone().try_acquire_owned().map_err(|_| {
            Status::resource_exhausted(
                "Too many Yellowstone subscriptions; close one or try again later",
            )
        })?;
        let (client, updates, terminal) = Client::channel();
        let mut subscription = Subscription {
            updates,
            terminal,
            disconnected: self.disconnected.clone(),
            _permit: permit,
        };
        YELLOWSTONE_ACTIVE_SUBSCRIPTIONS.inc();
        let (opened, id) = oneshot::channel();
        self.commands
            .send(Command::Open(client, opened))
            .await
            .map_err(|_| unavailable())?;
        let id = id.await.map_err(|_| unavailable())?;

        let commands = self.commands.clone();
        let cancel = self.cancel.clone();
        let mut requests = request.into_inner().fuse();
        let stream = try_stream! {
            let mut generation = 0;
            let mut slices = Vec::new();
            let mut ping = interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
            ping.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                let update = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    terminal = &mut subscription.terminal => {
                        // Stop before draining any more buffered deliveries.
                        Err(terminal_status(terminal))
                    }
                    request = read_request(&mut requests), if !requests.is_terminated() => {
                        match request {
                            Ok(Some(Change::Ping(id))) => Ok(envelope(UpdateOneof::Pong(SubscribeUpdatePong { id }))),
                            Ok(Some(Change::Replace(filters, new_slices))) => {
                                match subscription.replace(&commands, id, filters).await {
                                    Ok(applied) => {
                                        generation = applied;
                                        slices = new_slices;
                                        continue;
                                    }
                                    Err(status) => Err(status),
                                }
                            }
                            // Half-closing requests leaves the live subscription intact.
                            Ok(None) => continue,
                            Err(status) => Err(status),
                        }
                    }
                    _ = ping.tick() => Ok(envelope(UpdateOneof::Ping(SubscribeUpdatePing {}))),
                    delivery = subscription.updates.recv() => match delivery {
                        Some(delivery) if delivery.generation == generation => {
                            Ok(delivery.into_update(&slices))
                        }
                        // The queue can contain deliveries matched before the replacement.
                        Some(_) => continue,
                        // The sender can close between polling the two channels.
                        None => Err(terminal_status((&mut subscription.terminal).await)),
                    }
                };
                yield update?;
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    async fn ping(&self, request: Request<PingRequest>) -> Result<Response<PongResponse>, Status> {
        Ok(Response::new(PongResponse {
            count: request.into_inner().count,
        }))
    }

    async fn get_version(
        &self,
        _: Request<GetVersionRequest>,
    ) -> Result<Response<GetVersionResponse>, Status> {
        Ok(Response::new(GetVersionResponse {
            version: env!("CARGO_PKG_VERSION").into(),
        }))
    }

    async fn subscribe_deshred(
        &self,
        _: Request<Streaming<SubscribeDeshredRequest>>,
    ) -> Result<Response<Self::SubscribeDeshredStream>, Status> {
        Err(Status::unimplemented(
            "deshred subscriptions are not supported",
        ))
    }

    async fn subscribe_gossip(
        &self,
        _: Request<SubscribeGossipRequest>,
    ) -> Result<Response<Self::SubscribeGossipStream>, Status> {
        Err(Status::unimplemented(
            "gossip subscriptions are not supported",
        ))
    }

    async fn subscribe_replay_info(
        &self,
        _: Request<SubscribeReplayInfoRequest>,
    ) -> Result<Response<SubscribeReplayInfoResponse>, Status> {
        Err(Status::unimplemented("replay is not supported"))
    }

    async fn get_latest_blockhash(
        &self,
        _: Request<GetLatestBlockhashRequest>,
    ) -> Result<Response<GetLatestBlockhashResponse>, Status> {
        Err(Status::unimplemented(
            "use JSON-RPC for the latest blockhash",
        ))
    }

    async fn get_block_height(
        &self,
        _: Request<GetBlockHeightRequest>,
    ) -> Result<Response<GetBlockHeightResponse>, Status> {
        Err(Status::unimplemented("use JSON-RPC for the block height"))
    }

    async fn get_slot(
        &self,
        _: Request<GetSlotRequest>,
    ) -> Result<Response<GetSlotResponse>, Status> {
        Err(Status::unimplemented("use JSON-RPC for the current slot"))
    }

    async fn is_blockhash_valid(
        &self,
        _: Request<IsBlockhashValidRequest>,
    ) -> Result<Response<IsBlockhashValidResponse>, Status> {
        Err(Status::unimplemented("use JSON-RPC to check a blockhash"))
    }
}

fn envelope(payload: UpdateOneof) -> SubscribeUpdate {
    SubscribeUpdate {
        update_oneof: Some(payload),
        created_at: Some(SystemTime::now().into()),
        ..Default::default()
    }
}

enum Change {
    Replace(Box<Filters>, Vec<Range<usize>>),
    Ping(i32),
}

async fn read_request(
    requests: &mut Fuse<Streaming<SubscribeRequest>>,
) -> Result<Option<Change>, Status> {
    let Some(request) = requests.next().await.transpose().map_err(request_error)? else {
        return Ok(None);
    };
    let ping = request.ping.as_ref().map(|ping| ping.id);
    let (filters, slices) = Filters::parse(request)?;
    Ok(Some(match ping {
        Some(id) => Change::Ping(id),
        None => Change::Replace(Box::new(filters), slices),
    }))
}

struct Subscription {
    updates: mpsc::Receiver<Delivery>,
    terminal: oneshot::Receiver<Disconnect>,
    disconnected: Arc<Notify>,
    _permit: OwnedSemaphorePermit,
}

impl Subscription {
    async fn replace(
        &mut self,
        commands: &mpsc::Sender<Command>,
        id: ClientId,
        filters: Box<Filters>,
    ) -> Result<u64, Status> {
        let (ack, generation) = oneshot::channel();
        let apply = async {
            commands.send(Command::Replace(id, filters, ack)).await.ok()?;
            generation.await.ok()
        };
        let reason = tokio::select! {
            biased;
            reason = &mut self.terminal => reason,
            generation = apply => {
                if let Some(generation) = generation {
                    return Ok(generation);
                }
                // A lost acknowledgement can race the disconnect. Keep the actual reason.
                (&mut self.terminal).await
            }
        };
        Err(terminal_status(reason))
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        YELLOWSTONE_ACTIVE_SUBSCRIPTIONS.dec();
        self.updates.close();
        self.disconnected.notify_one();
    }
}

fn unavailable() -> Status {
    Status::unavailable("Yellowstone subscriptions are temporarily unavailable; try again")
}

fn terminal_status(reason: Result<Disconnect, oneshot::error::RecvError>) -> Status {
    let message = match reason {
        Ok(Disconnect::SubscriberFellBehind) => {
            "This Yellowstone subscription fell behind; reconnect to receive live updates"
        }
        Ok(Disconnect::ServiceFellBehind) => {
            "The Yellowstone service fell behind and stopped this subscription; reconnect to receive live updates"
        }
        Err(_) => return unavailable(),
    };
    Status::resource_exhausted(message)
}

fn request_error(cause: Status) -> Status {
    // Transport diagnostics are useful in logs but can contain implementation details.
    debug!(%cause, "Could not read Yellowstone subscription request");
    let code = cause.code();
    let message = match code {
        Code::OutOfRange | Code::ResourceExhausted => {
            "The Yellowstone subscription request is too large"
        }
        _ => "Could not read the Yellowstone subscription request",
    };
    Status::new(code, message)
}
