use std::{collections::HashSet, sync::Arc, time::Duration};

use mbv_core::intent::types::CommittedAccount;
use program::outbox::{ExecutionStage, TwoStageProgress};
use rpc_client::MagicblockRpcClient;
use solana_account::Account;
use solana_commitment_config::CommitmentConfig;
use solana_rpc_client::{
    mock_sender::{MockSender, MocksMap},
    nonblocking::rpc_client::RpcClient,
    rpc_client::RpcClientConfig,
    rpc_sender::{RpcSender, RpcTransportStats},
};
use solana_rpc_client_api::{client_error::Result as RpcResult, request::RpcRequest};

use super::*;
use crate::{
    execution::{cleanup::clean, test_utils::*},
    shared::tasks::{
        Task, UndelegateTask,
        commit_delivery::CommitDelivery,
        utils::{TransactionUtils, create_action_tasks, create_commit_finalize_task},
    },
};

fn commit() -> Task {
    let mut task = create_commit_finalize_task(
        2,
        true,
        CommittedAccount {
            commit_id: 2,
            pubkey: ACCOUNT,
            account: Account {
                data: vec![1; 512],
                ..Account::default()
            },
            remote_slot: 0,
        },
        None,
    );
    task.delivery = CommitDelivery::StateInBuffer;
    task.into()
}

fn undelegate() -> Task {
    Task::Undelegate(UndelegateTask {
        delegated_account: ACCOUNT,
        owner_program: Pubkey::new_unique(),
        rent_reimbursement: Pubkey::new_unique(),
        include_undelegation_request: false,
    })
}

fn action() -> Task {
    create_action_tasks(&[base_action()]).next().unwrap()
}

fn strategy(tasks: Vec<Task>) -> TransactionStrategy {
    TransactionStrategy {
        tasks,
        lookup_tables_keys: vec![RESERVED_ALT_KEY],
        ..Default::default()
    }
}

