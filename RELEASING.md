# Releasing

A release is made from a version tag. The workflow builds and checks the files and leaves a
**draft** GitHub release; nothing is public until the owner publishes that draft by hand.

## Before the tag

- One version everywhere: `client/Cargo.toml`, `server/Cargo.toml` and the wrapper manifests.
  `sh scripts/release/stamp-version.sh` writes the client version into the manifests;
  `server/Cargo.toml` is changed by hand. `sh scripts/release/stamp-version.sh --check` must
  print nothing and exit 0.
- That change is merged on `main`, and the CI run of that commit on `main` is green.

## Owner steps

1. On an up-to-date `main`: `git tag vX.Y.Z` (the version in the files, with a `v`).
2. `git push origin vX.Y.Z`
3. Wait for the **Release** workflow of that tag to finish (Actions tab).
4. Open the draft release of `vX.Y.Z` (Releases page). Check that it has the eleven files below,
   that the checksums in the notes match `SHA256SUMS`, and, if you like, download the files and
   run `sha256sum -c SHA256SUMS` (Linux) or `shasum -a 256 -c SHA256SUMS` (macOS).
5. Publish the draft. Until you do, only people with write access see it.

**A tag cannot be moved or deleted afterwards** (a repository rule protects `v*` tags). A wrong
tag, or a failed run you cannot fix by rerunning it, means a new version number: change the
version in the files, merge, and tag again.

## What the workflow does

`.github/workflows/release.yml`, started by the push of a `v*` tag:

1. Scans the whole history of the tagged commit for secrets (gitleaks).
2. Checks that the tag is `v` plus the version in the files, and that the client, the server and
   the manifests agree (`stamp-version.sh --check`).
3. Builds and checks the files (`.github/workflows/build-release.yml`): `cosmea` for Linux x64
   and arm64 (static) and macOS arm64 and x64, the Claude Code plugin, Codex plugin, Gemini CLI
   extension and skill archives, `LICENSE.md` and `THIRD_PARTY_LICENSES.md`, and one
   `SHA256SUMS` over all of them.
4. Only for a tag pushed to this repository: downloads those files, checks them again against
   `SHA256SUMS` (no file missing, changed or extra), refuses a tag that has a release already,
   writes the notes (version, files and SHA-256, how to verify, license) and creates the draft
   with `gh release create --draft --prerelease --verify-tag`. Every release below 1.0.0 is
   marked pre-release; the job refuses a tag that is not `v0.N.N` until that is looked at again.

## What it does not do

- It never publishes a release, never edits or replaces one, and never deletes one.
- It pushes no container image and logs in to no registry. The worker image is not distributed:
  each user builds it from `client/worker-image/Dockerfile`.
- It creates no tag and pushes no commit.
- It holds no secret but the run's own token. Only the last job may write, and only to the
  repository's releases (`contents: write`).

`client/tests/release_files.rs` pins the text of the workflows and fails on any change it does not
list, including any other way to create or change a release.
