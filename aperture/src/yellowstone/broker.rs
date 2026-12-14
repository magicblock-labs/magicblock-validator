use std::{cell::LazyCell, collections::HashMap, sync::Arc, time::SystemTime};

use engine::{
    Engine,
    feed::{self, Event, Feed, Interest, Update},
};
use keeper::error::{KeeperError, Result};
use metrics::metrics::{YELLOWSTONE_FEED_UPDATES, YELLOWSTONE_SLOW_SUBSCRIBER_DISCONNECTS};
use tokio::sync::{Notify, mpsc, oneshot};
use tracing::warn;

use super::{
    filter::{Filters, account_route},
    projection::{self, Delivery, Payload},
};

const CLIENT_QUEUE: usize = 32;

pub(super) type ClientId = u64;

/// Requests are serialized with fanout. A replacement is acknowledged only
/// after its interest is installed, so the stream can switch slices and labels.
pub(super) enum Command {
    Open(Client, oneshot::Sender<ClientId>),
    Replace(ClientId, Box<Filters>, oneshot::Sender<u64>),
}

/// Delivery stopped with a gap; these reasons stay independent of gRPC.
pub(super) enum Disconnect {
    SubscriberFellBehind,
    ServiceFellBehind,
}

pub(super) struct Client {
    revision: Option<Revision>,
    output: Output,
}

struct Revision {
    // Earliest feed generation that can be routed with these filters.
    generation: u64,
    filters: Box<Filters>,
}

impl Client {
    pub(super) fn channel() -> (
        Self,
        mpsc::Receiver<Delivery>,
        oneshot::Receiver<Disconnect>,
    ) {
        let (updates, rx) = mpsc::channel(CLIENT_QUEUE);
        let (terminal, end) = oneshot::channel();
        (
            Self {
                revision: None,
                output: Output {
                    updates,
                    terminal: Some(terminal),
                },
            },
            rx,
            end,
        )
    }

    fn matching(&mut self, generation: u64) -> Option<(&Revision, &mut Output)> {
        let revision = self.revision.as_ref()?;
        (revision.generation <= generation).then_some((revision, &mut self.output))
    }
}

struct Output {
    updates: mpsc::Sender<Delivery>,
    // A full update queue cannot also carry its own terminal notification.
    terminal: Option<oneshot::Sender<Disconnect>>,
}

impl Output {
    fn is_open(&self) -> bool {
        self.terminal.is_some() && !self.updates.is_closed()
    }

    fn send(
        &mut self,
        revision: &Revision,
        created_at: SystemTime,
        labels: Vec<String>,
        payload: Payload,
    ) -> bool {
        match self.updates.try_send(Delivery {
            generation: revision.generation,
            created_at,
            labels,
            payload,
        }) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if self.disconnect(Disconnect::SubscriberFellBehind) {
                    YELLOWSTONE_SLOW_SUBSCRIBER_DISCONNECTS.inc();
                }
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    fn disconnect(&mut self, reason: Disconnect) -> bool {
        self.terminal.take().is_some_and(|end| end.send(reason).is_ok())
    }
}

/// Sole owner of the live feed and its aggregate account and transaction interest.
#[derive(Default)]
pub(super) struct Broker {
    clients: HashMap<ClientId, Client>,
    next_client: ClientId,
    write_version: u64,
}

impl Broker {
    pub(super) async fn run(
        mut self,
        engine: Engine,
        mut feed: Feed,
        mut commands: mpsc::Receiver<Command>,
        disconnected: Arc<Notify>,
    ) {
        loop {
            match self.serve(&mut feed, &mut commands, &disconnected).await {
                Err(KeeperError::Feed(feed::Error::Overflow)) => {
                    // No replay is available. End every affected stream before reopening.
                    let mut affected_subscriptions = 0;
                    for (_, mut client) in self.clients.drain() {
                        if client.output.disconnect(Disconnect::ServiceFellBehind) {
                            affected_subscriptions += 1;
                        }
                    }
                    drop(feed);
                    let reopened = engine.open_feed();
                    warn!(
                        affected_subscriptions,
                        feed_reopened = reopened.is_ok(),
                        recovery_error = ?reopened.as_ref().err(),
                        "Yellowstone shared feed overflowed"
                    );
                    let Ok(reopened) = reopened else { break };
                    feed = reopened;
                }
                Err(error) => {
                    warn!(%error, "Yellowstone feed stopped");
                    break;
                }
                Ok(()) => break,
            }
        }
    }