fn split(follow_up: Vec<Task>) -> TransactionPlan {
    TransactionPlan {
        current: strategy(vec![commit()]),
        follow_up: Some(strategy(follow_up)),
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_preserves_actions_and_resolves_pending_transactions() {
    for phase in ["combined", "commit", "follow_up"] {
        for has_pending_transaction in [false, true] {
            let steps = if has_pending_transaction { vec![] } else { vec![Preparation::Wait] };
            let mut ctx = executor(steps, None).await;
            let pending = PendingTransaction {
                signature: Signature::new_unique(),
                blockhash: solana_hash::Hash::default(),
            };
            if has_pending_transaction {
                // The signed transaction may still land. Its first status is unknown;
                // it confirms after the callback deadline while resolving the same signature.
                let mut mocks = MocksMap::default();
                for _ in 0..2 {
                    mock_response(&mut mocks, RpcRequest::IsBlockhashValid, true);
                }
                mock_response(&mut mocks, RpcRequest::GetSignatureStatuses, "[null]");
                let rpc = MagicblockRpcClient::from(RpcClient::new_mock_with_mocks_map(
                    "succeeds", mocks,
                ));
                ctx.intent_client = crate::execution::client::IntentExecutionClient::new(rpc, 0);
            }
            let mut report = IntentExecutionReport::default();
            let earlier_commit = Signature::new_unique();
            let mut runner = match phase {
                "combined" => TransactionExecutor::new(
                    &ctx,
                    &mut report,
                    42,
                    &[ACCOUNT],
                    strategy(vec![commit(), action()]).into(),
                ),
                "commit" => TransactionExecutor::new(
                    &ctx,
                    &mut report,
                    42,
                    &[ACCOUNT],
                    split(vec![undelegate(), action()]),
                ),
                _ => TransactionExecutor::resume_follow_up(
                    &ctx,
                    &mut report,
                    42,
                    earlier_commit,
                    strategy(vec![undelegate(), action()]),
                ),
            };
            if has_pending_transaction {
                runner.in_flight = Some(InFlight::Saved(pending));
            }
            let deadline = tokio::time::Instant::now() + Duration::from_millis(10);
            let result = runner
                .execute(&mut Retry::default(), || {
                    deadline.checked_duration_since(tokio::time::Instant::now())
                })
                .await
                .unwrap();
            let callbacks = ctx.actions_callback_executor.0.lock().unwrap();
            assert!(
                matches!(
                    callbacks.as_slice(),
                    [(None, Err(ActionError::TimeoutError), _)]
                ),
                "{phase}, pending={has_pending_transaction}"
            );
            let prepared = ctx.transaction_preparator.prepared.lock().unwrap();
            assert_eq!(
                prepared.len(),
                usize::from(phase == "commit") + if has_pending_transaction { 0 } else { 2 }
            );
            assert!(prepared.iter().all(|tasks| !tasks.is_empty()));
            assert!(
                prepared.is_empty()
                    || prepared
                        .iter()
                        .any(|tasks| tasks.iter().any(|task| matches!(task, Task::BaseAction(_)))),
                "timeout must retain actions"
            );
            match result.confirmed_commit {
                None => {
                    assert_eq!(phase, "combined");
                    if has_pending_transaction {
                        assert_eq!(result.signature, pending.signature);
                    }
                }
                Some(commit_signature) => {
                    assert_ne!(phase, "combined");
                    if phase == "follow_up" {
                        assert_eq!(commit_signature, earlier_commit);
                        if has_pending_transaction {
                            assert_eq!(result.signature, pending.signature);
                        }
                    } else if has_pending_transaction {
                        assert_eq!(commit_signature, pending.signature);
                    }
                    if let Some(ExecutionStage::TwoStage(TwoStageProgress::Finalizing {
                        commit,
                        ..
                    })) = ctx.outbox_client.stages.lock().unwrap().last()
                    {
                        assert_eq!(*commit, commit_signature);
                    }
                }
            }
        }
    }

    // Resuming an empty follow-up reports only the transaction that actually ran.
    let ctx = executor(vec![], None).await;
    let mut report = IntentExecutionReport::default();
    let commit_signature = Signature::new_unique();
    let result = TransactionExecutor::resume_follow_up(
        &ctx,
        &mut report,
        42,
        commit_signature,
        strategy(vec![]),
    )
    .execute(&mut Retry::default(), || Some(Duration::from_secs(1)))
    .await;
    assert!(result.is_ok());
    assert!(ctx.transaction_preparator.prepared.lock().unwrap().is_empty());
    let meta = crate::shared::outbox::ScheduledBaseIntentMeta {
        id: 42,
        slot: 0,
        blockhash: Default::default(),
        payer: ACCOUNT,
        included_pubkeys: vec![ACCOUNT],
        requested_undelegation: false,
    };
    let receipt = crate::execution::report::build_sent_commit(meta, &result, &report);
    assert_eq!(receipt.chain_signatures, vec![commit_signature]);
}

struct UnconfirmedRpc {
    sender: MockSender,
    checked: std::sync::Mutex<bool>,
    lost_replies: usize,
    sends: Arc<std::sync::Mutex<Vec<json::Value>>>,
}

#[async_trait::async_trait]
impl RpcSender for UnconfirmedRpc {
    async fn send(&self, request: RpcRequest, params: json::Value) -> RpcResult<json::Value> {
        match request {
            RpcRequest::SendTransaction if self.lost_replies > 0 => {
                let mut sends = self.sends.lock().unwrap();
                sends.push(params[0].clone());
                if sends.len() <= self.lost_replies {
                    return Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset).into());
                }
            }
            RpcRequest::GetLatestBlockhash => {
                return Ok(json::json!({"context":{"slot":1000},"value":{
                    "blockhash":solana_hash::Hash::new_unique().to_string(), "lastValidBlockHeight":999
                }}));
            }
            RpcRequest::IsBlockhashValid => *self.checked.lock().unwrap() = true,
            RpcRequest::GetSignatureStatuses if params[1]["searchTransactionHistory"] == true => {
                let response = self.sender.send(request, params.clone()).await?;
                // A processed slot of 1200 alone cannot prove absence through slot 1151.
                if response["context"]["slot"] == 1200 {
                    assert_eq!(params[1]["commitment"], "finalized");
                    assert_eq!(params[1]["minContextSlot"], 1151);
                }
                return Ok(response);
            }
            RpcRequest::GetSignatureStatuses
                if params[1]["searchTransactionHistory"] != true
                    && !*self.checked.lock().unwrap() =>
            {
                return Ok(json::json!({ "context": { "slot": 1 }, "value": [null] }));
            }
            _ => {}
        }
        self.sender.send(request, params).await
    }

    fn get_transport_stats(&self) -> RpcTransportStats {
        self.sender.get_transport_stats()
    }

    fn url(&self) -> String {
        self.sender.url()
    }
}

