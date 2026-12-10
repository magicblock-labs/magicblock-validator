#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob

# core_pattern applies to the whole runner, so use this on isolated Linux CI.
directory="${RUNNER_TEMP:?}/native-crashes"
original_pattern="$directory/core-pattern"

executable_at_entry() {
  local entry=$1 range path

  # The NT_FILE mapping containing AT_ENTRY belongs to the executable, not the loader.
  while read -r range _ _ path; do
    [[ "$range" =~ ^([[:xdigit:]]+)-([[:xdigit:]]+)$ && "$path" == /* ]] || continue
    if (( entry >= 16#${BASH_REMATCH[1]} && entry < 16#${BASH_REMATCH[2]} )); then
      printf '%s\n' "$path"
      return
    fi
  done
}

build_id_at_entry() {
  local entry=$1 range build_id rest
  while read -r range build_id rest; do
    [[ "$range" =~ ^(0x[[:xdigit:]]+)\+(0x[[:xdigit:]]+)$ ]] || continue
    if (( entry >= BASH_REMATCH[1] && entry - BASH_REMATCH[1] < BASH_REMATCH[2] )); then
      printf '%s\n' "${build_id%%@*}"
      return
    fi
  done
}

case "${1:-}" in
  run)
    shift
    if (( $# == 0 )); then
      echo "Usage: $0 run COMMAND [ARGS...]" >&2
      exit 2
    fi
    (umask 077; mkdir -p "$directory")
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
    if ! command -v gdb >/dev/null || ! command -v eu-readelf >/dev/null; then
      if ! timeout 60s sudo -n apt-get update -qq ||
        ! timeout 90s sudo -n apt-get install -y -qq gdb elfutils; then
        echo "::warning::Could not install native crash debugging tools"
      fi
    fi

    export LC_ALL=C DEBUGINFOD_URLS=
    for core in "${cores[@]}"; do
      name=${core##*/}
      IFS=. read -r _ pid signal timestamp <<< "$name"
      report="$reports/$name.txt"
      printf 'PID: %s\nSignal: %s\nDump time (Unix): %s\nCore bytes: %s\n' \
        "$pid" "$signal" "$timestamp" "$(stat -c %s "$core")" > "$report"

      notes=$(timeout 20s eu-readelf -n "$core" 2>/dev/null) || :
      modules=$(timeout 20s eu-unstrip -n --core="$core" 2>/dev/null) || :
      entry=$(sed -nE 's/^[[:space:]]*ENTRY:[[:space:]]+(0x[[:xdigit:]]+)[[:space:]]*$/\1/p' <<< "$notes")
      executable=
      build_id=
      if [[ "$entry" =~ ^0x[[:xdigit:]]+$ ]]; then
        executable=$(executable_at_entry "$entry" <<< "$notes")
        build_id=$(build_id_at_entry "$entry" <<< "$modules")
      fi
      printf 'Executable: %s\nBuild ID: %s\n' "${executable:-unavailable}" "${build_id:-unavailable}" >> "$report"

      gdb_target=(--core "$core")
      if [[ -r "$executable" ]]; then
        gdb_target=(--se "$executable" "${gdb_target[@]}")
      fi

      # Skip GDB's startup banner, which can contain process arguments.
      errors="$directory/gdb.stderr"
      gdb_status=0
      timeout 45s gdb -nx -batch -iex 'set auto-load off' \
        "${gdb_target[@]}" \
        -ex 'set print frame-arguments none' -ex 'echo Native backtrace:\n' \
        -ex 'thread apply all backtrace' 2>"$errors" |
        sed -n '/^Native backtrace:$/,$p' >> "$report" || gdb_status=$?
      if (( gdb_status )); then
        printf 'GDB exited with status %s.\n' "$gdb_status" >> "$report"
      fi
      if grep -qi 'truncat' "$errors"; then
        echo 'GDB reported that the core was truncated.' >> "$report"
      fi
      if ! grep -q '^#0[[:space:]]' "$report"; then
        printf '\nFallback backtrace (elfutils):\n' >> "$report"
        timeout 20s eu-stack --core="$core" --module >> "$report" 2>/dev/null || :
      fi
      if ! grep -q '^#0[[:space:]]' "$report"; then
        echo 'Could not obtain a native backtrace.' >> "$report"
      fi
      if [[ -n "$modules" ]]; then
        printf '\nMapped modules and build IDs:\n%s\n' "$modules" >> "$report"
      fi
      echo "::warning::Native crash: PID $pid, signal $signal ($name.txt)"
    done
    ;;

  *) echo "Usage: $0 run COMMAND [ARGS...] | collect" >&2; exit 2 ;;
esac
