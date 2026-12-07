#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"
version="$(scripts/workspace-version.sh)"
package=packages/npm-package/package.json
template=$package.tmpl

if [[ "${1:-}" == --check ]]; then
    if ! jq -e --arg version "$version" '.version == $version' "$template" >/dev/null ||
        ! jq -e --arg version "$version" '
            .version == $version and (
                [.optionalDependencies | to_entries[] | select(.key | contains("ephemeral-validator"))]
                | length > 0 and all(.value == $version)
            )
        ' "$package" >/dev/null; then
        echo "Validator npm package versions must match workspace version $version." >&2
        exit 1
    fi
    exit
fi

jq --arg version "$version" '.version = $version' "$template" > "$template.tmp"
mv "$template.tmp" "$template"

# Refresh auxiliary pins only when preparing the version change for review.
pins="$(jq -n --arg version "$version" '{"ephemeral-validator": $version}')"
for component in vrf-oracle rpc-router query-filtering-service hydra-cranker; do
    if latest="$(npm view "@magicblock-labs/$component-linux-x64" version 2>/dev/null)" &&
        [[ -n "$latest" ]]; then
        pins="$(jq --arg component "$component" --arg latest "$latest" \
            '.[$component] = $latest' <<< "$pins")"
    else
        echo "Keeping existing $component dependencies; couldn't resolve the latest version." >&2
    fi
done

jq --arg version "$version" --argjson pins "$pins" '
    .version = $version
    | .optionalDependencies |= with_entries(
        reduce ($pins | to_entries[]) as $pin (.;
            if .key | contains($pin.key) then .value = $pin.value else . end
        )
    )
' "$package" > "$package.tmp"
mv "$package.tmp" "$package"
