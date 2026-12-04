use std::{
    cmp::Ordering,
    collections::{BinaryHeap, VecDeque},
    num::NonZeroUsize,
};

use accountsdb::AccountsDBError;
use engine::Engine;
use mbv_core::intent::outbox::{OUTBOX_INTENT_DISCRIMINATOR, outbox_intent_pda_with_bump};
use program::outbox_intent_bundles::OutboxIntentBundle;
use solana_account::{AccountMode, AccountSharedData, ReadableAccount};
use tracing::warn;

pub(crate) struct InternalOutboxIntentBundlesReader {
    /// Capacity of the buffer
    capacity: NonZeroUsize,
    /// Sorted ascending by intent id, drained from front on read()
    buffer: VecDeque<OutboxIntentBundle>,
    /// Max id returned so far; refill skips ids <= this
    last_consumed_id: Option<u64>,
    /// Engine handle we read outbox intents from
    engine: Engine,
}

impl InternalOutboxIntentBundlesReader {
    pub(crate) fn new(engine: Engine, capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            buffer: VecDeque::new(),
            last_consumed_id: None,
            engine,
        }
    }

    // Refills buffer with OutboxIntents up to capacity
    fn refill(&mut self) -> Result<(), AccountsDBError> {
        #[repr(transparent)]
        struct OrderedIntent {
            inner: OutboxIntentBundle,
        }
        impl Eq for OrderedIntent {}
        impl PartialEq for OrderedIntent {
            fn eq(&self, other: &Self) -> bool {
                self.inner.intent_id.eq(&other.inner.intent_id)
            }
        }
        impl PartialOrd for OrderedIntent {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for OrderedIntent {
            fn cmp(&self, other: &Self) -> Ordering {
                self.inner.intent_id.cmp(&other.inner.intent_id)
            }
        }

        let accounts = self.engine.accounts();
        let outbox_candidates_iter =
            accounts.program(&program::OUTBOX_INTENT_PROGRAM_ID, |_, account| {
                Self::outbox_accounts_filter(account)
                    .then(|| OutboxIntentBundle::try_from_bytes(account.data()))
            })?;

        // Create iterator that yields valid, unconsumed intents
        let outbox_iter = outbox_candidates_iter
            // Filter out failed deserializations + warn
            .filter_map(|(pubkey, account_result)| match account_result? {
                Ok(value) if outbox_intent_pda_with_bump(value.intent_id) == (pubkey, value.bump()) => Some(value),
                Ok(_) => { warn!(%pubkey, "Invalid outbox intent PDA"); None }
                Err(err) => {
                    warn!(error = ?err, "Account with OutboxIntentBundle failed to deserialize, pubkey; {}", pubkey);
                    None
                }
            })
            // Filter out already consumed intents
            .filter(|outbox_intent| if let Some(last_consumed_id) = self.last_consumed_id {
                outbox_intent.intent_id > last_consumed_id
            } else {
                true
            });

        // Retain only `capacity` of smallest id's intents
        let capacity = self.capacity.get();
        let mut heap: BinaryHeap<OrderedIntent> = BinaryHeap::with_capacity(capacity);
        for outbox_intent_bundle in outbox_iter {
            heap.push(OrderedIntent { inner: outbox_intent_bundle });
            if heap.len() > capacity {
                heap.pop();
            }
        }

        // SAFETY: OrderedIntent is #[repr(transparent)] over OutboxIntentBundle —
        // identical memory layout, zero-copy cast
        let mut items: Vec<OutboxIntentBundle> = unsafe {
            let mut v = std::mem::ManuallyDrop::new(heap.into_vec());
            Vec::from_raw_parts(
                v.as_mut_ptr() as *mut OutboxIntentBundle,
                v.len(),
                v.capacity(),
            )
        };
        items.sort_unstable_by_key(|b| b.intent_id);
        self.last_consumed_id = items.last().map(|b| b.intent_id).or(self.last_consumed_id);
        self.buffer.extend(items);
        Ok(())
    }

    /// Filter for OutboxIntentBundle accounts, those start with OUTBOX_INTENT_DISCRIMINATOR
    fn outbox_accounts_filter(account: &AccountSharedData) -> bool {
        account.is(AccountMode::Magic) && account.data().starts_with(&OUTBOX_INTENT_DISCRIMINATOR)
    }
}

impl InternalOutboxIntentBundlesReader {
    /// Returns up to `n` outbox intents sorted ascending by `ScheduledIntentBundle::intent_id`.
    /// If `Vec::len() < n`, no more intents are available.
    ///
    /// When the internal buffer runs low, triggers a full program-owned-accounts
    /// scan to refill — O(N log C) where N is open intent count and C is capacity.
    /// Callers recommended to drive each read batch to completion and close the accounts
    /// before reading again; closed accounts are removed from the DB and won't
    /// be scanned on the next refill.
    pub(crate) async fn read(
        &mut self,
        n: usize,
    ) -> Result<Vec<OutboxIntentBundle>, OutboxIntentBundlesReaderError> {
        if n == 0 {
            return Ok(vec![]);
        }
        let capacity = self.capacity.get();
        if n > capacity {
            return Err(OutboxIntentBundlesReaderError::ReadExceedsCapacity(
                n, capacity,
            ));
        }

        // Refill if buffer runs low
        if self.buffer.len() < n {
            self.refill()?;
        }

        // Take available amount
        let take = n.min(self.buffer.len());
        Ok(self.buffer.drain(..take).collect())
    }
}

