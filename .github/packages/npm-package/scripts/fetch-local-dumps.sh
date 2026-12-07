#!/usr/bin/env bash
set -euo pipefail

# Fetch the programs and accounts bundled with mb-test-validator.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PKG_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
DUMPS_DIR="$PKG_ROOT/lib/bin/local-dumps"
RPC_URL="${SOLANA_RPC_URL:-https://rpc.magicblock.app/devnet}"

mkdir -p "$DUMPS_DIR"

# The local VRF queues reference this identity even when it is unfunded on Devnet.
cp "$PKG_ROOT/fixtures/paywJiVATrVDLYLmowJqzG6MsaCt77L8WyTnBb2754t.json" "$DUMPS_DIR/"

# Dump accounts
accounts=(
  mAGicPQYBMvcYveUZA5F5UNNwyHvfYh5xkLS2Fr1mev
  EpJnX7ueXk7fKojBymqmVuCuwyhDQsYcLVL1XMsBbvDX
  7JrkjmZPprHwtuvtuGTXp9hwfGYFAQLnLeFM52kqAgXg
  Cuj97ggrhhidhbu39TijNVqE74xvKJ69gDervRUXAxGh  # vrf oracle queue
  5hBR571xnXppuCPveTrctfTU7tJLSN94nq7kv7FRK5Tc  # vrf oracle ephemeral queue
  F72HqCR8nwYsVyeVd38pgKkjXmXFzVAM8rjZZsXWbdE
  CXMc1eCiEp9YXjanBNB6HUvbWCmxeVmhcR3bPXw8exJA  # vrf oracle data
  GKE6d7iv8kCBrsxr78W3xVdjGLLLJnxsGiuzrsZCGEvb  # queue for paywJiVATrVDLYLmowJqzG6MsaCt77L8WyTnBb2754t
  FRqXJqfCi3o6gF3Yqnkx1gKA3YnbRDJbBs6hKpme3NHJ  # deleted queue for paywJiVATrVDLYLmowJqzG6MsaCt77L8WyTnBb2754t
  Sc9MJUngNbQXSXGP3F67KvKwVnhaYn6kcioxXNVowYT  # ephemeral (delegated) test queue, index 1 for paywJ
  9yvg9551MmE8mhWd88jAPLE3noTXHoopYG1BDhmtkCeR  # delegation record for Sc9MJ ephemeral test queue
  7L9eCRv52UpGVePGj9P1zop8kzmh4SpYzYn6YhoAKHBg  # delegation metadata for Sc9MJ ephemeral test queue
)

for acc in "${accounts[@]}"; do
  out="$DUMPS_DIR/$acc.json"
  echo "Dumping account $acc -> $out"
  solana account "$acc" --output json --url "$RPC_URL" > "$out"
done

# Dump programs
programs=(
  DELeGGvXpWV2fqJUhqcF5ZSYMS4JTLjteaAMARRSaeSh
  noopb9bkMVfRPU8AsbpTUg8AQkHtKwMYZiFUjNRtMmV
  Vrf1RNUjXmQGjmQrQLvJHs9SNkvDJEsRVFPkfSQUwGz
  DmnRGfyyftzacFb1XadYhWF6vWqXwtQk5tbr6XgR3BA1
  ACLseoPoyC3cBqoUtkbjZ4aDrkurZW86v19pXz2XQnp1
  EnhkomtzKms55jXi3ijn9XsMKYpMT4BJjmbuDQmPo3YS
  SPLxh1LVZzEkX99H6rqYizhytLWPZVV296zyYDPagv2
  KeyspM2ssCJbqUhQ4k7sveSiY4WjnYsrXkC8oDbwde5
  eHyd5BU8QffvHi4GnXwxrK4WpS7pM2x9UGKHBWii7mf
)

for prog in "${programs[@]}"; do
  out="$DUMPS_DIR/$prog.so"
  echo "Dumping program $prog -> $out"
  solana program dump "$prog" "$out" --url "$RPC_URL"
done

echo "local-dumps directory: $DUMPS_DIR"
