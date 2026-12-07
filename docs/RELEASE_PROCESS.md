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

This is a shortcut for opening a `release/v<version>` PR on the selected
release line. It aligns package versions and updates the workspace lockfiles,
rejecting changes to third-party dependency pins. It does not compile or
publish anything. A version branch needs these workflows before it can cut a
release.

Review the complete diff: version alignment also refreshes selected auxiliary
npm dependencies.

## Validate and publish

1. Wait for the PR checks, then merge the version bump as the tip of the release
   line. After the merged commit passes CI, the
   [staging workflow](../.github/workflows/release-tag.yml) builds and packages
   a stable release from that exact commit. It creates the annotated tag and
   attaches the binaries to a draft GitHub Release. Do not create validator
   `v*` release tags manually. Testing-only RCs get a draft prerelease without
   building or publishing packages.
2. Review the staging results, draft assets, tag target, and release notes.
   Keep the generated staging reference in the notes; it pins the exact npm
   bundle. If staging failed before the draft was ready, rerun the failed jobs
   on the original CI run. Review the wrapper result separately: if packing
   the wrapper failed, the draft's bundle contains only the platform packages.
3. Click **Publish release** for a stable draft. The
   [package publishing workflow](../.github/workflows/publish-packages.yml)
   verifies the staging run and publishes the same npm tarballs without
   rebuilding. Rerunning a partial publication verifies any already published
   package against its staged tarball before reusing it.
4. Verify the results in each destination: GitHub
   binaries for the validator, verifier, operator CLI, and TUI, plus the
   platform-independent `v42_calculator_program.so`; platform and wrapper npm
   packages. A GitHub Release alone does not prove that every output published.

The staging workflow reuses or builds v42 from the Engine revision in the
validator's `Cargo.lock`. Deployment hosts download the ELF from the same release
as the native binaries; they do not need an SBF toolchain.

The highest published stable version uses npm `latest` and the latest GitHub
Release designation. Older patch releases use an npm tag such as
`release-2.0` without replacing `latest`. v1 releases use npm `legacy` and
never replace the latest GitHub Release.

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

`--check` only checks the committed validator package versions. It does not
write files or contact npm.
