use ::metrics::metrics::LabelValue;
use delegation_program_api::args::CallHandlerArgs;
use mbv_core::intent::{BaseAction, BaseActionCallback};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;

pub(crate) mod buffer_task;
pub(crate) mod commit_delivery;
pub(crate) mod commit_finalize_task;
pub(crate) mod task_strategist;
pub(crate) mod utils;

use crate::shared::tasks::commit_finalize_task::CommitFinalizeTask;

#[derive(Clone, Debug)]
pub enum Task {
    CommitFinalize(CommitFinalizeTask),
    Undelegate(UndelegateTask),
    BaseAction(BaseActionTask),
}

impl Task {
    pub fn instruction(&self, validator: &Pubkey) -> Instruction {
        match self {
            Self::CommitFinalize(value) => value.instruction(validator),
            Self::Undelegate(value) => value.instruction(validator),
            Self::BaseAction(value) => value.instruction(validator),
        }
    }

    /// Switches inline commit data to buffer delivery. Returns whether the task changed.
    pub fn try_use_buffer(&mut self) -> bool {
        match self {
            Self::CommitFinalize(value) => value.try_use_buffer(),
            _ => false,
        }
    }

    pub fn compute_units(&self) -> u32 {
        match self {
            Self::CommitFinalize(value) => value.compute_units(),
            Self::BaseAction(value) => value.compute_units(),
            Self::Undelegate(_) => 120_000,
        }
    }
}

impl LabelValue for Task {
    fn value(&self) -> &str {
        match self {
            Self::CommitFinalize(task) => {
                if task.is_buffer() {
                    "buffer_commit_finalize"
                } else {
                    "args_commit_finalize"
                }
            }
            Self::Undelegate(_) => "args_undelegate",
            Self::BaseAction(BaseActionTask::V1(_)) => "args_action",
            Self::BaseAction(BaseActionTask::V2(_)) => "args_action_v2",
        }
    }
}

#[derive(Clone, Debug)]
pub struct UndelegateTask {
    pub delegated_account: Pubkey,
    pub owner_program: Pubkey,
    pub rent_reimbursement: Pubkey,
    pub include_undelegation_request: bool,
}

impl UndelegateTask {
    pub fn instruction(&self, validator: &Pubkey) -> Instruction {
        if self.include_undelegation_request {
            delegation_program_api::instruction_builder::undelegate_with_request(
                *validator,
                self.delegated_account,
                self.owner_program,
                self.rent_reimbursement,
            )
        } else {
            delegation_program_api::instruction_builder::undelegate(
                *validator,
                self.delegated_account,
                self.owner_program,
                self.rent_reimbursement,
            )
        }
    }
}

impl From<UndelegateTask> for Task {
    fn from(value: UndelegateTask) -> Self {
        Self::Undelegate(value)
    }
}

#[derive(Clone, Debug)]
pub enum BaseActionTask {
    V1(BaseActionTaskV1),
    V2(BaseActionTaskV2),
}

impl BaseActionTask {
    pub fn instruction(&self, validator: &Pubkey) -> Instruction {
        match self {
            Self::V1(value) => value.instruction(validator),
            Self::V2(value) => value.instruction(validator),
        }
    }

    pub fn action(&self) -> &BaseAction {
        match self {
            Self::V1(value) => &value.action,
            Self::V2(value) => &value.action,
        }
    }

    pub fn compute_units(&self) -> u32 {
        self.action().compute_units
    }

    pub fn extract_callback(&mut self) -> Option<BaseActionCallback> {
        let action = match self {
            BaseActionTask::V1(value) => &mut value.action,
            BaseActionTask::V2(value) => &mut value.action,
        };
        let callback = action.callback.take()?;
        // Recheck persisted actions before discarding their authenticated source
        // and handing the response to the validator's signing service. The V2
        // task's separate source_program is not callback authorization.
        if action.validate_callback_destination(&callback.destination_program).is_err() {
            tracing::warn!(
                action_id = action.id,
                source_program = ?action.source_program,
                destination_program = %callback.destination_program,
                "Rejected callback destination outside its scheduling source"
            );
            return None;
        }
        Some(callback)
    }

