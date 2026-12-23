use async_trait::async_trait;
use metrics::metrics;
use solana_keypair::Keypair;
use solana_message::VersionedMessage;
use solana_signer::Signer;

use crate::{
    execution::preparation::{
        delivery_preparator::{BufferExecutionError, DeliveryPreparatorResult},
        error::PreparatorResult,
    },
    shared::tasks::{task_strategist::TransactionStrategy, utils::TransactionUtils},
};

pub(crate) mod cleanup_resources;
pub(crate) mod delivery_preparator;
pub(crate) mod error;

use cleanup_resources::CleanupResources;
pub(crate) use delivery_preparator::Preparator;

#[async_trait]
pub(crate) trait TransactionPreparator: Send + Sync + 'static {
    /// Return [`VersionedMessage`] corresponding to [`TransactionStrategy`]
    /// Handles all preparation needed to execute the strategy's tasks.
    async fn prepare_for_strategy(
        &self,
        authority: &Keypair,
        transaction_strategy: &TransactionStrategy,
        cleanup: &mut CleanupResources,
    ) -> PreparatorResult<VersionedMessage>;

    /// Closes the buffers created by one preparation attempt.
    async fn cleanup_resources(
        &self,
        authority: &Keypair,
        resources: &CleanupResources,
    ) -> DeliveryPreparatorResult<(), BufferExecutionError>;
}

#[async_trait]
impl TransactionPreparator for Preparator {
    async fn prepare_for_strategy(
        &self,
        authority: &Keypair,
        tx_strategy: &TransactionStrategy,
        cleanup: &mut CleanupResources,
    ) -> PreparatorResult<VersionedMessage> {
        metrics::inc_committor_settlement_preparation_attempts();

        // Check that the transaction fits before creating buffers.
        let message = TransactionUtils::tasks_message(
            &authority.pubkey(),
            &tx_strategy.tasks,
            self.compute_budget_config.compute_unit_price,
            tx_strategy.uniqueness_nonce,
        )?;
        self.prepare_for_delivery(authority, tx_strategy, cleanup).await?;
        Ok(message)
    }

    async fn cleanup_resources(
        &self,
        authority: &Keypair,
        resources: &CleanupResources,
    ) -> DeliveryPreparatorResult<(), BufferExecutionError> {
        self.cleanup_buffers(authority, &resources.buffers, resources.uniqueness_nonce)
            .await
    }
}
