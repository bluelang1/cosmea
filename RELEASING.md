# Releasing

A release is made from a version tag `v0.Y.Z`. The workflow builds and checks the files and leaves
a **draft** GitHub release, which the owner publishes by hand.

**What is public before that.** Only the release page stays private until it is published (until
then only people with write access see it). The repository is public, and so is the workflow run
of the tag:

- Anyone can read the run's logs. They print the SHA-256 of every file (`SHA256SUMS`) and the
  whole release notes.
- Any signed-in GitHub user can download the run's artifacts, which are all the built files and
  the Upgrading text of the notes, from the run page until they expire, 14 days after the run.

## Before the tag

- One version everywhere: `client/Cargo.toml`, `server/Cargo.toml` and the wrapper manifests.
  Change `client/Cargo.toml` and `server/Cargo.toml` by hand, then run
  `sh scripts/release/stamp-version.sh`: it writes the client version into the wrapper manifests
  and nothing else. `sh scripts/release/stamp-version.sh --check` must then print nothing and
  exit 0.
- Refresh `Cargo.lock`: the stamp script does not touch it, and every build runs with
  `--locked`. Run `cargo build` and commit the changed `Cargo.lock` with the version change.
- `CHANGELOG.md` has the version's entry, under a heading `## 0.Y.Z - YYYY-MM-DD`: without the
  heading, its date or any text under it, the workflow stops before anything is built. If the
  entry has an `### Upgrading` subsection (written exactly so), its text appears in the release
  notes; write there what a person must do to update.
  `sh scripts/release/changelog-section.sh 0.Y.Z Upgrading` prints that text, as the notes will
  have it, and nothing when there is no such subsection. Indented wrapped lines are joined into
  one line for the release page. Paragraphs, lists, quotes, headings, tables whose rows start
  with `|`, and code blocks (``` or `~~~`, or indented by four spaces or more after a blank line)
  come out right; keep to these, as other forms (HTML, a table without the outer `|`, a heading
  underlined with `---`) may be joined wrongly. A paragraph indented by four spaces or more after
  a blank line keeps its line breaks. An entry with a ``` or `~~~` block that is not closed stops
  the workflow, and so does one with a version's heading (`## 0.Y.Z - `) inside such a block.
  Indent the closing mark like the opening one: four spaces deeper, or left of the list item the
  block is in, it closes nothing.
- That change is merged on `main`, and the CI run of that commit on `main` is green. The workflow
  refuses a tag on a commit that is not on `main`.
- Versions from 1.0.0 on need a workflow change first: the workflow refuses any tag that is not
  `v0.N.N`, because every release below 1.0.0 is marked pre-release and its notes say so.

## Owner steps

Tag the commit CI tested on `main`, not whatever your local checkout holds:

1. `git fetch origin`
2. Check that the latest commit of `origin/main` is the one with the version change and that its
   CI run is green (Actions tab, or the commit's check mark on GitHub).
3. `git tag v0.Y.Z origin/main` (the version in the files, with a `v`).
4. `git push origin v0.Y.Z`
5. Wait for the **Release** workflow of that tag to finish (Actions tab). A tag on a commit that
   is not on `main`, or that is not `v0.N.N`, not `v` plus the version in the files, or without an
   entry in `CHANGELOG.md`, fails within a minute or two, in the version job, before anything is
   built.
6. Open the draft release of `v0.Y.Z` (Releases page). Check that it has these eleven files:
   - `cosmea-darwin-arm64`, `cosmea-darwin-x64`, `cosmea-linux-arm64`, `cosmea-linux-x64`
   - `cosmea-claude-plugin.tar.gz`, `cosmea-codex-plugin.tar.gz`,
     `cosmea-gemini-plugin.tar.gz`, `cosmea-skill.tar.gz`
   - `LICENSE.md`, `THIRD_PARTY_LICENSES.md`
   - `SHA256SUMS`

   Compare the release's `SHA256SUMS` with the checksums printed in the build run's log (the
   checksum job of the Release run prints the whole file). If you like, also download the files
   and run `sha256sum -c SHA256SUMS` (Linux) or `shasum -a 256 -c SHA256SUMS` (macOS).

   If the version's entry in `CHANGELOG.md` has an `### Upgrading` subsection, check that the
   draft's notes show it. A mistyped heading does not stop the workflow: the notes then have no
   such section, and the log of the version job says `no Upgrading section for 0.Y.Z`.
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
2. Checks that the tagged commit is on `main` (against a mistake only: the workflow that runs is
   the tagged commit's own copy, so a commit that changed it is not held by it), that the tag has
   the form `v0.N.N`, that it is `v` plus the version in the files, that the
   client, the server and the manifests agree (`stamp-version.sh --check`), and that
   `CHANGELOG.md` has a dated entry for the version (`changelog-section.sh`). The same job reads
   the entry's `### Upgrading`, prints it, and hands it to the last job as an artifact
   (`release-notes-upgrading`): the last job may sign and write releases, so it checks out nothing
   and runs no code of the repository.
3. Builds and checks the files (`.github/workflows/build-release.yml`): `cosmea` for Linux x64
   and arm64 (static) and macOS arm64 and x64, the Claude Code plugin, Codex plugin, Gemini CLI
   extension and skill archives, `LICENSE.md` and `THIRD_PARTY_LICENSES.md`, and one
   `SHA256SUMS` over all of them.
4. Only for a tag pushed to this repository: downloads those files, checks them again against
   `SHA256SUMS` (no file missing, changed or extra), checks the tag form again, checks that the
   tag still names the built commit, refuses a tag that has a release already (a draft
   included), writes the notes (version, the changelog entry's `### Upgrading` if there is one, a
   link to the changelog, files and SHA-256, how to verify, license) and creates the draft with
   `gh release create --draft --prerelease --verify-tag`.

## What it does not do

- It never publishes a release, never edits or replaces one, and never deletes one.
- It pushes no container image and logs in to no registry. The worker image is not distributed:
  each user builds it from `client/worker-image/Dockerfile`.
- It creates no tag and pushes no commit.
- It holds no secret but the run's own token. Only the last job may write, and only to the
  repository's releases (`contents: write`).
- Its build provenance does not vouch for the source: see the next section.

`client/tests/release_files.rs` pins the text of the workflows and fails on any change it does not
list, including any other way to create or change a release.

## Build provenance

From the release after 0.1.1 on (0.1.1 has none), the publish job signs a build provenance
attestation (`actions/attest`, SLSA provenance) for every file it attaches: the four `cosmea-*`
binaries, the four archives, `SHA256SUMS`, and also `LICENSE.md` and `THIRD_PARTY_LICENSES.md`.
The step signs the whole `out/` folder that the draft step attaches, so the two sets cannot drift
apart; the licence files are attached and listed in `SHA256SUMS` like the rest. It runs after the
files are checked against `SHA256SUMS` and before the draft is created: if signing fails, there is
no draft and the job can be run again. Only the publish job gets `id-token: write` and
`attestations: write`; the build and CI's dry run sign nothing.

- What it proves: the file, byte for byte, was built by this repository's release workflow
  (`.github/workflows/release.yml`) in a run for that tag, at the tag's commit.
- What it does not prove: that the source at that commit is good, or that a workflow change
  merged before the tag was reviewed well. It also says nothing about 0.1.1.
- It is public at once: for a public repository the signed statement goes to the public
  Sigstore transparency log and to this repository's attestations as soon as the job makes it,
  before you publish the draft, and the log entry stays even if the draft is deleted.

Before you publish the draft, download its files and check each one, for example:

    gh attestation verify cosmea-linux-x64 --repo bluelang1/cosmea

Every file must verify. If one does not, do not publish the draft.
