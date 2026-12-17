use std::{
    collections::{BTreeMap, HashMap},
    pin::Pin,
    sync::{Arc, Mutex},
};

use engine::testkit::TestEngine;
use futures::{Stream, future::Either, stream};
use mbv_core::token_programs::EATA_PROGRAM_ID;
use nucleus::testkit::V42_ID;
use solana_account::{AccountMode, AccountSharedData, ReadableAccount};
use solana_pubkey::Pubkey;
use solana_sdk_ids::sysvar::clock;
use tokio::{net::TcpListener, sync::broadcast};
use tokio_stream::wrappers::TcpListenerStream;
use url::Url;
use yellowstone_grpc_proto::{
    cuckoo::CuckooFilter,
    prelude::{
        Message as TransactionMessage,
        geyser_server::{Geyser, GeyserServer},
        subscribe_update::UpdateOneof,
        *,
    },
    tonic::{self, Request, Response, Status, Streaming},
};

use super::{Account, LOOPBACK, REPLAY_SLOT, Tasks, delegation, within};

type Batch = Arc<Vec<UpdateOneof>>;

#[derive(Clone)]
struct Feed {
    live: broadcast::Sender<Batch>,
    history: Arc<Mutex<BTreeMap<u64, Batch>>>,
}

/// Loopback upstream with scripted history and filter replacement.
pub(crate) struct Server {
    pub(crate) endpoint: Url,
    feed: Feed,
    tasks: Tasks,
}

impl Server {
    pub(crate) async fn new() -> Self {
        let listener = TcpListener::bind(LOOPBACK).await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
        let feed = Feed {
            live: broadcast::channel(256).0,
            history: Default::default(),
        };
        let tasks = Tasks::default();
        let service = GeyserServer::new(feed.clone());
        tasks.spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let server = Self { endpoint, feed, tasks };
        server.seed(REPLAY_SLOT, &[]).await;
        server
    }

    pub(crate) async fn pair() -> [Self; 2] {
        [Self::new().await, Self::new().await]
    }

    /// Publishes a confirmed slot and retains it for later subscribers.
    pub(crate) async fn seed(&self, slot: u64, accounts: &[Account]) {
        let mut messages: Vec<_> = accounts
            .iter()
            .map(|account| UpdateOneof::Account(account.geyser(slot)))
            .collect();
        messages.push(UpdateOneof::BlockMeta(SubscribeUpdateBlockMeta {
            slot,
            ..Default::default()
        }));
        let messages = Arc::new(messages);
        let mut history = self.feed.history.lock().unwrap();
        history.insert(slot, messages.clone());
        let _ = self.feed.live.send(messages);
    }

    fn broadcast(&self, messages: Vec<UpdateOneof>) {
        let _ = self.feed.live.send(Arc::new(messages));
    }

    /// Controlled confirmed delivery, deliberately bypassing reconstruction and replay storage.
    pub(crate) fn confirmed(&self, slot: u64, accounts: &[Account]) {
        self.broadcast(
            accounts
                .iter()
                .map(|account| UpdateOneof::Account(account.geyser(slot)))
                .collect(),
        );
    }

    /// A terminal protocol violation ends ChainSync's outer stream attempt rather than reconnecting internally.
    pub(crate) fn malformed_transaction(&self, slot: u64) {
        self.broadcast(vec![Self::transaction(
            slot,
            Transaction::default(),
            Default::default(),
        )]);
    }

    /// Successful outer and CPI releases from one authority exercise decoding and deduplication.
    pub(crate) fn undelegated(
        &self,
        slot: u64,
        key: Pubkey,
        authority: Pubkey,
        callback_seeds: Option<[Pubkey; 2]>,
    ) {
        use delegation_program_api::{
            consts::EXTERNAL_UNDELEGATE_DISCRIMINATOR, discriminator::DlpDiscriminator,
        };
        let release = CompiledInstruction {
            program_id_index: 0,
            accounts: vec![2, 1],
            data: DlpDiscriminator::Undelegate.to_vec(),
        };
        let mut instructions = vec![InnerInstruction {
            program_id_index: release.program_id_index,
            accounts: release.accounts.clone(),
            data: release.data.clone(),
            ..Default::default()
        }];
        let mut account_keys = vec![
            delegation_program_api::id().to_bytes().to_vec(),
            key.to_bytes().to_vec(),
            authority.to_bytes().to_vec(),
        ];
        if let Some(seeds) = callback_seeds {
            let seeds: Vec<_> = seeds.iter().map(|seed| seed.as_ref().to_vec()).collect();
            instructions.push(InnerInstruction {
                program_id_index: account_keys.len() as u32,
                accounts: vec![1],
                data: [
                    EXTERNAL_UNDELEGATE_DISCRIMINATOR.as_slice(),
                    &borsh::to_vec(&seeds).unwrap(),
                ]
                .concat(),
                ..Default::default()
            });
            account_keys.push(EATA_PROGRAM_ID.to_bytes().to_vec());
        }
        let transaction = Transaction {
            message: Some(TransactionMessage {
                account_keys,
                instructions: vec![release],
                ..Default::default()
            }),
            ..Default::default()
        };
        let meta = TransactionStatusMeta {
            inner_instructions: vec![InnerInstructions { index: 0, instructions }],
            ..Default::default()
        };
        self.broadcast(vec![Self::transaction(slot, transaction, meta)]);
    }

