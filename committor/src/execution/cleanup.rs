use std::collections::HashSet;

use futures_util::future::join_all;
use solana_keypair::Keypair;
use solana_signer::Signer;

use crate::execution::preparation::{
    TransactionPreparator, cleanup_resources::CleanupResources,
    delivery_preparator::BufferExecutionError,
};

pub(super) async fn clean(
    authority: &Keypair,
    transaction_preparator: &dyn TransactionPreparator,
    mut resources: Vec<CleanupResources>,
    close_buffers: bool,
) -> Result<(), BufferExecutionError> {
    // Retries can prepare the same buffer generation again. Close it once, but release
    // every ALT reservation, even when separate attempts used identical keys.
    let mut buffers = HashSet::new();
    for resources in &mut resources {
        let mut retained = Vec::with_capacity(resources.buffers.len());
        for task in resources.buffers.drain(..) {
            if buffers.insert((task.buffer_pda(&authority.pubkey())?, task.commit_id)) {
                retained.push(task);
            }
        }
        resources.buffers = retained;
    }
    let cleanup_futs = resources.iter().map(|to_cleanup| {
        transaction_preparator.cleanup_resources(authority, to_cleanup, close_buffers)
    });

    join_all(cleanup_futs)
        .await
        .into_iter()
        .find_map(Result::err)
        .map_or(Ok(()), Err)
}
