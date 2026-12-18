#!/usr/bin/env bash
# Record the PR checkout, or decide whether a push needs validation and staging.
set -euo pipefail

tree=$(git rev-parse 'HEAD^{tree}')
artifact="ci-tree-$tree"
if [[ "$GITHUB_EVENT_NAME" == pull_request ]]; then
  printf '%s\n' "$tree" > "$RUNNER_TEMP/ci-tree.txt"
  echo "artifact=$artifact" >> "$GITHUB_OUTPUT"
  exit 0
fi

version=$(.github/scripts/workspace-version.sh)
previous=$(.github/scripts/workspace-version.sh HEAD^)
if [[ "$version" != "$previous" ]]; then
  source .github/scripts/release-line.sh
  release_branch_matches "$GITHUB_REF_NAME" "v$version"
  echo "release-tag=v$version" >> "$GITHUB_OUTPUT"
  exit 0
fi

# Reuse is optional: leave validation enabled unless there's an exact match.
before=$(jq -r '.before' "$GITHUB_EVENT_PATH") || exit 0
[[ "$before" == "$(git rev-parse HEAD^)" ]] || exit 0

# Validate changes to the CI machinery on the protected branch itself.
git diff --quiet HEAD^ HEAD -- .github/ || exit 0

head=$(gh api "repos/$GITHUB_REPOSITORY/commits/$GITHUB_SHA/pulls" |
  jq -r --arg sha "$GITHUB_SHA" --arg repo "$GITHUB_REPOSITORY" --arg branch "$GITHUB_REF_NAME" '
    first(.[] | select(.merged_at != null and .merge_commit_sha == $sha
      and .base.repo.full_name == $repo and .base.ref == $branch
      and .head.repo.full_name == $repo)) | .head.sha // empty
  ') || exit 0
[[ -n "$head" ]] || exit 0

runs=$(gh api --method GET "repos/$GITHUB_REPOSITORY/actions/workflows/ci.yml/runs" \
  -f event=pull_request -f status=success -f head_sha="$head" -f per_page=10 \
  --jq '.workflow_runs[] | select(.conclusion == "success") | .id') || exit 0
while read -r run; do
  [[ -n "$run" ]] || continue
  if gh api --method GET "repos/$GITHUB_REPOSITORY/actions/runs/$run/artifacts" \
    -f name="$artifact" --jq '.artifacts[] | select(.expired == false) | .name' |
    grep -Fx -- "$artifact" >/dev/null; then
    echo "Reusing passing PR CI from $GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/$run"
    echo 'reuse-pr-ci=true' >> "$GITHUB_OUTPUT"
    break
  fi
done <<< "$runs"
