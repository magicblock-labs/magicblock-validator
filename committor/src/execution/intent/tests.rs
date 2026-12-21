use std::sync::Arc;

use mbv_core::intent::{BaseAction, CommitType};
use program::outbox::{ExecutionStage, PendingTransaction, TwoStageProgress};
use rpc_client::MagicblockRpcClient;
use solana_commitment_config::CommitmentConfig;
use solana_pubkey::Pubkey;
use solana_rpc_client::{
    mock_sender::{MockSender, MocksMap},
    nonblocking::rpc_client::RpcClient,
    rpc_client::RpcClientConfig,
};
use solana_rpc_client_api::request::RpcRequest;
use solana_signature::Signature;

use super::*;
use crate::{
    execution::{
        client::IntentExecutionClient, scheduler::create_test_intent_bundle, test_utils::*,
        transaction::error::TransactionExecutionError,
    },
    shared::{account_state::RpcTaskInfoProvider, tasks::Task},
    test_utils::MockInfoProvider,
};

fn commit_finalize_with_actions(count: usize) -> ScheduledIntentBundle {
    let mut intent = create_test_intent_bundle(42, &[ACCOUNT], &[]).inner;
    let mut committed_accounts = intent.get_all_committed_accounts();
    intent.intent_bundle.commit = None;
    committed_accounts[0].commit_id = 2;
    let mut base_actions = vec![base_action(); count];
    for (id, action) in base_actions.iter_mut().enumerate() {
        action.id = id as u64;
    }
    intent.intent_bundle.commit_finalize =
        Some(CommitType::WithBaseActions { committed_accounts, base_actions });
    intent
}

