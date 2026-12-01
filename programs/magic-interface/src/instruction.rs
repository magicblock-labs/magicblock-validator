use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use solana_program::instruction::Instruction;
use wincode::{SchemaRead, SchemaWrite};

use crate::{
    Pubkey,
    args::{AddActionCallbackArgs, MagicBaseIntentArgs, MagicIntentBundleArgs, ScheduleTaskArgs},
    outbox::{ExecutionStage, SentCommit},
};

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub enum MagicBlockInstruction {
    /// Modify one or more accounts
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes the modification. | WRITE, SIGNER |
    /// | `1..n` | Modified accounts. Accounts to modify. | WRITE |
    /// | `n+1` | NativeLoader. Implicit NativeLoader account. | SIGNER |
    ModifyAccounts {
        accounts: HashMap<Pubkey, AccountModificationForInstruction>,
        message: Option<String>,
    },

    /// Schedules the accounts provided at end of accounts Vec to be committed
    /// and finalized in a single DLP instruction.
    /// It should be invoked from the program whose PDA accounts are to be
    /// committed.
    ///
    /// This is the first part of scheduling a commit.
    /// A second transaction [MagicBlockInstruction::AcceptScheduleCommits] has to run in order
    /// to finish scheduling the commit.
    ///
    /// Layout: `{ payer, magic_context, [magic_fee_vault], committee_0, ... }`
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Payer. Requests the commit to be scheduled. | WRITE, SIGNER |
    /// | `1` | Magic Context. Stores scheduled commits. | WRITE |
    /// | `2` | Magic fee-vault. Required for delegated, non-confined payers; otherwise optional. If present when not required, it is validated as usual but skipped for fee charging. | WRITE, OPTIONAL |
    /// | `m..n` | Commit accounts. `m` is `2` when the fee-vault is omitted and `3` when present. | - |
    ScheduleCommit,

    /// This is the exact same instruction as [MagicBlockInstruction::ScheduleCommit] except
    /// that the scheduled intent is flagged such that when accounts are committed and finalized,
    /// a request to undelegate them is included with the same transaction.
    /// Additionally the validator will refuse anymore transactions for the specific account
    /// since they are no longer considered delegated to it.
    ///
    /// This is the first part of scheduling a commit.
    /// A second transaction [MagicBlockInstruction::AcceptScheduleCommits] has to run in order
    /// to finish scheduling the commit.
    ///
    /// Layout: `{ payer, magic_context, [magic_fee_vault], committee_0, ... }`
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Payer. Requests the commit to be scheduled. | WRITE, SIGNER |
    /// | `1` | Magic Context. Stores scheduled commits. | WRITE |
    /// | `2` | Magic fee-vault. Required for delegated, non-confined payers; otherwise optional. If present when not required, it is validated as usual but skipped for fee charging. | WRITE, OPTIONAL |
    /// | `m..n` | Commit and undelegate accounts. `m` is `2` when the fee-vault is omitted and `3` when present. | - |
    ScheduleCommitAndUndelegate,

    /// Pops up to N intents from the front of `MagicContext.scheduled_base_intents`
    /// and for each CPIs into the outbox intent program's `CreateOutboxIntent`
    /// to create the corresponding outbox intent PDA with `status = Accepted`.
    /// This is the second part of scheduling a commit.
    ///
    /// N is determined by the number of writable PDA accounts provided beyond
    /// the three fixed accounts. It is run at the start of the slot.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes accepting scheduled commits. | SIGNER |
    /// | `1` | Outbox Intent Program. CPI target for creating outbox intent PDAs. | - |
    /// | `2` | Magic Context. Contains the initially scheduled commits. | WRITE |
    /// | `3..n` | Outbox intent PDAs. One PDA per accepted intent, with seeds `["outbox-intent", intent_id.to_le_bytes()]`. | WRITE |
    AcceptScheduleCommits,

    /// Deprecated, moved into the outbox intent program. Always errors.
    /// The bump is retained to preserve the serialized instruction ABI.
    ScheduledCommitSent((u64, u64)),

    /// Schedules execution of a single *base intent*.
    ///
    /// A "base intent" is an atomic unit of work executed by the validator on the Base layer,
    /// such as:
    /// - executing standalone base actions (`BaseActions`)
    /// - committing a set of accounts (`Commit`)
    /// - committing and undelegating accounts, optionally with post-actions (`CommitAndUndelegate`)
    ///
    /// This instruction is the legacy/single-intent variant of scheduling. For batching multiple
    /// independent intents into a single instruction, see [`MagicBlockInstruction::ScheduleIntentBundle`].
    ///
    /// Layout: `{ payer, magic_context, [magic_fee_vault], account_0, ... }`
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Payer. Requests the intent to be scheduled. | WRITE, SIGNER |
    /// | `1` | Magic Context. Stores scheduled intents. | WRITE |
    /// | `2` | Magic fee-vault. Required for delegated, non-confined payers; otherwise optional. If present when not required, it is validated as usual but skipped for fee charging. | WRITE, OPTIONAL |
    /// | `m..n` | Intent accounts. Accounts referenced by the intent, including action accounts. `m` is `2` when the fee-vault is omitted and `3` when present. | - |
    ///
    /// # Data
    /// The embedded [`MagicBaseIntentArgs`] encodes account references by indices into the
    /// accounts array.
    ScheduleBaseIntent(MagicBaseIntentArgs),

    /// Schedule a new task for execution
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Payer. Requests task scheduling. | WRITE, SIGNER |
    ScheduleTask(ScheduleTaskArgs),

    /// Cancel a task
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Task authority. Requests task cancellation. | WRITE, SIGNER |
    CancelTask { task_id: i64 },

    /// Disables the executable check, needed to modify the data of a program
    /// in preparation to deploying it via LoaderV4 and to modify its authority.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes the executable-check change. | SIGNER |
    DisableExecutableCheck,

    /// Enables the executable check, and should run after
    /// a program is deployed with the LoaderV4 and we modified its authority
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes the executable-check change. | SIGNER |
    EnableExecutableCheck,

    /// Noop instruction
    Noop(u64),

    /// Schedules execution of a *bundle* of intents in a single instruction.
    ///
    /// An intent bundle is an atomic unit of work executed by the validator on the Base layer,
    /// such as:
    /// - standalone base actions
    /// - an optional `Commit`
    /// - an optional `CommitAndUndelegate`
    ///
    /// This is the recommended scheduling path when the caller wants to submit multiple
    /// independent intents while paying account overhead only once.
    ///
    /// Layout: `{ payer, magic_context, [magic_fee_vault], account_0, ... }`
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Payer. Requests the bundle to be scheduled. | WRITE, SIGNER |
    /// | `1` | Magic Context. Stores scheduled intents. | WRITE |
    /// | `2` | Magic fee-vault. Required for delegated, non-confined payers; otherwise optional. If present when not required, it is validated as usual but skipped for fee charging. | WRITE, OPTIONAL |
    /// | `m..n` | Intent accounts. All accounts referenced by any intent. `m` is `2` when the fee-vault is omitted and `3` when present. | - |
    ///
    /// # Data
    /// The embedded [`MagicIntentBundleArgs`] encodes account references by their actual
    /// indices in the accounts array.
    ScheduleIntentBundle(MagicIntentBundleArgs),

    /// Creates a new Magic account with rent paid by a sponsor.
    /// The account is automatically owned by the calling program (CPI caller).
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Sponsor. Pays rent; can be PDA or oncurve. | WRITE |
    /// | `1` | Magic account. Account to create; must have 0 lamports. | WRITE |
    /// | `2` | Vault. Receives rent payment. | WRITE |
    CreateMagicAccount {
        /// Initial data length in bytes
        data_len: u32,
    },

    /// Resizes an existing Magic account, adjusting rent accordingly.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Sponsor. Pays or receives the rent difference. | WRITE |
    /// | `1` | Magic account. Account to resize. | WRITE |
    /// | `2` | Vault. Holds lamports for rent transfer. | WRITE |
    ResizeMagicAccount {
        /// New data length in bytes
        new_data_len: u32,
    },

    /// Closes a Magic account, refunding rent to the sponsor.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Sponsor. Receives rent refund. | WRITE |
    /// | `1` | Magic account. Account to close. | WRITE |
    /// | `2` | Vault. Source of rent refund. | WRITE |
    CloseMagicAccount,

    /// Creates or verifies a local Magic ATA.
    ///
    /// # Account references
    /// - **0.** `[SIGNER, WRITE]` Payer/sponsor
    /// - **1.** `[WRITE]`  Canonical ATA PDA
    /// - **2.** `[]`       Mint
    /// - **3.** `[]`       Token program
    CreateMagicAta { wallet_owner: Pubkey },

    /// Clone a single account that fits in one transaction (<63KB data).
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes cloning. | WRITE, SIGNER |
    /// | `1` | Account. Account to clone. | WRITE |
    CloneAccount {
        pubkey: Pubkey,
        data: Vec<u8>,
        fields: AccountCloneFields,
        actions: Vec<Instruction>,
    },

    /// Initialize a multi-transaction clone for a large account.
    /// Adds the pubkey to PENDING_CLONES. Must be followed by CloneAccountContinue
    /// with is_last=true to complete.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes cloning. | WRITE, SIGNER |
    /// | `1` | Account. Account to clone. | WRITE |
    CloneAccountInit {
        pubkey: Pubkey,
        total_data_len: u32,
        initial_data: Vec<u8>,
        fields: AccountCloneFields,
    },

    /// Continue a multi-transaction clone with the next data chunk.
    /// If is_last=true, removes the pubkey from PENDING_CLONES.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes cloning. | WRITE, SIGNER |
    /// | `1` | Account. Account being cloned. | WRITE |
    CloneAccountContinue {
        pubkey: Pubkey,
        offset: u32,
        data: Vec<u8>,
        is_last: bool,
        actions: Vec<Instruction>,
        needs_undelegation: bool,
    },

    /// Cleanup a partial clone on failure. Removes from PENDING_CLONES
    /// and deletes the account.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes cleanup. | WRITE, SIGNER |
    /// | `1` | Account. Account to clean up. | WRITE |
    CleanupPartialClone { pubkey: Pubkey },

    /// Finalize program deployment from a buffer account.
    /// Does the following:
    /// 1. Copies data from buffer account to program account
    /// 2. Sets loader header with Retracted status and validator authority
    /// 3. Closes buffer account
    ///
    /// After this, LoaderV4::Deploy must be called, then SetProgramAuthority.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes finalization. | SIGNER |
    /// | `1` | Program account. Program account to finalize. | WRITE |
    /// | `2` | Buffer account. Closed after finalization. | WRITE |
    FinalizeProgramFromBuffer { remote_slot: u64 },

    /// Finalize V1 program deployment from a buffer account.
    /// V1 programs are converted to V3 (upgradeable loader) format.
    /// Does the following:
    /// 1. Creates program_data account with V3 ProgramData header + ELF
    /// 2. Creates program account with V3 Program header
    /// 3. Closes buffer account
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes finalization. | SIGNER |
    /// | `1` | Program account. Program account to finalize. | WRITE |
    /// | `2` | Program data account. Created with V3 ProgramData header and ELF data. | WRITE |
    /// | `3` | Buffer account. Closed after finalization. | WRITE |
    FinalizeV1ProgramFromBuffer { remote_slot: u64, authority: Pubkey },

    /// Update the authority in a LoaderV4 program header.
    /// Used after Deploy to set the final chain authority.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes the authority update. | SIGNER |
    /// | `1` | Program account. LoaderV4 program account to update. | WRITE |
    SetProgramAuthority { authority: Pubkey },

    /// Attaches a callback to a previously scheduled action in the latest intent.
    ///
    /// Must be called via CPI from the program that originally scheduled the
    /// action. The caller's program ID is checked against the action's
    /// `source_program` field for authorization.
    ///
    /// A callback fee is deducted from the delegated payer into the magic fee-vault.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Payer. Delegated payer charged for the callback. | WRITE, SIGNER |
    /// | `1` | Magic Context. Contains the latest scheduled intent. | WRITE |
    /// | `2` | Magic fee-vault. Required; receives the callback fee. | WRITE |
    AddActionCallback(AddActionCallbackArgs),

    /// Evict an account from the ephemeral validator.
    /// Sets the account to empty state (lamports=0, data=[], owner=default,
    /// delegated=false, confined=false, ephemeral=true).
    /// The ephemeral+default-owner combination triggers automatic removal
    /// from AccountsDb during commit (see AccountsDb::upsert).
    /// Rejects accounts that are delegated or undelegating.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes eviction. | SIGNER |
    /// | `1` | Account. Account to evict. | WRITE |
    EvictAccount { pubkey: Pubkey },

    /// Reserved: crank execution moved to the Crank program's
    /// [`CrankInstruction::ExecuteCrank`]. The variant is kept so
    /// `CloseMagicAta` retains its wire discriminant for existing clients
    /// (MagicRoot / eSPL).
    _ExecuteCrank,

    /// Closes a drained Magic ATA previously created via
    /// `CreateMagicAta`. No-op unless the account matches the
    /// Magic ATA marker for the signing wallet owner and holds zero
    /// tokens, so it can be appended unconditionally to withdrawal flows.
    ///
    /// # Account references
    /// - **0.** `[SIGNER]` Wallet owner
    /// - **1.** `[WRITE]`  Canonical ATA PDA
    CloseMagicAta,

    /// Closes the outbox intent PDA on successful execution of the intent.
    /// Runs identically on replicas replaying the same transaction.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes closing the intent. | WRITE, SIGNER |
    /// | `1` | MagicBlock program. Must match the MagicBlock program ID. | - |
    /// | `2` | Outbox intent PDA. Account to close, with seeds `["outbox-intent", intent_id.to_le_bytes()]`. | WRITE |
    CloseOutboxIntent(u64),

    /// Sets or advances the execution stage of an outbox intent.
    /// Must be called before sending the L1 transaction.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator Authority. Authorizes the stage update. | SIGNER |
    /// | `1` | Outbox intent PDA. Account to update, with seeds `["outbox-intent", intent_id.to_le_bytes()]`. | WRITE |
    SetIntentExecutionStage {
        intent_id: u64,
        stage: ExecutionStage,
        recovery_commit_nonces: Vec<(Pubkey, u64)>,
    },
}