pub(crate) fn fetch_outbox_intent(
    engine: &Engine,
    intent_id: u64,
) -> Result<Option<OutboxIntentBundle>, OutboxIntentBundlesReaderError> {
    let (pda, bump) = outbox_intent_pda_with_bump(intent_id);
    engine
        .accounts()
        .loader()
        .read(&pda, |account| {
            if !account.is(AccountMode::Magic)
                || account.owner() != &program::OUTBOX_INTENT_PROGRAM_ID
            {
                return Err(wincode::ReadError::Custom("invalid outbox account"));
            }
            let bundle = OutboxIntentBundle::try_from_bytes(account.data())?;
            if bundle.intent_id != intent_id || bundle.bump() != bump {
                return Err(wincode::ReadError::Custom("invalid outbox intent"));
            }
            Ok(bundle)
        })?
        .transpose()
        .map_err(Into::into)
}

#[derive(thiserror::Error, Debug)]
pub enum OutboxIntentBundlesReaderError {
    #[error("Requested read exceeded capacity, n: {0}, capacity: {1}")]
    ReadExceedsCapacity(usize, usize),
    #[error("AccountsDbError: {0}")]
    AccountsDb(#[from] AccountsDBError),
    #[error("WincodeError: {0}")]
    Wincode(#[from] wincode::ReadError),
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use engine::testkit::TestEngine;
    use mbv_core::intent::outbox::{outbox_intent_pda, outbox_intent_pda_with_bump};
    use program::{
        magic_scheduled_base_intent::{MagicIntentBundle, ScheduledIntentBundle},
        outbox_intent_bundles::OutboxIntentBundle,
    };
    use solana_account::{AccountBuilder, AccountMode};
    use solana_hash::Hash;
    use solana_pubkey::Pubkey;

    use super::InternalOutboxIntentBundlesReader;

    fn make_bundle(id: u64) -> OutboxIntentBundle {
        let inner = ScheduledIntentBundle {
            intent_id: id,
            slot: 0,
            blockhash: Hash::default(),
            payer: Pubkey::default(),
            intent_bundle: MagicIntentBundle::default(),
        };
        let bump = outbox_intent_pda_with_bump(id).1;
        OutboxIntentBundle::accepted(inner, bump)
    }

    async fn insert_bundle(te: &TestEngine, bundle: &OutboxIntentBundle) {
        let bytes = bundle.try_to_bytes().expect("serialize");
        let pubkey = outbox_intent_pda(bundle.inner.intent_id);
        let account = AccountBuilder::default()
            .lamports(0)
            .data(bytes)
            .owner(program::OUTBOX_INTENT_PROGRAM_ID)
            .mode(AccountMode::Magic);
        te.account(pubkey)
            .await
            .expect("open account accessor")
            .materialize(account, None)
            .await
            .expect("insert outbox account");
    }

    #[tokio::test]
    async fn read_returns_ascending_order() {
        let te = TestEngine::new().await;
        insert_bundle(&te, &make_bundle(9)).await;
        insert_bundle(&te, &make_bundle(1)).await;
        insert_bundle(&te, &make_bundle(4)).await;

        let mut reader =
            InternalOutboxIntentBundlesReader::new((*te).clone(), NonZeroUsize::new(10).unwrap());
        let result = reader.read(3).await.unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].inner.intent_id, 1);
        assert_eq!(result[1].inner.intent_id, 4);
        assert_eq!(result[2].inner.intent_id, 9);

        te.close().await;
    }

    #[tokio::test]
    async fn read_fewer_than_n_when_db_has_less() {
        let te = TestEngine::new().await;
        insert_bundle(&te, &make_bundle(3)).await;

        let mut reader =
            InternalOutboxIntentBundlesReader::new((*te).clone(), NonZeroUsize::new(10).unwrap());
        let result = reader.read(5).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].inner.intent_id, 3);

        te.close().await;
    }

    #[tokio::test]
    async fn read_respects_capacity_smallest() {
        let te = TestEngine::new().await;
        for id in [10, 5, 1, 8, 3] {
            insert_bundle(&te, &make_bundle(id)).await;
        }

        let mut reader =
            InternalOutboxIntentBundlesReader::new((*te).clone(), NonZeroUsize::new(3).unwrap());
        let result = reader.read(3).await.unwrap();
        assert_eq!(
            result.iter().map(|b| b.inner.intent_id).collect::<Vec<_>>(),
            vec![1, 3, 5]
        );

        te.close().await;
    }

    #[tokio::test]
    async fn read_exceeds_capacity_errors() {
        let te = TestEngine::new().await;
        let mut reader =
            InternalOutboxIntentBundlesReader::new((*te).clone(), NonZeroUsize::new(3).unwrap());
        assert!(reader.read(4).await.is_err());

        te.close().await;
    }

    #[tokio::test]
    async fn sequential_reads_dont_repeat() {
        let te = TestEngine::new().await;
        for id in 1..=6 {
            insert_bundle(&te, &make_bundle(id)).await;
        }

        let mut reader =
            InternalOutboxIntentBundlesReader::new((*te).clone(), NonZeroUsize::new(5).unwrap());
        let first = reader.read(3).await.unwrap();
        let second = reader.read(3).await.unwrap();

        let first_ids: Vec<_> = first.iter().map(|b| b.inner.intent_id).collect();
        let second_ids: Vec<_> = second.iter().map(|b| b.inner.intent_id).collect();
        assert_eq!(first_ids, vec![1, 2, 3]);
        assert_eq!(second_ids, vec![4, 5, 6]);

        te.close().await;
    }
}