#[tokio::test(start_paused = true)]
async fn unconfirmed_commit_is_resolved_before_it_is_resent() {
    // 70 missing replies exceed the old two-minute limit at the capped backoff.
    for (status, lost_replies, timeout) in [
        (LANDED, 0, false),
        ("[null]", 0, false),
        (LANDED, 1, false),
        ("[null]", 70, false),
        (LANDED, 1, true),
        ("[null]", 1, true),
    ] {
        let mut ctx = executor(vec![], None).await;
        let mut mocks = MocksMap::default();
        let expired = lost_replies == 0;
        if expired {
            // The shared confirmer checks expiry before the runner reconciles.
            mock_response(&mut mocks, RpcRequest::IsBlockhashValid, false);
            mock_expiry(&mut mocks, status, false);
        } else {
            for _ in 0..lost_replies {
                mock_response(&mut mocks, RpcRequest::IsBlockhashValid, true);
                mock_response(&mut mocks, RpcRequest::GetSignatureStatuses, status);
            }
        }
        let sends = Arc::default();
        let sender = UnconfirmedRpc {
            sender: MockSender::new_with_mocks_map("succeeds", mocks),
            checked: Default::default(),
            lost_replies,
            sends: Arc::clone(&sends),
        };
        let config = RpcClientConfig::with_commitment(CommitmentConfig::confirmed());
        let rpc = RpcClient::new_sender(sender, config);
        ctx.intent_client = crate::execution::client::IntentExecutionClient::new(rpc.into(), 0);
        let mut report = IntentExecutionReport::default();
        // Interrupt the first backoff after a lost reply.
        let tasks = if timeout { vec![commit(), action()] } else { vec![commit()] };
        let plan = strategy(tasks).into();
        TransactionExecutor::new(&ctx, &mut report, 42, &[ACCOUNT], plan)
            .execute(&mut Retry::default(), || {
                timeout.then_some(Duration::from_millis(10))
            })
            .await
            .unwrap();
        if timeout {
            assert!(matches!(
                ctx.actions_callback_executor.0.lock().unwrap().as_slice(),
                [(None, Err(ActionError::TimeoutError), _)]
            ));
        }

        // A landed transaction is not resent; an expired one reuses its reserved ID.
        let prepared = ctx.transaction_preparator.prepared.lock().unwrap();
        assert_eq!(prepared.len(), 1);
        let stages = ctx.outbox_client.stages.lock().unwrap();
        let replaced = expired && status != LANDED;
        assert_eq!(stages.len(), if replaced { 2 } else { 1 });
        if !expired {
            let sends = sends.lock().unwrap();
            assert_eq!(
                sends.len(),
                if status == LANDED { 1 } else { lost_replies + 1 }
            );
            assert!(sends.iter().all(|bytes| bytes == &sends[0]));
        }
        if replaced {
            use program::outbox::ExecutionStage::SingleStage;
            let [SingleStage(first), SingleStage(second)] = stages.as_slice() else {
                panic!()
            };
            assert_ne!(first.blockhash, second.blockhash);
            assert_ne!(first.signature, second.signature);
        }
        assert_eq!(prepared[0].len(), if timeout { 2 } else { 1 });
        assert!(matches!(&prepared[0][0], Task::CommitFinalize(task) if task.commit_id == 2));
    }
}

