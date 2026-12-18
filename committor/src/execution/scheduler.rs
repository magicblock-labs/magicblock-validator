use std::collections::{HashMap, VecDeque, hash_map::Entry};

use program::outbox_intent_bundles::OutboxIntentBundle;
use solana_pubkey::Pubkey;
use thiserror::Error;
use tracing::error;

type IntentID = u64;
struct IntentMeta {
    num_keys: usize,
    intent: OutboxIntentBundle,
}

/// A scheduler that ensures mutually exclusive access to pubkeys across intents
///
/// # Data Structures
///
/// 1. `blocked_keys`: Maintains FIFO queues of intents waiting for each pubkey
///    - Key: Pubkey
///    - Value: Queue of IntentIDs in arrival order
///
/// 2. `blocked_intents`: Stores metadata for all blocked intents
///    - Key: IntentID
///    - Value: Intent metadata including original intent
///
/// # Scheduling Logic
///
/// 1. On intent arrival:
///     - Check if any required pubkey exists in `blocked_keys`
///     - If conflicted: Add intent to all relevant pubkey queues
///     - Else: Start executing immediately
///
/// 2. On intent completion:
///     - Pop 1st el-t from corresponding to Intent `blocked_keys` queues,
///       Note: `blocked_keys[msg.keys]` == msg.intent_id
///     - This moves forward other intents that were blocked by this one.
///
/// 3. On popping next intent to be executed:
///     - Find the first intent in `blocked_intents` which
///       has all of its pubkeys unblocked,
///       i.e they are first at corresponding queues
///
/// Retries keep the intent at the front of each queue. Once the worker finishes,
/// either outcome releases only that intent.
///
/// Some examples/edge cases:
/// (1) Assume `t1`:
/// executing: `[a1, a2, a3] [b1, b2, b3]` - 1
/// blocked:   `[a1,         b1]` - 2
/// arriving:  `[a1,     a3]` - 3
///
/// `t2`:
/// executing: `[b1, b2, b3]`
/// blocked:   `[a1,         b1]`
/// `[a1, a3]` - CAN't be executed, since `[a1, b1]` needs to be sent first, it has earlier state.
///
/// (2) Assume:
/// executing:         `[a1, a2, a3]`
/// blocked:      `[c1, a1]`
/// arriving: `[c2, c1]`
/// `[c2, c1]` - Even there's no overlaps with executing
/// we can't proceed since blocked intent has [c1] that has to be executed first
/// For tests on those edge-cases refer to complex_blocking_test module
pub(crate) struct IntentScheduler {
    blocked_keys: HashMap<Pubkey, VecDeque<IntentID>>,
    blocked_intents: HashMap<IntentID, IntentMeta>,
}

impl IntentScheduler {
    pub(crate) fn new() -> Self {
        Self {
            blocked_keys: HashMap::new(),
            blocked_intents: HashMap::new(),
        }
    }

    /// Returns [`ScheduledIntentBundle`] if intent can be executed,
    /// otherwise consumes it and enqueues
    pub(crate) fn schedule(
        &mut self,
        intent_bundle: OutboxIntentBundle,
    ) -> Option<OutboxIntentBundle> {
        let intent_id = intent_bundle.intent_id;
        let pubkeys = intent_bundle.get_all_committed_pubkeys();
        if pubkeys.is_empty() {
            return Some(intent_bundle);
        };

        // Check that id is not duplicated
        if self.is_duplicate(intent_id) {
            // This is critical error as we shouldn't schedule duplicate Intents!
            // this requires investigation
            error!(
                intent_id,
                "CRITICAL! Attempt to schedule already scheduled intent"
            );
            return None;
        }

        // Check if there are any conflicting keys
        let is_conflicting = pubkeys.iter().any(|pubkey| self.blocked_keys.contains_key(pubkey));
        // In any case block the corresponding accounts
        pubkeys
            .iter()
            .for_each(|pubkey| self.blocked_keys.entry(*pubkey).or_default().push_back(intent_id));

        if is_conflicting {
            // Enqueue incoming intent
            self.blocked_intents.insert(
                intent_id,
                IntentMeta {
                    num_keys: pubkeys.len(),
                    intent: intent_bundle,
                },
            );
            None
        } else {
            Some(intent_bundle)
        }
    }

