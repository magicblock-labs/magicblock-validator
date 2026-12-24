#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use keeper::testkit::{load_v42_lamports, store_v42};
use setup::{PROGRAM_ID, RpcTestEnv, remote_account_claims_header, transfer};
use solana_account_decoder::UiAccountEncoding;
use solana_hash::Hash as BlockHash;
use solana_message::VersionedMessage;
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::GetConfirmedSignaturesForAddress2Config;
use solana_rpc_client_api::{
    client_error::ErrorKind,
    config::{
        RpcSendTransactionConfig, RpcSimulateTransactionAccountsConfig,
        RpcSimulateTransactionConfig,
    },
    request::RpcError,
};
use solana_signature::Signature;
use solana_transaction_error::TransactionError;
use solana_transaction_status::UiTransactionEncoding;
use v42_calculator_interface::builder::Expr;

mod setup;

// --- sendTransaction Tests ---

/// Verifies that a simple, valid transaction is successfully processed.
#[tokio::test]
async fn test_send_transaction_success() {
    let env = RpcTestEnv::new().await;
    let (transfer_tx, sender, recipient) = env.rpc_transfer(RpcTestEnv::TRANSFER_AMOUNT);
    let sender_before = load_v42_lamports(&env.engine, sender).unwrap();
    let recipient_before = load_v42_lamports(&env.engine, recipient).unwrap();
    let config = RpcSendTransactionConfig {
        encoding: Some(UiTransactionEncoding::Base58),
        ..Default::default()
    };

    let signature = env
        .rpc
        .send_transaction_with_config(&transfer_tx, config)
        .await
        .expect("send_transaction failed for a valid transaction");

    assert!(
        matches!(
            env.engine.transactions().status(signature).await,
            Ok(Some(status)) if status.result.is_ok()
        ),
        "transaction should have executed successfully"
    );

    assert_eq!(
        load_v42_lamports(&env.engine, sender),
        Some(sender_before - RpcTestEnv::TRANSFER_AMOUNT),
        "sender account balance was not properly debited"
    );
    assert_eq!(
        load_v42_lamports(&env.engine, recipient),
        Some(recipient_before + RpcTestEnv::TRANSFER_AMOUNT),
        "recipient account balance was not properly credited"
    );
}

#[tokio::test]
async fn test_send_transaction_emits_remote_account_claims_header_zero() {
    let env = RpcTestEnv::new().await;
    let (transaction, _, _) = env.rpc_transfer(RpcTestEnv::TRANSFER_AMOUNT);
    let encoded =
        bs58::encode(wincode::serialize(&transaction).expect("transaction should serialize"))
            .into_string();
    let request = json::json!({
        "jsonrpc": "2.0",
        "method": "sendTransaction",
        "params": [encoded],
        "id": 1,
    });

    let response = reqwest::Client::new()
        .post(env.rpc.url())
        .json(&request)
        .send()
        .await
        .expect("sendTransaction HTTP request should succeed");

    assert!(response.status().is_success());
    assert_eq!(remote_account_claims_header(&response), 0);
    let body: json::Value = json::from_str(
        &response.text().await.expect("sendTransaction response body should decode"),
    )
    .expect("sendTransaction response body should be valid JSON");
    assert!(
        body["result"].is_string(),
        "response should contain signature"
    );
}

/// Verifies the higher-level `send_and_confirm_transaction` method works correctly,
/// particularly with preflight checks skipped.
#[tokio::test]
async fn test_send_and_confirm_transaction_success() {
    let env = RpcTestEnv::new().await;
    let (transfer_tx, _, _) = env.rpc_transfer(RpcTestEnv::TRANSFER_AMOUNT);
    let config = RpcSendTransactionConfig {
        skip_preflight: true, // Test with preflight checks disabled
        encoding: Some(UiTransactionEncoding::Base64),
        ..Default::default()
    };

    let signature = env
        .rpc
        .send_and_confirm_transaction_with_spinner_and_config(
            &transfer_tx,
            Default::default(),
            config,
        )
        .await
        .expect("send_and_confirm_transaction failed");

    assert!(
        matches!(
            env.engine.transactions().status(signature).await,
            Ok(Some(status)) if status.result.is_ok()
        ),
        "transaction should have executed successfully"
    );
}

