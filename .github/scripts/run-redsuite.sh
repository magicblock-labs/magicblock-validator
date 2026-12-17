#!/usr/bin/env bash
set -euo pipefail
family=${1:-}
case "$family" in
  redshift|redhat|redline) ;;
  *) echo "Usage: $0 {redshift|redhat|redline}" >&2; exit 1 ;;
esac
[ -n "${REDSUITE_CLONE_URL:-}" ] || unset REDSUITE_CLONE_URL
args=("$family" run)
if [ "$family" = redshift ]; then
  args+=(--fresh-concurrency 1)
fi
if [ "$family" = redline ]; then
  args+=(--profile lite --duration 30s)
fi
exec bash "$(dirname "$0")/ci-run.sh" ./redsuite-dist/redsuite "${args[@]}"
