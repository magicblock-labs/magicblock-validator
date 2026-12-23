use mbv_core::intent::{BaseAction, types::CommittedAccount};
use solana_account::Account;
use solana_hash::Hash;
use solana_instruction::Instruction;
use solana_message::{VersionedMessage, v1};
use solana_pubkey::{Pubkey, pubkey};

use crate::shared::{
    compute_budget::transaction_config,
    tasks::{
        BaseActionTask, BaseActionTaskV1, BaseActionTaskV2, Task,
        commit_delivery::CommitDelivery,
        commit_finalize_task::CommitFinalizeTask,
        task_strategist::{TaskStrategistError, TaskStrategistResult},
    },
};

pub(crate) use mbv_core::intent::limits::COMMIT_STATE_SIZE_THRESHOLD;

pub(crate) fn create_action_tasks(actions: &[BaseAction]) -> impl Iterator<Item = Task> + '_ {
    actions.iter().map(|action| {
        let task = match action.source_program {
            Some(source_program) => BaseActionTask::V2(BaseActionTaskV2 {
                action: action.clone(),
                source_program,
            }),
            None => BaseActionTask::V1(BaseActionTaskV1 { action: action.clone() }),
        };
        task.into()
    })
}

fn commit_delivery(account: &CommittedAccount, base_account: Option<Account>) -> CommitDelivery {
    let base_account = if account.account.data.len() > COMMIT_STATE_SIZE_THRESHOLD {
        base_account
    } else {
        None
    };

    if let Some(base_account) = base_account {
        CommitDelivery::DiffInArgs { base_account }
    } else {
        CommitDelivery::StateInArgs
    }
}

/// Builds a combined commit and finalization task for `account`.
pub(crate) fn create_commit_finalize_task(
    commit_id: u64,
    allow_undelegation: bool,
    account: CommittedAccount,
    base_account: Option<Account>,
) -> CommitFinalizeTask {
    let delivery_details = commit_delivery(&account, base_account);

    CommitFinalizeTask {
        commit_id,
        allow_undelegation,
        committed_account: account,
        delivery: delivery_details,
    }
}

pub(crate) struct TransactionUtils;
impl TransactionUtils {
    pub(crate) const MAX_COMPUTE_UNIT_LIMIT: u32 = 1_400_000;
    const UNIQUENESS_NOOP_COMPUTE_UNITS: u32 = 1_000;
    const UNIQUENESS_NOOP_PROGRAM_ID: Pubkey =
        pubkey!("noopb9bkMVfRPU8AsbpTUg8AQkHtKwMYZiFUjNRtMmV");

    pub(crate) fn tasks_instructions(validator: &Pubkey, tasks: &[Task]) -> Vec<Instruction> {
        tasks.iter().map(|task| task.instruction(validator)).collect()
    }

    pub(crate) fn tasks_message(
        authority: &Pubkey,
        tasks: &[Task],
        compute_unit_price: u64,
        uniqueness_nonce: Option<u64>,
    ) -> TaskStrategistResult<VersionedMessage> {
        let mut instructions = Self::tasks_instructions(authority, tasks);
        if let Some(nonce) = uniqueness_nonce {
            instructions.push(Self::uniqueness_noop_instruction(nonce));
        }
        let compute_units = Self::tasks_compute_units(tasks, uniqueness_nonce);
        Self::message(
            authority,
            &instructions,
            transaction_config(compute_units, compute_unit_price),
        )
    }

    pub(crate) fn message(
        authority: &Pubkey,
        instructions: &[Instruction],
        config: v1::TransactionConfig,
    ) -> TaskStrategistResult<VersionedMessage> {
        let message =
            v1::Message::try_compile_with_config(authority, instructions, Hash::default(), config)?;
        message.validate().map_err(|_| TaskStrategistError::FailedToFit)?;
        Ok(VersionedMessage::V1(message))
    }

    pub(crate) fn uniqueness_noop_instruction(id: u64) -> Instruction {
        // TODO(GabrielePicco): replace this temporary transaction-level
        // uniqueness padding with protocol-level standalone action nonces.
        Instruction {
            program_id: Self::UNIQUENESS_NOOP_PROGRAM_ID,
            accounts: vec![],
            data: id.to_le_bytes().to_vec(),
        }
    }

    /// Sums task estimates and caps the requested transaction limit at the runtime maximum.
    pub(crate) fn tasks_compute_units(tasks: &[Task], uniqueness_nonce: Option<u64>) -> u32 {
        // Empty recovery stages can still execute the uniqueness no-op.
        let overhead = uniqueness_nonce.map_or(0, |_| Self::UNIQUENESS_NOOP_COMPUTE_UNITS);
        tasks
            .iter()
            .fold(overhead, |sum, task| {
                sum.saturating_add(task.compute_units())
            })
            .min(Self::MAX_COMPUTE_UNIT_LIMIT)
    }
}
