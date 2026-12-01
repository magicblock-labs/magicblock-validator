# magicblock-task-scheduler

Stores and runs recurring application tasks on the leader. Applications schedule
work through the [native Magic programs](../programs/magic-program/README.md);
the scheduler persists it and submits due transactions to Engine.

## Task behavior

Tasks belong to an authority. Replacing or cancelling one requires that same
authority, and cancellation does not undo work already running.

Intervals are subject to a configured minimum and are not exact wall-clock
guarantees. Persisted tasks resume after restart. Execution and progress recording
are separate operations, so applications should tolerate re-execution after a
crash.

## Crank execution

**Deprecated.** New programs should create Hydra cranks directly and verify
Hydra crank execution from the instructions sysvar with
`ephemeral_rollups_sdk::crank::hydra::require_hydra_crank` (or the Pinocchio
equivalent).

To keep legacy `ScheduleTask` programs working on unmodified `hydra-ephemeral`
and `hydra-cranker`, every task scheduled via `MagicBlockInstruction::ScheduleTask`
is wrapped into a single compact `CrankInstruction::ExecuteCrank` instruction
with zero outer signer metas. On each trigger, `hydra-ephemeral` byte-verifies
`ExecuteCrank` verbatim, and the Crank program verifies the preceding `Trigger`
and validator-created crank `(authority, task_id)` seed before invoking the
task's instructions via CPI from `Crank11111111111111111111111111111111111111`.
This preserves both instructions-sysvar `CRANK_PROGRAM_ID` checks and read-only
`crank_signer_pda` (`["crank-executor", authority]`) signatures.

## Configuration

Use the `[task-scheduler]` section of the
[leader configuration](../config.validator.example.toml) for timing and retention settings.
The `reset` option deletes the task database; leave it disabled for normal
restarts.

See [scheduled tasks](https://github.com/magicblock-labs/knowledge-base/blob/main/projects/magicblock-validator/scheduled-tasks.md)
for detailed authority and recovery constraints.

[Back to workspace](../README.md)
