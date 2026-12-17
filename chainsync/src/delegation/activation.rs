//! Action preparation, assessed activation, and failed-activation rescue shared by all transports.

use std::collections::BTreeMap;

use delegation_program_api::{
    Decrypt,
    args::PostDelegationActions,
    decrypt::DecryptError,
    encryption::{ed25519_pubkey_to_x25519, ed25519_secret_to_x25519},
};
use engine::{AccountAccessor, PostFinalize};
use mbv_core::token_programs::EATA_PROGRAM_ID;
use solana_account::{AccountBuilder, AccountMode};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use solana_signer::Signer;
use tracing::{error, warn};

use super::{Delegation, activation_superseded, appended, undelegation_action};
use crate::{
    AccountProperty,
    AccountProperty::{Program, Readonly, Writable},
    ChainSync, Error, Result, aml, ata,
    metrics::{self, Op},
};

impl ChainSync {
    /// Decrypts and assesses actions before adding their dependencies. Call without account leases.
    pub(crate) async fn prepare_delegation(
        &self,
        delegation: Delegation,
        dependencies: &mut BTreeMap<Pubkey, AccountProperty>,
    ) -> Result<PreparedDelegation> {
        let Delegation {
            pubkey,
            account,
            record,
            source_program,
        } = delegation;
        let appended = appended(&record).ok_or(Error::Record("record too short"))?;
        // Retain invalid actions and definitive rejections for activation rescue.
        let mut actions = self.decode_actions(appended);
        if let (Some(aml), Ok(Some(instructions))) = (&self.aml, &actions) {
            // An unavailable service is not a rejection: propagate the error without rescue.
            let rejected = aml::check(aml, instructions)
                .await
                .inspect_err(|_| metrics::activation_failed("aml_assessment_error"))?;
            if !rejected.is_empty() {
                actions = Err(aml::Error::Rejected(rejected).into());
            }
        }
        if let Ok(Some(instructions)) = &actions {
            collect_dependencies(dependencies, pubkey, instructions);
        }
        Ok(PreparedDelegation {
            pubkey,
            account,
            actions,
            source_program,
        })
    }

    /// Decrypts an optional action payload; callers retain failures for activation rescue.
    fn decode_actions(&self, payload: &[u8]) -> Result<Option<Vec<Instruction>>> {
        if payload.is_empty() {
            return Ok(None);
        }
        let actions = borsh::from_slice::<PostDelegationActions>(payload)?;
        let signer = self.engine.signer();
        let secret = ed25519_secret_to_x25519(&signer.to_bytes()).map_err(DecryptError::from)?;
        let public =
            ed25519_pubkey_to_x25519(signer.pubkey().as_array()).map_err(DecryptError::from)?;
        Ok(Some(actions.decrypt(&public, &secret)?))
    }

    /// Completes a prepared delegation after its dependencies are acquired. This is shared by
    /// streamed and fetched delegations and may schedule rescue instead of running actions.
    /// Lease acquisition failures, changed accounts, and invalid ATA projections return
    /// without scheduling rescue.
    pub(crate) async fn finalize_delegation(&self, prepared: PreparedDelegation) -> Result<()> {
        let _timer = metrics::time(Op::Delegate);
        let PreparedDelegation {
            pubkey,
            account,
            actions,
            source_program,
        } = prepared;
        let result = match actions {
            Ok(actions) => {
                let accessor = self.engine.account(pubkey).await?;
                if activation_superseded(&accessor, AccountMode::Delegated, account.read().slot()) {
                    return Ok(());
                }
                let actions = actions.map(|actions| PostFinalize { source_program, actions });
                self.write_delegated_image(accessor, account.clone(), source_program, actions)
                    .await
            }
            Err(error) => Err(error),
        };
        let Err(error) = result else { return Ok(()) };
        if matches!(
            error,
            Error::InvalidAtaProjection(_) | Error::Engine(engine::EngineError::AccountChanged)
        ) {
            return Err(error);
        }
        warn!(%pubkey, %error, "activation failed; rescuing");
        if let Err(rescue_error) = self.rescue_delegation(pubkey, account, source_program).await {
            metrics::activation_failed("rescue_failed");
            error!(%pubkey, %error, %rescue_error, "rescue failed");
            return Err(error);
        }
        Ok(())
    }

    /// Acquires the account's lease and schedules rescue unless local state already supersedes it.
    pub(super) async fn rescue_delegation(
        &self,
        pubkey: Pubkey,
        account: AccountBuilder,
        source_program: Pubkey,
    ) -> Result<()> {
        let slot = account.read().slot();
        let accessor = self.engine.account(pubkey).await?;
        // Skip rescue for an already handled delegation, newer state, or confined account.
        let superseded = matches!(accessor.observed(), Some((AccountMode::Magic, _)))
            || activation_superseded(&accessor, AccountMode::Delegated, slot);
        if superseded {
            metrics::activation_failed("rescue_superseded");
            return Ok(());
        }
        let action = undelegation_action(self.engine.authority(), pubkey);
        let rescue = PostFinalize {
            source_program,
            actions: vec![action],
        };
        self.write_delegated_image(accessor, account, source_program, Some(rescue))
            .await?;
        metrics::activation_failed("rescue_scheduled");
        Ok(())
    }

    /// Writes an image and its actions in one Engine transaction, preserving conditional ATA takeover.
    async fn write_delegated_image(
        &self,
        accessor: AccountAccessor<'_>,
        account: AccountBuilder,
        source_program: Pubkey,
        actions: Option<PostFinalize>,
    ) -> Result<()> {
        if source_program == EATA_PROGRAM_ID
            && ata::companion(accessor.pubkey(), &account).is_some()
        {
            ata::materialize(&self.engine, accessor, account, actions).await
        } else {
            accessor.materialize(account, actions).await.map_err(Into::into)
        }
    }
}

/// Skip this delegation's target without removing dependencies added by other delegations.
fn collect_dependencies(
    dependencies: &mut BTreeMap<Pubkey, AccountProperty>,
    target: Pubkey,
    actions: &[Instruction],
) {
    for action in actions {
        if action.program_id != target {
            dependencies.insert(action.program_id, Program);
        }
        for meta in &action.accounts {
            if meta.pubkey == target {
                continue;
            }
            // A writable meta must not replace an invoked program's acquisition role.
            let property = dependencies.entry(meta.pubkey).or_insert(Readonly);
            if *property == Readonly && meta.is_writable {
                *property = Writable;
            }
        }
    }
}

/// Delegated account and assessed actions held while action dependencies are fetched.
pub(crate) struct PreparedDelegation {
    pub(crate) pubkey: Pubkey,
    account: AccountBuilder,
    /// Actions that passed preparation, or an error requiring rescue undelegation.
    pub(super) actions: Result<Option<Vec<Instruction>>>,
    /// Original owning program from the validated delegation record.
    /// For an eATA projection, this is the eATA program, not the ATA's token program.
    source_program: Pubkey,
}
