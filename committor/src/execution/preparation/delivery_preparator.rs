use std::{collections::HashSet, ops::ControlFlow, time::Duration};

use committor_interface::instruction_chunks::chunk_realloc_ixs;
use futures_util::future::{join, join_all, try_join_all};
use rpc_client::{
    MagicBlockRpcClientError, MagicBlockSendTransactionConfig, MagicBlockSendTransactionOutcome,
    MagicblockRpcClient,
    utils::{
        SendErrorMapper, TransactionErrorMapper, decide_rpc_error_flow,
        map_magicblock_client_error, send_transaction_with_retries,
    },
};
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_instruction::Instruction;
use solana_instruction_error::InstructionError;
use solana_keypair::Keypair;
use solana_message::{AddressLookupTableAccount, CompileError, VersionedMessage, v0::Message};
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_signer::{Signer, SignerError};
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction_error::TransactionError;
use table_mania::{TableMania, error::TableManiaError};
use tracing::{error, info};

use crate::{
    ComputeBudgetConfig, metrics,
    execution::preparation::cleanup_resources::CleanupResources,
    shared::tasks::{
        Task,
        buffer_task::{BufferCleanup, BufferPreparation},
        task_strategist::TransactionStrategy,
        utils::TransactionUtils,
    },
};

pub(crate) struct Preparator {
    rpc_client: MagicblockRpcClient,
    table_mania: TableMania,
    pub(super) compute_budget_config: ComputeBudgetConfig,
}

const MAX_PARALLEL_BUFFER_SENDS: usize = 8;

impl Preparator {
    pub(crate) fn new(
        rpc_client: MagicblockRpcClient,
        table_mania: TableMania,
        compute_budget_config: ComputeBudgetConfig,
    ) -> Self {
        Self {
            rpc_client,
            table_mania,
            compute_budget_config,
        }
    }

    /// Prepares buffers and necessary pieces for optimized TX
    pub(super) async fn prepare_for_delivery(
        &self,
        authority: &Keypair,
        strategy: &TransactionStrategy,
        cleanup: &mut CleanupResources,
    ) -> DeliveryPreparatorResult<Vec<AddressLookupTableAccount>> {
        cleanup.uniqueness_nonce = strategy.uniqueness_nonce;
        // Record identities before preparation can be cancelled. Only successful
        // intent execution may close these buffers, including partial writes.
        cleanup.buffers = strategy
            .tasks
            .iter()
            .filter_map(|task| match task {
                Task::CommitFinalize(task) => BufferCleanup::from_commit_finalize(task),
                _ => None,
            })
            .collect();
        let tasks = strategy.tasks.iter().map(|task| async move {
            let _timer = metrics::time_task(task);
            self.prepare_task(authority, task, strategy.uniqueness_nonce).await
        });
        let tables = async {
            let _timer = metrics::time_alt();
            self.prepare_lookup_tables(
                authority,
                &strategy.lookup_tables_keys,
                &mut cleanup.alt_reservation,
            )
            .await
        };

        let (tasks, tables) = join(join_all(tasks), tables).await;
        tasks
            .into_iter()
            .collect::<Result<(), _>>()
            .map_err(|err| DeliveryPreparatorError::FailedToPrepareBufferAccounts(err.into()))?;
        tables.map_err(DeliveryPreparatorError::FailedToCreateALTError)
    }

    async fn prepare_task(
        &self,
        authority: &Keypair,
        task: &Task,
        uniqueness_nonce: Option<u64>,
    ) -> Result<(), BufferExecutionError> {
        let _timer = metrics::observe_committor_intent_task_preparation_time(task);
        let Task::CommitFinalize(task) = task else {
            return Ok(());
        };
        let Some(buffer) = BufferPreparation::from_commit_finalize(task) else {
            return Ok(());
        };

        match self.prepare_buffer(authority, &buffer, uniqueness_nonce).await {
            Err(BufferExecutionError::AccountAlreadyInitializedError(err, signature)) => {
                info!(error = ?err, signature = ?signature, "Buffer already was initialized");
            }
            result => return result,
        }

        self.cleanup_buffers(authority, &[buffer.cleanup_task()], uniqueness_nonce)
            .await?;
        self.rpc_client.invalidate_cached_blockhash().await;
        self.prepare_buffer(authority, &buffer, uniqueness_nonce).await
    }