/// Verifies an invalid blockhash is rejected without retaining an execution status.
#[tokio::test]
async fn test_send_transaction_with_invalid_blockhash() {
    let env = RpcTestEnv::new().await;
    let (mut transfer_tx, _, _) = env.rpc_transfer(RpcTestEnv::TRANSFER_AMOUNT);
    let blockhash = BlockHash::new_unique();
    transfer_tx.sign(&[env.engine.signer()], blockhash);
    let signature = transfer_tx.signatures[0];

    let error = env
        .rpc
        .send_transaction(&transfer_tx)
        .await
        .expect_err("transaction with an invalid blockhash should fail");

    assert!(
        error.to_string().contains(&TransactionError::BlockhashNotFound.to_string()),
        "expected a blockhash rejection, got {error}"
    );
    assert!(
        matches!(env.engine.transactions().status(signature).await, Ok(None)),
        "admission rejection should not retain an execution status"
    );
}

/// Verifies a transaction with an invalid signature is rejected.
#[tokio::test]
async fn test_send_transaction_with_invalid_signature() {
    let env = RpcTestEnv::new().await;
    let (mut transfer_tx, _, _) = env.rpc_transfer(RpcTestEnv::TRANSFER_AMOUNT);
    let signature = Signature::new_unique();
    transfer_tx.signatures[0] = signature; // Use a bogus signature
    let config = RpcSendTransactionConfig {
        skip_preflight: true, // Skip preflight to test deeper validation
        ..Default::default()
    };

    let result = env.rpc.send_transaction_with_config(&transfer_tx, config).await;

    assert!(
        result.is_err(),
        "transaction with an invalid signature should fail"
    );
    assert!(
        !matches!(
            env.engine.transactions().status(signature).await,
            Ok(Some(_))
        ),
        "failed transaction should not be persisted"
    );
}

// --- simulateTransaction Tests ---

/// Verifies a valid transaction can be successfully simulated without changing state.
#[tokio::test]
async fn test_simulate_transaction_success() {
    let env = RpcTestEnv::new().await;
    let (transfer_tx, sender, recipient) = env.rpc_transfer(RpcTestEnv::TRANSFER_AMOUNT);
    let signature = transfer_tx.signatures[0];
    let sender_before = load_v42_lamports(&env.engine, sender);
    let recipient_before = load_v42_lamports(&env.engine, recipient);

    let result = env
        .rpc
        .simulate_transaction(&transfer_tx)
        .await
        .expect("simulate_transaction request failed")
        .value;

    assert!(
        !matches!(
            env.engine.transactions().status(signature).await,
            Ok(Some(_))
        ),
        "simulated transaction should not be persisted"
    );
    assert!(
        result.err.is_none(),
        "valid transaction simulation should not produce an error"
    );
    assert!(
        result.units_consumed.unwrap_or_default() > 0,
        "simulation should consume compute units"
    );

    // Critically, verify account balances were not affected.
    assert_eq!(
        load_v42_lamports(&env.engine, sender),
        sender_before,
        "sender balance should not change after simulation"
    );
    assert_eq!(
        load_v42_lamports(&env.engine, recipient),
        recipient_before,
        "recipient balance should not change after simulation"
    );
}

#[tokio::test]
async fn test_simulate_transaction_emits_remote_account_claims_header_zero() {
    let env = RpcTestEnv::new().await;
    let (transaction, _, _) = env.rpc_transfer(RpcTestEnv::TRANSFER_AMOUNT);
    let encoded =
        bs58::encode(wincode::serialize(&transaction).expect("transaction should serialize"))
            .into_string();
    let request = json::json!({
        "jsonrpc": "2.0",
        "method": "simulateTransaction",
        "params": [encoded],
        "id": 1,
    });

    let response = reqwest::Client::new()
        .post(env.rpc.url())
        .json(&request)
        .send()
        .await
        .expect("simulateTransaction HTTP request should succeed");

    assert!(response.status().is_success());
    assert_eq!(remote_account_claims_header(&response), 0);
    let body: json::Value = json::from_str(
        &response.text().await.expect("simulateTransaction response body should decode"),
    )
    .expect("simulateTransaction response body should be valid JSON");
    assert!(body["result"].is_object(), "response should contain result");
}