impl MagicBlockInstruction {
    pub fn try_to_vec(&self) -> Result<Vec<u8>, wincode::WriteError> {
        wincode::serialize(self)
    }
}

#[derive(Default, Clone, Serialize, Deserialize, Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub struct AccountModification {
    pub pubkey: Pubkey,
    pub owner: Option<Pubkey>,
    pub delegated: Option<bool>,
    pub confined: Option<bool>,
}

#[derive(Default, Clone, Serialize, Deserialize, Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub struct AccountModificationForInstruction {
    pub owner: Option<Pubkey>,
    pub delegated: Option<bool>,
    pub confined: Option<bool>,
}

/// Common fields for cloning an account.
#[derive(
    Default, Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq, SchemaRead, SchemaWrite,
)]
pub struct AccountCloneFields {
    pub lamports: u64,
    pub owner: Pubkey,
    pub executable: bool,
    pub delegated: bool,
    pub confined: bool,
    pub remote_slot: u64,
}

/// Instruction(s) for Callback Executor builtin-program
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub enum CallbackInstruction {
    /// Executes a callback
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Validator authority | SIGNER |
    /// | `1` | Callback signer PDA | - |
    /// | `2..n` | Accounts required by the embedded instructions | - |
    ExecuteCallback { instruction: Instruction },
}