    /// Returns if same IntentId is scheduled
    /// To check duplicate scheduling its enough to check:
    /// 1. currently blocked
    /// 2. currently executing
    ///
    /// NOTE: under assumption that outer system doesn't schedule duplcates
    /// this can be ommitted to reduce execution time
    fn is_duplicate(&self, intent_id: IntentID) -> bool {
        if self.blocked_intents.contains_key(&intent_id) {
            true
        } else {
            self.blocked_keys.iter().any(|(_, queue)| {
                if let Some(executing_id) = queue.front() {
                    &intent_id == executing_id
                } else {
                    false
                }
            })
        }
    }

    fn validate_executing(
        &self,
        intent_id: IntentID,
        pubkeys: &[Pubkey],
    ) -> IntentSchedulerResult<()> {
        if self.blocked_intents.contains_key(&intent_id) {
            return Err(IntentSchedulerError::CompletingBlockedIntent);
        }

        // All front of queues contain current intent id
        let mut all_front = true;
        // Some of front queues contain intent id
        let mut some_front = false;
        for pubkey in pubkeys {
            if let Some(front) = self.blocked_keys.get(pubkey).and_then(|queue| queue.front()) {
                if front != &intent_id {
                    // This intent isn't executing
                    all_front = false;
                } else {
                    some_front = true;
                }
            } else {
                // This intent isn't executing since queue for it doesn't exist
                all_front = false;
            }
        }

        // Intent is indeed executing - can complete it
        if all_front {
            Ok(())
        } else if some_front {
            // Only some part of pubkeys is executing - corrupted intent
            Err(IntentSchedulerError::CorruptedIntent)
        } else {
            // Intent was never scheduled before
            Err(IntentSchedulerError::NonScheduledMessage)
        }?;

        // The last check for corrupted intent
        // Say some keys got account got deleted from intent:
        // We will have all_front = true since number of keys is less than was initially
        let found_in_front = self
            .blocked_keys
            .iter()
            .filter(|(_, queue)| queue.front() == Some(&intent_id))
            .count();
        if found_in_front != pubkeys.len() {
            Err(IntentSchedulerError::CorruptedIntent)
        } else {
            Ok(())
        }
    }

    /// Completes Intent, cleaning up data after itself and allowing Intents to move forward
    /// NOTE: This doesn't unblock intent, hence Self::intents_blocked will return old value.
    /// NOTE: this shall be called on executing intents to finalize their execution.
    pub(crate) fn complete(
        &mut self,
        intent_bundle: &OutboxIntentBundle,
    ) -> IntentSchedulerResult<()> {
        // Release data for completed intent
        let intent_id = intent_bundle.intent_id;
        let pubkeys = intent_bundle.get_all_committed_pubkeys();
        if pubkeys.is_empty() {
            // This means BaseAction, it doesn't have to be scheduled
            return Ok(());
        };

        // Validate that requested intent is executing indeed
        self.validate_executing(intent_id, &pubkeys)?;

        // After all the checks we may safely complete
        for pubkey in &pubkeys {
            let Entry::Occupied(mut occupied) = self.blocked_keys.entry(*pubkey) else {
                return Err(IntentSchedulerError::CorruptedIntent);
            };

            let blocked_intents: &mut VecDeque<IntentID> = occupied.get_mut();
            blocked_intents.pop_front();
            if blocked_intents.is_empty() {
                occupied.remove();
            }
        }

        Ok(())
    }

