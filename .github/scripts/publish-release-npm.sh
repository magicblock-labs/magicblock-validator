#!/usr/bin/env bash
set -euo pipefail

printf '//registry.npmjs.org/:_authToken=%s\n' "${NODE_AUTH_TOKEN:?missing npm token}" > ~/.npmrc

version="${RELEASE_VERSION#v}"
result=0
for package in "$@"; do
    # npm can interpret a relative tarball path as a GitHub repository shorthand.
    package="$(realpath -- "$package")"
    manifest="$(tar -xOzf "$package" package/package.json)"
    if ! spec="$(jq -er --arg version "$version" '
        select(.version == $version) | .name + "@" + .version
    ' <<< "$manifest")"; then
        echo "::error::$package does not match $RELEASE_VERSION."
        result=1
        continue
    fi

    if npm publish "$package" --access public --tag "${NPM_CHANNEL:?missing release channel}"; then
        continue
    fi

    # Retrying a partial publish must not try to replace an existing version.
    integrity="sha512-$(openssl dgst -sha512 -binary "$package" | openssl base64 -A)"
    if [[ "$(npm view "$spec" dist.integrity --prefer-online)" == "$integrity" ]] &&
        npm dist-tag add "$spec" "$NPM_CHANNEL"; then
        echo "$spec already contains the staged package."
    else
        result=1
    fi
done
exit "$result"
