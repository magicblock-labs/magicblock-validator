use engine::Engine;
use ledger::request::{AccountSignaturesParams, BlockDetails, BlockParams, BlockResponse};
use ledger_deprecated::{Ledger, errors::LedgerError};
use mbv_core::Slot;
use solana_packet::PACKET_DATA_SIZE;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::response::RpcConfirmedTransactionStatusWithSignature;
use solana_signature::Signature;
use solana_transaction_error::TransactionError;
use solana_transaction_status::{
    BlockEncodingOptions, ConfirmedBlock, ConfirmedTransactionStatusWithSignature,
    ConfirmedTransactionWithStatusMeta, EncodedConfirmedTransactionWithStatusMeta,
    TransactionConfirmationStatus, TransactionDetails, TransactionStatus,
    TransactionWithStatusMeta, UiConfirmedBlock, UiTransactionEncoding,
};
use std::{collections::HashSet, mem, sync::Arc};
use tokio::{sync::Semaphore, task::block_in_place};

use crate::{
    RpcResult,
    error::{BLOCK_CLEANED_UP, BLOCK_NOT_FOUND, RpcError},
    transaction::retained_transaction,
};

/// Engine-first historical reads and bounded, read-only legacy fallback.
pub(crate) struct History {
    engine: Engine,
    ledger: Arc<Ledger>,
    ledger_reads: Semaphore,
}

impl History {
    pub(crate) fn new(engine: Engine, ledger: Arc<Ledger>) -> Self {
        Self {
            engine,
            ledger,
            ledger_reads: Semaphore::new((num_cpus::get() / 4).max(1)),
        }
    }
    /// Bounds legacy disk work and keeps it off RPC workers. Engine reads and
    /// request validation must happen before admission. The permit remains held
    /// until the synchronous read and any enclosed encoding finish.
    ///
    /// Current-thread runtimes run inline because `block_in_place` is unsupported.
    async fn with_ledger<T, E>(
        &self,
        read: impl FnOnce(&Ledger) -> Result<T, E>,
    ) -> Result<T, RpcError>
    where
        E: Into<RpcError>,
    {
        use tokio::runtime::{Handle, RuntimeFlavor};

        let _permit = self
            .ledger_reads
            .acquire()
            .await
            .map_err(|_| RpcError::internal("legacy ledger read limiter closed"))?;
        if Handle::current().runtime_flavor() == RuntimeFlavor::MultiThread {
            block_in_place(|| read(&self.ledger)).map_err(Into::into)
        } else {
            read(&self.ledger).map_err(Into::into)
        }
    }
    /// The response callback keeps JSON serialization under the legacy RocksDB read permit.
    pub(crate) async fn transaction<T>(
        &self,
        signature: Signature,
        encoding: UiTransactionEncoding,
        respond: impl FnOnce(Option<EncodedConfirmedTransactionWithStatusMeta>) -> RpcResult<T>,
    ) -> RpcResult<T> {
        let encode_response = |tx: Option<ConfirmedTransactionWithStatusMeta>, wire_len| {
            let Some(tx) = tx else {
                return respond(None);
            };
            let encoding = transaction_encoding(&tx.tx_with_meta, encoding, wire_len)?;
            // Aperture supports every retained transaction version.
            respond(tx.encode(encoding, Some(u8::MAX)).ok())
        };
        let Some(transaction) =
            self.engine.transactions().get(signature).await.map_err(RpcError::internal)?
        else {
            return self
                .with_ledger(|ledger| {
                    encode_response(ledger.get_complete_transaction(signature, Slot::MAX)?, None)
                })
                .await;
        };
        let slot = transaction.execution.header.slot;
        // Missing Engine block metadata does not trigger a separate legacy lookup.
        let block_time = self
            .engine
            .blocks()
            .get(BlockParams {
                slot,
                details: BlockDetails::None,
            })
            .await
            .map_err(RpcError::internal)?
            .map(|block| block.block().time);
        let wire_len = transaction.transaction.len();
        let transaction = ConfirmedTransactionWithStatusMeta {
            slot,
            tx_with_meta: retained_transaction(transaction, true)?,
            block_time,
            // Engine does not persist a transaction's block index.
            index: 0,
        };
        encode_response(Some(transaction), Some(wire_len))
    }
    /// Lists available history across Engine and the read-only legacy ledger.
    pub(crate) async fn slots(&self, start: Slot, end: Slot, limit: usize) -> RpcResult<Vec<Slot>> {
        if start > end || limit == 0 {
            return Ok(Vec::new());
        }
        let Some(retained) = self.engine.blocks().retained_range() else {
            return self.with_ledger(|ledger| ledger.get_block_slots(start..=end, limit)).await;
        };
        let first = *retained.start();
        let mut slots = if start < first {
            let legacy_end = end.min(first - 1);
            self.with_ledger(|ledger| ledger.get_block_slots(start..=legacy_end, limit))
                .await?
        } else {
            Vec::new()
        };
        slots.extend((start.max(first)..=end.min(*retained.end())).take(limit - slots.len()));
        Ok(slots)
    }