    // Returns [`ScheduledBaseIntent`] that can be executed
    pub(crate) fn pop_next_scheduled_intent(&mut self) -> Option<OutboxIntentBundle> {
        // TODO(edwin): optimize. Create counter im IntentMeta & update
        let mut execute_candidates: HashMap<IntentID, usize> = HashMap::new();
        for queue in self.blocked_keys.values() {
            if let Some(intent_id) = queue.front() {
                *execute_candidates.entry(*intent_id).or_default() += 1;
            }
        }

        // NOTE:
        // Not all self.blocked_intents would be in execute_candidates
        // t1:
        // 1: [a, b]
        // 2: [a, b]
        // 3: [b]
        // t2:
        // 1: [a, b] - completed
        // 2: [a, b]
        // 3: [b]
        // now 3 is in blocked intents but not in execute candidate
        // NOTE:
        // Other way around is also true, since execute_candidates also include
        // currently executing intents

        // Find and process the first eligible intent
        execute_candidates.into_iter().find_map(|(id, ready_keys)| {
            match self.blocked_intents.entry(id) {
                Entry::Occupied(entry) => {
                    if entry.get().num_keys == ready_keys {
                        Some(entry.remove().intent)
                    } else {
                        None
                    }
                }
                _ => None,
            }
        })
    }

    /// Returns number of blocked intents
    /// Note: this doesn't include "executing" intents
    pub(crate) fn intents_blocked(&self) -> usize {
        self.blocked_intents.len()
    }
}

#[derive(Error, Debug)]
pub enum IntentSchedulerError {
    #[error("Attempt to complete non-scheduled message")]
    NonScheduledMessage,
    #[error("Attempt to complete corrupted intent")]
    CorruptedIntent,
    #[error("Attempt to complete blocked message")]
    CompletingBlockedIntent,
}

pub(crate) type IntentSchedulerResult<T, E = IntentSchedulerError> = Result<T, E>;

#[cfg(test)]
pub(crate) fn create_test_intent_bundle(
    id: u64,
    commit_pubkeys: &[Pubkey],
    commit_and_undelegate_pubkeys: &[Pubkey],
) -> OutboxIntentBundle {
    use mbv_core::intent::{
        CommitAndUndelegate, CommitType, MagicIntentBundle, UndelegateType,
        outbox::outbox_intent_pda_with_bump, types::CommittedAccount,
    };
    use program::magic_scheduled_base_intent::ScheduledIntentBundle;
    use solana_account::Account;
    use solana_hash::Hash;

    let to_accounts = |keys: &[Pubkey]| -> Vec<CommittedAccount> {
        keys.iter()
            .copied()
            .map(|pubkey| CommittedAccount {
                commit_id: 1,
                pubkey,
                account: Account::default(),
                remote_slot: Default::default(),
            })
            .collect()
    };

    let mut intent = ScheduledIntentBundle {
        intent_id: id,
        slot: 0,
        blockhash: Hash::default(),
        payer: Pubkey::default(),
        intent_bundle: MagicIntentBundle::default(),
    };

    if !commit_pubkeys.is_empty() {
        intent.intent_bundle.commit = Some(CommitType::Standalone(to_accounts(commit_pubkeys)));
    }

    if !commit_and_undelegate_pubkeys.is_empty() {
        intent.intent_bundle.commit_and_undelegate = Some(CommitAndUndelegate {
            commit_action: CommitType::Standalone(to_accounts(commit_and_undelegate_pubkeys)),
            undelegate_action: UndelegateType::Standalone,
        });
    }

    let bump = outbox_intent_pda_with_bump(id).1;
    OutboxIntentBundle::accepted(intent, bump)
}

#[cfg(test)]
mod tests {
    use mbv_core::intent::{MagicIntentBundle, types::CommittedAccount};
    use solana_account::Account;
    use solana_pubkey::pubkey;

    use super::*;
    use crate::test_utils;

    fn setup() {
        test_utils::init_test_logger();
    }

    #[test]
    fn test_empty_scheduler() {
        setup();
        let mut scheduler = IntentScheduler::new();
        assert_eq!(scheduler.intents_blocked(), 0);
        assert!(scheduler.pop_next_scheduled_intent().is_none());
    }