/// Account reference inside a [`CompiledCrankInstruction`], indexing into the
/// outer [`CrankInstruction::ExecuteCrank`] account list to avoid duplicating
/// 32-byte pubkeys in the instruction data.
#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub struct CompiledCrankAccount {
    /// Index into the outer `ExecuteCrank` instruction's accounts.
    pub index: u8,
    /// Whether the inner instruction requires this account as a signer
    /// (only valid for the task authority's read-only crank signer PDA).
    pub is_signer: bool,
    /// Whether the inner instruction requires this account to be writable.
    pub is_writable: bool,
}

/// Compact representation of a scheduled instruction executed by
/// [`CrankInstruction::ExecuteCrank`].
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub struct CompiledCrankInstruction {
    /// Index of the target program into the outer `ExecuteCrank` accounts.
    pub program_id_index: u8,
    /// Ordered account references for the inner instruction.
    pub accounts: Vec<CompiledCrankAccount>,
    /// Opaque instruction data forwarded to the target program.
    pub data: Vec<u8>,
}

/// Instruction(s) for the Crank Executor builtin-program.
///
/// **Backward-compatibility shim (temporary):** kept only so legacy
/// `MagicBlockInstruction::ScheduleTask` clients continue working after the
/// Hydra migration; remove once all callers migrate to direct Hydra cranks.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub enum CrankInstruction {
    /// Executes the compiled instructions of a legacy `ScheduleTask` task via
    /// CPI from the Crank program, signing for the authority's crank signer PDA
    /// (see [`crate::pda::crank_signer_pda`]) when requested by an inner meta.
    ///
    /// Stored verbatim as the single scheduled instruction of a validator-created
    /// ephemeral Hydra crank (with zero outer signer metas), so unmodified
    /// `hydra-ephemeral` `Trigger` verifies it byte-for-byte before this
    /// instruction runs.
    ///
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0..n` | Deduplicated programs and accounts of the inner instructions (all non-signer). | - |
    ExecuteCrank {
        authority: Pubkey,
        task_id: i64,
        instructions: Vec<CompiledCrankInstruction>,
    },
}

/// Instructions for the Magic account builtin program: creates,
/// resizes, and closes Magic accounts.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub enum MagicAccountInstruction {
    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Sponsor account (pays rent, can be PDA or oncurve) | WRITE |
    /// | `1` | Magic account to create (must have 0 lamports) | WRITE |
    /// | `2` | Vault account (receives rent payment) | WRITE |
    CreateMagicAccount { data_len: u32 },

    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Sponsor account (pays/receives rent difference) | WRITE |
    /// | `1` | Magic account to resize | WRITE |
    /// | `2` | Vault account (holds/receives lamports for rent transfer) | WRITE |
    ResizeMagicAccount { new_data_len: u32 },

    /// # Account references
    /// | Index | Account | Access |
    /// | --- | --- | --- |
    /// | `0` | Sponsor account (receives rent refund) | WRITE |
    /// | `1` | Magic account to close | WRITE |
    /// | `2` | Vault account (source of rent refund) | WRITE |
    CloseMagicAccount,
}

/// Instruction(s) for the outbox intent builtin-program: stores accepted
/// intents in per-intent PDA accounts and tracks their execution stage
/// until they are sent to Base.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub enum OutboxIntentInstruction {
    /// Creates and populates an outbox intent PDA account. CPI-only, called
    /// by the magic program from `MagicBlockInstruction::AcceptScheduleCommits`
    /// after popping the intent off `MagicContext`. `data` is the already
    /// serialized `OutboxIntentBundle` bytes. Claims ownership of the PDA
    /// directly (it arrives as a fresh, system-owned, zero-lamport account),
    /// so no rent-paying vault or Magic account program CPI is needed.
    ///
    /// # Account references
    /// - 0. [SIGNER] Sponsor (validator authority)
    /// - 1. [WRITE]  Outbox intent PDA to create
    CreateOutboxIntent { data: Vec<u8> },

    /// Closes the outbox intent PDA on successful execution of the intent.
    /// The PDA never held lamports, so this just zeroes and marks it closed
    /// directly - no rent refund or Magic account program CPI is needed.
    ///
    /// # Account references
    /// - **0.** `[SIGNER]` Validator Authority
    /// - **1.** `[WRITE]`  Outbox intent PDA to close, seeds: `["outbox-intent", intent_id.to_le_bytes()]`
    CloseOutboxIntent(u64),

    /// Records the settlement result, emits its receipt logs, and closes the outbox.
    /// The payload is replayable and remains discoverable in transaction history.
    ///
    /// # Account references
    /// - 0. [SIGNER] Validator Authority
    /// - 1. [WRITE]  Outbox intent PDA, seeds: `["outbox-intent", intent_id.to_le_bytes()]`
    ScheduledCommitSent(SentCommit),

    /// Sets or advances the execution stage of an outbox intent.
    /// Must be called before sending the L1 transaction.
    ///
    /// # Account references
    /// - 0. [SIGNER] Validator Authority
    /// - 1. [WRITE]  Outbox intent PDA, seeds: `["outbox-intent", intent_id.to_le_bytes()]`
    SetIntentExecutionStage {
        intent_id: u64,
        stage: ExecutionStage,
        recovery_commit_nonces: Vec<(Pubkey, u64)>,
    },
}

impl OutboxIntentInstruction {
    pub fn try_to_vec(&self) -> Result<Vec<u8>, wincode::WriteError> {
        wincode::serialize(self)
    }
}