#[tokio::test]
async fn test_simulate_transaction_with_requested_accounts_emits_remote_account_claims_header_zero()
{
    let env = RpcTestEnv::new().await;
    let (transaction, sender, recipient) = env.rpc_transfer(RpcTestEnv::TRANSFER_AMOUNT);
    let encoded =
        bs58::encode(wincode::serialize(&transaction).expect("transaction should serialize"))
            .into_string();
    let request = json::json!({
        "jsonrpc": "2.0",
        "method": "simulateTransaction",
        "params": [
            encoded,
            {
                "accounts": {
                    "encoding": "base64",
                    "addresses": [
                        sender.to_string(),
                        recipient.to_string(),
                        PROGRAM_ID.to_string()
                    ]
                }
            }
        ],
        "id": 1,
    });

    let response = reqwest::Client::new()
        .post(env.rpc.url())
        .json(&request)
        .send()
        .await
        .expect("simulateTransaction HTTP request should succeed");

    assert!(response.status().is_success());
    assert_eq!(remote_account_claims_header(&response), 0);
    let body: json::Value = json::from_str(
        &response.text().await.expect("simulateTransaction response body should decode"),
    )
    .expect("simulateTransaction response body should be valid JSON");
    assert!(body["result"].is_object(), "response should contain result");
}

#[tokio::test]
async fn test_simulate_transaction_returns_requested_accounts() {
    let env = RpcTestEnv::new().await;
    let (transfer_tx, sender, recipient) = env.rpc_transfer(RpcTestEnv::TRANSFER_AMOUNT);
    let sender_before = load_v42_lamports(&env.engine, sender).unwrap();
    let recipient_before = load_v42_lamports(&env.engine, recipient).unwrap();
    let config = RpcSimulateTransactionConfig {
        accounts: Some(RpcSimulateTransactionAccountsConfig {
            encoding: Some(UiAccountEncoding::Base64),
            addresses: vec![sender.to_string(), recipient.to_string(), PROGRAM_ID.to_string()],
        }),
        ..Default::default()
    };

    let result = env
        .rpc
        .simulate_transaction_with_config(&transfer_tx, config)
        .await
        .expect("simulate_transaction request failed")
        .value;
    let accounts = result.accounts.expect("accounts should be returned");

    assert_eq!(accounts.len(), 3, "unexpected account count");
    assert_eq!(
        accounts[0].as_ref().map(|account| account.lamports),
        Some(sender_before - RpcTestEnv::TRANSFER_AMOUNT),
        "sender should reflect the simulated transfer",
    );
    assert_eq!(
        accounts[1].as_ref().map(|account| account.lamports),
        Some(recipient_before + RpcTestEnv::TRANSFER_AMOUNT),
        "recipient should reflect the simulated transfer",
    );
    assert!(
        accounts[2].is_some(),
        "program account should be returned for requested addresses"
    );
}