    /// Ensure intents with non-conflicting set of keys can run in parallel
    #[test]
    fn test_non_conflicting_intents() {
        setup();
        let mut scheduler = IntentScheduler::new();
        let msg1 = create_test_intent_bundle(
            1,
            &[pubkey!("1111111111111111111111111111111111111111111")],
            &[],
        );
        let msg2 = create_test_intent_bundle(
            2,
            &[pubkey!("22222222222222222222222222222222222222222222")],
            &[],
        );

        // First intent should execute immediately
        assert!(scheduler.schedule(msg1.clone()).is_some());
        // Second intent should also execute immediately
        assert!(scheduler.schedule(msg2.clone()).is_some());
        // No intents are blocked
        assert_eq!(scheduler.intents_blocked(), 0);
    }

    /// Ensure intents conflicting intents get blocked
    #[test]
    fn test_conflicting_intents() {
        setup();
        const NUM_INTENTS: u64 = 10;

        let mut scheduler = IntentScheduler::new();
        let pubkey = pubkey!("1111111111111111111111111111111111111111111");
        let msg1 = create_test_intent_bundle(1, &[pubkey], &[]);

        // First message executes immediately
        assert!(scheduler.schedule(msg1).is_some());
        for id in 2..=NUM_INTENTS {
            let msg = create_test_intent_bundle(id, &[pubkey], &[]);
            // intent gets blocked
            assert!(scheduler.schedule(msg).is_none());
        }

        // 1 intent executing, NUM_INTENTS - 1 are blocked
        assert_eq!(scheduler.intents_blocked() as u64, NUM_INTENTS - 1);
    }

    #[test]
    fn test_completion_unblocks_intents() {
        setup();
        let mut scheduler = IntentScheduler::new();
        let pubkey = pubkey!("1111111111111111111111111111111111111111111");
        let msg1 = create_test_intent_bundle(1, &[pubkey], &[]);
        let msg2 = create_test_intent_bundle(2, &[pubkey], &[]);

        // First intent executes immediately
        let executed = scheduler.schedule(msg1.clone()).unwrap();
        // Second intent gets blocked
        assert!(scheduler.schedule(msg2.clone()).is_none());
        assert_eq!(scheduler.intents_blocked(), 1);

        // Complete first intent
        assert!(scheduler.complete(&executed).is_ok());

        let next = scheduler.pop_next_scheduled_intent().unwrap();
        assert_eq!(next, msg2);
        assert_eq!(scheduler.intents_blocked(), 0);
    }

    #[test]
    fn test_multiple_blocked_intents() {
        setup();
        let mut scheduler = IntentScheduler::new();
        let pubkey = pubkey!("1111111111111111111111111111111111111111111");
        let msg1 = create_test_intent_bundle(1, &[pubkey], &[]);
        let msg2 = create_test_intent_bundle(2, &[pubkey], &[]);
        let msg3 = create_test_intent_bundle(3, &[pubkey], &[]);

        // First intent executes immediately
        let executed = scheduler.schedule(msg1.clone()).unwrap();
        // Others get blocked
        assert!(scheduler.schedule(msg2.clone()).is_none());
        assert!(scheduler.schedule(msg3.clone()).is_none());
        assert_eq!(scheduler.intents_blocked(), 2);

        // Complete first intent
        assert!(scheduler.complete(&executed).is_ok());

        // Second intent should now be available
        let expected_msg2 = scheduler.pop_next_scheduled_intent().unwrap();
        assert_eq!(expected_msg2, msg2);
        assert_eq!(scheduler.intents_blocked(), 1);

        // Complete second intent
        assert!(scheduler.complete(&expected_msg2).is_ok());

        // Third intent should now be available
        let expected_msg3 = scheduler.pop_next_scheduled_intent().unwrap();
        assert_eq!(expected_msg3, msg3);
        assert_eq!(scheduler.intents_blocked(), 0);
    }