    fn transaction(
        slot: u64,
        transaction: Transaction,
        meta: TransactionStatusMeta,
    ) -> UpdateOneof {
        UpdateOneof::Transaction(SubscribeUpdateTransaction {
            transaction: Some(SubscribeUpdateTransactionInfo {
                transaction: Some(transaction),
                meta: Some(meta),
                ..Default::default()
            }),
            slot,
            bank_id: slot,
        })
    }

    /// On a ready stream, this materialization follows earlier lifecycle events through the serialized worker.
    /// The canary can also be replayed if the stream is still opening.
    pub(crate) async fn delegation_barrier(&self, engine: &TestEngine, slot: u64) {
        let key = Pubkey::new_unique();
        let mut updates = engine.accounts().subscribe(key).await;
        let (account, record) = delegation(key, V42_ID, engine.authority(), slot, &[]);
        self.seed(slot, &[account, record]).await;
        let account = within(updates.recv()).await.unwrap();
        assert_eq!(account.mode(), AccountMode::Delegated);
        assert_eq!(account.slot(), slot);
    }

    pub(crate) async fn close(self) {
        self.tasks.close().await;
    }
}

#[tonic::async_trait]
impl Geyser for Feed {
    type SubscribeStream = Pin<Box<dyn Stream<Item = Result<SubscribeUpdate, Status>> + Send>>;
    type SubscribeDeshredStream = stream::Empty<Result<SubscribeUpdateDeshred, Status>>;
    type SubscribeGossipStream = stream::Empty<Result<SubscribeUpdateGossip, Status>>;