#[tokio::test]
async fn recovery_preserves_progress_and_resources() {
    let nonce_error = format!(
        r#"{{"InstructionError":[{},{{"Custom":{}}}]}}"#,
        TransactionUtils::COMPUTE_BUDGET_INSTRUCTION_COUNT,
        delegation_program_api::error::DlpError::NonceOutOfOrder as u32
    );
    // A rejected reserved ID must stop execution without renumbering or rebuilding.
    for (steps, error) in [
        (vec![Preparation::Fail], None),
        (vec![Preparation::Ready], Some(nonce_error.as_str())),
        (vec![Preparation::Ready, Preparation::Fail], None),
    ] {
        let expected_preparations = steps.len();
        let executor = executor(steps, error).await;
        let mut report = IntentExecutionReport::default();
        let result = TransactionExecutor::new(
            &executor,
            &mut report,
            42,
            &[ACCOUNT],
            split(vec![undelegate(), action()]),
        )
        .execute(&mut Retry::default(), || Some(Duration::from_secs(60)))
        .await;
        if error.is_some() {
            assert!(
                matches!(
                    result,
                    Err(IntentExecutorError::FailedExecution(
                        TransactionExecutionError::CommitIDError(_, _)
                    ))
                ),
                "{result:?}"
            );
        } else {
            assert!(
                matches!(result, Err(IntentExecutorError::FailedPreparation(_))),
                "{result:?}"
            );
        }
        {
            let prepared = executor.transaction_preparator.prepared.lock().unwrap();
            assert_eq!(prepared.len(), expected_preparations);
            assert!(
                matches!(prepared[0].as_slice(), [Task::CommitFinalize(task)] if task.commit_id == 2)
            );
            if expected_preparations == 2 {
                assert!(matches!(
                    prepared[1].as_slice(),
                    [Task::Undelegate(_), Task::BaseAction(_)]
                ));
            }
            let callbacks = executor.actions_callback_executor.0.lock().unwrap();
            assert_eq!(callbacks.len(), usize::from(expected_preparations == 2));
            assert_eq!(report.cleanup.len(), expected_preparations);
            assert_eq!(report.cleanup[0].buffers[0].pubkey, ACCOUNT);
            assert_eq!(report.cleanup[0].buffers[0].commit_id, 2);
            assert!(
                report
                    .cleanup
                    .iter()
                    .all(|resources| resources.alt_reservation.contains(&RESERVED_ALT_KEY))
            );
        }
        clean(
            executor.signer(),
            &executor.transaction_preparator,
            report.cleanup,
            false,
        )
        .await
        .unwrap();
        assert!(
            executor
                .transaction_preparator
                .cleaned
                .lock()
                .unwrap()
                .iter()
                .all(|(_, close_buffers)| !close_buffers)
        );
    }

    // Rejected actions and undelegations can leave commits or follow-up work.
    // Action-only intents must fail without sending a replacement transaction.
    let failed = &[(0, false)][..];
    for (tasks, confirmed, failed_task, succeeds, remaining, expected_callbacks) in [
        (vec![commit(), action()], false, 1, true, Some(1), failed),
        (vec![action()], false, 0, false, None, failed),
        (vec![undelegate(), action()], true, 1, true, Some(1), failed),
        (vec![action()], true, 0, true, None, failed),
        (
            vec![commit(), undelegate(), action()],
            false,
            1,
            true,
            Some(1),
            failed,
        ),
        (vec![undelegate(), action()], true, 0, false, None, failed),
        (
            vec![commit(), action(), undelegate(), action()],
            false,
            2,
            true,
            Some(2),
            &[(1, false), (0, true)],
        ),
    ] {
        let callback_destinations: Vec<_> = tasks
            .iter()
            .filter_map(|task| match task {
                Task::BaseAction(task) => {
                    Some(task.action().callback.as_ref().unwrap().destination_program)
                }
                _ => None,
            })
            .collect();
        let undelegation_failed = matches!(tasks[failed_task], Task::Undelegate(_));
        let instruction = TransactionUtils::COMPUTE_BUDGET_INSTRUCTION_COUNT as usize + failed_task;
        let error = format!(r#"{{"InstructionError":[{instruction},{{"Custom":1}}]}}"#);
        let mut ctx = executor(vec![], Some(&error)).await;
        let has_commits = tasks.iter().any(|task| matches!(task, Task::CommitFinalize(_)));
        if !has_commits {
            let outbox = Arc::new(RecordingOutbox::default());
            ctx.context.outbox_client = outbox.clone();
            ctx.outbox_client = outbox;
        }
        let mut report = IntentExecutionReport::default();
        let earlier_commit = Signature::new_unique();
        let mut strategy = strategy(tasks);
        strategy.uniqueness_nonce = Some(42);
        let runner = if confirmed {
            TransactionExecutor::resume_follow_up(&ctx, &mut report, 42, earlier_commit, strategy)
        } else {
            TransactionExecutor::new(
                &ctx,
                &mut report,
                42,
                if has_commits { &[ACCOUNT] } else { &[] },
                strategy.into(),
            )
        };
        let result = runner.execute(&mut Retry::default(), || Some(Duration::from_secs(60))).await;
        assert_eq!(
            result.is_ok(),
            succeeds,
            "confirmed={confirmed}, task={failed_task}: {result:?}"
        );
        assert_eq!(
            report.progress.confirmed_commit,
            confirmed.then_some(earlier_commit)
        );
        {
            let callbacks = ctx.actions_callback_executor.0.lock().unwrap();
            assert_eq!(callbacks.len(), expected_callbacks.len());
            for ((signature, result, destination), &(index, succeeds)) in
                callbacks.iter().zip(expected_callbacks)
            {
                assert_eq!(*destination, callback_destinations[index]);
                assert_eq!(result.is_ok(), succeeds);
                if undelegation_failed && !succeeds {
                    assert!(matches!(result, Err(ActionError::IntentFailedError(_))));
                    assert_eq!(
                        *signature,
                        Some(
                            ctx.outbox_client.stages.lock().unwrap()[0]
                                .pending_transaction()
                                .signature
                        )
                    );
                }
            }
        }
        {
            let prepared = ctx.transaction_preparator.prepared.lock().unwrap();
            assert_eq!(prepared.len(), 1 + usize::from(remaining.is_some()));
            if let Some(remaining) = remaining {
                assert_eq!(prepared[1].len(), remaining);
                if confirmed {
                    assert!(matches!(prepared[1][0], Task::Undelegate(_)));
                } else {
                    assert!(matches!(prepared[1][0], Task::CommitFinalize(_)));
                }
            }
            assert_eq!(report.cleanup.len(), prepared.len());
        }
        clean(
            ctx.signer(),
            &ctx.transaction_preparator,
            report.cleanup,
            succeeds,
        )
        .await
        .unwrap();
        let cleaned = ctx.transaction_preparator.cleaned.lock().unwrap();
        assert!(cleaned.iter().all(|(resources, close_buffers)| {
            *close_buffers == succeeds
                && resources.uniqueness_nonce == Some(42)
                && resources.alt_reservation.contains(&RESERVED_ALT_KEY)
        }));
        assert_eq!(
            cleaned.iter().map(|(resources, _)| resources.buffers.len()).sum::<usize>(),
            usize::from(has_commits)
        );
    }

    // Exercise real reservation counts: failed and cancelled preparation must
    // release only what it acquired, without consuming another intent's hold.
    use crate::execution::preparation::{Preparator, cleanup_resources::CleanupResources};
    let authority = solana_keypair::Keypair::new();
    let rpc = MagicblockRpcClient::from(RpcClient::new_mock("succeeds".to_owned()));
    let tables = table_mania::TableMania::new(rpc.clone(), authority.pubkey());
    let shared = HashSet::from([RESERVED_ALT_KEY]);
    let mut other_intent = HashSet::new();
    tables.reserve_pubkeys(&authority, &shared, &mut other_intent).await.unwrap();

    let mut resources = Vec::new();
    for _ in 0..2 {
        let cleanup = resources.push_mut(CleanupResources::default());
        tables
            .reserve_pubkeys(&authority, &shared, &mut cleanup.alt_reservation)
            .await
            .unwrap();
    }
    let requested = HashSet::from([RESERVED_ALT_KEY, Pubkey::new_unique()]);
    let failed = resources.push_mut(CleanupResources::default());
    assert!(
        tables
            .reserve_pubkeys(
                &solana_keypair::Keypair::new(),
                &requested,
                &mut failed.alt_reservation
            )
            .await
            .is_err()
    );
    assert_eq!(failed.alt_reservation, shared);

    let cancelled = resources.push_mut(CleanupResources::default());
    let locked_tables = tables.active_tables.read().await;
    // Existing keys can be reserved under the read lock. Adding the missing key
    // waits for the write lock, giving cancellation a deterministic boundary.
    assert!(
        timeout(
            Duration::from_millis(1),
            tables.reserve_pubkeys(&authority, &requested, &mut cancelled.alt_reservation),
        )
        .await
        .is_err()
    );
    // A timed-out release must not consume the other intent's reservation
    // when the same keys are released again during final cleanup.
    assert!(
        timeout(Duration::from_millis(1), tables.release_pubkeys(&shared))
            .await
            .is_err()
    );
    drop(locked_tables);
    assert_eq!(cancelled.alt_reservation, shared);
    assert_eq!(tables.get_pubkey_refcount(&RESERVED_ALT_KEY).await, Some(5));

    let preparator = Preparator::new(rpc, tables.clone(), crate::ComputeBudgetConfig::new(0));
    clean(&authority, &preparator, resources, false).await.unwrap();
    assert_eq!(tables.get_pubkey_refcount(&RESERVED_ALT_KEY).await, Some(1));
    assert_eq!(tables.released_tables_count().await, 0);
    let active = tables.active_table_addresses().await;
    tables.release_pubkeys(&other_intent).await;
    assert_eq!(tables.active_tables_count().await, 0);
    assert_eq!(tables.released_table_addresses().await, active);
}