    /// Case:
    /// executing: `[a1, a2, a3] [b1, b2, b3]` - 1
    /// blocked:   `[a1,         b1]` - 2
    /// arriving:  `[a1,     a3]` - 3
    #[test]
    fn test_edge_case_1_earlier_intent_blocks_later_overlapping() {
        setup();
        let mut scheduler = IntentScheduler::new();
        let a1 = pubkey!("1111111111111111111111111111111111111111111");
        let a2 = pubkey!("21111111111111111111111111111111111111111111");
        let a3 = pubkey!("31111111111111111111111111111111111111111111");
        let b1 = pubkey!("41111111111111111111111111111111111111111111");
        let b2 = pubkey!("51111111111111111111111111111111111111111111");
        let b3 = pubkey!("61111111111111111111111111111111111111111111");

        // intent 1: [a1, a2, a3]
        let msg1_keys = vec![a1, a2, a3];
        let msg1 = create_test_intent_bundle(1, &msg1_keys, &[]);
        assert!(scheduler.schedule(msg1.clone()).is_some());
        assert_eq!(scheduler.intents_blocked(), 0);

        // intent 2:  [b1, b2, b3]
        let msg2_keys = vec![b1, b2, b3];
        let msg2 = create_test_intent_bundle(2, &msg2_keys, &[]);
        assert!(scheduler.schedule(msg2.clone()).is_some());
        assert_eq!(scheduler.intents_blocked(), 0);

        // intent 3: [a1, b1] - blocked by msg1 & msg2
        let msg3_keys = vec![a1, b1];
        let msg3 = create_test_intent_bundle(3, &msg3_keys, &[]);
        assert!(scheduler.schedule(msg3.clone()).is_none());
        assert_eq!(scheduler.intents_blocked(), 1);

        // intent 4: [a1, a3] - blocked by msg1 & msg3
        let msg4_keys = vec![a1, a3];
        let msg4 = create_test_intent_bundle(4, &msg4_keys, &[]);
        assert!(scheduler.schedule(msg4.clone()).is_none());
        assert_eq!(scheduler.intents_blocked(), 2);

        // Complete msg1
        assert!(scheduler.complete(&msg1).is_ok());
        // None of the intents can execute yet
        // msg3 is blocked msg2
        // msg4 is blocked by msg3
        assert!(scheduler.pop_next_scheduled_intent().is_none());

        // Complete msg2
        assert!(scheduler.complete(&msg2).is_ok());
        // Now msg3 is unblocked
        let next = scheduler.pop_next_scheduled_intent().unwrap();
        assert_eq!(next, msg3);
        assert_eq!(scheduler.intents_blocked(), 1);
        // Complete msg3
        assert!(scheduler.complete(&next).is_ok());

        // Now msg4 should be available
        let next = scheduler.pop_next_scheduled_intent().unwrap();
        assert_eq!(next, msg4);
        assert_eq!(scheduler.intents_blocked(), 0);
    }

    /// Case:
    /// executing:         `[a1, a2, a3]`
    /// blocked:      `[c1, a1]`
    /// arriving: `[c2, c1]`
    /// `[c2, c1]` - Even there's no overlaps with executing
    #[test]
    fn test_edge_case_2_indirect_blocking_through_shared_key() {
        setup();
        let mut scheduler = IntentScheduler::new();
        let a1 = pubkey!("1111111111111111111111111111111111111111111");
        let a2 = pubkey!("21111111111111111111111111111111111111111111");
        let a3 = pubkey!("31111111111111111111111111111111111111111111");
        let c1 = pubkey!("41111111111111111111111111111111111111111111");
        let c2 = pubkey!("51111111111111111111111111111111111111111111");

        // intent 1: [a1, a2, a3] (executing)
        let msg1_keys = vec![a1, a2, a3];
        let msg1 = create_test_intent_bundle(1, &msg1_keys, &[]);

        // intent 2: [c1, a1] (blocked by msg1)
        let msg2_keys = vec![c1, a1];
        let msg2 = create_test_intent_bundle(2, &msg2_keys, &[]);

        // intent 3: [c2, c1] (arriving later)
        let msg3_keys = vec![c2, c1];
        let msg3 = create_test_intent_bundle(3, &msg3_keys, &[]);

        // Schedule msg1 (executes immediately)
        let executed_msg1 = scheduler.schedule(msg1.clone()).unwrap();
        assert_eq!(executed_msg1, msg1);

        // Schedule msg2 (gets blocked)
        assert!(scheduler.schedule(msg2.clone()).is_none());
        assert_eq!(scheduler.intents_blocked(), 1);

        // Schedule msg3 (gets blocked, even though c2 is available)
        assert!(scheduler.schedule(msg3.clone()).is_none());
        assert_eq!(scheduler.intents_blocked(), 2);

        // Complete msg1
        assert!(scheduler.complete(&executed_msg1).is_ok());

        // Now only msg2 should be available (not msg3)
        let expected_msg2 = scheduler.pop_next_scheduled_intent().unwrap();
        assert_eq!(expected_msg2, msg2);
        assert_eq!(scheduler.intents_blocked(), 1);
        // msg 3 still should be blocked
        assert_eq!(scheduler.pop_next_scheduled_intent(), None);

        // Complete msg2
        assert!(scheduler.complete(&expected_msg2).is_ok());

        // Now msg3 should be available
        let expected_msg3 = scheduler.pop_next_scheduled_intent().unwrap();
        assert_eq!(expected_msg3, msg3);
        assert_eq!(scheduler.intents_blocked(), 0);
    }

