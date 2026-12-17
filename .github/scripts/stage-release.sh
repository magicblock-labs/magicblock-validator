#!/usr/bin/env bash
set -euo pipefail
source .github/scripts/release-line.sh
source .github/scripts/release-artifacts.sh
release_branch_matches "$GITHUB_REF_NAME" "$TAG"
[[ "v$(.github/scripts/workspace-version.sh)" == "$TAG" ]]

if tagged=$(git rev-parse --verify --quiet "refs/tags/${TAG}^{commit}"); then
  if [[ "$tagged" != "$GITHUB_SHA" ]]; then
    echo "::error::$TAG already points to $tagged, not $GITHUB_SHA."
    exit 1
  fi
else
  git config user.name "github-actions[bot]"
  git config user.email "41898282+github-actions[bot]@users.noreply.github.com"
  git tag --annotate "$TAG" --message "$TAG" "$GITHUB_SHA"
  git push origin "refs/tags/$TAG"
fi

if ! gh release view "$TAG" >/dev/null 2>&1; then
  options=(--draft --verify-tag --generate-notes)
  if [[ "$TAG" == *-rc.* ]]; then
    options+=(--prerelease)
  fi
  gh release create "$TAG" "${options[@]}" \
    --target "$GITHUB_REF_NAME" --latest=false --title "$TAG"
fi
if [[ "$TAG" == *-rc.* ]]; then
  exit 0
fi

release=$(gh release view "$TAG" --json body,isDraft)
notes=$(jq -r .body <<< "$release")
if [[ "$notes" == *'<!-- release-ci: '* ]]; then
  echo "$TAG already has a staged release candidate."
  exit 0
fi
if [[ $(jq -r .isDraft <<< "$release") != true ]]; then
  echo "::error::$TAG has already been published."
  exit 1
fi

shopt -s nullglob
assets=(release-stage/release-binaries/*)
if (( ${#assets[@]} != 17 )); then
  echo '::error::Expected 17 staged GitHub assets.'
  exit 1
fi
check_platform_packages release-stage/release-npm

gh release upload "$TAG" "${assets[@]}" --clobber
if [[ "$WRAPPER_RESULT" != success ]]; then
  echo "::warning::Native assets are staged. Retry Pack npm wrapper before publishing."
  exit 0
fi
check_wrapper_package release-stage/release-npm

# Only a complete npm bundle is ready to publish.
printf '%s\n\n<!-- release-ci: %s %s -->\n' "$notes" "$GITHUB_RUN_ID" "${CANDIDATE_ID:?missing candidate}" |
  gh release edit "$TAG" --notes-file -
