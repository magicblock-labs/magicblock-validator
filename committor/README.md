# magicblock-committor-service

Delivers the leader's account commits, undelegations, and associated actions to
the base chain. Start with [`CommittorService`](src/service.rs): it constructs
and supervises intake, execution, and cleanup. The validator starts this service;
scheduling itself runs in Engine on leaders and followers.

## Before and after acceptance

```text
User transaction → admission checks → MagicContext
                                          │
                                    accept transaction
                                          │
                                    durable outbox
                                          │
                         account ordering → execution → report and cleanup
```

- [`intake/`](src/intake): accepting scheduled intents.
- [`execution/`](src/execution): restart recovery, account ordering, task building,
  transaction preparation and sending, confirmation, callbacks, and cleanup.
- [`shared/`](src/shared): account state, task and transaction representation,
  sizing, and access to the durable outbox.

Acceptance moves an intent from MagicContext into its outbox account. Only
accepted intents enter execution. Startup queues recoverable outbox work before
accepting fresh intents. The shared [size estimate](../core/src/intent/limits.rs) cannot calculate the
actual base-account diff, so scheduling is not an execution guarantee.

Large payloads use [commit buffers](../programs/committor-interface/README.md)
and [address lookup tables](../table-mania/README.md). Work affecting the same
accounts is ordered while independent work can proceed concurrently.

Scheduling reserves a commit ID in each committed account and captures it in the
intent. Fees use those IDs, and retries never allocate replacements. When the
worker finishes its attempts, the next eligible intent runs in account order
even if the previous one failed. An unsettled commit keeps its outbox for
restart recovery. Base can reject later commits if it still expects an earlier ID.

## Settlement receipts

Each successful scheduling transaction logs `Scheduled intent id: <id>` and
`Outbox for scheduled intent: <address>` for every intent it creates. The address
is known before the acceptance transaction creates its account; an absent outbox
at that point means the intent is still queued.

After settlement, the committor asks Engine to sign and execute
`OutboxIntentInstruction::ScheduledCommitSent(SentCommit)`. Its payload contains
the result, actual base-chain signatures, and callback scheduling results.
Execution emits the same `Settlement receipt ...` logs on leaders and followers,
including `Settlement receipt intent id: <id>` and
`Settlement receipt signature[0]: <signature>`, and closes the outbox in that
transaction. Failed submission leaves the outbox pending.

Clients discover completion through `getSignaturesForAddress(outbox)` and
`getTransaction(signature)`, including after the account closes. Select a successful
completion transaction from the outbox program with the matching intent ID;
acceptance and progress transactions are not receipts. Check scheduling success
as well: failed transactions can contain logs without creating an intent. The
serialized completion payload remains the full result if diagnostic logs are
truncated. Missing or pruned history is not proof of successful settlement.

This replaces the predicted-signature receipt contract and changes the WIP
intent/outbox format without a migration. SDK receipt support is tracked in
[SDK #304](https://github.com/magicblock-labs/ephemeral-rollups-sdk/issues/304);
RedSuite's signature-based receipt reader also needs updating before qualification.

## Completion and shutdown

Local queue acceptance does not mean settlement has completed. Base-chain
actions and local callbacks are separate executions; callback signatures alone
do not confirm their success.

Temporary Base failures back off from 25 ms to 2 s without an attempt limit.
The committor releases its execution slot during backoff and keeps the intent's
place in account order. After a lost reply or restart, it checks the signature
saved in the outbox. Rebroadcasts reuse the signed bytes. If Base confirms a
saved transaction failed, recovery rebuilds the remaining work and skips any
previously confirmed commit.

When the last valid block height is known, the committor waits for finalized
Base height to exceed it. After restart the outbox provides only the signature
and blockhash. If the height is unavailable, recovery trusts Base RPC to report
the hash invalid at the signing commitment, even on the first check.

In both cases, a replacement requires a fresh finalized history lookup at or
beyond the observed slot that finds no signature. A lagging RPC that misses
both a live hash and its signature can cause duplicate execution after restart.

Shutdown stops intake and new attempts, then allows active execution and cleanup
up to three seconds to finish. Remaining work is cancelled; unfinished outbox
records remain available for recovery. Failed or interrupted execution must not
close buffer accounts that a pending transaction might still use.

See the [leader configuration](../config.validator.example.toml) for settings and
[settlement delivery](https://github.com/magicblock-labs/knowledge-base/blob/main/projects/magicblock-validator/settlement-delivery.md)
for the detailed completion and recovery contract.

[Back to workspace](../README.md)
