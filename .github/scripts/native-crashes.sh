#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob

# core_pattern applies to the whole runner, so use this on isolated Linux CI.
directory="${RUNNER_TEMP:?}/native-crashes"
original_pattern="$directory/core-pattern"

case "${1:-}" in
  run)
    shift
    if (( $# == 0 )); then
      echo "Usage: $0 run COMMAND [ARGS...]" >&2
      exit 2
    fi
    mkdir -m 700 -p "$directory"
    sysctl -n kernel.core_pattern > "$original_pattern"
    sudo -n sysctl -qw "kernel.core_pattern=$directory/core.%p.%s.%t"
    if ! ulimit -Sc unlimited; then
      sudo -n prlimit --pid "$$" --core=unlimited:unlimited
    fi

    # Exercise the kernel path once. Remove the probe before running the workload.
    bash -c 'kill -SEGV "$$"' >/dev/null 2>&1 &
    probe=$!
    status=0
    { wait "$probe" || status=$?; } 2>/dev/null
    cores=("$directory"/core."$probe".11.*)
    if [[ "$status" != 139 || "${#cores[@]}" != 1 || ! -s "${cores[0]:-}" ]]; then
      echo "::error::Native crash probe did not produce a core in $directory (exit $status)"
      exit 1
    fi
    rm -- "${cores[0]}"
    exec "$@"
    ;;

  collect)
    [[ -f "$original_pattern" ]] || exit 0
    if ! sudo -n sysctl -qw "kernel.core_pattern=$(< "$original_pattern")"; then
      echo "::warning::Could not restore the runner's core_pattern"
    fi
    cores=("$directory"/core.*.*.*)
    (( ${#cores[@]} )) || exit 0

    reports="$directory/reports"
    mkdir -p "$reports"
    if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
      echo "found=true" >> "$GITHUB_OUTPUT"
    fi

    # Install debugger tools only when a process crashed.
    if ! command -v gdb >/dev/null || ! command -v eu-unstrip >/dev/null; then
      if ! sudo -n apt-get update -qq || ! sudo -n apt-get install -y -qq gdb elfutils; then
        echo "::warning::Could not install native crash debugging tools"
      fi
    fi

    for core in "${cores[@]}"; do
      name=${core##*/}
      IFS=. read -r _ pid signal timestamp <<< "$name"
      report="$reports/$name.txt"
      printf 'PID: %s\nSignal: %s\nDump time (Unix): %s\nCore bytes: %s\n' \
        "$pid" "$signal" "$timestamp" "$(stat -c %s "$core")" > "$report"

      # Use the main ELF mapping rather than the (possibly renamed) thread.
      module=
      if command -v eu-unstrip >/dev/null; then
        module=$(timeout 20s eu-unstrip -n --core="$core" 2>/dev/null |
          sed -nE 's/^[^ ]+ +(.+) +[^ ]+ +\[exe\]$/\1/p') || module=
      fi
      executable=${module#* }
      build_id=${module%% *}
      gdb_target=(--core "$core")
      if [[ -r "$executable" ]]; then
        printf 'Executable: %s\nBuild ID: %s\n' "$executable" "${build_id%%@*}" >> "$report"
        gdb_target=(--se "$executable" "${gdb_target[@]}")
      else
        echo 'Executable could not be resolved from the core; symbols may be incomplete.' >> "$report"
      fi

      # Skip GDB's startup banner, which can contain process arguments.
      errors="$directory/gdb.stderr"
      if ! DEBUGINFOD_URLS= timeout 45s gdb -nx -batch -iex 'set auto-load off' \
        "${gdb_target[@]}" \
        -ex 'set print frame-arguments none' -ex 'echo Native backtrace:\n' \
        -ex 'thread apply all backtrace' 2>"$errors" |
        sed -n '/^Native backtrace:$/,$p' >> "$report" ||
        ! grep -q '^#0' "$report"; then
        echo 'Could not obtain a native backtrace.' >> "$report"
      fi
      if grep -qi 'truncat' "$errors"; then
        echo 'GDB reported that the core was truncated.' >> "$report"
      fi
      echo "::warning::Native crash: PID $pid, signal $signal ($name.txt)"
    done
    ;;

  *) echo "Usage: $0 run COMMAND [ARGS...] | collect" >&2; exit 2 ;;
esac
