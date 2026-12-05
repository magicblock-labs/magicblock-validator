# magicblock-aperture

Serves the leader's Solana-style HTTP RPC, WebSocket subscriptions, and optional Yellowstone stream.
Applications use Aperture to submit transactions, read accounts and history,
and follow live updates.

It works with [ChainSync](../chainsync/README.md) to load accounts and
Engine to execute transactions. Verifiers do not run this service.

Bind the configured listeners with `Aperture::bind`; the consuming `run` owns
the performance sampler and optional Yellowstone listener.

## Listeners

Use the [leader configuration](../config.validator.example.toml) for listener
addresses. For a nonzero HTTP port, the WebSocket listener uses that port plus
one. If the configured HTTP port is `0`, the OS assigns each listener a separate
ephemeral port.

Set `aperture.yellowstone-listen = "127.0.0.1:10001"` to serve live accounts,
transactions, finalized slots, and block metadata over Yellowstone gRPC. Put
TLS and authentication at the proxy, forwarding to the configured bind address.
Remove `aperture.geyser-plugins` from existing configurations, even when empty;
the validator no longer recognizes it.

Each named account filter needs at least one account or owner public key.
`datasize` and `memcmp` narrow the match but cannot be used on their own.

If a subscriber falls behind, the server stops queuing updates and reports an
error when the client can read again. A stalled response holds its subscription
slot until it ends or the client disconnects. Reconnecting starts at the live
tip without replay.

## What responses mean

A transaction signature is not proof of base-chain settlement. Aperture serves only the history retained by Engine and preserves its
transaction metadata; it does not repair fees or balances.

See [service interfaces](https://github.com/magicblock-labs/knowledge-base/blob/main/projects/magicblock-validator/service-interfaces.md)
for detailed client-facing behavior.

[Back to workspace](../README.md)
