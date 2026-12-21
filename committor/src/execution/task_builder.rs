use std::{collections::HashMap, sync::Arc};

use delegation_program_api::state::{DelegationMetadata, UndelegationRequester};
use mbv_core::intent::{
    BaseAction, CommitAndUndelegate, CommitType, MagicIntentBundle, UndelegateType,
    types::CommittedAccount,
};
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Commit,
    FollowUp,
}

fn commit_actions(commit: &CommitType) -> &[BaseAction] {
    match commit {
        CommitType::Standalone(_) => &[],
        CommitType::WithBaseActions { base_actions, .. } => base_actions,
    }
}

/// The planner may combine both stages. For a split, keep CommitFinalize
/// actions with the commit if ordinary actions or undelegation already
/// occupy the follow-up. Otherwise those trailing actions form the follow-up.
/// Recovery derives this boundary from the same scheduled intent.
fn commit_finalize_action_stage(intent: &MagicIntentBundle) -> Stage {
    if !intent.has_committed_accounts()
        || intent.has_undelegate_intent()
        || intent.commit.as_ref().is_some_and(|commit| !commit_actions(commit).is_empty())
    {
        Stage::Commit
    } else {
        Stage::FollowUp
    }
}

pub(crate) struct TaskBuilder;

impl TaskBuilder {
    fn get_follow_up_metadata_accounts(
        intent_bundle: &ScheduledIntentBundle,
    ) -> Vec<(Pubkey, u64)> {
        [
            intent_bundle.get_undelegate_intent_accounts(),
            intent_bundle.intent_bundle.get_commit_finalize_and_undelegate_intent_accounts(),
        ]
        .into_iter()
        .flatten()
        .flatten()
        .map(|account| (account.pubkey, account.remote_slot))
        .collect()
    }

    async fn fetch_commit_inputs<C: TaskInfoProvider + ?Sized>(
        intent_bundle: &ScheduledIntentBundle,
        task_info_provider: &Arc<C>,
    ) -> TaskBuilderResult<HashMap<Pubkey, Account>> {
        // Fetch necessary data for commit task creation.
        let all_committed_accounts = intent_bundle.get_all_committed_accounts();
        // Keep session validation even though scheduling now allocates the IDs.
        let min_context_slot = all_committed_accounts
            .iter()
            .map(|account| account.remote_slot)
            .max()
            .unwrap_or(0);
        let committed_accounts = all_committed_accounts
            .iter()
            .map(|account| (account.pubkey, account.remote_slot))
            .collect::<Vec<_>>();
        let diffable_pubkeys = all_committed_accounts
            .iter()
            .filter(|account| account.account.data.len() > COMMIT_STATE_SIZE_THRESHOLD)
            .map(|account| account.pubkey)
            .collect::<Vec<_>>();
        let (metadata, base_accounts) = tokio::join!(
            task_info_provider.fetch_delegation_metadata(&committed_accounts, min_context_slot),
            task_info_provider.get_base_accounts(&diffable_pubkeys, min_context_slot)
        );
        metadata.map_err(TaskBuilderError::CommitTasksBuildError)?;
        match base_accounts {
            Ok(accounts) => Ok(accounts),
            Err(err) if err.is_transient() => Err(TaskBuilderError::CommitTasksBuildError(err)),
            Err(err) => {
                tracing::warn!(intent_id = intent_bundle.intent_id, error = ?err, "Failed to fetch base accounts, falling back to full-state CommitFinalize");
                Ok(HashMap::new())
            }
        }
    }

    /// Builds commits and actions that can run before the follow-up transaction.
    pub(crate) async fn commit_tasks<C: TaskInfoProvider + ?Sized>(
        task_info_provider: &Arc<C>,
        intent_bundle: &ScheduledIntentBundle,
    ) -> TaskBuilderResult<Vec<Task>> {
        let mut tasks = Vec::new();
        // Add standalone actions first
        tasks.extend(create_action_tasks(
            intent_bundle.standalone_actions().as_slice(),
        ));

        // Fetch data necessary for task creation
        let mut base_accounts =
            Self::fetch_commit_inputs(intent_bundle, task_info_provider).await?;

        let bundle = &intent_bundle.intent_bundle;
        if let Some(value) = &bundle.commit {
            tasks.extend(build_commit_tasks(value, false, &mut base_accounts));
        }
        if let Some(value) = &bundle.commit_finalize {
            tasks.extend(build_commit_tasks(value, false, &mut base_accounts));
            if commit_finalize_action_stage(bundle) == Stage::Commit {
                tasks.extend(create_action_tasks(commit_actions(value)));
            }
        }
        if let Some(value) = &bundle.commit_and_undelegate {
            tasks.extend(build_commit_tasks(
                &value.commit_action,
                true,
                &mut base_accounts,
            ));
        }
        if let Some(value) = &bundle.commit_finalize_and_undelegate {
            tasks.extend(build_commit_tasks(
                &value.commit_action,
                true,
                &mut base_accounts,
            ));
            tasks.extend(create_action_tasks(commit_actions(&value.commit_action)));
        }

        Ok(tasks)
    }

    /// Returns tasks for remaining actions and undelegation
    pub(crate) async fn follow_up_tasks<C: TaskInfoProvider + ?Sized>(
        info_provider: &Arc<C>,
        intent_bundle: &ScheduledIntentBundle,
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

        let bundle = &intent_bundle.intent_bundle;
        let mut tasks = Vec::new();
        if let Some(value) = &bundle.commit_finalize
            && commit_finalize_action_stage(bundle) == Stage::FollowUp
        {
            tasks.extend(create_action_tasks(commit_actions(value)));
        }
        if let Some(value) = &bundle.commit {
            tasks.extend(create_action_tasks(commit_actions(value)));
        }
        if !bundle.has_undelegate_intent() {
            return Ok(tasks);
        }

        let follow_up_metadata_accounts = Self::get_follow_up_metadata_accounts(intent_bundle);
        let min_context_slot = intent_bundle
            .get_all_committed_accounts()
            .iter()
            .map(|account| account.remote_slot)
            .max()
            .unwrap_or(0);
        let delegation_metadata = info_provider
            .fetch_delegation_metadata(&follow_up_metadata_accounts, min_context_slot)
            .await
            .map_err(TaskBuilderError::FollowUpTasksBuildError)?;

        if let Some(value) = &bundle.commit_and_undelegate {
            tasks.extend(create_action_tasks(commit_actions(&value.commit_action)));
            tasks.extend(create_undelegate_tasks(value, &delegation_metadata)?);
        }

        if let Some(value) = &bundle.commit_finalize_and_undelegate {
            tasks.extend(create_undelegate_tasks(value, &delegation_metadata)?);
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