    pub(crate) async fn first_available_block(&self) -> RpcResult<Slot> {
        Ok(self.slots(0, Slot::MAX, 1).await?.first().copied().unwrap_or_default())
    }

    async fn check_cleaned_block(&self, slot: Slot) -> RpcResult<()> {
        let first = self.first_available_block().await?;
        if slot < first {
            return Err(RpcError::custom(
                format!(
                    "Block {slot} cleaned up, does not exist on node. First available block: {first}"
                ),
                BLOCK_CLEANED_UP,
            ));
        }
        Ok(())
    }

    /// Encode the requested block details, falling back only when Engine has no record.
    pub(crate) async fn block(
        &self,
        slot: Slot,
        details: BlockDetails,
        encoding: UiTransactionEncoding,
        options: BlockEncodingOptions,
    ) -> RpcResult<Option<UiConfirmedBlock>> {
        let block = self
            .engine
            .blocks()
            .get(BlockParams { slot, details })
            .await
            .map_err(RpcError::internal)?;

        if let Some(block) = block {
            return encode_engine_block(block, encoding, options).map(Some);
        }
        let block = self
            .with_ledger(|ledger| {
                ledger
                    .get_block(slot)?
                    .map(|mut block| {
                        let transactions = mem::take(&mut block.transactions)
                            .into_iter()
                            .map(|tx| Ok((TransactionWithStatusMeta::Complete(tx), None)));
                        encode_block(ConfirmedBlock::from(block), transactions, encoding, options)
                    })
                    .transpose()
            })
            .await?;
        if block.is_none() {
            self.check_cleaned_block(slot).await?;
        }
        Ok(block)
    }
    /// Resolve a retained block time or report a skipped/unavailable slot.
    pub(crate) async fn block_time(&self, block: Slot) -> RpcResult<i64> {
        let engine_block = self
            .engine
            .blocks()
            .get(BlockParams {
                slot: block,
                details: BlockDetails::None,
            })
            .await
            .map_err(RpcError::internal)?;
        if let Some(block) = engine_block {
            return Ok(block.block().time);
        }
        let time = self.with_ledger(|ledger| ledger.get_block_time(block)).await?;
        if time.is_none() {
            self.check_cleaned_block(block).await?;
        }
        time.ok_or_else(|| {
            RpcError::custom(
                format!("Slot {block} was skipped, or is not yet available"),
                BLOCK_NOT_FOUND,
            )
        })
    }
    /// Resolve statuses in request order with one legacy admission for all Engine misses.
    pub(crate) async fn statuses(
        &self,
        signatures: &[Signature],
    ) -> RpcResult<Vec<Option<TransactionStatus>>> {
        let mut statuses = Vec::with_capacity(signatures.len());

        for signature in signatures {
            // Level 1: Ask the engine, which owns the recent status cache.
            if let Some(status) = self
                .engine
                .transactions()
                .status(*signature)
                .await
                .map_err(RpcError::internal)?
            {
                statuses.push(Some(build_transaction_status(status.slot, status.result)));
                continue;
            }

            statuses.push(None);
        }

        // One legacy admission for the batch; engine-only results never wait on it.
        if statuses.iter().any(Option::is_none) {
            self.with_ledger(|ledger| {
                for (signature, status) in signatures.iter().zip(&mut statuses) {
                    if status.is_none() {
                        *status = ledger
                            .get_transaction_status(*signature, Slot::MAX)?
                            .map(|(slot, meta)| build_transaction_status(slot, meta.status));
                    }
                }
                Ok::<_, RpcError>(())
            })
            .await?;
        }

        Ok(statuses)
    }
    /// Whether an optional cursor has a retained Engine execution status.
    async fn contains_cursor(&self, signature: Option<Signature>) -> RpcResult<bool> {
        let Some(signature) = signature else {
            return Ok(false);
        };
        Ok(self
            .engine
            .transactions()
            .status(signature)
            .await
            .map_err(RpcError::internal)?
            .is_some())
    }

