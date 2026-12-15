use std::{collections::HashMap, fmt, time::Duration};

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction_error::TransactionError;
use tokio::{signal, task::consume_budget, time::timeout};
use tracing::{debug, info, warn};
use url::Url;
use yellowstone_grpc_client::{ClientTlsConfig, GeyserGrpcClient, GeyserStream};
use yellowstone_grpc_proto::geyser::{
    SubscribeRequest, SubscribeRequestFilterTransactions, SubscribeRequestPing,
    SubscribeUpdateTransaction, subscribe_update::UpdateOneof,
};

const SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const READY_PING: i32 = 1;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Yellowstone gRPC endpoint (http:// or https://).
    #[arg(long)]
    url: Url,
}

impl Args {
    pub(crate) async fn run(self) -> Result<()> {
        let monitor = async {
            let mut updates = timeout(SETUP_TIMEOUT, subscribe(&self.url))
                .await
                .context("timed out connecting and subscribing to Yellowstone")??;
            info!(endpoint = %self.url, "Monitoring transaction failures");
            loop {
                handle_update(&mut updates).await?;
            }
        };
        tokio::select! {
            result = signal::ctrl_c() => result.context("listening for Ctrl-C"),
            result = monitor => result,
        }
    }
}

async fn subscribe(url: &Url) -> Result<GeyserStream> {
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "monitor requires the Yellowstone gRPC endpoint (http:// or https://)"
    );
    let mut builder = GeyserGrpcClient::build_from_shared(url.to_string())?;
    if url.scheme() == "https" {
        builder = builder.tls_config(ClientTlsConfig::new().with_native_roots())?;
    }
    let mut client = builder.connect().await.context("connecting to Yellowstone")?;
    let (mut requests, mut updates) = client
        .subscribe_with_request(Some(SubscribeRequest {
            transactions: HashMap::from([(
                "failed".into(),
                SubscribeRequestFilterTransactions {
                    failed: Some(true),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        }))
        .await
        .context("opening Yellowstone failure subscription")?;
    // Aperture answers after applying the filter and keeps streaming when requests close.
    requests
        .send(SubscribeRequest {
            ping: Some(SubscribeRequestPing { id: READY_PING }),
            ..Default::default()
        })
        .await
        .context("confirming Yellowstone failure filter")?;
    drop(requests);
    while handle_update(&mut updates).await? != Some(READY_PING) {}
    Ok(updates)
}

/// Logs failures even if they arrive before the readiness pong.
async fn handle_update(updates: &mut GeyserStream) -> Result<Option<i32>> {
    // Let the deadline and Ctrl-C run even while gRPC has buffered updates.
    consume_budget().await;
    let update = updates
        .next()
        .await
        .context("Yellowstone failure stream disconnected")?
        .context("receiving Yellowstone failure updates")?;
    match update.update_oneof {
        Some(UpdateOneof::Pong(pong)) => return Ok(Some(pong.id)),
        Some(UpdateOneof::Transaction(update)) => log_failure(update)?,
        _ => {}
    }
    Ok(None)
}

fn log_failure(update: SubscribeUpdateTransaction) -> Result<()> {
    let tx = update.transaction.context("Yellowstone update is missing its transaction")?;
    let meta = tx.meta.context("Yellowstone transaction is missing metadata")?;
    let Some(error) = meta.err else { return Ok(()) };
    let signature = Signature::try_from(tx.signature.as_slice())
        .context("invalid signature in Yellowstone transaction")?;
    let error: TransactionError =
        wincode::deserialize(&error.err).context("decoding Yellowstone transaction error")?;
    warn!(%signature, slot = update.slot, ?error, "Transaction failed");

    let message = tx.transaction.as_ref().and_then(|tx| tx.message.as_ref());
    debug!(
        %signature,
        account_keys = ?message.map(|message| fmt::from_fn(|f| {
            f.debug_list()
                .entries(message.account_keys.iter().map(|key| Pubkey::try_from(key.as_slice()).ok()))
                .finish()
        })),
        instructions = ?message.map(|message| &message.instructions),
        logs = ?(!meta.log_messages_none).then_some(&meta.log_messages),
        "Transaction failure details"
    );
    Ok(())
}
