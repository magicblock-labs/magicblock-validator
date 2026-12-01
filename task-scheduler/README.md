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

## Configuration

Use the `[task-scheduler]` section of the
[leader configuration](../config.validator.example.toml) for timing and retention settings.
The `reset` option deletes the task database; leave it disabled for normal
restarts.

See [scheduled tasks](https://github.com/magicblock-labs/knowledge-base/blob/main/projects/magicblock-validator/scheduled-tasks.md)
for detailed authority and recovery constraints.

[Back to workspace](../README.md)

### Legacy crank execution context

The optional leader TOML setting `legacy-crank-programs` is a list of program
addresses. It defaults to an empty list. When a listed program calls
`ScheduleTask` via CPI, the validator wraps each scheduled call targeting that
same program. Other instructions in the batch keep their original ordering
and execution context. Direct client scheduling uses ordinary Hydra replay.

The stored wrapper runs at transaction level under `Crank11111111111111111111111111111111111111`.
Its CPI forwards the original data and account privileges with no PDA signer.
Programs reading the current instruction from the instructions sysvar therefore
see the legacy Crank program ID. The wrapper adds one program account meta and
64 bytes of authentication data per wrapped instruction. Hydra and transaction
size limits still apply. Configuration changes apply when tasks are scheduled.