    /// Initializes buffer account for future writes
    async fn initialize_buffer_account(
        &self,
        authority: &Keypair,
        preparation_task: &BufferPreparation,
        uniqueness_nonce: Option<u64>,
    ) -> DeliveryPreparatorResult<(), BufferExecutionError> {
        let authority_pubkey = authority.pubkey();
        let init_instruction = preparation_task.init_instruction(&authority_pubkey);
        let realloc_instructions = preparation_task.realloc_instructions(&authority_pubkey);

        let preparation_instructions =
            chunk_realloc_ixs(realloc_instructions, Some(init_instruction));
        let mut preparation_instructions = preparation_instructions
            .into_iter()
            .enumerate()
            .map(|(i, ixs)| {
                let mut ixs_with_budget = if i == 0 {
                    self.compute_budget_config.buffer_init.instructions(ixs.len())
                } else {
                    self.compute_budget_config.buffer_realloc.instructions(ixs.len())
                };
                ixs_with_budget.extend(ixs);
                ixs_with_budget
            })
            .collect::<Vec<_>>();

        // Initialization
        self.send_ixs_with_retry(
            &mut preparation_instructions[0],
            authority,
            5,
            uniqueness_nonce,
        )
        .await?;

        // Reallocs can be performed in parallel
        for batch in preparation_instructions[1..].chunks_mut(MAX_PARALLEL_BUFFER_SENDS) {
            let preparation_futs = batch.iter_mut().map(|instructions| {
                self.send_ixs_with_retry(instructions, authority, 5, uniqueness_nonce)
            });
            try_join_all(preparation_futs).await?;
        }

        Ok(())
    }

    async fn prepare_buffer(
        &self,
        authority: &Keypair,
        buffer: &BufferPreparation,
        uniqueness_nonce: Option<u64>,
    ) -> Result<(), BufferExecutionError> {
        self.initialize_buffer_account(authority, buffer, uniqueness_nonce).await?;

        let write_instructions = buffer.write_instructions(&authority.pubkey());
        let mut writes = buffer
            .chunks
            .get_missing_chunks()
            .into_iter()
            .map(|index| {
                let instruction = write_instructions[index].clone();
                let mut instructions =
                    self.compute_budget_config.buffer_write.instructions(instruction.data.len());
                instructions.push(instruction);
                instructions
            })
            .collect::<Vec<_>>();

        for batch in writes.chunks_mut(MAX_PARALLEL_BUFFER_SENDS) {
            let sends = batch.iter_mut().map(|instructions| {
                self.send_ixs_with_retry(instructions, authority, 5, uniqueness_nonce)
            });
            try_join_all(sends).await?;
        }

        Ok(())
    }

    // CommitProcessor::init_accounts analog
    async fn send_ixs_with_retry(
        &self,
        instructions: &mut Vec<Instruction>,
        authority: &Keypair,
        max_attempts: usize,
        uniqueness_nonce: Option<u64>,
    ) -> DeliveryPreparatorResult<(), BufferExecutionError> {
        if let Some(nonce) = uniqueness_nonce {
            instructions.push(TransactionUtils::uniqueness_noop_instruction(nonce));
        }

        /// Error mappers
        struct IntentTransactionErrorMapper;
        impl TransactionErrorMapper for IntentTransactionErrorMapper {
            type ExecutionError = BufferExecutionError;
            fn try_map(
                &self,
                error: TransactionError,
                signature: Option<Signature>,
            ) -> Result<Self::ExecutionError, TransactionError> {
                match error {
                    err @ TransactionError::InstructionError(
                        _,
                        InstructionError::AccountAlreadyInitialized,
                    ) => Ok(BufferExecutionError::AccountAlreadyInitializedError(
                        err, signature,
                    )),
                    err => Err(err),
                }
            }
        }

        struct BufferErrorMapper<TxMap> {
            transaction_error_mapper: TxMap,
        }
        impl<TxMap> SendErrorMapper<TransactionSendError> for BufferErrorMapper<TxMap>
        where
            TxMap: TransactionErrorMapper<ExecutionError = BufferExecutionError>,
        {
            type ExecutionError = BufferExecutionError;
            fn map(&self, error: TransactionSendError) -> Self::ExecutionError {
                match error {
                    TransactionSendError::MagicBlockRpcClient(err) => {
                        map_magicblock_client_error(&self.transaction_error_mapper, *err)
                    }
                    err => BufferExecutionError::TransactionSendError(err),
                }
            }

            fn decide_flow(&self, err: &Self::ExecutionError) -> ControlFlow<(), Duration> {
                match err {
                    BufferExecutionError::TransactionSendError(
                        TransactionSendError::MagicBlockRpcClient(err),
                    ) => decide_rpc_error_flow(err),
                    _ => ControlFlow::Break(()),
                }
            }
        }

        let default_error_mapper = BufferErrorMapper {
            transaction_error_mapper: IntentTransactionErrorMapper,
        };
        let instructions = instructions.as_slice();
        let attempt = || self.try_send_ixs(instructions, authority);

        send_transaction_with_retries(attempt, default_error_mapper, |i, _| i >= max_attempts)
            .await?;
        Ok(())
    }