    /// Merge cursor-partitioned histories in descending slot/index order, deduplicating signatures.
    pub(crate) async fn signatures(
        &self,
        address: Pubkey,
        before: Option<Signature>,
        until: Option<Signature>,
        limit: usize,
    ) -> RpcResult<Vec<RpcConfirmedTransactionStatusWithSignature>> {
        // A cursor retained by the engine partitions the history: legacy data
        // is older than an engine `before` cursor and newer engine data is
        // excluded by a legacy `before` cursor. The same boundary is inverted
        // for `until`.
        let before_in_engine = self.contains_cursor(before).await?;
        let until_in_engine = self.contains_cursor(until).await?;

        let include_engine = before.is_none() || before_in_engine;
        let engine = if include_engine {
            self.engine
                .accounts()
                .signatures(AccountSignaturesParams {
                    pubkey: address,
                    limit,
                    before: before.filter(|_| before_in_engine),
                    until: until.filter(|_| until_in_engine),
                })
                .await
                .map_err(RpcError::internal)?
        } else {
            Vec::new()
        };

        let include_legacy = !until_in_engine;
        let legacy = if include_legacy {
            self.with_ledger(|ledger| {
                ledger.get_confirmed_signatures_for_address(
                    address,
                    Slot::MAX,
                    before.filter(|_| !before_in_engine),
                    until.filter(|_| !until_in_engine),
                    limit,
                )
            })
            .await?
            .infos
        } else {
            Vec::new()
        };

        let mut merged = engine
            .into_iter()
            .map(|info| {
                (
                    ConfirmedTransactionStatusWithSignature {
                        signature: info.signature,
                        slot: info.slot,
                        err: info.result.err(),
                        memo: None,
                        block_time: (info.blocktime != 0).then_some(info.blocktime),
                        // The engine does not retain an intra-block transaction index.
                        index: 0,
                    },
                    true,
                )
            })
            .chain(legacy.into_iter().map(|info| (info, false)))
            .collect::<Vec<_>>();
        // Keep Engine entries first on exact ties, then deduplicate before limiting
        // so overlapping records cannot consume the caller's result budget.
        merged.sort_by(|a, b| b.0.slot.cmp(&a.0.slot).then_with(|| b.0.index.cmp(&a.0.index)));
        let mut seen = HashSet::with_capacity(merged.len());
        merged.retain(|info| seen.insert(info.0.signature));
        merged.truncate(limit);

        let signatures = merged
            .into_iter()
            .map(|(info, from_engine)| {
                let mut rpc = RpcConfirmedTransactionStatusWithSignature::from(info);
                rpc.confirmation_status = Some(TransactionConfirmationStatus::Finalized);
                if from_engine {
                    // Preserve the documented engine placeholder instead of
                    // presenting a fabricated transaction index.
                    rpc.transaction_index = None;
                }
                rpc
            })
            .collect::<Vec<_>>();

        Ok(signatures)
    }
}

fn transaction_encoding(
    tx: &TransactionWithStatusMeta,
    encoding: UiTransactionEncoding,
    wire_len: Option<usize>,
) -> RpcResult<UiTransactionEncoding> {
    if encoding == UiTransactionEncoding::Base64 {
        return Ok(encoding);
    }
    let size = match wire_len {
        Some(len) => len as u64,
        None => legacy_wire_size(tx)?,
    };
    Ok(if size > PACKET_DATA_SIZE as u64 {
        UiTransactionEncoding::Base64
    } else {
        encoding
    })
}

