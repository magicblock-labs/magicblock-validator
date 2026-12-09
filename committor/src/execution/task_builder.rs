use std::{collections::HashMap, sync::Arc};

use delegation_program_interface::{self as dpi, UndelegationRequester};
use mbv_core::intent::{CommitAndUndelegate, CommitType, UndelegateType, types::CommittedAccount};
use program::magic_scheduled_base_intent::ScheduledIntentBundle;
use solana_account::Account;
use solana_pubkey::Pubkey;
use solana_signature::Signature;

use crate::shared::{
    account_state::{DelegationInfo, DelegationVersion, TaskInfoProvider, TaskInfoProviderError},
    tasks::{
        Task, UndelegateTask, checked_v2_commit_seq,
        commit_delivery::CommitDelivery,
        commit_many_task::CommitManyTask,
        utils::{create_action_tasks, create_commit_task},
    },
};

/// Delegation metadata and base account snapshots needed to build commit tasks.
struct CommitInputs {
    /// Base account state for diff calculation
    base_accounts: HashMap<Pubkey, Account>,
    delegation_info: HashMap<Pubkey, DelegationInfo>,
}

/// Task builder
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
    ) -> TaskBuilderResult<CommitInputs> {
        // Fetch necessary data for commit task creation.
        let all_committed_accounts = intent_bundle.get_all_committed_accounts();
        // Commit IDs are reserved in the scheduled intent; fetch only the
        // delegation metadata and base accounts needed to build tasks.
        let min_context_slot = all_committed_accounts
            .iter()
            .map(|account| account.remote_slot)
            .max()
            .unwrap_or(0);
        let committed_accounts = all_committed_accounts
            .iter()
            .map(|account| (account.pubkey, account.remote_slot))
            .collect::<Vec<_>>();
        // V2 account growth needs the exact current base-layer length even
        // when the new state is small or will be sent without a diff.
        let base_pubkeys =
            all_committed_accounts.iter().map(|account| account.pubkey).collect::<Vec<_>>();
        let (base_accounts, delegation_info) = tokio::join!(
            task_info_provider.get_base_accounts(&base_pubkeys, min_context_slot),
            task_info_provider.fetch_delegation_info(&committed_accounts, min_context_slot)
        );
        let delegation_info = delegation_info.map_err(TaskBuilderError::CommitTasksBuildError)?;
        let base_accounts = match base_accounts {
            Ok(accounts) => accounts,
            Err(err)
                if delegation_info
                    .values()
                    .any(|info| matches!(info.version, DelegationVersion::V2 { .. })) =>
            {
                return Err(TaskBuilderError::CommitTasksBuildError(err));
            }
            Err(err) => {
                tracing::warn!(intent_id = intent_bundle.intent_id, error = ?err, "Failed to fetch base accounts, falling back to full-state commit");
                Default::default()
            }
        };

        Ok(CommitInputs { base_accounts, delegation_info })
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
        let CommitInputs {
            mut base_accounts,
            delegation_info,
        } = Self::fetch_commit_inputs(intent_bundle, task_info_provider).await?;

        // Create tasks per intent type
        if let Some(ref value) = intent_bundle.intent_bundle.commit {
            tasks.extend(build_commit_tasks(
                value,
                false,
                &mut base_accounts,
                &delegation_info,
            )?);
        }
        if let Some(ref value) = intent_bundle.intent_bundle.commit_finalize {
            tasks.extend(build_commit_tasks(
                value,
                false,
                &mut base_accounts,
                &delegation_info,
            )?);
            if let CommitType::WithBaseActions { base_actions, .. } = value {
                tasks.extend(create_action_tasks(base_actions));
            }
        }
        if let Some(ref value) = intent_bundle.intent_bundle.commit_and_undelegate {
            tasks.extend(build_commit_tasks(
                &value.commit_action,
                true,
                &mut base_accounts,
                &delegation_info,
            )?);
        }
        if let Some(ref value) = intent_bundle.intent_bundle.commit_finalize_and_undelegate {
            tasks.extend(build_commit_tasks(
                &value.commit_action,
                true,
                &mut base_accounts,
                &delegation_info,
            )?);
            if let CommitType::WithBaseActions { base_actions, .. } = &value.commit_action {
                tasks.extend(create_action_tasks(base_actions));
            }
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
            metadata: &DelegationInfo,
        ) -> TaskBuilderResult<Task> {
            let payload_generation = match metadata.version {
                DelegationVersion::V2 { .. }
                    if account.account.data.len()
                        > dpi::PayloadBuffer::MAX_ACCOUNT_DATA_GROWTH_PER_WRITE =>
                {
                    Some(u64::from(checked_v2_commit_seq(account.commit_id)?))
                }
                _ => None,
            };
            Ok(UndelegateTask {
                version: metadata.version,
                delegated_account: account.pubkey,
                final_commit_id: account.commit_id,
                owner_program: account.account.owner,
                rent_reimbursement: metadata.rent_payer,
                settlement_lamports: account.account.lamports,
                payload_generation,
                include_undelegation_request: metadata.undelegation_requester
                    == UndelegationRequester::OwnerProgram,
            }
            .into())
        }

        // Helper to process commit types
        fn create_follow_up_tasks(commit: &CommitType) -> Vec<Task> {
            match commit {
                CommitType::Standalone(_) => Vec::new(),
                CommitType::WithBaseActions { base_actions, .. } => {
                    // State is finalized in the commit stage. Keep ordinary
                    // commit actions here, before undelegation, as before.
                    create_action_tasks(base_actions).collect()
                }
            }
        }

        fn create_undelegate_tasks(
            commit_and_undelegate: &CommitAndUndelegate,
            delegation_info: &HashMap<Pubkey, DelegationInfo>,
        ) -> TaskBuilderResult<Vec<Task>> {
            let accounts = commit_and_undelegate.get_committed_accounts();

            let mut tasks = accounts
                .iter()
                .map(|account| {
                    let metadata = delegation_info_for_pubkey(account.pubkey, delegation_info)?;
                    undelegate_task(account, metadata)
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
        let follow_up_metadata_accounts = Self::get_follow_up_metadata_accounts(intent_bundle);
        let min_context_slot = intent_bundle
            .get_all_committed_accounts()
            .iter()
            .map(|account| account.remote_slot)
            .max()
            .unwrap_or(0);
        let delegation_info = info_provider
            .fetch_delegation_info(&follow_up_metadata_accounts, min_context_slot)
            .await
            .map_err(TaskBuilderError::FollowUpTasksBuildError)?;

        if let Some(ref value) = intent_bundle.intent_bundle.commit {
            tasks.extend(create_follow_up_tasks(value));
        }

        if let Some(ref value) = intent_bundle.intent_bundle.commit_and_undelegate {
            tasks.extend(create_follow_up_tasks(&value.commit_action));
            tasks.extend(create_undelegate_tasks(value, &delegation_info)?);
        }

        if let Some(ref value) = intent_bundle.intent_bundle.commit_finalize_and_undelegate {
            tasks.extend(create_undelegate_tasks(value, &delegation_info)?);
        }

        Ok(tasks)
    }
}

fn build_commit_tasks(
    commit_type: &CommitType,
    allow_undelegation: bool,
    base_accounts: &mut HashMap<Pubkey, Account>,
    delegation_info: &HashMap<Pubkey, DelegationInfo>,
) -> TaskBuilderResult<Vec<Task>> {
    let mut per_account = Vec::new();
    for account in commit_type.get_committed_accounts() {
        let nonce = account.commit_id;
        let base = base_accounts.remove(&account.pubkey);
        let metadata = delegation_info_for_pubkey(account.pubkey, delegation_info)?;
        let mut task = create_commit_task(nonce, allow_undelegation, account.clone(), base);
        task.version = metadata.version;
        if allow_undelegation
            && matches!(metadata.version, DelegationVersion::V2 { .. })
            && account.account.data.len() > dpi::PayloadBuffer::MAX_ACCOUNT_DATA_GROWTH_PER_WRITE
        {
            // Large undelegation reuses this finalized full-state buffer as
            // the owner callback source, so a diff buffer is not sufficient.
            task.delivery = CommitDelivery::StateInBuffer;
        }
        per_account.push((task.resize_tasks()?, task));
    }

    let commits = per_account.iter().map(|(_, commit)| commit).collect::<Vec<_>>();
    let cluster = commits.first().and_then(|commit| match commit.version {
        DelegationVersion::V2 { cluster } => Some(cluster),
        DelegationVersion::Legacy => None,
    });
    let can_batch = commits.len() > 1
        && cluster.is_some()
        && commits.iter().all(|commit| {
            matches!(
                commit.version,
                DelegationVersion::V2 { cluster: value }
                    if Some(value) == cluster
            )
        })
        // Large undelegation needs one full-state buffer per account for the
        // owner callback, so it cannot use the shared CommitMany buffer.
        && !commits.iter().any(|commit| commit.is_buffer());

    if can_batch {
        let Some(cluster) = cluster else {
            return Err(wheels::DataLayoutError::InvalidDataLength.into());
        };
        let mut tasks = per_account
            .iter_mut()
            .flat_map(|(resize_tasks, _)| std::mem::take(resize_tasks))
            .collect::<Vec<_>>();
        tasks.push(
            CommitManyTask::new(
                cluster,
                per_account.into_iter().map(|(_, commit)| commit).collect(),
            )?
            .into(),
        );
        return Ok(tasks);
    }

    Ok(per_account
        .into_iter()
        .flat_map(|(resize_tasks, commit)| resize_tasks.into_iter().chain([Task::Commit(commit)]))
        .collect())
}

fn delegation_info_for_pubkey(
    pubkey: Pubkey,
    delegation_info: &HashMap<Pubkey, DelegationInfo>,
) -> TaskBuilderResult<&DelegationInfo> {
    delegation_info
        .get(&pubkey)
        .ok_or(TaskBuilderError::MissingDelegationInfo(pubkey))
}

#[derive(thiserror::Error, Debug)]
pub enum TaskBuilderError {
    #[error("CommitIdFetchError: {0}")]
    CommitTasksBuildError(#[source] TaskInfoProviderError),
    #[error("FollowUpTasksBuildError: {0}")]
    FollowUpTasksBuildError(#[source] TaskInfoProviderError),
    #[error("Missing delegation metadata for {0}")]
    MissingDelegationInfo(Pubkey),
    #[error("Failed to build DLP resize task: {0}")]
    InstructionEncoding(#[from] wheels::DataLayoutError),
}

impl TaskBuilderError {
    pub fn signature(&self) -> Option<Signature> {
        match self {
            Self::CommitTasksBuildError(err) => err.signature(),
            Self::FollowUpTasksBuildError(err) => err.signature(),
            Self::MissingDelegationInfo(_) | Self::InstructionEncoding(_) => None,
        }
    }

    pub fn is_transient(&self) -> bool {
        match self {
            Self::CommitTasksBuildError(err) | Self::FollowUpTasksBuildError(err) => {
                err.is_transient()
            }
            Self::MissingDelegationInfo(_) => false,
            Self::InstructionEncoding(_) => false,
        }
    }
}

pub(crate) type TaskBuilderResult<T, E = TaskBuilderError> = Result<T, E>;
