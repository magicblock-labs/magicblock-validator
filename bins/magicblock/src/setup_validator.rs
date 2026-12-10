use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use config::LeaderParams;
use delegation_program_api::{
    instruction_builder::{delegate_magic_fee_vault, init_magic_fee_vault},
    pda::{
        delegation_metadata_pda_from_delegated_account,
        delegation_record_pda_from_delegated_account, magic_fee_vault_pda_from_validator,
        validator_fees_vault_pda_from_validator,
    },
    state::{DelegationMetadata, DelegationRecord},
};
use solana_account::Account;
use solana_commitment_config::CommitmentConfig;
use solana_native_token::LAMPORTS_PER_SOL;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_sdk_ids::system_program;
use solana_signer::Signer;
use solana_transaction::Transaction;
use tokio::time::timeout;
use tracing::info;

const MIN_BALANCE_SOL: u64 = 5;
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(120);

pub(super) async fn run(config: LeaderParams) -> Result<()> {
    let rpc =
        RpcClient::new_with_commitment(config.rpc_url().to_owned(), CommitmentConfig::confirmed());
    let signer = config.engine.authority.local;
    let validator = signer.pubkey();
    let allowlist_address = validator_fees_vault_pda_from_validator(&validator);
    let vault_address = magic_fee_vault_pda_from_validator(&validator);
    let accounts = rpc
        .get_multiple_accounts(&[
            validator,
            allowlist_address,
            vault_address,
            delegation_record_pda_from_delegated_account(&vault_address),
            delegation_metadata_pda_from_delegated_account(&vault_address),
        ])
        .await
        .with_context(|| format!("failed to read base-chain setup accounts for {validator}"))?;
    let [identity, allowlist, vault, record, metadata] = accounts.as_slice() else {
        bail!("base-chain RPC returned an incomplete setup account snapshot for {validator}");
    };

    let balance = identity.as_ref().map_or(0, |account| account.lamports);
    ensure!(
        balance >= MIN_BALANCE_SOL * LAMPORTS_PER_SOL,
        "fund validator {validator} on the base chain with at least {MIN_BALANCE_SOL} SOL \
         before setup (current balance: {balance} lamports)"
    );
    ensure!(
        allowlist
            .as_ref()
            .is_some_and(|account| account.owner == delegation_program_api::id()),
        "validator {validator} is not allowlisted on this base chain: \
         initialize its delegation-program validator fees vault {allowlist_address} first"
    );

    let state = VaultState::from_accounts(
        validator,
        vault.as_ref(),
        record.as_ref(),
        metadata.as_ref(),
    )
    .with_context(|| format!("invalid Magic fee vault {vault_address} for {validator}"))?;
    let (action, instructions) = match state {
        VaultState::Missing => (
            "initialize and delegate",
            vec![
                init_magic_fee_vault(validator, validator),
                delegate_magic_fee_vault(validator, validator),
            ],
        ),
        VaultState::Undelegated => (
            "delegate",
            vec![delegate_magic_fee_vault(validator, validator)],
        ),
        VaultState::Delegated => {
            info!(%validator, vault = %vault_address, "Magic fee vault already set up");
            return Ok(());
        }
    };

    let blockhash = rpc
        .get_latest_blockhash()
        .await
        .with_context(|| format!("failed to get latest blockhash for validator {validator}"))?;
    let mut transaction = Transaction::new_with_payer(&instructions, Some(&validator));
    transaction
        .try_sign(&[signer.as_ref()], blockhash)
        .with_context(|| format!("failed to sign Magic fee vault setup for {validator}"))?;
    let submitted_signature = transaction.signatures[0];
    let signature = timeout(
        CONFIRM_TIMEOUT,
        rpc.send_and_confirm_transaction(&transaction),
    )
    .await
    .with_context(|| {
        format!("timed out confirming setup transaction {submitted_signature} for {validator}")
    })?
    .with_context(|| {
        format!(
            "failed to {action} Magic fee vault {vault_address} for {validator} \
                 (transaction {submitted_signature})"
        )
    })?;
    info!(%validator, vault = %vault_address, %signature, "Magic fee vault setup confirmed");
    Ok(())
}

enum VaultState {
    Missing,
    Undelegated,
    Delegated,
}

impl VaultState {
    fn from_accounts(
        validator: Pubkey,
        vault: Option<&Account>,
        record: Option<&Account>,
        metadata: Option<&Account>,
    ) -> Result<Self> {
        let dlp = delegation_program_api::id();
        let vault = initialized(vault);
        if let Some(vault) = vault {
            ensure!(vault.owner == dlp, "unexpected vault owner {}", vault.owner);
        }
        let Some(record) = initialized(record) else {
            return Ok(if vault.is_some() { Self::Undelegated } else { Self::Missing });
        };

        ensure!(
            vault.is_some(),
            "delegation record exists without an initialized vault"
        );
        ensure!(
            record.owner == dlp,
            "unexpected delegation record owner {}",
            record.owner
        );
        let record = DelegationRecord::try_from_bytes_with_discriminator(&record.data)
            .context("invalid delegation record data")?;
        ensure!(
            record.authority == validator && record.owner == dlp,
            "wrong delegation authority or original owner (authority: {}, owner: {})",
            record.authority,
            record.owner
        );
        let metadata = initialized(metadata).context("missing delegation metadata")?;
        ensure!(
            metadata.owner == dlp,
            "unexpected delegation metadata owner {}",
            metadata.owner
        );
        DelegationMetadata::try_from_bytes_with_discriminator(&metadata.data)
            .context("invalid delegation metadata")?;
        Ok(Self::Delegated)
    }
}

fn initialized(account: Option<&Account>) -> Option<&Account> {
    // A prefunded, empty system account is still uninitialized.
    account.filter(|account| account.owner != system_program::ID || !account.data.is_empty())
}
