# Upgrade MagicBlock Validator from v2.0.x to v2.1.0

Upgrade in place using the existing AccountsDB and Engine ledger. Do not rerun
the V1 migration. Stage the v2.1.0 validator and `magicblock` CLI before stopping
the leader. If you run verifiers, stage the matching verifier binaries too.

RPC serves only the history retained by Engine in v2.1.0. If clients still rely
on records available only in the legacy RocksDB ledger, retire that dependency
or arrange separate access to those records before the upgrade. v2.1.0 does not
import them into Engine.

**Plan for a forward-only upgrade.** On first open,
[Engine 0.28.0](https://github.com/magicblock-labs/magicblock-engine/releases/tag/0.28.0)
upgrades the active superblock to format v2. It can still read retained v1
segments, but v2.0.x cannot reopen the upgraded ledger. If you require rollback,
preserve a matching pre-upgrade copy of the Engine ledger and AccountsDB after
shutdown. Switching binaries or restoring AccountsDB alone is not enough.

## Update the configuration

Remove the top-level `[ledger]` section and unset these legacy environment
variables in the service configuration:

- `MBV_LEDGER__BLOCK_CACHE_SIZE`
- `MBV_LEDGER__VERIFY_KEYPAIR`
- `MBV_LEDGER__RESET`

Keep the existing `[engine.ledger]` and `[engine.accountsdb]` settings.
v2.0.x creates a RocksDB database at `<engine.ledger.directory>/rocksdb` even
after the legacy history is removed. v2.1.0 neither uses nor recreates that
database.

## Upgrade steps

1. If verifiers are running, stop them cleanly while the v2.0.x leader is still
   producing blocks. Then stop the leader cleanly and wait for it to exit so
   Engine can drain pending ledger writes and indexing.
2. Retire the unused compatibility path at
   `<engine.ledger.directory>/rocksdb`. If it is a symlink, unlink it without
   deleting its target. If it contains history you need to keep, move it off
   the Engine ledger filesystem; files left there still count toward Engine's
   ledger size limit. Otherwise remove only the unused RocksDB directory.
   Leave the Engine ledger and AccountsDB untouched.
3. Start v2.1.0 with the updated config and the same storage paths. Check the
   startup logs for storage or recovery errors, confirm slots advance, and
   query a known retained block and transaction.
4. **Enable slot-stall checks.** Update the scheduled
   [healthcheck](../bins/magicblock/README.md#healthcheck) to run periodically
   against the node's direct HTTP RPC using the v2.1.0 `magicblock`
   binary. Pass both flags below. Match `--expected-slot-time` to the node's
   `engine.blockstore.blocktime` (50 ms in this example) and give each node its
   own `--slot-state` file in an existing, writable directory.

   ```sh
   magicblock healthcheck --url http://127.0.0.1:7799 --timeout 10s \
     --slot-state /var/lib/magicblock-healthcheck/leader.json --expected-slot-time 50ms
   ```

   Confirm the scheduled check succeeds and records a baseline. The second
   consecutive anomalous interval fails the check.
   Transaction and WebSocket checks still run on every invocation and require
   the v42 calculator program. Probe stages log at debug level by default.

After the upgrade, confirm that the next snapshot completes.
[Engine 0.27.0](https://github.com/magicblock-labs/magicblock-engine/releases/tag/0.27.0)
moved volatile-account snapshot writes off the execution barrier; graceful
shutdown still waits for an outstanding export.

## Restart replication, if configured

Do not run mixed v2.0.x and v2.1.0 replication peers: ledger positions are byte
offsets, and the releases use different record encodings. To rejoin, use a
v2.1.0 verifier with fresh, independent ledger and AccountsDB paths. Wait for a
completed leader snapshot (`accountsdb.tar.zst`) before starting the verifier.

Keep the verifier identity, upstream authority, allowlist, and runtime programs
aligned as described in the [verifier guide](../bins/verifier/README.md#run-a-verifier).
Confirm the verifier installs the snapshot, connects to the stream, and catches
up. A connected stream alone does not establish that it has caught up.
