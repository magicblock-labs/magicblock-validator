pub(crate) mod cleanup;
pub(crate) mod client;
pub(crate) mod error;
pub(crate) mod intent;
pub(crate) mod progress;
pub(crate) mod transaction;
pub(crate) mod utils;

#[cfg(test)]
mod test_utils;

use std::sync::Arc;

use engine::Engine;
use mbv_core::{
    intent::BaseActionCallback,
    traits::{ActionError, ActionResult, CallbackScheduleError, RecordedCallbacks},
};
use metrics::metrics;
use nucleus::ledger::Block;
use program::outbox::{CallbackBatch, ExecutionStage, MAX_RECORDED_REPAIRS, OutboxChanges};
use progress::{ExecutionProgress, TransactionProgress};
use solana_keypair::Keypair;
use solana_signature::Signature;
use tokio::sync::{mpsc, watch};
use transaction::error::TransactionExecutionError;
use worker::ExecutorSlot;

use crate::{
    execution::{
        client::IntentExecutionClient,
        error::{IntentExecutorError, IntentExecutorResult},
        preparation::cleanup_resources::CleanupResources,
    },
    shared::{account_state::TaskInfoProvider, tasks::Task},
};

pub(crate) struct ExecutionContext {
    pub engine: Engine,
    pub intent_client: IntentExecutionClient,
    pub transaction_preparator: Arc<dyn preparation::TransactionPreparator>,
    pub task_info_provider: Arc<dyn TaskInfoProvider>,
    pub outbox_client: Arc<dyn crate::shared::outbox::OutboxClient>,
    pub actions_callback_executor: Arc<dyn mbv_core::traits::ActionsCallbackScheduler>,
    pub actions_timeout_slots: u64,
    pub current_slot: watch::Sender<u64>,
    pub maintenance: tokio_util::task::TaskTracker,
    pub cancel: tokio_util::sync::CancellationToken,
}

impl ExecutionContext {
    pub(crate) fn signer(&self) -> &Keypair {
        self.engine.signer()
    }

    pub(crate) async fn subscribe_slots(&self) -> engine::Result<mpsc::Receiver<Block>> {
        // Register and read the initial slot between block publications.
        let _barrier = self.engine.barrier().await?;
        let blocks = self.engine.blocks().subscribe().await;
        self.current_slot.send_replace(self.engine.blocks().current_slot());
        Ok(blocks)
    }

