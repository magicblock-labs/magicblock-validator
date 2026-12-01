use std::sync::Arc;

use engine::Engine;
use hydra_api::{ephemeral::ID as EPHEMERAL_PROGRAM_ID, instruction::ephemeral};
use keeper::error::KeeperError;
use magic_root_interface::MagicRootInstruction;
use nucleus::shutdown::{ShutdownHandle, ShutdownReason};
use program::args::{CancelTaskRequest, ScheduleTaskRequest, TaskRequest};
use solana_account::{AccountMode, ReadableAccount};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_signer::Signer;
use solana_transaction::Transaction;
use tokio::{
    select,
    sync::{Semaphore, mpsc},
};
use tracing::*;

use crate::{
    crank::{build_create_ix, crank_pubkey, interval_slots, is_valid_task_interval},
    errors::{TaskSchedulerError, TaskSchedulerResult},
};

/// Serves runtime schedule/cancel requests by sending hydra transactions.
/// The service is stateless: it derives each task's crank PDA deterministically
/// from `(authority, task_id)`, so cancel and reschedule need no persisted
/// lookup.
pub struct TaskSchedulerService {
    /// Receives service messages the engine publishes once a transaction
    /// commits; task requests arrive on this stream.
    service_messages: mpsc::UnboundedReceiver<Vec<u8>>,
    /// Schedule/cancel worker; one request runs at a time.
    processor: Arc<Processor>,
}

/// Schedule/cancel worker, shared with the active request.
struct Processor {
    legacy_crank_programs: Vec<Pubkey>,
    /// Reads account state and the latest blockhash/slot, and provides the
    /// validator identity that sponsors and signs crank transactions.
    engine: Engine,
    /// RPC client used to send transactions.
    /// Otherwise, accounts are not ensured.
    rpc_client: RpcClient,
    /// Slot interval of the validator, used to convert millisecond intervals
    /// into the slot-based cadence hydra expects.
    slot_interval: tokio::time::Duration,
}

impl TaskSchedulerService {
    /// Creates a new `TaskSchedulerService`.
    pub fn new(
        engine: Engine,
        self_rpc_url: String,
        slot_interval: tokio::time::Duration,
        legacy_crank_programs: Vec<Pubkey>,
    ) -> TaskSchedulerResult<Self> {
        Ok(Self {
            service_messages: engine.transactions().subscribe_service_messages()?,
            processor: Arc::new(Processor {
                engine,
                rpc_client: RpcClient::new(self_rpc_url),
                slot_interval,
                legacy_crank_programs,
            }),
        })
    }

    /// Runs the task scheduler and reports its terminal status.
    pub async fn run(mut self, mut shutdown: ShutdownHandle) {
        self.run_loop(&shutdown).await;
        let reason = if shutdown.requested() {
            ShutdownReason::Signalled
        } else {
            ShutdownReason::Unexpected
        };
        shutdown.terminate(reason);
    }

    /// Main loop: serves runtime schedule/cancel requests until cancelled.
    async fn run_loop(&mut self, shutdown: &ShutdownHandle) {
        let submissions = Arc::new(Semaphore::new(1));
        loop {
            // Reserve in receive order, before inspecting crank state or spawning work.
            let Ok(permit) = (select! {
                permit = Arc::clone(&submissions).acquire_owned() => permit,
                _ = shutdown.signalled() => break,
            }) else {
                break;
            };
            select! {
                message = self.service_messages.recv() => {
                    let encoded = match message {
                        Some(encoded) => encoded,
                        None => {
                            info!("Service message stream closed, stopping task scheduler");
                            break;
                        }
                    };
                    // The stream carries every service message, not only task
                    // requests; anything that is not a `TaskRequest` is ignored.
                    let Ok(request) =
                        wincode::deserialize::<TaskRequest>(&encoded)
                    else {
                        continue;
                    };
                    let processor = Arc::clone(&self.processor);
                    tokio::spawn(async move {
                        let _permit = permit;
                        processor.process(request).await;
                    });
                }
                _ = shutdown.signalled() => {
                    break;
                }
            }
        }

        info!("TaskSchedulerService shutdown!");
    }
}

impl Processor {
    /// Processes a [TaskRequest] from the transaction executor.
    async fn process(&self, request: TaskRequest) {
        let task_id = request.id();
        let result = match request {
            TaskRequest::Schedule(task) => self.schedule(task, None).await,
            TaskRequest::ScheduleFromProgram(caller, task) => {
                self.schedule(task, Some(caller)).await
            }
            TaskRequest::Cancel(task) => self.cancel(task).await,
        };
        if let Err(e) = result {
            error!("Failed to process task request {}: {}", task_id, e);
        }
    }