    #[test]
    fn test_complex_contention_scenario() {
        setup();
        let mut scheduler = IntentScheduler::new();
        let a = pubkey!("1111111111111111111111111111111111111111111");
        let b = pubkey!("21111111111111111111111111111111111111111111");
        let c = pubkey!("31111111111111111111111111111111111111111111");

        // intents with various key combinations
        let msg1 = create_test_intent_bundle(1, &[a, b], &[]);
        let msg2 = create_test_intent_bundle(2, &[a, c], &[]);
        let msg3 = create_test_intent_bundle(3, &[c], &[]);
        let msg4 = create_test_intent_bundle(4, &[b], &[]);
        let msg5 = create_test_intent_bundle(5, &[a], &[]);

        // msg1 executes immediately
        let executed1 = scheduler.schedule(msg1.clone()).unwrap();
        // Others get blocked
        assert!(scheduler.schedule(msg2.clone()).is_none());
        assert!(scheduler.schedule(msg3.clone()).is_none());
        assert!(scheduler.schedule(msg4.clone()).is_none());
        assert!(scheduler.schedule(msg5.clone()).is_none());
        assert_eq!(scheduler.intents_blocked(), 4);

        // Complete msg1
        assert!(scheduler.complete(&executed1).is_ok());

        // msg2 and msg4 should be available (they don't conflict)
        let next_msgs = [
            scheduler.pop_next_scheduled_intent().unwrap(),
            scheduler.pop_next_scheduled_intent().unwrap(),
        ];
        assert!(next_msgs.contains(&msg2));
        assert!(next_msgs.contains(&msg4));
        assert_eq!(scheduler.intents_blocked(), 2);

        // Complete msg2
        assert!(scheduler.complete(&msg2).is_ok());
        // msg2 and msg4 should be available (they don't conflict)
        let next_intents = [
            scheduler.pop_next_scheduled_intent().unwrap(),
            scheduler.pop_next_scheduled_intent().unwrap(),
        ];
        assert!(next_intents.contains(&msg3));
        assert!(next_intents.contains(&msg5));
        assert_eq!(scheduler.intents_blocked(), 0);
    }

    #[test]
    fn test_intent_without_pubkeys() {
        setup();
        let mut scheduler = IntentScheduler::new();
        let mut msg = create_test_intent_bundle(1, &[], &[]);
        msg.inner.intent_bundle = MagicIntentBundle::default();

        // Should execute immediately since it has no pubkeys
        assert!(scheduler.schedule(msg.clone()).is_some());
        assert_eq!(scheduler.intents_blocked(), 0);
    }

    #[test]
    fn test_complete_non_scheduled_message() {
        setup();
        let mut scheduler = IntentScheduler::new();
        let msg = create_test_intent_bundle(
            1,
            &[pubkey!("1111111111111111111111111111111111111111111")],
            &[],
        );

        // Attempt to complete message that was never scheduled
        let result = scheduler.complete(&msg);
        assert!(matches!(
            result,
            Err(IntentSchedulerError::NonScheduledMessage)
        ));
    }

