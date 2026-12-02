# Upgrade MagicBlock Validator from v2.0.x to v2.1.0

This guide assumes legacy RPC history has already been retired. Keep the
existing AccountsDB and Engine ledger. Do not rerun the V1 migration.

[Engine 0.28.0](https://github.com/magicblock-labs/magicblock-engine/releases/tag/0.28.0)
upgrades the active superblock to v2 when it opens the ledger and continues
to read retained v1 segments.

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

1. Stop v2.0.x cleanly so Engine drains pending ledger writes and indexing.
   Wait for the process to exit.
2. **Remove the legacy RocksDB directory** at
   `<engine.ledger.directory>/rocksdb` before starting v2.1.0. If it is already
   gone, continue. Leave its parent directory and all other Engine ledger
   files untouched.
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