fn encode_block(
    mut block: ConfirmedBlock,
    transactions: impl Iterator<Item = RpcResult<(TransactionWithStatusMeta, Option<usize>)>>,
    encoding: UiTransactionEncoding,
    mut options: BlockEncodingOptions,
) -> RpcResult<UiConfirmedBlock> {
    if options.transaction_details != TransactionDetails::Full {
        block.transactions =
            transactions.map(|tx| tx.map(|(tx, _)| tx)).collect::<RpcResult<_>>()?;
        return block.encode_with_options(encoding, options).map_err(RpcError::internal);
    }
    let transactions = transactions
        .map(|tx| {
            let (tx, wire_len) = tx?;
            let encoding = transaction_encoding(&tx, encoding, wire_len)?;
            tx.encode(
                encoding,
                options.max_supported_transaction_version,
                options.show_rewards,
            )
            .map_err(RpcError::internal)
        })
        .collect::<RpcResult<_>>()?;
    // Let Solana encode the remaining fields without re-encoding the transactions.
    options.transaction_details = TransactionDetails::None;
    let mut block = block.encode_with_options(encoding, options).map_err(RpcError::internal)?;
    block.transactions = Some(transactions);
    Ok(block)
}

/// Encode Engine's available block fields, retaining placeholders for unavailable metadata.
fn encode_engine_block(
    response: BlockResponse,
    encoding: UiTransactionEncoding,
    mut options: BlockEncodingOptions,
) -> Result<UiConfirmedBlock, RpcError> {
    let block = *response.block();
    let header = ConfirmedBlock {
        previous_blockhash: block.parent.to_string(),
        blockhash: block.hash.to_string(),
        parent_slot: block.slot.saturating_sub(1),
        transactions: Vec::new(),
        rewards: Vec::new(),
        num_partitions: None,
        block_time: Some(block.time),
        block_height: Some(block.slot),
    };
    let signatures = match response {
        BlockResponse::Full(full) => {
            let full_metadata = options.transaction_details == TransactionDetails::Full;
            let transactions = full.transactions.into_iter().map(|tx| {
                let wire_len = tx.transaction.len();
                Ok((retained_transaction(tx, full_metadata)?, Some(wire_len)))
            });
            return encode_block(header, transactions, encoding, options);
        }
        BlockResponse::WithSignatures(block) => {
            Some(block.signatures.into_iter().map(|signature| signature.to_string()).collect())
        }
        BlockResponse::Bare(_) => None,
        BlockResponse::WithTransactions(_) => {
            return Err(RpcError::internal(
                "engine returned transaction-only block for an unsupported detail request",
            ));
        }
    };
    options.transaction_details = TransactionDetails::None;
    let mut block = header.encode_with_options(encoding, options).map_err(RpcError::internal)?;
    block.signatures = signatures;
    Ok(block)
}

/// Report retained execution results as finalized, without a fabricated confirmation count.
fn build_transaction_status(slot: Slot, status: Result<(), TransactionError>) -> TransactionStatus {
    TransactionStatus {
        slot,
        status: status.clone(),
        confirmations: None,
        err: status.err(),
        confirmation_status: Some(TransactionConfirmationStatus::Finalized),
    }
}

impl From<LedgerError> for RpcError {
    fn from(value: LedgerError) -> Self {
        Self::internal(value)
    }
}

// Legacy RocksDB only: its read API discards wire lengths. Once removed,
// transaction_encoding can require the length from Engine's retained bytes.
fn legacy_wire_size(tx: &TransactionWithStatusMeta) -> RpcResult<u64> {
    match tx {
        TransactionWithStatusMeta::MissingMetadata(tx) => wincode::serialized_size(tx),
        TransactionWithStatusMeta::Complete(tx) => wincode::serialized_size(&tx.transaction),
    }
    .map_err(RpcError::internal)
}
