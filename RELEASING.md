# Releasing

A release is made from a version tag `v0.Y.Z`. The workflow builds and checks the files and leaves
a **draft** GitHub release, which the owner publishes by hand.

**What is public before that.** Only the release page stays private until it is published (until
then only people with write access see it). The repository is public, and so is the workflow run
of the tag:

- Anyone can read the run's logs. They print the SHA-256 of every file (`SHA256SUMS`) and the
  whole release notes.
- Any signed-in GitHub user can download the run's artifacts, which are all the built files, from
  the run page until they expire, 14 days after the run.

## Before the tag

- One version everywhere: `client/Cargo.toml`, `server/Cargo.toml` and the wrapper manifests.
  Change `client/Cargo.toml` and `server/Cargo.toml` by hand, then run
  `sh scripts/release/stamp-version.sh`: it writes the client version into the wrapper manifests
  and nothing else. `sh scripts/release/stamp-version.sh --check` must then print nothing and
  exit 0.
- Refresh `Cargo.lock`: the stamp script does not touch it, and every build runs with
  `--locked`. Run `cargo build` and commit the changed `Cargo.lock` with the version change.
- That change is merged on `main`, and the CI run of that commit on `main` is green.
- Versions from 1.0.0 on need a workflow change first: the workflow refuses any tag that is not
  `v0.N.N`, because every release below 1.0.0 is marked pre-release and its notes say so.

## Owner steps

Tag the commit CI tested on `main`, not whatever your local checkout holds:

1. `git fetch origin`
2. Check that the latest commit of `origin/main` is the one with the version change and that its
   CI run is green (Actions tab, or the commit's check mark on GitHub).
3. `git tag v0.Y.Z origin/main` (the version in the files, with a `v`).
4. `git push origin v0.Y.Z`
5. Wait for the **Release** workflow of that tag to finish (Actions tab). A tag that is not
   `v0.N.N`, or not `v` plus the version in the files, fails within a minute or two, in the
   version job, before anything is built.
6. Open the draft release of `v0.Y.Z` (Releases page). Check that it has these eleven files:
   - `cosmea-darwin-arm64`, `cosmea-darwin-x64`, `cosmea-linux-arm64`, `cosmea-linux-x64`
   - `cosmea-claude-plugin.tar.gz`, `cosmea-codex-plugin.tar.gz`,
     `cosmea-gemini-plugin.tar.gz`, `cosmea-skill.tar.gz`
   - `LICENSE.md`, `THIRD_PARTY_LICENSES.md`
   - `SHA256SUMS`

   Compare the release's `SHA256SUMS` with the checksums printed in the build run's log (the
   checksum job of the Release run prints the whole file). If you like, also download the files
   and run `sha256sum -c SHA256SUMS` (Linux) or `shasum -a 256 -c SHA256SUMS` (macOS).
7. Publish the draft.

**A tag cannot be moved or deleted afterwards.** A repository rule protects `v*` tags against
update and deletion, and it must stay on: the workflow relies on it. The run builds the commit the
tag named when the run started, and the publish job attaches those files to the tag; only the rule
keeps the tag on that commit in between and after. (The publish job also checks, just before it
creates the draft, that the tag still names the built commit, and stops if not.) A wrong tag, or a failed run you cannot fix by rerunning it,
means a new version number: change the version in the files, merge, and tag again.

## When something goes wrong

**A build must be held back.** Deleting or never publishing the draft is not enough: the run's
artifacts stay downloadable for 14 days. Delete them: open the run (Actions tab, the **Release**
run of the tag), and in its **Artifacts** section delete each artifact with its trash icon. To
remove the run with its logs and artifacts altogether, use **Delete workflow run** in the run's
`...` menu, or `gh run delete <run-id>`. Then delete the draft release, if there is one. Logs that
were already read, and files already downloaded, cannot be called back.

**The draft step failed halfway.** If `gh release create` dies after it made the release, a
partial draft may be left, and every rerun stops with "a release of v0.Y.Z exists already". The
job refuses on purpose; do not change that. Instead:

1. Open the stale draft on the Releases page and delete it. The tag rule protects the tag, not
   drafts: the draft can be deleted, and the tag itself stays.
2. On the run page, use **Re-run failed jobs**. This works only while the run's artifacts exist,
   within 14 days of the run; after that the run cannot be completed and the version needs a new
   number.

## What the workflow does

`.github/workflows/release.yml`, started by the push of a `v*` tag:

1. Scans the whole history of the tagged commit for secrets (gitleaks).
2. Checks that the tag has the form `v0.N.N`, that it is `v` plus the version in the files, and
   that the client, the server and the manifests agree (`stamp-version.sh --check`).
3. Builds and checks the files (`.github/workflows/build-release.yml`): `cosmea` for Linux x64
   and arm64 (static) and macOS arm64 and x64, the Claude Code plugin, Codex plugin, Gemini CLI
   extension and skill archives, `LICENSE.md` and `THIRD_PARTY_LICENSES.md`, and one
   `SHA256SUMS` over all of them.
4. Only for a tag pushed to this repository: downloads those files, checks them again against
   `SHA256SUMS` (no file missing, changed or extra), checks the tag form again, checks that the
   tag still names the built commit, refuses a tag that has a release already (a draft
   included), writes the notes (version, files and SHA-256, how to verify, license) and creates
   the draft with `gh release create --draft --prerelease --verify-tag`.

## What it does not do

- It never publishes a release, never edits or replaces one, and never deletes one.
- It pushes no container image and logs in to no registry. The worker image is not distributed:
  each user builds it from `client/worker-image/Dockerfile`.
- It creates no tag and pushes no commit.
- It holds no secret but the run's own token. Only the last job may write, and only to the
  repository's releases (`contents: write`).
- It makes no build provenance attestation yet. Without one, users can check that a file is intact
  against `SHA256SUMS`, but not that it was built by this workflow from this commit. With one, an
  entry in a public transparency log would exist for good, even for a draft that is never
  published. It is a candidate for a later release.

`client/tests/release_files.rs` pins the text of the workflows and fails on any change it does not
list, including any other way to create or change a release.
