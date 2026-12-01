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

**Deprecated.** New programs should create Hydra cranks directly and
authenticate execution by checking the preceding Hydra `Trigger` instruction via
the instructions sysvar. As a temporary backward-compatibility shim (remove
once callers migrate), newly scheduled self-scheduled `ScheduleTask` CPIs
targeting the calling program are wrapped in `CrankInstruction::ExecuteCrank`
(tagged with `LEGACY_CRANK_CU_LIMIT`) so unmodified `hydra-ephemeral` replays
them through `CRANK_PROGRAM_ID`. Direct client and cross-program tasks remain on
plain Hydra replay, and existing raw Hydra cranks retain their stored
instructions until rescheduled.

## Configuration

Use the `[task-scheduler]` section of the
[leader configuration](../config.validator.example.toml) for timing and retention settings.
The `reset` option deletes the task database; leave it disabled for normal
restarts.

See [scheduled tasks](https://github.com/magicblock-labs/knowledge-base/blob/main/projects/magicblock-validator/scheduled-tasks.md)
for detailed authority and recovery constraints.

[Back to workspace](../README.md)