    #[test]
    fn test_corrupted_intent_state_more_keys_initially() {
        setup();
        let mut scheduler = IntentScheduler::new();
        let pubkey1 = pubkey!("1111111111111111111111111111111111111111111");
        let pubkey2 = pubkey!("21111111111111111111111111111111111111111111");

        // Schedule first intent
        let mut msg1 = create_test_intent_bundle(1, &[pubkey1, pubkey2], &[]);
        assert!(scheduler.schedule(msg1.clone()).is_some());

        // Schedule second intent that conflicts with first
        let msg2 = create_test_intent_bundle(2, &[pubkey1], &[]);
        assert!(scheduler.schedule(msg2.clone()).is_none());

        msg1.inner.get_commit_intent_accounts_mut().unwrap().pop();

        // Attempt to complete msg1 - should detect corrupted state
        let result = scheduler.complete(&msg1);
        assert!(matches!(result, Err(IntentSchedulerError::CorruptedIntent)));
    }

    #[test]
    fn test_corrupted_intent_state_less_keys_initially() {
        setup();
        let mut scheduler = IntentScheduler::new();
        let pubkey1 = pubkey!("1111111111111111111111111111111111111111111");
        let pubkey2 = pubkey!("21111111111111111111111111111111111111111111");
        let pubkey3 = pubkey!("31111111111111111111111111111111111111111111");

        // Schedule first intent
        let mut msg1 = create_test_intent_bundle(1, &[pubkey1, pubkey2], &[]);
        assert!(scheduler.schedule(msg1.clone()).is_some());

        msg1.inner
            .intent_bundle
            .get_commit_intent_accounts_mut()
            .unwrap()
            .push(CommittedAccount {
                commit_id: 1,
                pubkey: pubkey3,
                account: Account::default(),
                remote_slot: Default::default(),
            });

        // Attempt to complete msg1 - should detect corrupted state
        let result = scheduler.complete(&msg1);
        assert!(matches!(result, Err(IntentSchedulerError::CorruptedIntent)));
    }

    #[test]
    fn test_completing_blocked_message_complex() {
        setup();
        let mut scheduler = IntentScheduler::new();
        let pubkey1 = pubkey!("1111111111111111111111111111111111111111111");
        let pubkey2 = pubkey!("21111111111111111111111111111111111111111111");

        // Schedule first intent for pubkey1 only
        let msg1 = create_test_intent_bundle(1, &[pubkey1], &[]);
        assert!(scheduler.schedule(msg1.clone()).is_some());

        // Create second intent using both pubkeys
        let msg2 = create_test_intent_bundle(2, &[pubkey1, pubkey2], &[]);
        // Manually add to blocked_keys without proper scheduling
        scheduler.schedule(msg2.clone());

        // Attempt to complete - should detect corrupted state
        let result = scheduler.complete(&msg2);
        assert!(matches!(
            result,
            Err(IntentSchedulerError::CompletingBlockedIntent)
        ));
    }

    #[test]
    fn test_completing_blocked_message() {
        setup();
        let mut scheduler = IntentScheduler::new();
        let pubkey = pubkey!("1111111111111111111111111111111111111111111");

        // Schedule two intents for same pubkey
        let msg1 = create_test_intent_bundle(1, &[pubkey], &[]);
        let msg2 = create_test_intent_bundle(2, &[pubkey], &[]);

        // First executes immediately
        assert!(scheduler.schedule(msg1.clone()).is_some());
        // Second gets blocked
        assert!(scheduler.schedule(msg2.clone()).is_none());

        // Attempt to complete msg2 before msg1 - should detect corrupted state
        let result = scheduler.complete(&msg2);
        assert!(matches!(
            result,
            Err(IntentSchedulerError::CompletingBlockedIntent)
        ));
    }