/// Verifies simulation honors signature verification and replacement blockhash options.
#[tokio::test]
async fn test_simulate_transaction_with_config_options() {
    let env = RpcTestEnv::new().await;

    // Replacing the blockhash invalidates the original signature, so this must
    // run with signature verification disabled.
    // Test `replace_recent_blockhash: true`
    {
        let (mut transfer_tx, _, _) = env.rpc_transfer(RpcTestEnv::TRANSFER_AMOUNT);
        let bogus_blockhash = BlockHash::new_unique();
        transfer_tx.message.recent_blockhash = bogus_blockhash;

        let config = RpcSimulateTransactionConfig {
            sig_verify: false,
            replace_recent_blockhash: true,
            ..Default::default()
        };
        let result = env
            .rpc
            .simulate_transaction_with_config(&transfer_tx, config)
            .await
            .expect("simulation with blockhash replacement failed")
            .value;

        assert!(
            result.err.is_none(),
            "simulation with replaced blockhash should succeed"
        );
        assert!(
            result
                .replacement_blockhash
                .map(|bh| bh.blockhash != bogus_blockhash.to_string())
                .unwrap_or(false),
            "blockhash must have been replaced with a recent one"
        );
    }

    // Test `sig_verify: false`
    {
        let (mut transfer_tx, _, _) = env.rpc_transfer(RpcTestEnv::TRANSFER_AMOUNT);
        transfer_tx.signatures[0] = Signature::new_unique(); // Invalid signature

        let config = RpcSimulateTransactionConfig {
            sig_verify: false, // Skip signature verification
            ..Default::default()
        };
        let result = env
            .rpc
            .simulate_transaction_with_config(&transfer_tx, config)
            .await
            .expect("simulation with sig_verify=false failed")
            .value;

        assert!(
            result.err.is_none(),
            "simulation without signature verification should succeed"
        );

        for (replace_recent_blockhash, expected) in [
            (false, "transaction verification error"),
            (
                true,
                "sigVerify may not be used with replaceRecentBlockhash",
            ),
        ] {
            let config = RpcSimulateTransactionConfig {
                sig_verify: true,
                replace_recent_blockhash,
                ..Default::default()
            };
            let error = env
                .rpc
                .simulate_transaction_with_config(&transfer_tx, config)
                .await
                .expect_err("invalid signature or incompatible options must be rejected");
            assert!(
                error.to_string().contains(expected),
                "expected {expected}: {error}"
            );
        }
    }
}

/// Verifies that simulating an invalid transaction correctly returns an error.
#[tokio::test]
async fn test_simulate_transaction_failure() {
    let env = RpcTestEnv::new().await;

    // Test with an instruction that is guaranteed to fail (e.g., insufficient funds).
    let sender = store_v42(&env.engine, 0, solana_account::AccountMode::Magic);
    let recipient = store_v42(&env.engine, 0, solana_account::AccountMode::Magic);
    let amount = load_v42_lamports(&env.engine, sender).unwrap() + 1;
    let failing_tx = env.rpc_transaction(&[transfer(sender, recipient, amount)]);
    let result = env
        .rpc
        .simulate_transaction(&failing_tx)
        .await
        .expect("simulate_transaction request itself should not fail")
        .value;

    assert!(
        result.err.is_some(),
        "invalid transaction simulation should have returned an error"
    );
}

// --- requestAirdrop & getFeeForMessage Tests ---

/// Verifies that airdrops correctly fund an account.
#[tokio::test]
async fn test_request_airdrop() {
    let env = RpcTestEnv::new().await;
    let recipient = Pubkey::new_unique();
    let airdrop_amount = RpcTestEnv::TOKEN_AMOUNT / 10;

    let result = env.rpc.request_airdrop(&recipient, airdrop_amount).await;

    // TODO: restore the behavior, once the airdrops are enabled again
    assert!(result.is_err(), "airdrop transaction should have failed");
}

/// Verifies that `get_fee_for_message` returns the protocol's fixed zero fee.
#[tokio::test]
async fn test_get_fee_for_message() {
    let env = RpcTestEnv::new().await;
    let (transfer_tx, _, _) = env.rpc_transfer(RpcTestEnv::TRANSFER_AMOUNT);

    let fee = env
        .rpc
        .get_fee_for_versioned_message(&VersionedMessage::Legacy(transfer_tx.message))
        .await
        .expect("get_fee_for_message failed");

    assert_eq!(fee, 0);
}

// --- Signature and Transaction History Tests ---