    pub fn has_callback(&self) -> bool {
        match self {
            BaseActionTask::V1(value) => value.action.callback.is_some(),
            BaseActionTask::V2(value) => value.action.callback.is_some(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct BaseActionTaskV1 {
    pub action: BaseAction,
}

impl BaseActionTaskV1 {
    pub fn instruction(&self, validator: &Pubkey) -> Instruction {
        let action = &self.action;
        #[allow(deprecated)]
        delegation_program_api::instruction_builder::call_handler(
            *validator,
            action.destination_program,
            action.escrow_authority,
            Self::account_metas_static(action),
            Self::call_handler_args_static(action),
        )
    }

    fn account_metas_static(action: &BaseAction) -> Vec<AccountMeta> {
        action
            .account_metas_per_program
            .iter()
            .map(|short_meta| AccountMeta {
                pubkey: short_meta.pubkey,
                is_writable: short_meta.is_writable,
                is_signer: false,
            })
            .collect()
    }

    fn call_handler_args_static(action: &BaseAction) -> CallHandlerArgs {
        CallHandlerArgs {
            data: action.data_per_program.data.clone(),
            escrow_index: action.data_per_program.escrow_index,
        }
    }
}

impl From<BaseActionTaskV1> for BaseActionTask {
    fn from(value: BaseActionTaskV1) -> Self {
        Self::V1(value)
    }
}

impl From<BaseActionTask> for Task {
    fn from(value: BaseActionTask) -> Self {
        Self::BaseAction(value)
    }
}

#[derive(Clone, Debug)]
pub struct BaseActionTaskV2 {
    pub action: BaseAction,
    pub source_program: Pubkey,
}

impl BaseActionTaskV2 {
    pub fn instruction(&self, validator: &Pubkey) -> Instruction {
        let action = &self.action;
        delegation_program_api::instruction_builder::call_handler_v2(
            *validator,
            action.destination_program,
            self.source_program,
            action.escrow_authority,
            self.account_metas(),
            self.call_handler_args(),
        )
    }

    pub fn account_metas(&self) -> Vec<AccountMeta> {
        BaseActionTaskV1::account_metas_static(&self.action)
    }

    pub fn call_handler_args(&self) -> CallHandlerArgs {
        BaseActionTaskV1::call_handler_args_static(&self.action)
    }
}

impl From<BaseActionTaskV2> for BaseActionTask {
    fn from(value: BaseActionTaskV2) -> Self {
        Self::V2(value)
    }
}

#[cfg(test)]
mod tests {
    use delegation_program_api::{
        discriminator::DlpDiscriminator, pda::undelegation_request_pda_from_delegated_account,
    };
    use mbv_core::intent::{
        ProgramArgs,
        limits::{MAX_BASE_LAYER_TX_ACCOUNT_LOCKS, wire_size},
    };

    use super::*;
    use crate::shared::{
        compute_budget::transaction_config,
        tasks::{
            buffer_task::BufferCleanup, task_strategist::TransactionStrategy,
            utils::TransactionUtils,
        },
        transaction::MAX_TRANSACTION_V1_WIRE_SIZE,
    };

    /// Only A-to-A responses reach the signing scheduler, even for persisted
    /// mismatches, missing provenance, or a separately supplied V2 source B.
    #[test]
    fn test_callback_destination_bound_to_recorded_source() {
        let source = Pubkey::new_unique();
        let other = Pubkey::new_unique();
        for (recorded_source, destination, accepted) in
            [(Some(source), source, true), (Some(source), other, false), (None, other, false)]
        {
            let callback = BaseActionCallback {
                destination_program: destination,
                discriminator: vec![1],
                payload: vec![2],
                compute_units: 10_000,
                account_metas_per_program: vec![],
            };
            let action = BaseAction {
                id: 0,
                compute_units: 10_000,
                // The base action may still target B.
                destination_program: other,
                source_program: recorded_source,
                escrow_authority: Pubkey::new_unique(),
                data_per_program: ProgramArgs { data: vec![], escrow_index: 0 },
                account_metas_per_program: vec![],
                callback: Some(callback.clone()),
            };
            for task in [
                BaseActionTask::V1(BaseActionTaskV1 { action: action.clone() }),
                BaseActionTask::V2(BaseActionTaskV2 { action, source_program: other }),
            ] {
                let mut strategy = TransactionStrategy {
                    tasks: vec![Task::BaseAction(task)],
                    ..Default::default()
                };
                let callbacks = strategy.extract_action_callbacks();
                // An empty extraction prevents any response transaction to B
                // from reaching the validator's callback signing service.
                assert_eq!(
                    callbacks,
                    if accepted { vec![callback.clone()] } else { vec![] }
                );
                assert!(!strategy.has_actions_callbacks());
                assert!(strategy.extract_action_callbacks().is_empty());
            }
        }
    }

    #[test]
    fn test_undelegate_task_uses_request_account_when_included() {
        let delegated_account = Pubkey::new_unique();

        let ix = UndelegateTask {
            delegated_account,
            owner_program: Pubkey::new_unique(),
            rent_reimbursement: Pubkey::new_unique(),
            include_undelegation_request: true,
        }
        .instruction(&Pubkey::new_unique());

        assert_eq!(ix.program_id, delegation_program_api::id());
        assert_eq!(ix.data, DlpDiscriminator::Undelegate.to_vec());
        assert_eq!(ix.accounts.len(), 13);
        assert_eq!(
            ix.accounts[12].pubkey,
            undelegation_request_pda_from_delegated_account(&delegated_account)
        );
        assert!(ix.accounts[12].is_writable);
        assert!(!ix.accounts[12].is_signer);
    }

    #[test]
    fn test_close_buffer_limit() {
        let authority = Pubkey::new_unique();
        let mut instructions: Vec<_> = (0..BufferCleanup::MAX_PER_TRANSACTION as u64)
            .map(|commit_id| {
                BufferCleanup {
                    commit_id,
                    pubkey: Pubkey::new_unique(),
                }
                .instruction(&authority)
            })
            .collect();
        instructions.push(TransactionUtils::uniqueness_noop_instruction(42));
        let message =
            TransactionUtils::message(&authority, &instructions, transaction_config(0, 0)).unwrap();
        assert!(message.static_account_keys().len() <= MAX_BASE_LAYER_TX_ACCOUNT_LOCKS);
        assert!(wire_size(message) <= MAX_TRANSACTION_V1_WIRE_SIZE);
    }
}