    async fn try_send_ixs(
        &self,
        instructions: &[Instruction],
        authority: &Keypair,
    ) -> DeliveryPreparatorResult<MagicBlockSendTransactionOutcome, TransactionSendError> {
        let latest_block_hash = self.rpc_client.get_latest_blockhash().await?;
        let message =
            Message::try_compile(&authority.pubkey(), instructions, &[], latest_block_hash)?;
        let transaction =
            VersionedTransaction::try_new(VersionedMessage::V0(message), &[authority])?;

        let outcome = self
            .rpc_client
            .send_transaction(
                &transaction,
                &MagicBlockSendTransactionConfig::ensure_committed(),
            )
            .await?;
        Ok(outcome)
    }

    /// Prepares ALTs for pubkeys participating in tx
    async fn prepare_lookup_tables(
        &self,
        authority: &Keypair,
        lookup_table_keys: &[Pubkey],
        reserved: &mut HashSet<Pubkey>,
    ) -> DeliveryPreparatorResult<Vec<AddressLookupTableAccount>, InternalError> {
        let _timer = metrics::observe_committor_intent_alt_preparation_time();
        if lookup_table_keys.is_empty() {
            return Ok(vec![]);
        }

        let pubkeys = HashSet::from_iter(lookup_table_keys.iter().copied());
        self.table_mania.reserve_pubkeys(authority, &pubkeys, reserved).await?;

        let alts = self
            .table_mania
            .try_get_active_address_lookup_table_accounts(
                &pubkeys, // enough time for init/extend lookup table transaction to complete
                Duration::from_secs(50),
                // enough time for lookup table to finalize
                Duration::from_secs(50),
            )
            .await?;
        Ok(alts)
    }

    /// Releases pubkeys from TableMania and cleans up after buffer tasks.
    //
    // Cleaning buffers on failure isn't safe due to potential race condition:
    // Assume pubkey set A being committed
    // Intent1 fails and cleans up, another Intent2 with set A executes right away
    // That could lead for Intent2 init of buffers executing prior of Intent1 buffer cleanup
    // With same set A buffers will have same address
    //
    // To avoid this race on buffers we cleanup only succesfully executed intents
    // With intent retries all buffers will be eventually closed once intent succeeds
    pub(crate) async fn cleanup(
        &self,
        authority: &Keypair,
        resources: &CleanupResources,
        close_buffers: bool,
    ) -> DeliveryPreparatorResult<(), BufferExecutionError> {
        let release_alts = async {
            if !resources.alt_reservation.is_empty() {
                self.table_mania.release_pubkeys(&resources.alt_reservation).await;
            }
        };

        if close_buffers {
            let (res, ()) = join(
                self.cleanup_buffers(authority, &resources.buffers, resources.uniqueness_nonce),
                release_alts,
            )
            .await;
            res
        } else {
            release_alts.await;
            Ok(())
        }
    }

    async fn cleanup_buffers(
        &self,
        authority: &Keypair,
        cleanup_tasks: &[BufferCleanup],
        uniqueness_nonce: Option<u64>,
    ) -> DeliveryPreparatorResult<(), BufferExecutionError> {
        if cleanup_tasks.is_empty() {
            return Ok(());
        }

        let close_futs =
            cleanup_tasks.chunks(BufferCleanup::MAX_PER_TRANSACTION).map(|cleanup_tasks| {
                let compute_units = BufferCleanup::COMPUTE_UNITS * cleanup_tasks.len() as u32;
                let mut instructions = vec![
                    ComputeBudgetInstruction::set_compute_unit_limit(compute_units),
                    ComputeBudgetInstruction::set_compute_unit_price(
                        self.compute_budget_config.compute_unit_price,
                    ),
                ];
                instructions
                    .extend(cleanup_tasks.iter().map(|task| task.instruction(&authority.pubkey())));

                async move {
                    (
                        cleanup_tasks,
                        self.send_ixs_with_retry(&mut instructions, authority, 1, uniqueness_nonce)
                            .await,
                    )
                }
            });

        join_all(close_futs).await.into_iter().try_for_each(|(cleanup_tasks, res)| {
            res.inspect_err(|err| {
                let buffer_pdas = cleanup_tasks
                    .iter()
                    .map(|el| el.buffer_pda(&authority.pubkey()))
                    .collect::<Vec<_>>();
                error!(error = ?err, "Failed to cleanup buffers: {:?}", buffer_pdas);
            })
        })
    }
}