/// Verifies `get_signature_statuses` for successful, failed, and non-existent transactions.
#[tokio::test]
async fn test_get_signature_statuses() {
    let env = RpcTestEnv::new().await;
    let sig_success = env.execute_write().await;
    let sig_fail = env.execute_failing_transfer().await;
    let sig_nonexistent = Signature::new_unique();

    let statuses = env
        .rpc
        .get_signature_statuses(&[sig_success, sig_fail, sig_nonexistent])
        .await
        .expect("get_signature_statuses request failed")
        .value;

    assert_eq!(
        statuses.len(),
        3,
        "should return status for all 3 signatures"
    );

    let status_success = statuses[0].clone().unwrap();
    assert_eq!(status_success.status, Ok(()));

    let status_fail = statuses[1].clone().unwrap();
    assert!(status_fail.status.is_err());

    assert!(
        statuses[2].is_none(),
        "status for non-existent signature should be None"
    );
}

/// Verifies `get_signatures_for_address` finds all relevant transactions.
#[tokio::test]
async fn test_get_signatures_for_address() {
    let env = RpcTestEnv::new().await;
    let signature1 = env.execute_write().await;
    let signature2 = env.execute_write().await;
    env.engine.sync().await;

    let signatures = env
        .rpc
        .get_signatures_for_address(&PROGRAM_ID)
        .await
        .expect("get_signatures_for_address failed");

    assert!(signatures.len() >= 2, "should find at least two signatures");
    let sig_strings: Vec<_> = signatures.iter().map(|s| s.signature.clone()).collect();
    assert!(sig_strings.contains(&signature1.to_string()));
    assert!(sig_strings.contains(&signature2.to_string()));
}

/// Completion stays discoverable after closure, and rejected receipts keep the outbox.
#[tokio::test]
async fn settlement_receipt_history_survives_outbox_closure() {
    use engine::testkit::{Pacing, TestEngine};
    use keeper::testkit::{Dirs, keeper_builder};
    use mbv_core::intent::{MagicIntentBundle, outbox::outbox_intent_pda_with_bump};
    use program::{
        OUTBOX_INTENT_PROGRAM_ID, SentCommit, instruction::OutboxIntentInstruction,
        instruction_utils::InstructionUtils, magic_scheduled_base_intent::ScheduledIntentBundle,
        magicblock_processor::OutboxIntentEntrypoint, outbox_intent_bundles::OutboxIntentBundle,
    };
    use solana_account::{AccountBuilder, AccountMode};
    use solana_instruction::Instruction;
    use solana_program_runtime::solana_sbpf::program::BuiltinFunctionDefinition;

    let receipt = SentCommit {
        intent_id: 42,
        payer: Pubkey::new_unique(),
        chain_signatures: vec![Signature::new_unique()],
        // Larger than the old, fixed-size notification.
        patched_errors: vec!["diagnostic ".repeat(200)],
        ..Default::default()
    };
    let (outbox, bump) = outbox_intent_pda_with_bump(receipt.intent_id);
    let bundle = OutboxIntentBundle::accepted(
        ScheduledIntentBundle {
            intent_id: receipt.intent_id,
            slot: receipt.slot,
            blockhash: receipt.blockhash,
            payer: receipt.payer,
            intent_bundle: MagicIntentBundle::default(),
        },
        bump,
    );
    let dirs = Dirs::default();
    let mut builder = keeper_builder(&dirs);
    builder.builtins.insert(
        OUTBOX_INTENT_PROGRAM_ID,
        (OutboxIntentEntrypoint::vm, OutboxIntentEntrypoint::codegen),
    );
    builder.possibly_missing_accounts.insert(
        outbox,
        AccountBuilder::default()
            .data(bundle.try_to_bytes().unwrap())
            .owner(OUTBOX_INTENT_PROGRAM_ID)
            .mode(AccountMode::Magic)
            .build(),
    );
    let env =
        RpcTestEnv::with_engine(TestEngine::from_builder(dirs, builder, Pacing::External).await)
            .await;
    let original = env.engine.get_account(outbox).unwrap();

    let mut oversized = receipt.clone();
    oversized.patched_errors = vec![String::new()];
    let overhead = wincode::serialized_size(&OutboxIntentInstruction::ScheduledCommitSent(
        oversized.clone(),
    ))
    .unwrap() as usize;
    oversized.patched_errors[0] = "x".repeat(u16::MAX as usize - overhead);
    // The instruction fits, but the signed transaction exceeds Engine's wire limit.
    let ix = InstructionUtils::scheduled_commit_sent_instruction(
        env.engine.authority(),
        oversized.clone(),
    )
    .unwrap();
    assert!(env.engine.transaction(&[ix]).is_err());
    // Exceeding the instruction's own length limit must also return an error,
    // before reaching Solana's signing path (which would panic).
    oversized.patched_errors[0].push('x');
    assert!(
        InstructionUtils::scheduled_commit_sent_instruction(env.engine.authority(), oversized)
            .is_err()
    );
    assert_eq!(env.engine.get_account(outbox), Some(original.clone()));

    let ix = InstructionUtils::scheduled_commit_sent_instruction(
        env.engine.authority(),
        receipt.clone(),
    )
    .unwrap();
    let failed = env.rpc_transaction(&[
        ix.clone(),
        Instruction {
            program_id: OUTBOX_INTENT_PROGRAM_ID,
            accounts: vec![],
            data: vec![255],
        },
    ]);
    assert!(env.engine.execute(failed).await.is_err());
    assert_eq!(env.engine.get_account(outbox), Some(original));

    let tx = env.rpc_transaction(&[ix]);
    let signature = tx.signatures[0];
    env.engine.execute(tx).await.unwrap();
    env.engine.sync().await;
    assert!(env.engine.get_account(outbox).is_none());

    let history = env.rpc.get_signatures_for_address(&outbox).await.unwrap();
    assert!(
        history
            .iter()
            .any(|entry| entry.signature == signature.to_string() && entry.err.is_none())
    );
    assert!(history.iter().any(|entry| entry.err.is_some()));
    let completed = env
        .rpc
        .get_transaction(&signature, UiTransactionEncoding::Base64)
        .await
        .unwrap();
    let meta = completed.transaction.meta.unwrap();
    assert!(meta.err.is_none());
    let logs = meta.log_messages.unwrap();
    assert!(logs.contains(&format!(
        "Settlement receipt signature[0]: {}",
        receipt.chain_signatures[0]
    )));
    let recorded = completed.transaction.transaction.decode().unwrap();
    let payload: OutboxIntentInstruction =
        wincode::deserialize(&recorded.message.instructions()[0].data).unwrap();
    assert_eq!(
        payload,
        OutboxIntentInstruction::ScheduledCommitSent(receipt)
    );
}

