use std::sync::Arc;

use mbv_core::traits::ActionError;
use program::outbox::{ExecutionStage, PendingTransaction, TwoStageProgress};
use rpc_client::MagicblockRpcClient;
use solana_pubkey::Pubkey;
use solana_rpc_client::{mock_sender::MocksMap, nonblocking::rpc_client::RpcClient};
use solana_rpc_client_api::request::RpcRequest;
use solana_signature::Signature;

use super::*;
use crate::{
    execution::{
        client::IntentExecutionClient, scheduler::create_test_intent_bundle, test_utils::*,
    },
    shared::tasks::Task,
    test_utils::MockInfoProvider,
};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Resolution {
    Confirmed,
    Rejected,
    Expired,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Failure {
    None,
    Preparation,
    Reporting,
    CommitRejected,
}

#[derive(Clone, Copy, PartialEq)]
enum IntentKind {
    CommitAndUndelegate,
    Actions,
    CommitOnly,
}

#[tokio::test(start_paused = true)]
async fn intent_execution_preserves_recovery_and_completion() {
    use Failure::{CommitRejected, None, Preparation as PreparationFailure, Reporting};
    use IntentKind::{Actions, CommitAndUndelegate, CommitOnly};
    use Resolution::{Confirmed, Expired, Rejected, Unavailable};

    const CURRENT_SLOT: u64 = 100;
    const TIMEOUT_SLOTS: u64 = 2;
    let pending = PendingTransaction {
        signature: Signature::new_unique(),
        blockhash: Default::default(),
    };
    let earlier_commit = Signature::new_unique();
    let accepted = OutboxIntentBundleStatus::Accepted;
    let combined = OutboxIntentBundleStatus::Executing(ExecutionStage::SingleStage(pending));
    let committing = OutboxIntentBundleStatus::Executing(ExecutionStage::TwoStage(
        TwoStageProgress::Committing(pending),
    ));
    let following = OutboxIntentBundleStatus::Executing(ExecutionStage::TwoStage(
        TwoStageProgress::Finalizing {
            commit: earlier_commit,
            finalize: pending,
        },
    ));
    // Expected task counts per prepared transaction: (commits, undelegations, actions).
    let combined_tasks: &[(usize, usize, usize)] = &[(2, 1, 0)];
    let split_tasks: &[(usize, usize, usize)] = &[(2, 0, 0), (0, 1, 0)];
    let follow_up_tasks: &[(usize, usize, usize)] = &[(0, 1, 0)];
    for (status, resolution, failure, expected_tasks, kind) in [
        (
            &accepted,
            Confirmed,
            None,
            combined_tasks,
            CommitAndUndelegate,
        ),
        (&accepted, Confirmed, None, &[(0, 0, 1)], Actions),
        (
            &accepted,
            Confirmed,
            CommitRejected,
            combined_tasks,
            CommitAndUndelegate,
        ),
        (&combined, Expired, None, &[(0, 0, 1)], Actions),
        (&combined, Confirmed, None, &[], CommitAndUndelegate),
        (
            &combined,
            Expired,
            None,
            combined_tasks,
            CommitAndUndelegate,
        ),
        (
            &committing,
            Confirmed,
            None,
            follow_up_tasks,
            CommitAndUndelegate,
        ),
        (&committing, Expired, None, split_tasks, CommitAndUndelegate),
        (&following, Confirmed, None, &[], CommitAndUndelegate),
        (&following, Rejected, None, &[], CommitAndUndelegate),
        (&combined, Unavailable, None, &[], CommitAndUndelegate),
        (
            &accepted,
            Confirmed,
            PreparationFailure,
            combined_tasks,
            CommitAndUndelegate,
        ),
        (
            &following,
            Expired,
            PreparationFailure,
            follow_up_tasks,
            CommitAndUndelegate,
        ),
        (
            &accepted,
            Confirmed,
            Reporting,
            combined_tasks,
            CommitAndUndelegate,
        ),
        (&committing, Confirmed, None, &[], CommitOnly),
    ] {
        let actions_only = kind == Actions;
        let undelegated = Pubkey::new_unique();
        let undelegations = if kind == CommitAndUndelegate { vec![undelegated] } else { vec![] };
        let mut intent = create_test_intent_bundle(42, &[ACCOUNT], &undelegations).inner;
        intent.slot = if status == &accepted { CURRENT_SLOT } else { CURRENT_SLOT - TIMEOUT_SLOTS };
        if actions_only {
            intent.intent_bundle = Default::default();
            intent.intent_bundle.standalone_actions.push(base_action());
        }
        let info = Arc::new(MockInfoProvider {
            default_commit_id: 1,
            ..Default::default()
        });
        let mut mocks = MocksMap::default();
        if matches!(status, OutboxIntentBundleStatus::Executing(_)) {
            let statuses = match resolution {
                Confirmed => vec![],
                Rejected => vec![
                    r#"[{"slot":1,"confirmations":null,"err":"AccountNotFound","status":{"Err":"AccountNotFound"},"confirmationStatus":"finalized"}]"#;
                    2
                ],
                Expired => vec!["[null]"],
                Unavailable => vec!["[]"; 5],
            };
            for value in statuses {
                mock_response(
                    &mut mocks,
                    RpcRequest::IsBlockhashValid,
                    resolution != Expired,
                );
                mock_response(&mut mocks, RpcRequest::GetSignatureStatuses, value);
            }
            if resolution == Confirmed {
                mock_response(&mut mocks, RpcRequest::IsBlockhashValid, true);
            }
        }
        if failure == CommitRejected {
            let error = format!(
                r#"{{"InstructionError":[2,{{"Custom":{}}}]}}"#,
                delegation_program_api::error::DlpError::NonceOutOfOrder as u32
            );
            mock_response(
                &mut mocks,
                RpcRequest::GetSignatureStatuses,
                format!(
                    r#"[{{"slot":1,"confirmations":null,"err":{error},"status":{{"Err":{error}}},"confirmationStatus":"finalized"}}]"#
                ),
            );
        }
        let rpc = MagicblockRpcClient::from(RpcClient::new_mock_with_mocks_map("succeeds", mocks));
        let mut base = executor(
            if failure == PreparationFailure { vec![Preparation::Fail] } else { vec![] },
            Option::None,
        )
        .await;
        let outbox = Arc::new(RecordingOutbox {
            expected_commit_nonces: if actions_only {
                vec![]
            } else {
                std::iter::once(ACCOUNT)
                    .chain(undelegations.iter().copied())
                    .map(|key| (key, 1))
                    .collect()
            },
            fail_reporting: failure == Reporting,
            ..Default::default()
        });
        if let OutboxIntentBundleStatus::Executing(stage) = status {
            outbox.stages.lock().unwrap().push(stage.clone());
        }
        let preparator = &base.transaction_preparator;
        let ctx = &mut base.context;
        ctx.intent_client = IntentExecutionClient::new(rpc, 0);
        ctx.task_info_provider = info;
        ctx.outbox_client = outbox.clone();
        ctx.actions_timeout_slots = TIMEOUT_SLOTS;
        ctx.current_slot.send_replace(CURRENT_SLOT);
        let (result, cleanup) = ctx.execute_intent(&intent, status).await;
        let succeeds = failure == None && resolution != Unavailable && resolution != Rejected;
        assert_eq!(
            result.is_ok(),
            succeeds,
            "{status:?}, {resolution:?}, {failure:?}: {:?}",
            result.inner
        );
        match failure {
            PreparationFailure => assert!(matches!(
                result.inner,
                Err(IntentExecutorError::FailedPreparation(_))
            )),
            CommitRejected => assert!(matches!(
                result.inner,
                Err(IntentExecutorError::FailedExecution(
                    crate::execution::transaction::error::TransactionExecutionError::CommitIDError(
                        ..
                    )
                ))
            )),
            Reporting => assert!(matches!(
                result.inner,
                Err(IntentExecutorError::OutboxClientError(_))
            )),
            None if resolution == Unavailable => assert!(matches!(result.inner,
                Err(IntentExecutorError::PendingSignatureResolutionError(sig)) if sig == pending.signature)),
            None if resolution == Rejected => assert!(matches!(
                result.inner,
                Err(IntentExecutorError::FailedExecution(_))
            )),
            None => match result.inner.as_ref().unwrap().confirmed_commit {
                Option::None => {
                    assert!(status == &accepted || status == &combined);
                    if status == &combined && expected_tasks.is_empty() {
                        assert_eq!(result.inner.as_ref().unwrap().signature, pending.signature);
                    }
                }
                Some(commit_signature) => {
                    assert!(status == &committing || status == &following);
                    if status == &following {
                        assert_eq!(commit_signature, earlier_commit);
                    } else if resolution == Confirmed {
                        assert_eq!(commit_signature, pending.signature);
                    }
                    if expected_tasks.is_empty() {
                        assert_eq!(result.inner.as_ref().unwrap().signature, pending.signature);
                    }
                }
            },
        }
        let actual_tasks: Vec<_> = preparator
            .prepared
            .lock()
            .unwrap()
            .iter()
            .map(|tasks| {
                tasks.iter().fold(
                    (0, 0, 0),
                    |(commits, undelegations, actions), task| match task {
                        Task::CommitFinalize(_) => (commits + 1, undelegations, actions),
                        Task::Undelegate(_) => (commits, undelegations + 1, actions),
                        Task::BaseAction(_) => (commits, undelegations, actions + 1),
                    },
                )
            })
            .collect();
        assert_eq!(
            actual_tasks, expected_tasks,
            "{status:?}, {resolution:?}, {failure:?}"
        );
        if actions_only {
            assert_eq!(
                *preparator.uniqueness_nonces.lock().unwrap(),
                vec![Some(42)]
            );
        }
        match base.actions_callback_executor.0.lock().unwrap().as_slice() {
            [] => assert!(!actions_only),
            [(_, Ok(()), _)] => assert!(actions_only && status == &accepted),
            [(_, Err(ActionError::TimeoutError), _)] => {
                assert!(actions_only && status != &accepted)
            }
            other => panic!("unexpected callbacks: {other:?}"),
        }
        assert_eq!(result.callbacks_reported, actions_only);
        let mut expected_signatures = vec![];
        if let Some(stage) = outbox.stages.lock().unwrap().last() {
            if let ExecutionStage::TwoStage(TwoStageProgress::Finalizing { commit, .. }) = stage {
                expected_signatures.push(*commit);
            }
            expected_signatures.push(stage.pending_transaction().signature);
        }
        assert_eq!(
            result.progress.signatures(result.inner.as_ref().err()).collect::<Vec<_>>(),
            expected_signatures,
            "{status:?}, {resolution:?}, {failure:?}"
        );
        {
            let reports = outbox.reports.lock().unwrap();
            assert_eq!(
                reports.len(),
                usize::from(
                    failure != PreparationFailure
                        && failure != CommitRejected
                        && resolution != Unavailable
                        && resolution != Rejected
                )
            );
            if let Some(sent) = reports.first() {
                assert!(sent.error_message.is_none());
                assert_eq!(sent.chain_signatures, expected_signatures);
            }
        }
        if result.inner.is_err() {
            assert_eq!(
                result.is_retriable(true),
                result.progress.confirmed_commit.is_some()
            );
        }
        crate::execution::cleanup::clean(
            ctx.signer(),
            ctx.transaction_preparator.as_ref(),
            cleanup,
            succeeds,
        )
        .await
        .unwrap();
        let cleaned = preparator.cleaned.lock().unwrap();
        assert!(cleaned.iter().all(|(_, close_buffers)| *close_buffers == succeeds));
        assert_eq!(
            cleaned
                .iter()
                .filter(|(resources, _)| resources.alt_reservation.contains(&RESERVED_ALT_KEY))
                .count(),
            expected_tasks.len()
        );
    }
}
