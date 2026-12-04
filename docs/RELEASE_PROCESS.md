# Release process

Prepare each release from the branch that maintains its release line. Merge the
intended changes there before preparing a release. Use `master` for current
development, `V<major>` for a major line (for example `V3`), or
`V<major>.<minor>` for a minor line (for example `V2.1` or `V3.4`). A version
branch can release only versions with a matching prefix; v1 releases stay on
v1 version branches.

## Prepare

Run the [Prepare release workflow](../.github/workflows/prepare-release.yml)
on the selected release-line branch; it uses that branch's workflow
and source. Supply `X.Y.Z` or `X.Y.Z-rc.N`, optionally prefixed with `v`.
Leaving the version empty promotes the current RC to stable, or selects the
next patch for a stable version. The workflow rejects versions that are not
newer, existing release branches, and existing tags.

It opens a `release/v<version>` PR targeting the selected release line, aligns
package versions, and updates local package versions in the Cargo lockfiles
without re-resolving third-party dependencies. It builds the root workspace and
`test-integration` when present, using `--locked`. These builds do not replace
the PR's test gates. A version branch needs these workflows before it can cut
a release.

Review the complete diff: version alignment also refreshes selected auxiliary
npm dependencies.

## Validate and publish

1. Wait for the PR checks, then merge the release PR into its release line.
   The [tag workflow](../.github/workflows/release-tag.yml)
   creates an annotated tag at the commit that introduced the version and opens
   a draft GitHub Release. Do not create validator `v*` release tags manually.
2. For a stable release, run the
   [package publishing workflow](../.github/workflows/publish-packages.yml)
   from `master` or a matching version branch with `release_version` set to
   the draft's tag, `v<version>`. It verifies the tagged version and branch
   ancestry, then builds and dry-runs publication from the tagged commit.
   Wait for the dry run to pass.
3. Review the draft's tag target and release notes. Publish the stable release
   to trigger actual distribution. Keep testing-only RCs as draft prereleases;
   RC/prerelease builds do not publish binaries or npm packages.
4. Verify successful jobs and expected versions in each destination: GitHub
   binaries for the validator, verifier, operator CLI, and TUI, plus the
   platform-independent `v42_calculator_program.so`; platform and wrapper npm
   packages. A GitHub Release alone does not prove that every output published.

Publication reuses the dry run's binaries for that exact tag commit and builds
from the tag if the cache misses. Dispatching the dry run from `master` also
warms its Cargo cache so later releases can reuse unchanged dependencies.

The publishing workflow reuses or builds v42 from the Engine revision in the
validator's `Cargo.lock`. Deployment hosts download the ELF from the same release
as the native binaries; they do not need an SBF toolchain.

The highest published stable version uses npm `latest` and the latest GitHub
Release designation. Older patch releases use an npm tag such as
`release-2.0` without replacing `latest`. v1 releases use npm `legacy` and
never replace the latest GitHub Release.

Pushes to `release/v*` only run version-alignment validation; they do not run the
package dry run or publish artifacts.

## Magic program API releases

`magicblock-magic-program-api` has an independent version and is not published
by validator releases on master. Merge the crate's version and lockfile changes
into master, then push an annotated `magic-program-api-vX.Y.Z` tag at the release
commit. The tag must match the stable version in the crate manifest.

The [API publishing workflow](../.github/workflows/publish-magic-program-api.yml)
checks the tag and master ancestry, checks the crate, and publishes it to crates.io.
Verify that workflow and the crates.io version separately from validator outputs.
No GitHub Release is required.

## Manual version alignment

Run the [alignment script](../.github/version-align.sh) from `.github`:

```sh
(cd .github && ./version-align.sh)
```

It requires `jq` and npm. It reads the root workspace version, updates the npm
manifest and template, and queries npm for the latest VRF oracle, RPC router,
query-filtering service, and Hydra cranker packages. Failed queries retain existing versions.
It does not generate crates or refresh Cargo lockfiles.

**`--check` also writes files and queries npm** before checking manifest
differences. A newly published auxiliary dependency can therefore cause the
check to fail after preparation.