    /// Creates and funds a crank, atomically replacing it on reschedule.
    async fn schedule(
        &self,
        mut task: ScheduleTaskRequest,
        caller: Option<Pubkey>,
    ) -> TaskSchedulerResult<()> {
        if !is_valid_task_interval(task.execution_interval_millis) || task.iterations <= 0 {
            return Ok(());
        }
        let crank = crank_pubkey(&task.authority, task.id);
        let crank_exists = self.crank_exists(&crank);

        let start_slot = self.engine.blocks().current_slot();

        let interval_slots = interval_slots(task.execution_interval_millis, self.slot_interval);
        // `i64::MAX` iterations is how the magic API spells "run forever". Hydra
        // has its own sentinel for that — wire-level `0`, which `Create` stores
        // as `REMAINING_INFINITE` — and passing the raw count instead produces a
        // *finite* crank of ~9.2e18 executions.
        let iterations = if task.iterations == i64::MAX { 0 } else { task.iterations as u64 };

        let sponsor = self.engine.signer().pubkey();
        self.wrap_legacy_instructions(caller, &crank, &mut task.instructions)?;
        let create_ix = build_create_ix(
            &sponsor,
            &task.authority,
            task.id,
            crank,
            start_slot,
            interval_slots,
            iterations,
            &task.instructions,
        );

        let ixs = if crank_exists {
            let cancel_ix = ephemeral::cancel(sponsor, crank, sponsor);
            vec![cancel_ix, create_ix]
        } else {
            vec![create_ix]
        };

        self.submit(ixs).await?;
        debug!("Created hydra crank for task {}", task.id);
        Ok(())
    }

    fn wrap_legacy_instructions(
        &self,
        caller: Option<Pubkey>,
        crank: &Pubkey,
        instructions: &mut [Instruction],
    ) -> TaskSchedulerResult<()> {
        if let Some(program_id) = caller.filter(|id| self.legacy_crank_programs.contains(id)) {
            for ix in instructions.iter_mut().filter(|ix| ix.program_id == program_id) {
                program::legacy_crank::wrap_instruction(ix, crank, self.engine.signer())?;
            }
        }
        Ok(())
    }

    /// Cancels the crank and returns its remaining lamports to the validator.
    ///
    /// Cancelling a crank that is already gone is a successful no-op: a
    /// repeated `CancelTask` must not submit a hydra transaction that is bound
    /// to fail its owner check.
    async fn cancel(&self, request: CancelTaskRequest) -> TaskSchedulerResult<()> {
        let crank = crank_pubkey(&request.authority, request.task_id);
        if self.crank_is_gone(&crank)? {
            debug!("Hydra crank for task {} is already closed", request.task_id);
            return Ok(());
        }
        let sponsor = self.engine.signer().pubkey();
        let cancel_ix = ephemeral::cancel(sponsor, crank, sponsor);
        self.submit(vec![cancel_ix]).await?;
        debug!("Cancelled hydra crank for task {}", request.task_id);
        Ok(())
    }

    /// Returns whether `crank` is known to be gone: absent or `Missing`.
    /// A live account owned by anything other than hydra, or a failed lookup,
    /// is an error rather than a reason to skip the cancel.
    fn crank_is_gone(&self, crank: &Pubkey) -> TaskSchedulerResult<bool> {
        let image = self
            .engine
            .accounts()
            .loader()
            .read(crank, |account| (account.mode(), *account.owner()))
            .map_err(KeeperError::from)?;
        match image {
            None | Some((AccountMode::Missing, _)) => Ok(true),
            Some((_, owner)) if owner == EPHEMERAL_PROGRAM_ID => Ok(false),
            Some((_, owner)) => {
                Err(TaskSchedulerError::UnexpectedCrankOwner { crank: *crank, owner })
            }
        }
    }

    /// Returns whether a hydra-owned crank account currently exists at `crank`.
    fn crank_exists(&self, crank: &Pubkey) -> bool {
        self.engine
            .accounts()
            .loader()
            .read(crank, |account| *account.owner() == EPHEMERAL_PROGRAM_ID)
            .ok()
            .flatten()
            .unwrap_or(false)
    }

