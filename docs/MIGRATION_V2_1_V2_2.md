# Upgrade our validators from v2.1.x to v2.2.0

Upgrade each leader in place using its existing identity, programs, Engine
ledger, and AccountsDB. The cutover assumes no ledger replay before the first
post-upgrade snapshot. [Engine 0.30.1](https://github.com/magicblock-labs/magicblock-engine/releases/tag/0.30.1)
can read the existing storage, but replaying v2.1.x transactions under Agave 4.5
can produce different state. Start from durable AccountsDB state rather than
replaying across the upgrade.

## Prepare the rollout

- Stage the matching validator and `magicblock` CLI.
- Remove the `aperture.geyser-plugins` key from node configs and
  `MBV_APERTURE__GEYSER_PLUGINS` from the service environment.
- Drop `RUST_LOG_STYLE` and update log queries that match the old `EPHEM` or
  `DEVNET` prefixes. Keep `RUST_LOG`.

On nodes using Yellowstone or the failure monitor, add the native listener to
the existing `[aperture]` section and point our consumers at it. Leave the
HTTP RPC bind unchanged.

```toml
[aperture]
yellowstone-listen = "127.0.0.1:10001"
```

Check our subscription filters: each account filter needs an `account` or
`owner` key, and the stream is live-only (no `from_slot` or startup snapshot).
The failure monitor now uses Yellowstone instead of
`transactionFailureSubscribe`. Run it against the new listener:

```sh
magicblock monitor --url http://127.0.0.1:10001
```

## Cut over and verify

1. Pause writes and stop v2.1.x gracefully. Wait for the process to exit so it
   can finish flushing storage.
2. Start the new validator with the existing storage paths. Confirm the build
   and check startup logs for storage errors and replay. Verify that slots
   advance and that a retained block and transaction are readable.
3. Run our [healthcheck](../bins/magicblock/README.md#healthcheck) against the
   HTTP RPC. Where Yellowstone is enabled, confirm our consumers receive
   matching updates. Then resume writes.
4. Confirm that the next snapshot finishes and publishes a new
   `accountsdb.tar.zst` in the ledger directory.