    async fn subscribe(
        &self,
        request: Request<Streaming<SubscribeRequest>>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        let mut requests = request.into_inner();
        let first = requests
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("missing subscription"))?;
        let (mut live, replay) = {
            let history = self.history.lock().unwrap();
            let replay: Vec<_> = first
                .from_slot
                .into_iter()
                .flat_map(|slot| history.range(slot..).map(|(_, batch)| batch.clone()))
                .collect();
            (self.live.subscribe(), replay)
        };
        let mut filters = Filters::new(first);
        let stream = async_stream::try_stream! {
            for batch in replay {
                for update in batch.iter().filter_map(|item| filters.update(item)) {
                    yield update;
                }
            }
            loop {
                let event = tokio::select! {
                    request = requests.message() => Either::Left(request),
                    batch = live.recv() => Either::Right(batch),
                };
                match event {
                    Either::Left(request) => {
                        let Some(request) = request? else { break };
                        if let Some(ping) = request.ping {
                            yield SubscribeUpdate {
                                update_oneof: Some(UpdateOneof::Pong(SubscribeUpdatePong { id: ping.id })),
                                ..Default::default()
                            };
                            continue;
                        }
                        filters = Filters::new(request);
                    }
                    Either::Right(batch) => {
                        let batch = batch.map_err(|error| Status::unavailable(error.to_string()))?;
                        for update in batch.iter().filter_map(|item| filters.update(item)) {
                            yield update;
                        }
                    }
                }
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    async fn subscribe_deshred(
        &self,
        _: Request<Streaming<SubscribeDeshredRequest>>,
    ) -> Result<Response<Self::SubscribeDeshredStream>, Status> {
        Err(Status::unimplemented("fixture only serves subscriptions"))
    }

    async fn subscribe_gossip(
        &self,
        _: Request<SubscribeGossipRequest>,
    ) -> Result<Response<Self::SubscribeGossipStream>, Status> {
        Err(Status::unimplemented("fixture only serves subscriptions"))
    }

    async fn subscribe_replay_info(
        &self,
        _: Request<SubscribeReplayInfoRequest>,
    ) -> Result<Response<SubscribeReplayInfoResponse>, Status> {
        Err(Status::unimplemented("fixture only serves subscriptions"))
    }

    async fn ping(&self, _: Request<PingRequest>) -> Result<Response<PongResponse>, Status> {
        Err(Status::unimplemented("fixture only serves subscriptions"))
    }

    async fn get_latest_blockhash(
        &self,
        _: Request<GetLatestBlockhashRequest>,
    ) -> Result<Response<GetLatestBlockhashResponse>, Status> {
        Err(Status::unimplemented("fixture only serves subscriptions"))
    }

    async fn get_block_height(
        &self,
        _: Request<GetBlockHeightRequest>,
    ) -> Result<Response<GetBlockHeightResponse>, Status> {
        Err(Status::unimplemented("fixture only serves subscriptions"))
    }

    async fn get_slot(
        &self,
        _: Request<GetSlotRequest>,
    ) -> Result<Response<GetSlotResponse>, Status> {
        Err(Status::unimplemented("fixture only serves subscriptions"))
    }

    async fn is_blockhash_valid(
        &self,
        _: Request<IsBlockhashValidRequest>,
    ) -> Result<Response<IsBlockhashValidResponse>, Status> {
        Err(Status::unimplemented("fixture only serves subscriptions"))
    }

    async fn get_version(
        &self,
        _: Request<GetVersionRequest>,
    ) -> Result<Response<GetVersionResponse>, Status> {
        Err(Status::unimplemented("fixture only serves subscriptions"))
    }
}

/// Evaluates the filter fields used by ChainSync against the scripted wire updates.
struct Filters {
    request: SubscribeRequest,
    cuckoo: HashMap<String, CuckooFilter<[u8; 32]>>,
}

impl Filters {
    fn new(request: SubscribeRequest) -> Self {
        let cuckoo = request
            .accounts
            .iter()
            .filter_map(|(name, filter)| {
                filter
                    .cuckoo_accounts_filter
                    .as_ref()
                    .map(|filter| (name.clone(), CuckooFilter::from(filter)))
            })
            .collect();
        Self { request, cuckoo }
    }

    fn update(&self, item: &UpdateOneof) -> Option<SubscribeUpdate> {
        let filters: Vec<_> = match item {
            UpdateOneof::Account(update) => {
                let account = update.account.as_ref().unwrap();
                let key: [u8; 32] = account.pubkey.as_slice().try_into().unwrap();
                let key_str = Pubkey::new_from_array(key).to_string();
                let owner = Pubkey::try_from(account.owner.as_slice()).unwrap().to_string();
                self.request
                    .accounts
                    .iter()
                    .filter(|(name, filter)| {
                        (filter.account.is_empty() || filter.account.contains(&key_str))
                            && (filter.owner.is_empty() || filter.owner.contains(&owner))
                            && filter
                                .nonempty_txn_signature
                                .is_none_or(|required| required == account.txn_signature.is_some())
                            && self.cuckoo.get(*name).is_none_or(|filter| filter.contains(&key))
                    })
                    .map(|(name, _)| name.clone())
                    .collect()
            }
            UpdateOneof::BlockMeta(_) => self.request.blocks_meta.keys().cloned().collect(),
            UpdateOneof::Transaction(_) => {
                // Every scripted transaction (including the malformed one) represents a DLP notification.
                let dlp = delegation_program_api::id().to_string();
                self.request
                    .transactions
                    .iter()
                    .filter(|(_, filter)| filter.account_include.contains(&dlp))
                    .map(|(name, _)| name.clone())
                    .collect()
            }
            _ => return None,
        };
        if filters.is_empty() {
            return None;
        }
        Some(SubscribeUpdate {
            filters,
            update_oneof: Some(item.clone()),
            ..Default::default()
        })
    }
}

/// Observed materialization and the last broadcast slot, which may still have an update in flight.
pub(crate) struct Delivery {
    pub(crate) sent_slot: u64,
    pub(crate) account: AccountSharedData,
}

/// Waits for retained-account delivery, pacing retries by Clock while the filter ages.
/// Returns the last sent slot as well as the accepted image: a later retry may still be in flight.
pub(crate) async fn wait_for_retained_update(
    engine: &mut TestEngine,
    providers: &[Server],
    image: &Account,
) -> Delivery {
    let mut updates = engine.accounts().subscribe(image.key).await;
    let clock = Account::new(clock::ID);
    let floor = engine
        .accounts()
        .chain_slot()
        .max(engine.get_account(image.key).unwrap().slot());
    let mut slot = floor;
    within(async {
        loop {
            assert!(
                engine.get_account(image.key).is_some(),
                "covered mirror must remain present"
            );
            slot += 1;
            for provider in providers {
                provider.confirmed(slot, &[clock.clone(), image.clone()]);
            }
            loop {
                tokio::select! {
                    update = updates.recv() => {
                        let update = update.unwrap();
                        if update.slot() > floor && update.data() == image.data {
                            return Delivery { sent_slot: slot, account: update };
                        }
                    }
                    () = engine.advance(1) => {
                        if engine.accounts().chain_slot() >= slot {
                            break;
                        }
                    }
                }
            }
        }
    })
    .await
}