/// Verifies pagination (`before` and `until`) for `get_signatures_for_address`.
#[tokio::test]
async fn test_get_signatures_for_address_pagination() {
    let env = RpcTestEnv::new().await;
    let mut signatures = Vec::new();
    for _ in 0..5 {
        signatures.push(env.execute_write().await);
    }
    env.engine.sync().await;

    // Test `before`: Get 2 signatures that occurred before the 4th transaction.
    let config_before = GetConfirmedSignaturesForAddress2Config {
        before: Some(signatures[3]), // 4th signature
        limit: Some(2),
        ..Default::default()
    };
    let result_before = env
        .rpc
        .get_signatures_for_address_with_config(&PROGRAM_ID, config_before)
        .await
        .unwrap();

    assert_eq!(result_before.len(), 2);
    assert_eq!(result_before[0].signature, signatures[2].to_string()); // 3rd tx
    assert_eq!(result_before[1].signature, signatures[1].to_string()); // 2nd tx

    // Test `until`: Get all signatures that occurred after the 2nd transaction.
    let config_until = GetConfirmedSignaturesForAddress2Config {
        until: Some(signatures[1]), // 2nd signature
        limit: Some(20),
        ..Default::default()
    };
    let result_until = env
        .rpc
        .get_signatures_for_address_with_config(&PROGRAM_ID, config_until)
        .await
        .unwrap();

    assert_eq!(result_until.len(), 3);
    assert_eq!(result_until[0].signature, signatures[4].to_string()); // 5th tx
    assert_eq!(result_until[1].signature, signatures[3].to_string()); // 4th tx
    assert_eq!(result_until[2].signature, signatures[2].to_string()); // 3rd tx
}