#[derive(thiserror::Error, Debug)]
pub enum TransactionSendError {
    #[error("CompileError: {0}")]
    Compile(#[from] CompileError),
    #[error("SignerError: {0}")]
    Signer(#[from] SignerError),
    #[error("MagicBlockRpcClientError: {0}")]
    MagicBlockRpcClient(Box<MagicBlockRpcClientError>),
}

impl From<MagicBlockRpcClientError> for TransactionSendError {
    fn from(e: MagicBlockRpcClientError) -> Self {
        Self::MagicBlockRpcClient(Box::new(e))
    }
}

impl TransactionSendError {
    pub fn signature(&self) -> Option<Signature> {
        match self {
            Self::MagicBlockRpcClient(err) => err.signature(),
            _ => None,
        }
    }

    pub fn is_transient(&self) -> bool {
        match self {
            Self::Compile(_) | Self::Signer(_) => false,
            Self::MagicBlockRpcClient(err) => err.is_transient(),
        }
    }
}

#[derive(thiserror::Error, Debug)]
pub enum BufferExecutionError {
    #[error("AccountAlreadyInitializedError: {0}")]
    AccountAlreadyInitializedError(#[source] TransactionError, Option<Signature>),
    #[error("TransactionSendError: {0}")]
    TransactionSendError(#[from] TransactionSendError),
}

impl BufferExecutionError {
    pub fn signature(&self) -> Option<Signature> {
        match self {
            Self::AccountAlreadyInitializedError(_, signature) => *signature,
            Self::TransactionSendError(err) => err.signature(),
        }
    }

    pub fn is_transient(&self) -> bool {
        match self {
            // Leftover buffer from a prior attempt: the cleanup-and-retry in
            // `prepare_task` failed, a fresh attempt can heal
            Self::AccountAlreadyInitializedError(_, _) => true,
            Self::TransactionSendError(err) => err.is_transient(),
        }
    }
}

impl From<MagicBlockRpcClientError> for BufferExecutionError {
    fn from(value: MagicBlockRpcClientError) -> Self {
        Self::TransactionSendError(TransactionSendError::MagicBlockRpcClient(Box::new(value)))
    }
}

#[derive(thiserror::Error, Debug)]
pub enum InternalError {
    #[error("0 retries was requested")]
    ZeroRetriesRequested,
    #[error("Chunks PDA does not exist for writing. pda: {0}")]
    ChunksPDAMissing(Pubkey),
    #[error("BorshError: {0}")]
    Borsh(#[from] std::io::Error),
    #[error("TableManiaError: {0}")]
    TableMania(#[from] TableManiaError),
    #[error("MagicBlockRpcClientError: {0}")]
    MagicBlockRpcClient(Box<MagicBlockRpcClientError>),
    #[error("BufferExecutionError: {0}")]
    BufferExecution(#[from] BufferExecutionError),
}

impl InternalError {
    /// A from-scratch re-preparation recreates missing chunk PDAs, so those
    /// count as transient alongside RPC and table-sync failures.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::ZeroRetriesRequested | Self::Borsh(_) => false,
            Self::ChunksPDAMissing(_) => true,
            Self::TableMania(err) => err.is_transient(),
            Self::MagicBlockRpcClient(err) => err.is_transient(),
            Self::BufferExecution(err) => err.is_transient(),
        }
    }
}

impl From<MagicBlockRpcClientError> for InternalError {
    fn from(e: MagicBlockRpcClientError) -> Self {
        Self::MagicBlockRpcClient(Box::new(e))
    }
}

impl InternalError {
    pub fn signature(&self) -> Option<Signature> {
        match self {
            Self::MagicBlockRpcClient(err) => err.signature(),
            Self::BufferExecution(err) => err.signature(),
            _ => None,
        }
    }
}

#[derive(thiserror::Error, Debug)]
pub enum DeliveryPreparatorError {
    #[error("FailedToPrepareBufferAccounts: {0}")]
    FailedToPrepareBufferAccounts(#[source] InternalError),
    #[error("FailedToCreateALTError: {0}")]
    FailedToCreateALTError(#[source] InternalError),
}

impl DeliveryPreparatorError {
    pub fn signature(&self) -> Option<Signature> {
        match self {
            Self::FailedToCreateALTError(err) | Self::FailedToPrepareBufferAccounts(err) => {
                err.signature()
            }
        }
    }

    pub fn is_transient(&self) -> bool {
        match self {
            Self::FailedToCreateALTError(err) | Self::FailedToPrepareBufferAccounts(err) => {
                err.is_transient()
            }
        }
    }
}

pub(crate) type DeliveryPreparatorResult<T, E = DeliveryPreparatorError> = Result<T, E>;
