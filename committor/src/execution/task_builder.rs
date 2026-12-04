use std::collections::HashMap;

use delegation_program_api::state::{DelegationMetadata, UndelegationRequester};
use mbv_core::intent::{CommitAndUndelegate, CommitType, UndelegateType, types::CommittedAccount};
use program::magic_scheduled_base_intent::ScheduledIntentBundle;
use solana_account::Account;
use solana_pubkey::Pubkey;
use solana_signature::Signature;

use crate::shared::{
    account_state::{TaskInfoProvider, TaskInfoProviderError},
    tasks::{
        Task, UndelegateTask,
        utils::{COMMIT_STATE_SIZE_THRESHOLD, create_action_tasks, create_commit_finalize_task},
    },
};

/// Task builder
pub(crate) struct TaskBuilder;

impl TaskBuilder {
    pub(crate) async fn build_tasks(
        task_info_provider: &dyn TaskInfoProvider,
        intent_bundle: &ScheduledIntentBundle,
    ) -> TaskBuilderResult<(Vec<Task>, Vec<Task>)> {
        let committed_accounts: Vec<_> = intent_bundle
            .intent_bundle
            .committed_accounts()
            .map(|account| (account.pubkey, account.remote_slot))
            .collect();
        let min_context_slot =
            committed_accounts.iter().map(|(_, slot)| *slot).max().unwrap_or_default();
        let diffable_pubkeys: Vec<_> = intent_bundle
            .intent_bundle
            .committed_accounts()
            .filter(|account| account.account.data.len() > COMMIT_STATE_SIZE_THRESHOLD)
            .map(|account| account.pubkey)
            .collect();
        let (metadata, base_accounts) = tokio::join!(
            task_info_provider.fetch_delegation_metadata(&committed_accounts, min_context_slot),
            task_info_provider.get_base_accounts(&diffable_pubkeys, min_context_slot)
        );
        let metadata = metadata.map_err(TaskBuilderError::CommitTasksBuildError)?;
        let mut base_accounts = base_accounts.unwrap_or_else(|err| {
            tracing::warn!(intent_id = intent_bundle.intent_id, error = ?err, "Failed to fetch base accounts, falling back to full-state CommitFinalize");
            Default::default()
        });

        let mut tasks: Vec<_> = create_action_tasks(intent_bundle.standalone_actions()).collect();
        if let Some(ref value) = intent_bundle.intent_bundle.commit {
            tasks.extend(build_commit_tasks(value, false, &mut base_accounts));
        }
        if let Some(ref value) = intent_bundle.intent_bundle.commit_finalize {
            tasks.extend(build_commit_tasks(value, false, &mut base_accounts));
            tasks.extend(create_action_tasks(value.base_actions()));
        }
        if let Some(ref value) = intent_bundle.intent_bundle.commit_and_undelegate {
            tasks.extend(build_commit_tasks(
                &value.commit_action,
                true,
                &mut base_accounts,
            ));
        }
        if let Some(ref value) = intent_bundle.intent_bundle.commit_finalize_and_undelegate {
            tasks.extend(build_commit_tasks(
                &value.commit_action,
                true,
                &mut base_accounts,
            ));
            tasks.extend(create_action_tasks(value.commit_action.base_actions()));
        }

        Ok((
            tasks,
            Self::build_follow_up_tasks(intent_bundle, &metadata)?,
        ))
    }

    pub(crate) fn build_follow_up_tasks(
        intent_bundle: &ScheduledIntentBundle,
        delegation_metadata: &HashMap<Pubkey, DelegationMetadata>,
    ) -> TaskBuilderResult<Vec<Task>> {
        // Helper to create an undelegate task
        fn undelegate_task(
            account: &CommittedAccount,
            rent_reimbursement: &Pubkey,
            include_undelegation_request: bool,
        ) -> Task {
            UndelegateTask {
                delegated_account: account.pubkey,
                owner_program: account.account.owner,
                rent_reimbursement: *rent_reimbursement,
                include_undelegation_request,
            }
            .into()
        }

        fn create_undelegate_tasks(
            commit_and_undelegate: &CommitAndUndelegate,
            delegation_metadata: &HashMap<Pubkey, DelegationMetadata>,
        ) -> TaskBuilderResult<Vec<Task>> {
            let accounts = commit_and_undelegate.get_committed_accounts();

            let mut tasks = accounts
                .iter()
                .map(|account| {
                    let metadata =
                        delegation_metadata_for_pubkey(account.pubkey, delegation_metadata)?;
                    Ok(undelegate_task(
                        account,
                        &metadata.rent_payer,
                        metadata.undelegation_requester == UndelegationRequester::OwnerProgram,
                    ))
                })
                .collect::<TaskBuilderResult<Vec<_>>>()?;

            if let UndelegateType::WithBaseActions(actions) =
                &commit_and_undelegate.undelegate_action
            {
                tasks.extend(create_action_tasks(actions));
            }
            Ok(tasks)
        }

        let mut tasks = Vec::new();

        if let Some(ref value) = intent_bundle.intent_bundle.commit {
            tasks.extend(create_action_tasks(value.base_actions()));
        }

        if let Some(ref value) = intent_bundle.intent_bundle.commit_and_undelegate {
            tasks.extend(create_action_tasks(value.commit_action.base_actions()));
            tasks.extend(create_undelegate_tasks(value, delegation_metadata)?);
        }

        if let Some(ref value) = intent_bundle.intent_bundle.commit_finalize_and_undelegate {
            tasks.extend(create_undelegate_tasks(value, delegation_metadata)?);
        }

        Ok(tasks)
    }
}

fn build_commit_tasks(
    commit_type: &CommitType,
    allow_undelegation: bool,
    base_accounts: &mut HashMap<Pubkey, Account>,
) -> Vec<Task> {
    commit_type
        .get_committed_accounts()
        .iter()
        .map(|account| {
            let nonce = account.commit_id;
            let base = base_accounts.remove(&account.pubkey);
            create_commit_finalize_task(nonce, allow_undelegation, account.clone(), base).into()
        })
        .collect()
}

fn delegation_metadata_for_pubkey(
    pubkey: Pubkey,
    delegation_metadata: &HashMap<Pubkey, DelegationMetadata>,
) -> TaskBuilderResult<&DelegationMetadata> {
    delegation_metadata
        .get(&pubkey)
        .ok_or(TaskBuilderError::MissingDelegationMetadata(pubkey))
}

#[derive(thiserror::Error, Debug)]
pub enum TaskBuilderError {
    #[error("CommitMetadataFetchError: {0}")]
    CommitTasksBuildError(#[source] TaskInfoProviderError),
    #[error("FollowUpTasksBuildError: {0}")]
    FollowUpTasksBuildError(#[source] TaskInfoProviderError),
    #[error("Missing delegation metadata for {0}")]
    MissingDelegationMetadata(Pubkey),
}

impl TaskBuilderError {
    pub fn signature(&self) -> Option<Signature> {
        match self {
            Self::CommitTasksBuildError(err) => err.signature(),
            Self::FollowUpTasksBuildError(err) => err.signature(),
            Self::MissingDelegationMetadata(_) => None,
        }
    }

    pub fn is_transient(&self) -> bool {
        match self {
            Self::CommitTasksBuildError(err) | Self::FollowUpTasksBuildError(err) => {
                err.is_transient()
            }
            Self::MissingDelegationMetadata(_) => false,
        }
    }
}

pub(crate) type TaskBuilderResult<T, E = TaskBuilderError> = Result<T, E>;