/// Verifies `get_signatures_for_address` rejects limits outside `1..=1000` like Agave.
#[tokio::test]
async fn test_get_signatures_for_address_invalid_limit() {
    let env = RpcTestEnv::new().await;
    env.execute_write().await;
    env.engine.sync().await;

    for limit in [0, 1_001] {
        let config = GetConfirmedSignaturesForAddress2Config {
            limit: Some(limit),
            ..Default::default()
        };
        let error = env
            .rpc
            .get_signatures_for_address_with_config(&PROGRAM_ID, config)
            .await
            .unwrap_err();
        match error.kind() {
            ErrorKind::RpcError(RpcError::RpcResponseError { code, message, .. }) => {
                assert_eq!(*code, -32602);
                assert!(message.ends_with("Invalid limit; max 1000"), "{message}");
            }
            other => panic!("unexpected error for limit {limit}: {other:?}"),
        }
    }

    let config = GetConfirmedSignaturesForAddress2Config {
        limit: Some(1_000),
        ..Default::default()
    };
    let signatures = env
        .rpc
        .get_signatures_for_address_with_config(&PROGRAM_ID, config)
        .await
        .unwrap();
    assert!(!signatures.is_empty());
}

/// Verifies `get_transaction` for both successful and failed transactions.
#[tokio::test]
async fn test_get_transaction() {
    // Test successful transaction
    let env = RpcTestEnv::new().await;
    let initial_slot = env.engine.blocks().current_slot();
    let success_sig = env.execute_write().await;
    env.engine.sync().await;
    let transaction = env
        .rpc
        .get_transaction(&success_sig, UiTransactionEncoding::Base64)
        .await
        .expect("getTransaction request failed");
    assert_eq!(transaction.slot, initial_slot);
    assert_eq!(transaction.transaction.meta.unwrap().err, None);

    // Test failed transaction
    let fail_sig = env.execute_failing_transfer().await;
    env.engine.sync().await;
    let transaction = env
        .rpc
        .get_transaction(&fail_sig, UiTransactionEncoding::Base64)
        .await
        .expect("getTransaction request failed");
    assert!(transaction.transaction.meta.unwrap().err.is_some());
}

/// With `innerInstructions: true`, CPIs are reported like Agave reports them: with the
/// program and account addresses resolved (`programId`, `accounts`), not in the compiled
/// form (`programIdIndex`, account indices) that @solana/web3.js rejects.
#[tokio::test]
async fn test_simulate_transaction_inner_instructions_resolve_addresses() {
    let env = RpcTestEnv::new().await;
    let output = store_v42(&env.engine, 0, solana_account::AccountMode::Magic);
    // The v42 program invokes itself once.
    let transaction = env.rpc_transaction(&[Expr::lit(7).cpi().compose(output, &[])]);
    let encoded =
        bs58::encode(wincode::serialize(&transaction).expect("transaction should serialize"))
            .into_string();
    let request = json::json!({
        "jsonrpc": "2.0",
        "method": "simulateTransaction",
        "params": [encoded, { "innerInstructions": true }],
        "id": 1,
    });

    let response = reqwest::Client::new()
        .post(env.rpc.url())
        .json(&request)
        .send()
        .await
        .expect("simulateTransaction HTTP request should succeed");
    let body: json::Value = json::from_str(
        &response.text().await.expect("simulateTransaction response body should decode"),
    )
    .expect("simulateTransaction response body should be valid JSON");

    let value = &body["result"]["value"];
    assert!(
        value["err"].is_null(),
        "the CPI simulation should succeed: {body}"
    );
    let instruction = &value["innerInstructions"][0]["instructions"][0];
    assert_eq!(
        instruction["programId"],
        json::json!(PROGRAM_ID.to_string()),
        "the inner instruction should name its program: {instruction}"
    );
    assert!(
        instruction["accounts"]
            .as_array()
            .is_some_and(|accounts| accounts.contains(&json::json!(output.to_string()))),
        "the inner instruction should list account addresses: {instruction}"
    );
}