    pub(crate) async fn track_slots(
        &self,
        mut blocks: mpsc::Receiver<Block>,
    ) -> engine::Result<()> {
        loop {
            while let Some(block) = blocks.recv().await {
                self.current_slot.send_replace(block.slot.saturating_add(1));
            }
            blocks = self.subscribe_slots().await?;
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ExecutionOutput {
    pub confirmed_commit: Option<Signature>,
    /// Equals `confirmed_commit` when no follow-up transaction is sent.
    pub signature: Signature,
}

impl ExecutionOutput {
    pub(crate) fn progress(self) -> ExecutionProgress {
        ExecutionProgress {
            confirmed_commit: self.confirmed_commit,
            transaction: TransactionProgress::Confirmed(self.signature),
        }
    }
}

impl metrics::LabelValue for ExecutionOutput {
    fn value(&self) -> &str {
        // Keep existing dashboard labels while the internal stage types disappear.
        if self.confirmed_commit.is_some() {
            "two_stage_succeeded"
        } else {
            "single_stage_succeeded"
        }
    }
}

pub(crate) struct IntentExecutionResult {
    /// Final result of Intent Execution
    pub inner: IntentExecutorResult<ExecutionOutput>,
    pub progress: ExecutionProgress,
    pub callbacks_reported: bool,
}

impl IntentExecutionResult {
    pub(crate) fn is_retriable(&self, has_dedup_guard: bool) -> bool {
        let Err(err) = &self.inner else { return false };
        if matches!(err, IntentExecutorError::MissingStageActions(_)) {
            return false;
        }
        if self.progress.confirmed_commit.is_some() {
            return true;
        }
        if self.callbacks_reported || !self.progress.can_retry() || !err.is_transient() {
            return false;
        }
        has_dedup_guard || !matches!(err, IntentExecutorError::FailedExecution(_))
    }

    pub(crate) fn is_ok(&self) -> bool {
        self.inner.is_ok()
    }
}

#[derive(Default)]
pub(crate) struct IntentExecutionReport {
    pub progress: ExecutionProgress,
    callback_deadline: u64,
    /// Resource ownership from each preparation attempt, including failed attempts.
    cleanup: Vec<CleanupResources>,
    patched_errors: Vec<String>,
    callback_results: Vec<Result<Signature, CallbackScheduleError>>,
    pending_callbacks: Vec<RecordedCallbacks>,
    removed_actions: Vec<u64>,
    pending_errors: Vec<String>,
}

impl IntentExecutionReport {
    fn new(callback_deadline: u64) -> Self {
        Self {
            callback_deadline,
            ..Default::default()
        }
    }

    pub(crate) fn add_patched_error(&mut self, value: TransactionExecutionError) {
        let message = value.to_string();
        if self.patched_errors.len() + self.pending_errors.len() < MAX_RECORDED_REPAIRS
            && !self.patched_errors.contains(&message)
            && !self.pending_errors.contains(&message)
        {
            self.pending_errors.push(message);
        }
    }

    fn record_callbacks(
        &mut self,
        ctx: &ExecutionContext,
        callbacks: Vec<(u64, BaseActionCallback)>,
        base_signature: Option<Signature>,
        result: ActionResult,
    ) {
        if callbacks.is_empty() {
            return;
        }
        let (base_signature, result) = if *ctx.current_slot.borrow() >= self.callback_deadline {
            (None, Err(ActionError::TimeoutError))
        } else {
            (base_signature, result)
        };
        let (action_ids, callbacks) = callbacks.into_iter().unzip();
        let batch = CallbackBatch {
            action_ids,
            blockhash: ctx.engine.blockhash(),
            base_signature,
            error: result.err().map(|err| err.to_string()),
        };
        self.pending_callbacks.push(RecordedCallbacks { batch, callbacks });
    }

    pub(crate) async fn update_outbox(
        &mut self,
        intent_id: u64,
        ctx: &ExecutionContext,
        replacement: Option<(ExecutionStage, &[Task])>,
    ) -> IntentExecutorResult<()> {
        let mut changes = OutboxChanges {
            callbacks: self.pending_callbacks.iter().map(|record| record.batch.clone()).collect(),
            patched_errors: self.pending_errors.clone(),
            ..Default::default()
        };
        let stage = replacement.map(|(stage, tasks)| {
            changes.stage_actions = tasks.iter().filter_map(Task::action_id).collect();
            changes.removed_actions.clone_from(&self.removed_actions);
            (stage, transaction::utils::recovery_commit_nonces(tasks))
        });
        if stage.is_none() && changes.is_empty() {
            return Ok(());
        }
        let replacing = stage.is_some();
        ctx.outbox_client.update_outbox_intent(intent_id, stage, changes).await?;
        if replacing {
            self.removed_actions.clear();
        }
        let results = ctx
            .actions_callback_executor
            .submit(intent_id, &self.pending_callbacks, false)
            .await;
        self.callback_results.extend(results);
        self.pending_callbacks.clear();
        self.patched_errors.append(&mut self.pending_errors);
        Ok(())
    }
}

#[async_trait::async_trait]
pub(crate) trait IntentRunner: Send + Sync {
    async fn execute(
        self: Arc<Self>,
        intent: &program::outbox_intent_bundles::OutboxIntentBundle,
        slot: &mut ExecutorSlot,
    ) -> IntentExecutionResult;
    async fn reconcile_intent(
        &self,
        intent: &program::outbox_intent_bundles::OutboxIntentBundle,
    ) -> IntentExecutorResult<program::outbox_intent_bundles::OutboxIntentBundle> {
        Ok(intent.clone())
    }
}

#[async_trait::async_trait]
impl IntentRunner for ExecutionContext {
    async fn execute(
        self: Arc<Self>,
        intent: &program::outbox_intent_bundles::OutboxIntentBundle,
        slot: &mut ExecutorSlot,
    ) -> IntentExecutionResult {
        let (result, resources) = self
            .execute_recorded_intent(&intent.inner, intent.status(), &intent.recovery, slot)
            .await;
        let close_buffers = result.is_ok();
        let output = result.inner.as_ref().ok().copied();
        let ctx = self.clone();
        self.maintenance.spawn(async move {
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => {},
                _ = async {
                    let cleanup = async {
                        if let Err(err) = cleanup::clean(ctx.signer(), ctx.transaction_preparator.as_ref(), resources, close_buffers).await {
                            tracing::error!(error = ?err, "Failed to clean up intent resources");
                        }
                    };
                    let metrics = async { if let Some(output) = output { ctx.intent_client.intent_metrics(output).await } };
                    tokio::join!(cleanup, metrics);
                } => {},
            }
        });
        result
    }

    async fn reconcile_intent(
        &self,
        intent: &program::outbox_intent_bundles::OutboxIntentBundle,
    ) -> IntentExecutorResult<program::outbox_intent_bundles::OutboxIntentBundle> {
        self.outbox_client.fetch_outbox_intent(intent.intent_id).await?.ok_or_else(|| {
            crate::shared::outbox::outbox_client::InternalOutboxClientError::MissingIntent(
                intent.intent_id,
            )
            .into()
        })
    }
}

pub(crate) mod backlog;
pub(crate) mod preparation;
pub(crate) mod queue;
pub(crate) mod report;
pub(crate) mod scheduler;
pub(crate) mod stream;
pub(crate) mod task_builder;
pub(crate) mod worker;
pub(crate) use worker::IntentExecutor;