    /// Bundle contains BOTH Commit and CommitAndUndelegate.
    /// Scheduler must treat committed pubkeys as UNION across both.
    #[test]
    fn test_bundle_with_commit_and_cau_blocks_on_union() {
        let mut scheduler = IntentScheduler::new();

        let a = pubkey!("1111111111111111111111111111111111111111111");
        let b = pubkey!("21111111111111111111111111111111111111111111");
        let c = pubkey!("31111111111111111111111111111111111111111111");

        // msg1 has commit[a] and cau[b]
        let msg1 = create_test_intent_bundle(1, &[a], &[b]);

        // msg2 conflicts with commit key (a)
        let msg2 = create_test_intent_bundle(2, &[a], &[]);
        // msg3 conflicts with cau key (b)
        let msg3 = create_test_intent_bundle(3, &[b], &[]);
        // msg4 is unrelated (c), should run immediately even while msg1 executes
        let msg4 = create_test_intent_bundle(4, &[c], &[]);

        // msg1 executes immediately
        let executed1 = scheduler.schedule(msg1.clone()).unwrap();
        assert_eq!(executed1, msg1);
        assert_eq!(scheduler.intents_blocked(), 0);

        // msg2 and msg3 should be blocked due to union keys [a, b]
        assert!(scheduler.schedule(msg2.clone()).is_none());
        assert!(scheduler.schedule(msg3.clone()).is_none());
        assert_eq!(scheduler.intents_blocked(), 2);

        // msg4 doesn't conflict, should execute immediately
        assert!(scheduler.schedule(msg4.clone()).is_some());
        assert_eq!(scheduler.intents_blocked(), 2);
    }

    /// After completing a bundle with both intents, the blocked intents should become eligible.
    #[test]
    fn test_bundle_with_commit_and_cau_unblocks_correctly() {
        let mut scheduler = IntentScheduler::new();

        let a = pubkey!("1111111111111111111111111111111111111111111");
        let b = pubkey!("21111111111111111111111111111111111111111111");

        // msg1 has commit[a] and cau[b]
        let msg1 = create_test_intent_bundle(1, &[a], &[b]);
        // both should be blocked behind msg1
        let msg2 = create_test_intent_bundle(2, &[a], &[]);
        let msg3 = create_test_intent_bundle(3, &[b], &[]);

        // msg1 executes immediately
        let executed1 = scheduler.schedule(msg1.clone()).unwrap();
        // enqueue blockers
        assert!(scheduler.schedule(msg2.clone()).is_none());
        assert!(scheduler.schedule(msg3.clone()).is_none());
        assert_eq!(scheduler.intents_blocked(), 2);

        // Complete msg1
        assert!(scheduler.complete(&executed1).is_ok());

        // Now both msg2 and msg3 are eligible (order doesn't matter)
        let next1 = scheduler.pop_next_scheduled_intent().unwrap();
        assert!(next1 == msg2 || next1 == msg3);
        assert_eq!(scheduler.intents_blocked(), 1);

        assert!(scheduler.complete(&next1).is_ok());

        let next2 = scheduler.pop_next_scheduled_intent().unwrap();
        assert!(next2 == msg2 || next2 == msg3);
        assert_ne!(next1, next2);
        assert_eq!(scheduler.intents_blocked(), 0);
    }

    #[test]
    fn completion_releases_only_the_head_on_each_account() {
        let mut scheduler = IntentScheduler::new();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let first = create_test_intent_bundle(1, &[a], &[]);
        let other = create_test_intent_bundle(2, &[b], &[]);
        let both = create_test_intent_bundle(3, &[a, b], &[]);
        let last = create_test_intent_bundle(4, &[b], &[]);
        assert!(scheduler.schedule(first.clone()).is_some());
        assert!(scheduler.schedule(other.clone()).is_some());
        assert!(scheduler.schedule(both.clone()).is_none());
        assert!(scheduler.schedule(last.clone()).is_none());
        scheduler.complete(&first).unwrap();
        assert!(scheduler.pop_next_scheduled_intent().is_none());
        scheduler.complete(&other).unwrap();
        assert_eq!(scheduler.pop_next_scheduled_intent().unwrap().intent_id, 3);
        assert!(scheduler.pop_next_scheduled_intent().is_none());
        scheduler.complete(&both).unwrap();
        assert_eq!(scheduler.pop_next_scheduled_intent().unwrap().intent_id, 4);
        scheduler.complete(&last).unwrap();
        assert!(scheduler.blocked_keys.is_empty());
    }
}
