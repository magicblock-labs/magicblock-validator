#!/usr/bin/env bash
set -euo pipefail

current_version="$(.github/scripts/workspace-version.sh)"

if [[ ! "$current_version" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)(-rc\.([1-9][0-9]*))?$ ]]; then
  echo "Invalid current workspace version: $current_version" >&2
  exit 1
fi

current_major=$((10#${BASH_REMATCH[1]}))
current_minor=$((10#${BASH_REMATCH[2]}))
current_patch=$((10#${BASH_REMATCH[3]}))
current_rc=${BASH_REMATCH[5]:-}

if [[ -z "$INPUT_VERSION" ]]; then
  if [[ -n "$current_rc" ]]; then
    version="${current_major}.${current_minor}.${current_patch}"
  else
    version="${current_major}.${current_minor}.$((current_patch + 1))"
  fi
else
  requested_version="${INPUT_VERSION#v}"
  if [[ ! "$requested_version" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)(-rc\.([1-9][0-9]*))?$ ]]; then
    echo "Version must have the form X.Y.Z or X.Y.Z-rc.N, optionally prefixed with v" >&2
    exit 1
  fi

  new_major=$((10#${BASH_REMATCH[1]}))
  new_minor=$((10#${BASH_REMATCH[2]}))
  new_patch=$((10#${BASH_REMATCH[3]}))
  new_rc=${BASH_REMATCH[5]:-}

  newer=false
  if (( new_major > current_major ||
        (new_major == current_major && new_minor > current_minor) ||
        (new_major == current_major && new_minor == current_minor && new_patch > current_patch) )); then
    newer=true
  elif (( new_major == current_major && new_minor == current_minor && new_patch == current_patch )) && [[ -n "$current_rc" ]]; then
    if [[ -z "$new_rc" ]] || (( new_rc > current_rc )); then
      newer=true
    fi
  fi
  if [[ "$newer" != true ]]; then
    echo "Version must be newer than $current_version" >&2
    exit 1
  fi

  version="${new_major}.${new_minor}.${new_patch}"
  if [[ -n "$new_rc" ]]; then
    version+="-rc.${new_rc}"
  fi
fi

source .github/scripts/release-line.sh
if ! release_branch_matches "$RELEASE_BASE_BRANCH" "$version"; then
  echo "::error::Version $version cannot be prepared from $RELEASE_BASE_BRANCH."
  exit 1
fi

release_branch="release/v${version}"
remote_branch="$(git ls-remote --heads origin "refs/heads/${release_branch}")"
if [[ -n "$remote_branch" ]]; then
  echo "Branch $release_branch already exists" >&2
  exit 1
fi
remote_tag="$(git ls-remote --tags origin "refs/tags/v${version}")"
if [[ -n "$remote_tag" ]]; then
  echo "Tag v${version} already exists" >&2
  exit 1
fi

git switch --create "$release_branch"

awk -v version="$version" '
  BEGIN { in_section = 0; updated = 0 }
  $0 == "[workspace.package]" {
    in_section = 1
    print
    next
  }
  in_section && /^\[/ { in_section = 0 }
  in_section && /^version = "/ {
    print "version = \"" version "\""
    updated++
    next
  }
  { print }
  END { if (updated != 1) exit 1 }
' Cargo.toml > Cargo.toml.tmp
mv Cargo.toml.tmp Cargo.toml

.github/version-align.sh

for manifest in Cargo.toml test-integration/Cargo.toml; do
  [[ -f "$manifest" ]] || continue
  cargo update --workspace --manifest-path "$manifest"

  # Release preparation may bump local versions, but not dependency pins.
  python3 - "$(dirname "$manifest")/Cargo.lock" <<'PYTHON'
import subprocess
import sys
import tomllib
from pathlib import Path

lockfile = Path(sys.argv[1])

def external_pins(contents):
    return {
        (p["name"], p["version"], p["source"], p.get("checksum", ""))
        for p in tomllib.loads(contents)["package"]
        if "source" in p
    }

before = external_pins(subprocess.check_output(
    ["git", "show", f"HEAD:{lockfile}"], text=True
))
after = external_pins(lockfile.read_text())
if before != after:
    print(f"{lockfile}: release bump changed external dependencies", file=sys.stderr)
    for pin in sorted(before - after):
        print("-", *pin, file=sys.stderr)
    for pin in sorted(after - before):
        print("+", *pin, file=sys.stderr)
    sys.exit(1)
PYTHON
done

{
  echo "VERSION=$version"
  echo "RELEASE_BRANCH=$release_branch"
} >> "$GITHUB_ENV"

echo "Preparing v${version} from v${current_version} (base: ${RELEASE_BASE_BRANCH})" >> "$GITHUB_STEP_SUMMARY"