    async fn serve(
        &mut self,
        feed: &mut Feed,
        commands: &mut mpsc::Receiver<Command>,
        disconnected: &Notify,
    ) -> Result<()> {
        loop {
            let prune = tokio::select! {
                command = commands.recv() => {
                    match command {
                        Some(Command::Open(client, opened)) => {
                            let id = self.next_client;
                            if opened.send(id).is_ok() {
                                self.next_client += 1;
                                self.clients.insert(id, client);
                            }
                        }
                        Some(Command::Replace(id, filters, applied)) => {
                            if let Some(generation) = self.replace(feed, id, filters)? {
                                let _ = applied.send(generation);
                            }
                        }
                        None => return Ok(()),
                    }
                    false
                }
                _ = disconnected.notified() => true,
                event = feed.recv() => match event? {
                    Some(event) => self.dispatch(event),
                    None => return Ok(()),
                }
            };
            if prune && self.prune_closed() {
                apply_interest(feed, self.interest(None))?;
            }
        }
    }

    fn prune_closed(&mut self) -> bool {
        let mut interest_changed = false;
        self.clients.retain(|_, client| {
            let keep = client.output.is_open();
            interest_changed |= !keep && client.revision.is_some();
            keep
        });
        interest_changed
    }

    fn replace(
        &mut self,
        feed: &mut Feed,
        id: ClientId,
        filters: Box<Filters>,
    ) -> Result<Option<u64>> {
        let mut interest = self.interest(Some(id));
        let Some(client) = self.clients.get_mut(&id).filter(|client| client.output.is_open())
        else {
            return Ok(None);
        };
        filters.add_to(&mut interest, id);
        let Some(generation) = apply_interest(feed, interest)? else {
            return Ok(None);
        };
        client.revision = Some(Revision { generation, filters });
        Ok(Some(generation))
    }

    fn interest(&self, except: Option<ClientId>) -> Interest {
        let mut interest = Interest::default();
        for (&id, client) in &self.clients {
            if Some(id) != except
                && client.output.is_open()
                && let Some(revision) = &client.revision
            {
                revision.filters.add_to(&mut interest, id);
            }
        }
        interest
    }

    /// Return whether a client fell behind or closed while routing this event.
    fn dispatch(&mut self, event: Event) -> bool {
        YELLOWSTONE_FEED_UPDATES.inc();
        let created_at = SystemTime::now();
        let generation = event.generation;
        let mut prune = false;
        match event.update {
            Update::Account {
                slot,
                pubkey,
                image,
                mut selector_ids,
            } => {
                // Group overlapping filters so a client receives one update with all its labels.
                selector_ids.sort_unstable();
                let account = LazyCell::new(|| {
                    let version = self.write_version;
                    self.write_version += 1;
                    Arc::new(projection::account(pubkey, image, version))
                });
                for group in
                    selector_ids.chunk_by(|a, b| account_route(*a).0 == account_route(*b).0)
                {
                    let (id, _) = account_route(group[0]);
                    let Some((revision, output)) =
                        self.clients.get_mut(&id).and_then(|client| client.matching(generation))
                    else {
                        continue;
                    };
                    // The generation check above makes these label positions valid.
                    let labels = group
                        .iter()
                        .map(|&selector| {
                            let (_, index) = account_route(selector);
                            revision.filters.accounts[index].0.clone()
                        })
                        .collect();
                    prune |= !output.send(
                        revision,
                        created_at,
                        labels,
                        Payload::Account(slot, LazyCell::force(&account).clone()),
                    );
                }
            }
            Update::Transaction { view, execution } => {
                let failed = execution.header.result.is_err();
                let transaction =
                    LazyCell::new(|| Arc::new(projection::transaction(&view, &execution)));
                for (revision, output) in self.matching(generation) {
                    let labels = revision.filters.transaction_labels(
                        failed,
                        &execution.header.signature,
                        view.static_account_keys(),
                    );
                    if labels.is_empty() {
                        continue;
                    }
                    prune |= !output.send(
                        revision,
                        created_at,
                        labels,
                        Payload::Transaction(LazyCell::force(&transaction).clone()),
                    );
                }
            }
            Update::SlotClosed(block) => {
                let metadata = LazyCell::new(|| Arc::new(projection::block_meta(&block)));
                for (revision, output) in self.matching(generation) {
                    let filters = &revision.filters;
                    if !filters.slots.is_empty()
                        && !output.send(
                            revision,
                            created_at,
                            filters.slots.clone(),
                            Payload::Slot(block.slot),
                        )
                    {
                        prune = true;
                        continue;
                    }
                    if !filters.blocks_meta.is_empty() {
                        prune |= !output.send(
                            revision,
                            created_at,
                            filters.blocks_meta.clone(),
                            Payload::BlockMeta(LazyCell::force(&metadata).clone()),
                        );
                    }
                }
            }
        }
        prune
    }

    fn matching(&mut self, generation: u64) -> impl Iterator<Item = (&Revision, &mut Output)> {
        self.clients.values_mut().filter_map(move |client| client.matching(generation))
    }
}

fn apply_interest(feed: &mut Feed, interest: Interest) -> Result<Option<u64>> {
    match feed.replace_interest(interest) {
        Ok(generation) => Ok(Some(generation)),
        // Only recv distinguishes normal closure from overflow. Let it drive recovery.
        Err(KeeperError::Feed(feed::Error::Closed)) => Ok(None),
        Err(error) => Err(error),
    }
}