    /// Signs `instructions` with the validator identity — the crank sponsor —
    /// and submits them. Self-RPC with preflight enabled waits for execution,
    /// so the next request observes this request's committed crank state.
    async fn submit(&self, mut instructions: Vec<Instruction>) -> TaskSchedulerResult<()> {
        let validator = self.engine.signer();
        instructions.push(MagicRootInstruction::Nonce(rand::random()).compose(validator.pubkey())?);
        let transaction = Transaction::new_signed_with_payer(
            &instructions,
            Some(&validator.pubkey()),
            &[validator],
            self.engine.blockhash(),
        );
        self.rpc_client.send_transaction(&transaction).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use engine::testkit::TestEngine;
    use nucleus::shutdown::{Service, ShutdownManager};
    use solana_account::AccountBuilder;

    use super::*;

    /// Builds a processor whose RPC endpoint refuses connections, so any
    /// attempted submission fails and is observable as an error.
    fn unreachable_processor(engine: &TestEngine) -> Processor {
        Processor {
            legacy_crank_programs: Vec::new(),
            engine: (*engine).clone(),
            rpc_client: RpcClient::new("http://127.0.0.1:1".into()),
            slot_interval: tokio::time::Duration::from_millis(50),
        }
    }

    #[tokio::test]
    async fn legacy_context_requires_an_enabled_self_scheduling_program() {
        let engine = TestEngine::new().await;
        let mut processor = unreachable_processor(&engine);
        let crank = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let other = Pubkey::new_unique();
        let batch = [
            Instruction::new_with_bytes(program, &[42], vec![]),
            Instruction::new_with_bytes(other, &[17], vec![]),
        ];
        let mut instructions = batch.clone();
        processor
            .wrap_legacy_instructions(Some(program), &crank, &mut instructions)
            .unwrap();
        assert_eq!(instructions, batch);
        processor.legacy_crank_programs.push(program);
        for caller in [None, Some(other)] {
            processor.wrap_legacy_instructions(caller, &crank, &mut instructions).unwrap();
            assert_eq!(instructions, batch);
        }
        processor
            .wrap_legacy_instructions(Some(program), &crank, &mut instructions)
            .unwrap();
        assert_eq!(instructions[0].program_id, program::CRANK_PROGRAM_ID);
        assert_eq!(
            instructions[0].accounts,
            [solana_instruction::AccountMeta::new_readonly(program, false)]
        );
        assert_eq!(instructions[1], batch[1]);
        engine.close().await;
    }

    /// Writes an account with `owner` at `pubkey` through MagicRoot.
    async fn create_account(engine: &TestEngine, pubkey: Pubkey, owner: Pubkey) {
        let account = AccountBuilder::default()
            .lamports(1_000_000)
            .data(vec![0; 8])
            .owner(owner)
            .mode(AccountMode::Magic)
            .build();
        let create = MagicRootInstruction::compose_account(pubkey, account).unwrap();
        engine.execute(create.as_slice()).await.unwrap();
    }

    fn cancel_request(authority: Pubkey, task_id: i64) -> CancelTaskRequest {
        CancelTaskRequest { authority, task_id }
    }

    /// A repeated cancel for a crank that hydra already closed must not submit
    /// another transaction: the unreachable RPC would turn any submit into an
    /// error.
    #[tokio::test]
    async fn cancel_of_absent_or_closed_crank_is_a_noop() {
        let engine = TestEngine::new().await;
        let processor = unreachable_processor(&engine);
        let authority = Pubkey::new_unique();

        // Never created.
        processor.cancel(cancel_request(authority, 1)).await.unwrap();

        // Created, then closed: the address is left as a tombstone/placeholder.
        let crank = crank_pubkey(&authority, 2);
        create_account(&engine, crank, EPHEMERAL_PROGRAM_ID).await;
        assert!(!processor.crank_is_gone(&crank).unwrap());
        let delete = MagicRootInstruction::Delete.compose(crank).unwrap();
        engine.execute(&[delete]).await.unwrap();
        assert!(processor.crank_is_gone(&crank).unwrap());
        processor.cancel(cancel_request(authority, 2)).await.unwrap();

        engine.close().await;
    }

    /// A live hydra crank is still cancelled through a submitted transaction.
    #[tokio::test]
    async fn cancel_of_live_crank_submits() {
        let engine = TestEngine::new().await;
        let processor = unreachable_processor(&engine);
        let authority = Pubkey::new_unique();
        create_account(&engine, crank_pubkey(&authority, 3), EPHEMERAL_PROGRAM_ID).await;

        let error = processor.cancel(cancel_request(authority, 3)).await.unwrap_err();
        assert!(matches!(error, TaskSchedulerError::RpcClient(_)), "{error}");

        engine.close().await;
    }

    /// An existing account with an unexpected owner surfaces an error instead
    /// of being treated as an already-closed crank.
    #[tokio::test]
    async fn cancel_of_foreign_owned_account_errors() {
        let engine = TestEngine::new().await;
        let processor = unreachable_processor(&engine);
        let authority = Pubkey::new_unique();
        let crank = crank_pubkey(&authority, 4);
        let owner = Pubkey::new_unique();
        create_account(&engine, crank, owner).await;

        let error = processor.cancel(cancel_request(authority, 4)).await.unwrap_err();
        assert!(
            matches!(
                error,
                TaskSchedulerError::UnexpectedCrankOwner { crank: c, owner: o } if c == crank && o == owner
            ),
            "{error}"
        );

        engine.close().await;
    }

    /// Builds a service wired to a real test engine and returns it alongside
    /// the engine, which the caller must keep alive.
    async fn test_service() -> (TestEngine, TaskSchedulerService) {
        let engine = TestEngine::new().await;
        let service = TaskSchedulerService::new(
            engine.clone(),
            "http://localhost:8899".into(),
            tokio::time::Duration::from_secs(1),
            Vec::new(),
        )
        .unwrap();
        (engine, service)
    }

    #[tokio::test]
    async fn test_service_shuts_down_on_cancel() {
        mbv_core::logger::init_for_tests();

        let (_engine, service) = test_service().await;
        let mut shutdown = ShutdownManager::default();
        let handle = tokio::spawn(service.run(shutdown.handle(Service::TaskScheduler)));

        let _ = shutdown.terminate().await;
        tokio::time::timeout(tokio::time::Duration::from_secs(2), handle)
            .await
            .expect("service should shut down promptly")
            .expect("task should not panic");
    }
}