#[tokio::test]
async fn commit_finalize_limit_rejection_does_not_change_the_plan() {
    let intent = commit_finalize_with_actions(1);
    let mut ctx = executor(
        vec![],
        Some(r#"{"InstructionError":[3,"MaxInstructionTraceLengthExceeded"]}"#),
    )
    .await;
    ctx.task_info_provider = Arc::new(MockInfoProvider::default());
    let status = OutboxIntentBundleStatus::Accepted;
    let (result, _) = ctx.execute_intent(&intent, &status, &mut Retry::default()).await;
    assert!(matches!(
        result.inner.unwrap_err(),
        IntentExecutorError::FailedExecution(TransactionExecutionError::CpiLimitError(..))
    ));
    assert!(matches!(
        ctx.outbox_client.stages.lock().unwrap().as_slice(),
        [ExecutionStage::SingleStage(_)]
    ));
}

#[tokio::test(start_paused = true)]
async fn commit_finalize_restart_runs_only_the_planned_actions() {
    // One commit plus 22 actions exceeds the planner's combined task limit.
    let intent = commit_finalize_with_actions(22);
    let mut ctx = executor(vec![Preparation::Ready, Preparation::Wait], None).await;
    ctx.task_info_provider = Arc::new(MockInfoProvider::default());
    // Interrupt the live executor after confirmation, before recording the follow-up.
    let accepted = OutboxIntentBundleStatus::Accepted;
    let mut retry = Retry::default();
    let live = ctx.execute_intent(&intent, &accepted, &mut retry);
    assert!(tokio::time::timeout(Duration::from_secs(1), live).await.is_err());
    let stage = ctx.outbox_client.stages.lock().unwrap()[0].clone();
    let ExecutionStage::TwoStage(TwoStageProgress::Committing(pending)) = stage else {
        panic!("expected a planned two-stage commit")
    };
    assert!(ctx.outbox_client.reports.lock().unwrap().is_empty());

    let status = OutboxIntentBundleStatus::Executing(stage);
    let (result, _) = ctx.execute_intent(&intent, &status, &mut Retry::default()).await;
    let output = result.inner.unwrap();
    assert_eq!(output.confirmed_commit, Some(pending.signature));
    assert_ne!(output.signature, pending.signature);
    let prepared = ctx.transaction_preparator.prepared.lock().unwrap();
    let [commit, planned, resumed] = prepared.as_slice() else {
        panic!("expected one commit and two attempts to prepare the follow-up")
    };
    assert!(matches!(commit.as_slice(), [Task::CommitFinalize(_)]));
    for tasks in [planned, resumed] {
        assert_eq!(tasks.len(), 22);
        for (id, task) in tasks.iter().enumerate() {
            assert!(matches!(task, Task::BaseAction(action) if action.action().id == id as u64));
        }
    }
    assert_eq!(ctx.actions_callback_executor.0.lock().unwrap().len(), 22);
    assert_eq!(
        ctx.outbox_client.reports.lock().unwrap()[0].chain_signatures,
        [pending.signature, output.signature]
    );
}

#[tokio::test]
async fn action_only_plan_keeps_all_actions_in_one_transaction() {
    let mut intent = create_test_intent_bundle(42, &[], &[]).inner;
    intent.intent_bundle.standalone_actions.push(base_action());
    intent.intent_bundle.commit_finalize = Some(CommitType::WithBaseActions {
        committed_accounts: vec![],
        base_actions: vec![BaseAction { id: 1, ..base_action() }],
    });
    let mut ctx = executor(vec![], None).await;
    ctx.task_info_provider = Arc::new(MockInfoProvider::default());
    let plan = ctx
        .build_strategy(&OutboxIntentBundleStatus::Accepted, &intent, &[])
        .await
        .unwrap();
    assert!(plan.follow_up.is_none());
    let [Task::BaseAction(first), Task::BaseAction(second)] = plan.current.tasks.as_slice() else {
        panic!("expected both actions")
    };
    assert_eq!([first.action().id, second.action().id], [0, 1]);
}

#[tokio::test]
async fn saved_split_preserves_action_placement_in_small_bundles() {
    let mut ctx = executor(vec![], None).await;
    ctx.task_info_provider = Arc::new(MockInfoProvider::default());
    let status = OutboxIntentBundleStatus::Executing(ExecutionStage::TwoStage(
        TwoStageProgress::Committing(PendingTransaction {
            signature: Signature::new_unique(),
            blockhash: Default::default(),
        }),
    ));
    let simple = commit_finalize_with_actions(1);
    let mut mixed = simple.clone();
    let other = create_test_intent_bundle(42, &[Pubkey::new_unique()], &[]).inner;
    mixed.intent_bundle.commit = Some(CommitType::WithBaseActions {
        committed_accounts: other.get_all_committed_accounts(),
        base_actions: vec![BaseAction { id: 1, ..base_action() }],
    });
    // Both fit in one transaction. With a recorded split, action 0 stays
    // with the commit only when the ordinary commit has its own follow-up.
    for (intent, inline, follow_up_id) in [(&simple, false, 0), (&mixed, true, 1)] {
        let plan = ctx
            .build_strategy(&status, intent, &intent.get_all_committed_pubkeys())
            .await
            .unwrap();
        let resumed = ctx.build_follow_up(intent, &mut Retry::default()).await.unwrap();
        let planned = plan.follow_up.unwrap();
        for tasks in [&planned.tasks, &resumed.tasks] {
            assert!(
                matches!(tasks.as_slice(), [Task::BaseAction(action)] if action.action().id == follow_up_id)
            );
        }
        assert_eq!(
            plan.current
                .tasks
                .iter()
                .any(|task| matches!(task, Task::BaseAction(action) if action.action().id == 0)),
            inline
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Resolution {
    Confirmed,
    ProcessedThenConfirmed,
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
    InvalidSendReply,
    IncompleteMetadata,
}

#[derive(Clone, Copy, PartialEq)]
enum IntentKind {
    CommitAndUndelegate,
    Actions,
    CommitOnly,
}

#[tokio::test(start_paused = true)]
async fn intent_execution_preserves_recovery_and_completion() {
    use Failure::{
        CommitRejected, IncompleteMetadata, InvalidSendReply, None,
        Preparation as PreparationFailure, Reporting,
    };
    use IntentKind::{Actions, CommitAndUndelegate, CommitOnly};
    use Resolution::{Confirmed, Expired, ProcessedThenConfirmed, Rejected, Unavailable};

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
            InvalidSendReply,
            &[(0, 0, 1)],
            Actions,
        ),
        (
            &committing,
            Confirmed,
            InvalidSendReply,
            follow_up_tasks,
            CommitAndUndelegate,
        ),
        (
            &committing,
            Confirmed,
            IncompleteMetadata,
            &[],
            CommitAndUndelegate,
        ),
        (
            &accepted,
            Confirmed,
            CommitRejected,
            combined_tasks,
            CommitAndUndelegate,
        ),
        (&combined, ProcessedThenConfirmed, None, &[], Actions),
        (&combined, Confirmed, None, &[], Actions),
        (&combined, Expired, None, &[(0, 0, 1)], Actions),
        (&combined, Expired, IncompleteMetadata, &[], CommitOnly),
        (&combined, Rejected, None, &[(0, 0, 1)], Actions),
        (&combined, Confirmed, None, &[], CommitAndUndelegate),
        (
            &combined,
            Rejected,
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
        (
            &committing,
            Rejected,
            None,
            split_tasks,
            CommitAndUndelegate,
        ),
        (&committing, Expired, None, split_tasks, CommitAndUndelegate),
        (&following, Confirmed, None, &[], CommitAndUndelegate),
        (
            &following,
            Expired,
            None,
            follow_up_tasks,
            CommitAndUndelegate,
        ),
        (
            &following,
            Rejected,
            None,
            follow_up_tasks,
            CommitAndUndelegate,
        ),
        (&combined, Unavailable, None, &[], CommitAndUndelegate),
        (&following, Unavailable, None, &[], CommitAndUndelegate),
        (
            &accepted,
            Confirmed,
            PreparationFailure,
            combined_tasks,
            CommitAndUndelegate,
        ),
        (
            &committing,
            Confirmed,
            PreparationFailure,
            follow_up_tasks,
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
        if actions_only {
            intent.intent_bundle = Default::default();
            intent.intent_bundle.standalone_actions.push(base_action());
        }
        if resolution == Unavailable {
            // The saved transaction eventually confirms. Its callback may already have run.
            let group = intent.intent_bundle.commit_and_undelegate.as_mut().unwrap();
            group.undelegate_action =
                mbv_core::intent::UndelegateType::WithBaseActions(vec![base_action()]);
        }
        let info = Arc::new(MockInfoProvider {
            default_commit_id: 1,
            ..Default::default()
        });
        let mut mocks = MocksMap::default();
        if matches!(status, OutboxIntentBundleStatus::Executing(_)) {
            match resolution {
                ProcessedThenConfirmed => {
                    mock_response(&mut mocks, RpcRequest::IsBlockhashValid, false);
                    for (confirmations, level) in [(0, "processed"), (1, "confirmed")] {
                        mock_response(
                            &mut mocks,
                            RpcRequest::GetSignatureStatuses,
                            json::json!([{
                                "slot": 1, "confirmations": confirmations, "confirmationStatus": level,
                                "err": null, "status": {"Ok": null}
                            }]),
                        );
                    }
                }
                Confirmed if actions_only => mock_expiry(&mut mocks, LANDED, true),
                Confirmed => (),
                Expired => mock_expiry(&mut mocks, "[null]", true),
                Rejected => mock_response(
                    &mut mocks,
                    RpcRequest::GetSignatureStatuses,
                    r#"[{"slot":1,"confirmations":null,"err":"AccountNotFound","status":{"Err":"AccountNotFound"},"confirmationStatus":"finalized"}]"#,
                ),
                Unavailable => {
                    for _ in 0..12 {
                        mock_response(&mut mocks, RpcRequest::GetSignatureStatuses, "[]");
                    }
                }
            }
        }
        if failure == InvalidSendReply {
            let reply =
                if actions_only { json::json!({}) } else { json::json!("invalid signature") };
            mocks.insert(RpcRequest::SendTransaction, reply);
        }
        if failure == IncompleteMetadata {
            mock_response(&mut mocks, RpcRequest::GetMultipleAccounts, "[null]");
            // The retry and fresh-slot recheck each need two PDAs per account.
            let missing = if kind == CommitOnly { "[null,null]" } else { "[null,null,null,null]" };
            mocks.insert(RpcRequest::GetSlot, json::json!(1));
            for _ in 0..2 {
                mock_response(&mut mocks, RpcRequest::GetMultipleAccounts, missing);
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
        let rpc = MagicblockRpcClient::from(if resolution == ProcessedThenConfirmed {
            // Polling past confirmed must fail instead of getting a default finalized success.
            RpcClient::new_sender(
                MockSender::new_with_mocks_map("instruction_error", mocks),
                RpcClientConfig::with_commitment(CommitmentConfig::confirmed()),
            )
        } else {
            RpcClient::new_mock_with_mocks_map("succeeds", mocks)
        });
        let base = executor(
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
            // CommitOnly returns just the commit signature, as when recovery drops all actions.
            fail_reporting: failure == Reporting
                || kind == CommitOnly
                || (failure == PreparationFailure && status == &committing),
            ..Default::default()
        });
        if let OutboxIntentBundleStatus::Executing(stage) = status {
            outbox.stages.lock().unwrap().push(stage.clone());
        }
        let preparator = base.transaction_preparator.clone();
        let callbacks = base.actions_callback_executor.clone();
        let ctx = ExecutionContext {
            engine: base.context.engine,
            task_info_provider: if failure == IncompleteMetadata {
                Arc::new(RpcTaskInfoProvider::new(rpc.clone()))
            } else {
                info
            },
            intent_client: IntentExecutionClient::new(rpc, 0),
            transaction_preparator: Arc::new(base.transaction_preparator),
            outbox_client: outbox.clone(),
            actions_callback_executor: Arc::new(base.actions_callback_executor),
            actions_timeout: if resolution == Unavailable {
                Duration::from_millis(5)
            } else {
                Duration::from_secs(60)
            },
            maintenance: tokio_util::task::TaskTracker::new(),
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let mut retry = Retry::default();
        let execution = ctx.execute_intent(&intent, status, &mut retry);
        tokio::pin!(execution);
        if resolution == ProcessedThenConfirmed
            || matches!(failure, InvalidSendReply | IncompleteMetadata)
        {
            assert!(tokio::time::timeout(Duration::from_millis(1), &mut execution).await.is_err());
            assert!(outbox.reports.lock().unwrap().is_empty());
            assert!(callbacks.0.lock().unwrap().is_empty());
        }
        let (result, cleanup) = execution.await;
        let succeeds = matches!(failure, None | InvalidSendReply);
        assert_eq!(
            result.is_ok(),
            succeeds,
            "{status:?}, {resolution:?}, {failure:?}: {:?}",
            result.inner
        );
        match failure {
            IncompleteMetadata => {
                assert_eq!(
                    result.progress.confirmed_commit,
                    (resolution == Confirmed).then_some(pending.signature)
                );
                assert!(!result.inner.as_ref().unwrap_err().is_transient());
            }
            PreparationFailure => assert!(matches!(
                result.inner,
                Err(IntentExecutorError::FailedPreparation(_))
            )),
            CommitRejected => assert!(matches!(
                result.inner,
                Err(IntentExecutorError::FailedExecution(
                    TransactionExecutionError::CommitIDError(..)
                ))
            )),
            Reporting => assert!(matches!(
                result.inner,
                Err(IntentExecutorError::OutboxClientError(_))
            )),
            None | InvalidSendReply => match result.inner.as_ref().unwrap().confirmed_commit {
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
        let executed_action = actions_only && !expected_tasks.is_empty();
        if executed_action {
            assert_eq!(
                *preparator.uniqueness_nonces.lock().unwrap(),
                vec![Some(42)]
            );
        }
        assert_eq!(
            callbacks.0.lock().unwrap().len(),
            usize::from(executed_action)
        );
        assert_eq!(result.callbacks_reported, executed_action);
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
            let failed_follow_up = (failure == PreparationFailure && status != &accepted)
                || (failure == IncompleteMetadata && resolution == Confirmed);
            assert_eq!(
                reports.len(),
                usize::from(succeeds || failure == Reporting || failed_follow_up)
            );
            if let Some(sent) = reports.first() {
                assert_eq!(sent.error_message.is_some(), failed_follow_up);
                assert_eq!(sent.chain_signatures, expected_signatures);
            }
        }
        if result.inner.is_err() {
            assert!(!result.is_retriable(true));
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
