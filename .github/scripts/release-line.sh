# shellcheck shell=bash

# A version can be cut from its major or minor maintenance branch. Master can
# cut any current-line release; v1 remains on its maintenance branches.
release_branches() {
  local version="${1#v}"
  [[ "$version" =~ ^([1-9][0-9]*)\.([0-9]+)\.[0-9]+(-rc\.[1-9][0-9]*)?$ ]] || return 1
  local major="${BASH_REMATCH[1]}" minor="${BASH_REMATCH[2]}"
  printf '%s\n' "V$major.$minor" "V$major"
  if [[ "$major" != 1 ]]; then
    printf '%s\n' master
  fi
}

release_branch_matches() {
  release_branches "$2" | grep -Fx -- "$1" >/dev/null
}

# A published release gives us a tag and a commit, not a dependable source
# branch. Verify the manifest and check ancestry on the permitted remote refs.
release_commit_matches() {
  local commit="$1" tag="$2" branches branch version
  branches="$(release_branches "$tag")" || return 1
  version="$(.github/scripts/workspace-version.sh "$commit")" || return 1
  [[ "v$version" == "$tag" ]] || return 1
  while IFS= read -r branch; do
    if git merge-base --is-ancestor "$commit" "refs/remotes/origin/$branch" 2>/dev/null; then
      return 0
    fi
  done <<< "$branches"
  return 1
}
