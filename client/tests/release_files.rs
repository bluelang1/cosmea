//! Checks on the workflow files that build a release. They are read as
//! text: no YAML crate, no network, nothing is started.
//!
//! The build and release workflows may only hold what is listed here: keys, jobs, runners,
//! actions, artifacts, expressions and shell lines. **A failure after an intended change is expected:
//! read what the rule protects, then change the list here in the same commit.** Next to the
//! lists are rules about properties (checksums, secrets, publishing), so a list that was only
//! copied over is still caught by them.
//!
//! This is a **tripwire, not a proof**. Each checker returns a list of problems and is also fed
//! changed copies of the real files (`the_checkers_bite`), so a broken one cannot pass.

use std::collections::BTreeSet;
use std::iter::Peekable;
use std::path::Path;
use std::str::Chars;

const BUILD: &str = ".github/workflows/build-release.yml";
const CI: &str = ".github/workflows/ci.yml";
const RELEASE: &str = ".github/workflows/release.yml";

/// Every file of `.github/workflows/`: a job that publishes cannot hide in a fourth one.
const WORKFLOWS: [&str; 3] = ["build-release.yml", "ci.yml", "release.yml"];

const UPDATE: &str = "if this is intended, update the list in client/tests/release_files.rs";

/// Every key the build workflow may use. Not here on purpose: `if`, `continue-on-error`,
/// `secrets`, `environment`, `container`, `services`, `token`, `merge-multiple`.
const KEYS: [&str; 40] = [
    "name",
    "on",
    "workflow_call",
    "permissions",
    "contents",
    "defaults",
    "run",
    "shell",
    "env",
    "CARGO_TERM_COLOR",
    "CARGO_INCREMENTAL",
    "RUSTUP_TOOLCHAIN",
    "VERSION",
    "SHA256",
    "FILE",
    "MACHINE",
    "BUILDER",
    "jobs",
    "audit",
    "macos",
    "linux",
    "wrappers",
    "checksums",
    "needs",
    "runs-on",
    "timeout-minutes",
    "strategy",
    "matrix",
    "include",
    "arch",
    "runner",
    "machine",
    "steps",
    "uses",
    "with",
    "persist-credentials",
    "working-directory",
    "path",
    "if-no-files-found",
    "retention-days",
];

/// Each job with its runner.
const JOBS: [&str; 5] = [
    "audit on ubuntu-24.04",
    "macos on macos-15",
    "linux on ${{ matrix.runner }}",
    "wrappers on ubuntu-24.04",
    "checksums on ubuntu-24.04",
];

const MATRIX: [&str; 6] = [
    "arch: x64",
    "runner: ubuntu-24.04",
    "machine: Advanced Micro Devices X86-64",
    "arch: arm64",
    "runner: ubuntu-24.04-arm",
    "machine: AArch64",
];

/// v7.0.1
const CHECKOUT: &str = "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1";

/// The actions of the build, each with the commit that was looked at: another commit of the same
/// action, or of a fork of it, is a change to review here.
const ACTIONS: [&str; 3] = [CHECKOUT, DOWNLOAD, UPLOAD_ARTIFACT];

/// v7.0.2
const UPLOAD_ARTIFACT: &str = "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9";

/// v8.0.2
const DOWNLOAD: &str = "actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333";

/// The cargo-audit release file and its SHA-256: both change together, or neither.
const CARGO_AUDIT: [&str; 2] = [
    "VERSION: 0.23.0",
    "SHA256: 4f01c74ed84b2dffd0b1d37012a62cdf2a92c96e25bdf8eec7fcc0d4d3eb7811",
];

const EXPRESSIONS: [&str; 3] = ["matrix.arch", "matrix.machine", "matrix.runner"];

/// What every artifact step sends or fetches: named files, never a whole folder.
const ARTIFACTS: [&str; 8] = [
    "macos: upload-artifact build-darwin: out/cosmea-darwin-arm64 out/cosmea-darwin-x64 out/SHA256SUMS.darwin",
    "linux: upload-artifact build-linux-${{ matrix.arch }}: out/cosmea-linux-${{ matrix.arch }} out/SHA256SUMS.linux-${{ matrix.arch }}",
    "wrappers: upload-artifact build-wrappers: out/cosmea-claude-plugin.tar.gz out/cosmea-codex-plugin.tar.gz out/cosmea-gemini-plugin.tar.gz out/cosmea-skill.tar.gz out/LICENSE.md out/THIRD_PARTY_LICENSES.md out/SHA256SUMS.wrappers",
    "checksums: download-artifact build-darwin: in/darwin",
    "checksums: download-artifact build-linux-arm64: in/linux-arm64",
    "checksums: download-artifact build-linux-x64: in/linux-x64",
    "checksums: download-artifact build-wrappers: in/wrappers",
    "checksums: upload-artifact SHA256SUMS: out/SHA256SUMS",
];

/// Every shell line of every job, without comments, continued lines joined by one space.
const SCRIPTS: [(&str, &str); 5] = [
    (
        "audit",
        r##"name="cargo-audit-x86_64-unknown-linux-musl-v$VERSION"
cd "$RUNNER_TEMP"
curl -fsSL --proto '=https' --retry 3 -o cargo-audit.tgz "https://github.com/rustsec/rustsec/releases/download/cargo-audit%2Fv$VERSION/$name.tgz"
echo "$SHA256  cargo-audit.tgz" | sha256sum -c -
mkdir audit-bin
tar -xzf cargo-audit.tgz -C audit-bin --strip-components 1 "$name/cargo-audit"
echo "$RUNNER_TEMP/audit-bin" >> "$GITHUB_PATH"
rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --no-self-update
cargo audit --deny yanked
cargo test -p cosmea --test release_files the_third_party_notices_match_the_dependency_graph --locked"##,
    ),
    (
        "macos",
        r##"rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --no-self-update --target aarch64-apple-darwin --target x86_64-apple-darwin
cargo build --release --locked -p cosmea --target aarch64-apple-darwin
cargo build --release --locked -p cosmea --target x86_64-apple-darwin
mkdir out
cp target/aarch64-apple-darwin/release/cosmea out/cosmea-darwin-arm64
cp target/x86_64-apple-darwin/release/cosmea out/cosmea-darwin-x64
test "$(lipo -archs out/cosmea-darwin-arm64)" = arm64
test "$(lipo -archs out/cosmea-darwin-x64)" = x86_64
shasum -a 256 cosmea-darwin-arm64 cosmea-darwin-x64 | tee SHA256SUMS.darwin
version="$(out/cosmea-darwin-arm64 version)"
echo "$version"
echo "- macOS files, commit $GITHUB_SHA" >> "$GITHUB_STEP_SUMMARY"
echo "- cosmea-darwin-arm64: built and run ($version)" >> "$GITHUB_STEP_SUMMARY"
echo "- cosmea-darwin-x64: built, not run" >> "$GITHUB_STEP_SUMMARY""##,
    ),
    (
        "linux",
        r##"mkdir out
docker run --rm -v "$PWD:/src:ro" -v "$PWD/out:/out" -w /src -e CARGO_TARGET_DIR=/tmp/target -e CARGO_INCREMENTAL -e RUSTUP_TOOLCHAIN -e FILE "$BUILDER" sh -euc '
cargo build --release --locked -p cosmea
cp /tmp/target/release/cosmea "/out/$FILE"
'
test "$(ls -A out)" = "$FILE"
test -f "out/$FILE"
test ! -L "out/$FILE"
segments="$(readelf -lW "out/$FILE")"
if grep -q INTERP <<< "$segments"; then
echo "$FILE is not static" >&2; exit 1
fi
machine="$(readelf -h "out/$FILE" | sed -n 's/^ *Machine: *//p')"
if [ "$machine" != "$MACHINE" ]; then
echo "$FILE is built for '$machine', not '$MACHINE'" >&2; exit 1
fi
sha256sum "$FILE" | tee "SHA256SUMS.${FILE#cosmea-}"
version="$("out/$FILE" version)"
echo "$version"
echo "- Linux file, commit $GITHUB_SHA" >> "$GITHUB_STEP_SUMMARY"
echo "- $FILE: built and run ($version)" >> "$GITHUB_STEP_SUMMARY""##,
    ),
    (
        "wrappers",
        r##"scripts/release/pack-wrappers.sh out
sha256sum cosmea-claude-plugin.tar.gz cosmea-codex-plugin.tar.gz cosmea-gemini-plugin.tar.gz cosmea-skill.tar.gz LICENSE.md THIRD_PARTY_LICENSES.md | tee SHA256SUMS.wrappers
echo "- Claude Code plugin, Codex plugin, Gemini CLI extension and skill: packed, commit $GITHUB_SHA" >> "$GITHUB_STEP_SUMMARY""##,
    ),
    (
        "checksums",
        r##"check() {
part="$1"; shift
present="$(find "in/$part" -mindepth 1 -printf '%y %P\n' | LC_ALL=C sort | xargs)"
expected="$(printf 'f %s\n' "SHA256SUMS.$part" "$@" | LC_ALL=C sort | xargs)"
echo "$part: $present"
test "$present" = "$expected"
test "$(sed 's/^[0-9a-f]\{64\}  //' "in/$part/SHA256SUMS.$part" | xargs)" = "$*"
(cd "in/$part" && sha256sum --strict -c "SHA256SUMS.$part")
}
check darwin cosmea-darwin-arm64 cosmea-darwin-x64
check linux-arm64 cosmea-linux-arm64
check linux-x64 cosmea-linux-x64
check wrappers cosmea-claude-plugin.tar.gz cosmea-codex-plugin.tar.gz cosmea-gemini-plugin.tar.gz cosmea-skill.tar.gz LICENSE.md THIRD_PARTY_LICENSES.md
mkdir out
cp in/darwin/cosmea-* in/linux-arm64/cosmea-* in/linux-x64/cosmea-* in/wrappers/cosmea-* out/
cp in/wrappers/LICENSE.md in/wrappers/THIRD_PARTY_LICENSES.md out/
cat in/*/SHA256SUMS.* > out/SHA256SUMS
cd out
sha256sum --strict -c SHA256SUMS
darwin="cosmea-darwin-arm64 cosmea-darwin-x64"
linux="cosmea-linux-arm64 cosmea-linux-x64"
plugins="cosmea-claude-plugin.tar.gz cosmea-codex-plugin.tar.gz"
gemini="cosmea-gemini-plugin.tar.gz"
summed="$darwin $linux $plugins $gemini cosmea-skill.tar.gz LICENSE.md THIRD_PARTY_LICENSES.md"
listed="LICENSE.md SHA256SUMS THIRD_PARTY_LICENSES.md $plugins $darwin $gemini $linux cosmea-skill.tar.gz"
test "$(sed 's/^[0-9a-f]\{64\}  //' SHA256SUMS | xargs)" = "$summed"
test "$(LC_ALL=C ls -A | xargs)" = "$listed"
cat SHA256SUMS"##,
    ),
];

/// Every key `release.yml` may use. Not here on purpose: what `KEYS` leaves out but `if`, and
/// `workflow_dispatch`, `branches`, `outputs`, and the provenance step's other inputs
/// (`push-to-registry`, `predicate…`, `github-token`). `id-token` and `attestations` are there
/// for the publish job alone (`release_permissions`).
const RELEASE_KEYS: [&str; 35] = [
    "if-no-files-found",
    "retention-days",
    "id-token",
    "attestations",
    "subject-path",
    "publish",
    "if",
    "path",
    "working-directory",
    "TAG",
    "GH_REPO",
    "GH_TOKEN",
    "name",
    "on",
    "push",
    "tags",
    "permissions",
    "contents",
    "defaults",
    "run",
    "shell",
    "jobs",
    "secret-scan",
    "version",
    "build",
    "needs",
    "runs-on",
    "timeout-minutes",
    "steps",
    "uses",
    "with",
    "fetch-depth",
    "persist-credentials",
    "env",
    "GITLEAKS",
];

/// Each job of `release.yml` with its runner; `build` is a call and has none.
const RELEASE_JOBS: [&str; 4] = [
    "secret-scan on ubuntu-24.04",
    "version on ubuntu-24.04",
    "build on ",
    "publish on ubuntu-24.04",
];

/// The head of the one job that may write, up to its steps: it starts only on a tag push in this
/// repository (a fork makes nothing), only after the scan, the version check and the whole build
/// with its checksum job. It may write `contents`, and, for its provenance step, get the run's
/// OIDC token and store attestations; nothing else. The tag reaches the scripts through `env:`.
const PUBLISH_HEAD: [&str; 13] = [
    "name: Draft release (the owner publishes it by hand)",
    "needs: [secret-scan, version, build]",
    "if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') && github.repository == 'bluelang1/cosmea'",
    "runs-on: ubuntu-24.04",
    "timeout-minutes: 15",
    "permissions:",
    "contents: write",
    "id-token: write",
    "attestations: write",
    "env:",
    "TAG: ${{ github.ref_name }}",
    "GH_REPO: bluelang1/cosmea",
    "steps:",
];

/// What the publish job fetches: the four artifacts of the build and its one SHA256SUMS, each in
/// its own folder of `in/`. Then the Upgrading text of the version job, outside `in/` and `out/`:
/// it is no released file.
const PUBLISH_DOWNLOADS: [&str; 6] = [
    "actions/download-artifact build-darwin: in/darwin",
    "actions/download-artifact build-linux-arm64: in/linux-arm64",
    "actions/download-artifact build-linux-x64: in/linux-x64",
    "actions/download-artifact build-wrappers: in/wrappers",
    "actions/download-artifact SHA256SUMS: in/sums",
    "actions/download-artifact release-notes-upgrading: notes",
];

/// The one upload of `release.yml`, the whole step, in the version job: that job has the source
/// and may only read, so the changelog is read there and the publish job gets a text.
const NOTES_UPLOAD: [&str; 6] = [
    "uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9",
    "with:",
    "name: release-notes-upgrading",
    "path: notes/upgrading.md",
    "if-no-files-found: error",
    "retention-days: 14",
];

/// Everything the publish job starts, by name: the runner's own programs, builtins of the shell,
/// and the function `check` of its first script. Never a path, an interpreter, `.`, `source`,
/// `eval`, or what starts the program named after it (`env`, `exec`, `command`, `xargs`).
const PUBLISH_COMMANDS: [&str; 26] = [
    "[",
    "[[",
    "awk",
    "cat",
    "cd",
    "check",
    "cmp",
    "cp",
    "diff",
    "echo",
    "exit",
    "find",
    "gh",
    "git",
    "grep",
    "mapfile",
    "mkdir",
    "printf",
    "read",
    "sed",
    "set",
    "sha256sum",
    "shift",
    "sort",
    "test",
    "wc",
];

/// The one `awk` program and the one `sed` script of the publish job. Both languages can start
/// programs, so no other text is accepted.
const PUBLISH_AWK: &str = "$2 == ref { print $1 }";
const PUBLISH_SED: &str = r"s/^[0-9a-f]\{64\}  /f /";

/// What stands in the `${…}` of the publish job. Others can run a command: `${a@P}`, `${a[…]}`.
const PUBLISH_EXPANSIONS: [&str; 4] = ["TAG#v", "peeled:-$direct", "#files[@]", "files[@]"];

/// The words of the shell that a command can follow. `for`, `case`, `function` and `time` are not
/// here: the publish job has none, and the check then refuses them.
const SHELL_KEYWORDS: [&str; 12] = [
    "!", "{", "}", "if", "then", "elif", "else", "fi", "while", "until", "do", "done",
];

/// The provenance action, by commit (`actions/attest`, which `actions/attest-build-provenance`
/// now only wraps), and its one input: every file of `out/`, the folder the draft attaches whole.
const ATTEST: &str = "actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6";
const ATTEST_WITH: [&str; 2] = ["with:", "subject-path: out/*"];

/// The permissions of the publish job, all of them.
const PUBLISH_PERMISSIONS: [&str; 3] =
    ["contents: write", "id-token: write", "attestations: write"];

/// The expressions of the publish job. The rest of `release.yml` has none.
const PUBLISH_EXPRESSIONS: [&str; 2] = ["github.ref_name", "github.token"];

/// The one line of `release.yml` that names the token, in the step that creates the draft.
const RELEASE_SECRETS: [&str; 1] = ["GH_TOKEN: ${{ github.token }}"];

/// Never, in any workflow: what would change, replace or publish a release. The only `gh`
/// commands are `gh release create` (once, a draft of a tag that exists) and `gh release list`,
/// both in the publish job of `release.yml`.
const GH_RELEASE_NEVER: [&str; 7] = [
    "gh release upload",
    "gh release edit",
    "gh release delete",
    "--clobber",
    "--draft=false",
    "--draft false",
    "--draft=0",
];

/// Ways to push a container image or to log in to a registry. The worker image is built by its
/// user from `client/worker-image/Dockerfile` and is published by no workflow.
const IMAGE_PUSH: [&str; 10] = [
    "docker push",
    "docker login",
    "login-action",
    "push: true",
    "push=true",
    "--push",
    "podman push",
    "buildah push",
    "skopeo",
    "registry",
];

/// The whole job of `release.yml` that calls the build: no `secrets`, `with` or `permissions`.
const RELEASE_BUILD: [&str; 3] = [
    "name: Build",
    "needs: [secret-scan, version]",
    "uses: ./.github/workflows/build-release.yml",
];

/// The image index of v8.24.3, read with `docker buildx imagetools inspect` on 2026-12-22.
const GITLEAKS: &str = "zricethezav/gitleaks:v8.24.3@sha256:e1b35e12a8c6fa8901f060459cfb6b2fc4c484d3afbe3b029733a3bbfab07055";

const RELEASE_SCRIPTS: [(&str, &str); 3] = [
    (
        "publish",
        r###"set -u
check() {
part="$1"; shift
find "in/$part" -mindepth 1 -printf '%y %P\n' | LC_ALL=C sort > "$RUNNER_TEMP/present"
printf 'f %s\n' "$@" | LC_ALL=C sort > "$RUNNER_TEMP/expected"
echo "$part:"
cat "$RUNNER_TEMP/present"
diff -u -- "$RUNNER_TEMP/expected" "$RUNNER_TEMP/present"
}
find in -mindepth 1 -maxdepth 1 -printf '%y %P\n' | LC_ALL=C sort > "$RUNNER_TEMP/parts"
printf 'd %s\n' darwin linux-arm64 linux-x64 sums wrappers > "$RUNNER_TEMP/expected"
diff -u -- "$RUNNER_TEMP/expected" "$RUNNER_TEMP/parts"
check darwin cosmea-darwin-arm64 cosmea-darwin-x64 SHA256SUMS.darwin
check linux-arm64 cosmea-linux-arm64 SHA256SUMS.linux-arm64
check linux-x64 cosmea-linux-x64 SHA256SUMS.linux-x64
check wrappers cosmea-claude-plugin.tar.gz cosmea-codex-plugin.tar.gz cosmea-gemini-plugin.tar.gz cosmea-skill.tar.gz LICENSE.md THIRD_PARTY_LICENSES.md SHA256SUMS.wrappers
check sums SHA256SUMS
cat in/darwin/SHA256SUMS.darwin in/linux-arm64/SHA256SUMS.linux-arm64 in/linux-x64/SHA256SUMS.linux-x64 in/wrappers/SHA256SUMS.wrappers | cmp - in/sums/SHA256SUMS
mkdir out
cp -- in/darwin/cosmea-* in/linux-arm64/cosmea-* in/linux-x64/cosmea-* in/wrappers/cosmea-* out/
cp -- in/wrappers/LICENSE.md in/wrappers/THIRD_PARTY_LICENSES.md in/sums/SHA256SUMS out/
cd out
sha256sum --strict -c SHA256SUMS
find . -mindepth 1 -printf '%y %P\n' | LC_ALL=C sort > "$RUNNER_TEMP/attached"
{ sed 's/^[0-9a-f]\{64\}  /f /' SHA256SUMS; echo 'f SHA256SUMS'; } | LC_ALL=C sort > "$RUNNER_TEMP/summed"
echo 'attached:'
cat "$RUNNER_TEMP/attached"
diff -u -- "$RUNNER_TEMP/summed" "$RUNNER_TEMP/attached"
test "$(wc -l < "$RUNNER_TEMP/attached")" -eq 11
set -u
if [ "$GITHUB_REF" != "refs/tags/$TAG" ]; then
echo "the ref is '$GITHUB_REF', not the tag '$TAG'" >&2; exit 1
fi
if [[ ! "$TAG" =~ ^v0\.[0-9]+\.[0-9]+$ ]]; then
echo "'$TAG' is not v0.N.N: from 1.0.0 on, look at --prerelease and the notes again" >&2; exit 1
fi
set -u
remote="$(git ls-remote "$GITHUB_SERVER_URL/$GH_REPO" "refs/tags/$TAG" "refs/tags/$TAG^{}")"
echo "$remote"
direct="$(awk -v ref="refs/tags/$TAG" '$2 == ref { print $1 }' <<< "$remote")"
peeled="$(awk -v ref="refs/tags/$TAG^{}" '$2 == ref { print $1 }' <<< "$remote")"
tagged="${peeled:-$direct}"
if [ "$tagged" != "$GITHUB_SHA" ]; then
echo "the tag $TAG names '$tagged' in $GH_REPO, not the built commit $GITHUB_SHA" >&2; exit 1
fi
set -u
find notes -mindepth 1 -printf '%y %P\n' > "$RUNNER_TEMP/notes-present"
echo 'f upgrading.md' | diff -u -- - "$RUNNER_TEMP/notes-present"
size="$(wc -c < notes/upgrading.md)"
if [ "$size" -ge 65536 ]; then
echo "the Upgrading text has $size bytes, 64 KiB or more" >&2; exit 1
fi
set -u
{
echo "cosmea ${TAG#v}"
echo
echo 'Pre-release: interfaces may change.'
echo
if grep -q '[^[:space:]]' ../notes/upgrading.md; then
echo '## Upgrading'
echo
cat ../notes/upgrading.md
fi
echo "What changed: [CHANGELOG.md](https://github.com/$GH_REPO/blob/$TAG/CHANGELOG.md)."
echo
echo '## Files and their SHA-256'
echo
while read -r sum name; do
printf -- '- `%s`  `%s`\n' "$name" "$sum"
done < SHA256SUMS
echo
echo '## Verify'
echo
echo 'Download the files and SHA256SUMS into one folder and run there `sha256sum -c SHA256SUMS` (Linux) or `shasum -a 256 -c SHA256SUMS` (macOS). Every line must say OK.'
echo
echo 'If you downloaded only some of the files, add `--ignore-missing` to either command: it skips the files that are not in the folder, and still checks every file that is.'
echo
echo '## Provenance'
echo
echo 'Each file has a signed build provenance attestation: it says the file was built by the release workflow of bluelang1/cosmea from the commit of this tag. With the GitHub CLI: `gh attestation verify <file> --repo bluelang1/cosmea`.'
echo
echo '## Not in this release'
echo
echo 'The worker container image is not distributed: you build it yourself from `client/worker-image/Dockerfile`.'
echo
echo '## License'
echo
echo 'FSL-1.1-ALv2 (`LICENSE.md`); the plugins and the skill: Apache-2.0. Third-party notices: `THIRD_PARTY_LICENSES.md`.'
} > "$RUNNER_TEMP/notes.md"
cat "$RUNNER_TEMP/notes.md"
set -u
releases="$(gh release list --limit 1000 --json tagName --jq '.[].tagName')"
if grep -Fxq -- "$TAG" <<< "$releases"; then
echo "a release of $TAG exists already; nothing is changed" >&2; exit 1
fi
mapfile -t files < <(find . -mindepth 1 -maxdepth 1 -printf './%P\n' | LC_ALL=C sort)
test "${#files[@]}" -eq 11
gh release create "$TAG" --draft --prerelease --verify-tag --title "$TAG" --notes-file "$RUNNER_TEMP/notes.md" -- "${files[@]}"
echo "- Draft release $TAG created with ${#files[@]} files: review it and publish it by hand" >> "$GITHUB_STEP_SUMMARY""###,
    ),
    (
        "secret-scan",
        r##"docker run --rm --network none -v "$PWD:/repo:ro" -w /repo "$GITLEAKS" git --redact --verbose --no-banner --log-opts="--full-history HEAD" /repo"##,
    ),
    (
        "version",
        r##"set -u
git fetch --no-tags origin +refs/heads/main:refs/remotes/origin/main
if git merge-base --is-ancestor "$GITHUB_SHA^{commit}" refs/remotes/origin/main; then
echo "the tag's commit $GITHUB_SHA is on main"
elif [ "$?" -eq 1 ]; then
echo "the tag's commit is not on main: '$GITHUB_REF_NAME' names $GITHUB_SHA" >&2; exit 1
else
echo "cannot tell whether the tag's commit is on main: git failed" >&2; exit 1
fi
if [[ ! "$GITHUB_REF_NAME" =~ ^v0\.[0-9]+\.[0-9]+$ ]]; then
echo "'$GITHUB_REF_NAME' is not v0.N.N: from 1.0.0 on, look at --prerelease and the notes again" >&2; exit 1
fi
scripts/release/stamp-version.sh --check
version="$(scripts/release/stamp-version.sh --print)"
if [ "$GITHUB_REF_NAME" != "v$version" ]; then
echo "the tag is '$GITHUB_REF_NAME', client/Cargo.toml says 'v$version'" >&2; exit 1
fi
set -u
version="${GITHUB_REF_NAME#v}"
mkdir notes
scripts/release/changelog-section.sh "$version" Upgrading > notes/upgrading.md
if [ -s notes/upgrading.md ]; then
echo "the Upgrading section of $version, for the release notes:"
cat notes/upgrading.md
else
echo "no Upgrading section for $version"
fi
echo >> notes/upgrading.md"##,
    ),
];

/// Every line of `ci.yml` that names a secret or the token: the pull-request secret scan reads
/// the run's own read-only token, and nothing else is read anywhere.
const CI_SECRETS: [&str; 3] = [
    "secrets:",
    "- name: Scan for committed secrets",
    "GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}",
];

/// What starts `ci.yml`. A tag or a manual start has no place there: that is `release.yml`.
const CI_ON: [&str; 3] = ["pull_request:", "push:", "branches: [main]"];

/// The jobs of `ci.yml`. A change that adds a job adds it here, and its actions to `CI_USES`.
const CI_JOBS: [&str; 6] = [
    "secrets",
    "rust",
    "docker",
    "worker-image",
    "release-files",
    "release-build",
];

/// Every `permissions:` of `ci.yml`, at any level, with everything below it.
const CI_PERMISSIONS: [&str; 2] = [
    "top: permissions: contents: read",
    "secrets: permissions: contents: read, pull-requests: read",
];

/// Every action and called workflow of `ci.yml`, by job, in the order of the file.
const CI_USES: [&str; 14] = [
    "secrets: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
    "secrets: gitleaks/gitleaks-action@ff98106e4c7b2bc287b24eaf42907196329070c7",
    "rust: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
    "rust: dtolnay/rust-toolchain@d915a31d3cb64096b97269d1c7dd6373c82e7d31",
    "rust: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0",
    "docker: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
    "docker: docker/setup-buildx-action@8d2750c68a42422c14e847fe6c8ac0403b4cbd6f",
    "docker: docker/build-push-action@10e90e3645eae34f1e60eeb005ba3a3d33f178e8",
    "worker-image: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
    "worker-image: docker/setup-buildx-action@8d2750c68a42422c14e847fe6c8ac0403b4cbd6f",
    "worker-image: docker/build-push-action@10e90e3645eae34f1e60eeb005ba3a3d33f178e8",
    "worker-image: dtolnay/rust-toolchain@d915a31d3cb64096b97269d1c7dd6373c82e7d31",
    "worker-image: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0",
    "release-files: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
];

/// The action that installs Rust, by a commit on its master branch: there it installs only the
/// version given as `toolchain`, which is the one of `rust-toolchain.toml`.
const RUST_TOOLCHAIN: &str = "dtolnay/rust-toolchain@d915a31d3cb64096b97269d1c7dd6373c82e7d31";

/// The words of `NEVER` that `ci.yml` has a use for: its own build cache, and images that are
/// built and not pushed (`push: true` is still refused).
const CI_MAY_NAME: [&str; 2] = ["cache", "build-push-action"];

/// Ways to publish something, or to restore something. The lists above leave no room for them;
/// this is the second net, for whoever updates a list.
const NEVER: [&str; 24] = [
    "cache",
    "self-hosted",
    "pull_request_target",
    "gh release",
    "gh api",
    "action-gh-release",
    "softprops",
    "create-release",
    "upload-release",
    "docker push",
    "docker login",
    "build-push-action",
    "login-action",
    "push: true",
    "cargo publish",
    "npm publish",
    "git push",
    "git tag",
    // Only in the publish job of `release.yml` (`release_never`, `release_attest`): there the
    // released files get signed build provenance, which a public transparency log keeps for
    // good, even for a draft never published. Nowhere else: not the build, not CI's dry run.
    "attest",
    "id-token",
    "gh workflow",
    "api.github.com",
    "uploads.github.com",
    "imagetools",
];

/// Files whose change on a pull request starts the dry run: the release files, and what the
/// released binaries are built from (dependencies, manifests, toolchain, licence list).
const RELEASE_FILES: [&str; 13] = [
    ".cargo/audit.toml",
    ".github/workflows/build-release.yml",
    ".github/workflows/ci.yml",
    ".github/workflows/release.yml",
    "Cargo.lock",
    "Cargo.toml",
    "about.toml",
    "client/Cargo.toml",
    "client/tests/release_files.rs",
    "rust-toolchain.toml",
    "scripts/release",
    "server/Cargo.toml",
    "store/Cargo.toml",
];

/// The whole job of `ci.yml` that calls the build: no `secrets`, `with` or `permissions`.
const CALLER: [&str; 4] = [
    "name: Release build (dry run, nothing published)",
    "needs: release-files",
    "if: needs.release-files.outputs.changed == 'true'",
    "uses: ./.github/workflows/build-release.yml",
];

/// Every key of the `ci.yml` job that compares the files. `permissions` is not one of them.
const COMPARE_KEYS: [&str; 15] = [
    "name",
    "if",
    "runs-on",
    "timeout-minutes",
    "outputs",
    "changed",
    "steps",
    "uses",
    "with",
    "fetch-depth",
    "persist-credentials",
    "id",
    "env",
    "BASE_SHA",
    "HEAD_SHA",
];

const COMPARE_EXPRESSIONS: [&str; 3] = [
    "github.event.pull_request.base.sha",
    "github.event.pull_request.head.sha",
    "steps.diff.outputs.changed",
];

fn read(name: &str) -> String {
    let path = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/..")).join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

// --- Reading a workflow as text ---

/// One `key: value` line, with the lines of its block when the value starts one.
#[derive(Debug)]
struct Entry {
    /// The column of the key (after a list dash).
    depth: usize,
    /// The line starts a list item.
    item: bool,
    /// Empty when the line is not a plain `key:` or `key: value`.
    key: String,
    /// Without a comment.
    value: String,
    /// The value with everything after it.
    raw: String,
    /// The line without its indent and comment.
    line: String,
    /// The lines of a `|` or `>` block, comments included.
    block: Vec<String>,
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Up to a `#` that follows a space, as YAML reads a line outside a block.
fn uncommented(line: &str) -> &str {
    let end = [" #", "\t#"].iter().filter_map(|mark| line.find(mark));
    line[..end.min().unwrap_or(line.len())].trim_end()
}

fn entries(text: &str) -> Vec<Entry> {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let mut found = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        at += 1;
        let start = line.trim_start();
        if start.starts_with('#') {
            continue;
        }
        let bare = start.strip_prefix("- ").unwrap_or(start).trim_start();
        let depth = line.len() - bare.len();
        let plain = |key: &str| {
            !key.is_empty()
                && !key.starts_with('-')
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        };
        let (key, raw) = match bare.split_once(':') {
            Some((key, rest)) if plain(key) && (rest.is_empty() || rest.starts_with(' ')) => {
                (key, rest)
            }
            _ => ("", bare),
        };
        let value = uncommented(raw).trim();
        let mut block = Vec::new();
        if value.starts_with(['|', '>']) {
            while at < lines.len() && indent(lines[at]) > depth {
                block.push(lines[at].to_string());
                at += 1;
            }
        }
        found.push(Entry {
            depth,
            item: start.starts_with("- "),
            key: key.to_string(),
            value: value.to_string(),
            raw: raw.trim().to_string(),
            line: uncommented(bare).to_string(),
            block,
        });
    }
    found
}

/// The entries below the entry at `at`.
fn below(entries: &[Entry], at: usize) -> Vec<&Entry> {
    entries[at + 1..]
        .iter()
        .take_while(|entry| entry.depth > entries[at].depth)
        .collect()
}

/// The lines below every `key` at the top of the file.
fn top(text: &str, key: &str) -> Vec<String> {
    let entries = entries(text);
    let mut lines = Vec::new();
    for (at, entry) in entries.iter().enumerate() {
        if entry.depth == 0 && entry.key == key {
            lines.extend(below(&entries, at).iter().map(|entry| entry.line.clone()));
            if !entry.value.is_empty() {
                lines.push(entry.line.clone());
            }
        }
    }
    lines
}

/// Every job's name and text.
fn jobs(text: &str) -> Vec<(String, String)> {
    let mut jobs: Vec<(String, String)> = Vec::new();
    let lines = text
        .lines()
        .skip_while(|line| line.trim_end() != "jobs:")
        .skip(1);
    for line in lines.filter(|line| !line.trim().is_empty()) {
        match indent(line) {
            0..=2 if line.trim_start().starts_with('#') => {}
            0 => break,
            2 => jobs.push((line.trim().trim_end_matches(':').to_string(), String::new())),
            _ => {
                let (_, body) = jobs.last_mut().expect("a job header first");
                body.push_str(line);
                body.push('\n');
            }
        }
    }
    jobs
}

fn job(text: &str, name: &str) -> String {
    let found = jobs(text).into_iter().find(|(job, _)| job == name);
    found.map_or_else(String::new, |(_, body)| body)
}

/// Every line of every `run:`, comments included: GitHub fills in `${{ … }}` there as well.
fn raw_shell_lines(text: &str) -> Vec<String> {
    let runs = entries(text).into_iter().filter(|entry| entry.key == "run");
    runs.flat_map(|entry| {
        if entry.block.is_empty() {
            vec![entry.raw]
        } else {
            entry.block
        }
    })
    .map(|line| line.trim().to_string())
    .filter(|line| !line.is_empty())
    .collect()
}

/// The commands: without comment lines, continued lines joined.
fn shell_lines(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut open = false;
    for line in raw_shell_lines(text) {
        if !open && line.starts_with('#') {
            continue;
        }
        let part = line.strip_suffix('\\').map_or(line.as_str(), str::trim_end);
        match out.last_mut() {
            Some(last) if open => {
                last.push(' ');
                last.push_str(part);
            }
            _ => out.push(part.to_string()),
        }
        open = line.ends_with('\\');
    }
    out
}

/// The first difference between two lists of lines.
fn difference(what: &str, found: &[String], expected: &[String]) -> Vec<String> {
    if found == expected {
        return Vec::new();
    }
    let same = found.iter().zip(expected).take_while(|(a, b)| a == b);
    let at = same.count();
    vec![format!(
        "{what}, line {}:\n  found    {:?}\n  expected {:?}\n  {UPDATE}",
        at + 1,
        found.get(at),
        expected.get(at)
    )]
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|line| line.to_string()).collect()
}

// --- Checkers for any workflow text ---

/// Only plain `key: value` lines, so that the other checkers see everything: no quoted key, no
/// `key :`, no `{…}`, no anchor, no folded block.
fn form_problems(text: &str) -> Vec<String> {
    entries(text)
        .iter()
        .filter(|entry| {
            entry.key.is_empty()
                || entry.value.starts_with(['{', '&', '*', '!', '"', '>'])
                || (entry.value.starts_with('|') && entry.value != "|")
        })
        .map(|entry| format!("a form this test does not read: {}", entry.line))
        .collect()
}

fn key_problems(text: &str, allowed: &[&str]) -> Vec<String> {
    entries(text)
        .iter()
        .filter(|entry| !allowed.contains(&entry.key.as_str()))
        .map(|entry| format!("a key that is not listed: {}; {UPDATE}", entry.line))
        .collect()
}

/// The actions are exactly `allowed` (`owner/repo@commit`), each written plainly.
fn uses_problems(text: &str, allowed: &[&str]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut found = BTreeSet::new();
    for entry in entries(text) {
        if !entry.line.contains("uses") {
            continue;
        }
        let (_, commit) = entry.value.split_once('@').unwrap_or_default();
        let pinned =
            commit.len() == 40 && commit.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'));
        if entry.key != "uses" || !pinned {
            problems.push(format!(
                "not a plain `uses: owner/repo@<40-character commit>`: {}",
                entry.line
            ));
        }
        found.insert(entry.value);
    }
    if found != strings(allowed).into_iter().collect() {
        problems.push(format!(
            "the actions are {found:?}, not {allowed:?}; {UPDATE}"
        ));
    }
    problems
}

/// `${{ … }}` anywhere, comments included, holds a listed name and nothing else.
fn expression_problems(text: &str, allowed: &[&str]) -> Vec<String> {
    text.split("${{")
        .skip(1)
        .map(|part| part.split("}}").next().unwrap_or(part).trim())
        .filter(|inside| !allowed.contains(inside))
        .map(|inside| format!("an expression that is not listed: {inside}; {UPDATE}"))
        .collect()
}

fn secret_problems(text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    for line in text.lines() {
        let lower = line.to_lowercase();
        let tight: String = lower.split_whitespace().collect();
        let named = [
            "github.token",
            "github_token",
            "github[",
            "tojson(github",
            "tojson(secrets",
        ];
        if lower.contains("secrets") || named.iter().any(|word| tight.contains(word)) {
            problems.push(format!("a secret or the token is named: {}", line.trim()));
        }
    }
    problems
}

/// `${{ … }}` inside a script is pasted in before the shell reads it: a value from the event
/// could be a command. Values go through `env:`.
fn script_problems(text: &str) -> Vec<String> {
    raw_shell_lines(text)
        .into_iter()
        .filter(|line| line.contains("${{"))
        .map(|line| format!("an expression inside a script (use `env:`): {line}"))
        .collect()
}

fn never_problems(text: &str) -> Vec<String> {
    never_problems_but(text, &[])
}

/// `NEVER` without the words in `allowed`.
fn never_problems_but(text: &str, allowed: &[&str]) -> Vec<String> {
    let words: Vec<_> = NEVER.iter().filter(|w| !allowed.contains(*w)).collect();
    let mut problems = Vec::new();
    for line in text.to_lowercase().lines() {
        for word in words.iter().filter(|word| line.contains(***word)) {
            problems.push(format!("`{word}` has no place here: {}", line.trim()));
        }
    }
    problems
}

/// A check that fails must stop the job.
fn ignored_failure_problems(text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if text.contains("continue-on-error") {
        problems.push("continue-on-error hides a failed check".to_string());
    }
    for line in shell_lines(text) {
        if line.contains("||") || line.contains("set +") {
            problems.push(format!("this can hide a failed check: {line}"));
        }
    }
    problems
}

/// The script of every listed job, line by line, in one shell that stops at a failure.
fn listed_script_problems(text: &str, scripts: &[(&str, &str)]) -> Vec<String> {
    let mut problems = Vec::new();
    for (name, expected) in scripts {
        problems.extend(difference(
            &format!("the script of job {name}"),
            &shell_lines(&job(text, name)),
            &strings(&expected.lines().collect::<Vec<_>>()),
        ));
    }
    if top(text, "defaults") != ["run:", "shell: bash"]
        || entries(text).iter().filter(|e| e.key == "shell").count() != 1
    {
        problems.push("every script runs in `shell: bash` (`-e -o pipefail`)".to_string());
    }
    problems
}

/// `contents: read` at the top, no other `permissions:`, and no token left by a checkout.
fn read_only_problems(text: &str) -> Vec<String> {
    let all = entries(text);
    let mut problems = difference(
        "the top-level permissions are `contents: read`",
        &top(text, "permissions"),
        &strings(&["contents: read"]),
    );
    if all.iter().filter(|e| e.key == "permissions").count() != 1 {
        problems.push("exactly one `permissions:`, at the top".to_string());
    }
    for entry in &all {
        for word in ["write", "id-token", "packages:", "attestations"] {
            if entry.line.contains(word) {
                problems.push(format!("`{word}` is not allowed here: {}", entry.line));
            }
        }
    }
    // The checkout must not leave the token in the working copy for a build script to find.
    let checkouts = all.iter().filter(|e| e.value.contains("actions/checkout"));
    let without = all
        .iter()
        .filter(|e| e.line == "persist-credentials: false");
    if checkouts.count() != without.count() {
        problems.push("every checkout sets `persist-credentials: false`".to_string());
    }
    problems
}

/// An environment can hand a job secrets of its own. This repository uses none.
fn environment_problems(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| line.to_lowercase().contains("environment"))
        .map(|line| format!("no workflow names an environment: {}", line.trim()))
        .collect()
}

fn workflow_files_problems(found: &[String]) -> Vec<String> {
    difference(
        "the files of .github/workflows",
        found,
        &strings(&WORKFLOWS),
    )
}

// --- Checkers for build-release.yml ---

/// The job makes files that are released: it compiles the program or packs the wrappers.
fn makes_files(body: &str) -> bool {
    body.contains("cargo build") || body.contains("pack-wrappers.sh")
}

fn build_form(text: &str) -> Vec<String> {
    let mut problems = form_problems(text);
    problems.extend(key_problems(text, &KEYS));
    problems
}

fn build_trigger(text: &str) -> Vec<String> {
    difference(
        "`on:` holds `workflow_call:` and nothing else",
        &top(text, "on"),
        &strings(&["workflow_call:"]),
    )
}

fn build_uses(text: &str) -> Vec<String> {
    uses_problems(text, &ACTIONS)
}

fn build_expressions(text: &str) -> Vec<String> {
    expression_problems(text, &EXPRESSIONS)
}

fn build_jobs(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut matrix = Vec::new();
    let mut problems = Vec::new();
    for (name, body) in jobs(text) {
        let all = entries(&body);
        let value = |key: &str| {
            let values: Vec<_> = all.iter().filter(|e| e.key == key).collect();
            values
                .iter()
                .map(|e| e.value.as_str())
                .collect::<Vec<_>>()
                .join(" and ")
        };
        found.push(format!("{name} on {}", value("runs-on")));
        if value("timeout-minutes").is_empty() {
            problems.push(format!("job {name} has no timeout"));
        }
        if makes_files(&body) && value("needs") != "audit" {
            problems.push(format!("job {name} builds without waiting for the audit"));
        }
        if name == "checksums" && value("needs") != "[macos, linux, wrappers]" {
            problems.push("job checksums waits for every job that makes files".to_string());
        }
        matrix.extend(
            all.iter()
                .filter(|e| ["arch", "runner", "machine"].contains(&e.key.as_str()))
                .map(|e| e.line.clone()),
        );
    }
    problems.extend(difference("the jobs", &found, &strings(&JOBS)));
    problems.extend(difference("the Linux matrix", &matrix, &strings(&MATRIX)));
    problems
}

fn build_scripts(text: &str) -> Vec<String> {
    listed_script_problems(text, &SCRIPTS)
}

fn build_artifacts(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (name, body) in jobs(text) {
        let all = entries(&body);
        for (at, entry) in all.iter().enumerate() {
            let action = entry.value.split('@').next().unwrap_or_default();
            let Some(action) = action.strip_prefix("actions/") else {
                continue;
            };
            if !action.ends_with("-artifact") {
                continue;
            }
            let step: Vec<_> = all[at + 1..].iter().take_while(|e| !e.item).collect();
            let value = |key: &str| {
                let entry = step.iter().find(|e| e.key == key);
                entry.map_or(String::new(), |e| {
                    if e.block.is_empty() {
                        return e.value.clone();
                    }
                    let lines: Vec<_> = e.block.iter().map(|line| line.trim()).collect();
                    lines.join(" ")
                })
            };
            found.push(format!(
                "{name}: {action} {}: {}",
                value("name"),
                value("path")
            ));
        }
    }
    difference("the artifact steps", &found, &strings(&ARTIFACTS))
}

/// A job that builds or packs makes the checksums of its files, before it uploads. Every other
/// job may only compare, with `sha256sum -c`.
fn build_checksums(text: &str) -> Vec<String> {
    const OTHER_TOOLS: [&str; 8] = [
        "openssl",
        "shasum",
        "b2sum",
        "md5",
        "sha1sum",
        "sha384sum",
        "sha512sum",
        "cksum",
    ];
    // Command by command: a `-c` counts only for the command it belongs to.
    let hashes = |body: &str| -> Vec<String> {
        let lines = shell_lines(body);
        let commands = lines
            .iter()
            .flat_map(|l| l.split(['|', ';', '&', '(', ')']));
        commands
            .filter(|command| {
                let words: Vec<_> = command.split_whitespace().collect();
                let compares = words.contains(&"-c") || words.contains(&"--check");
                (command.contains("sha256sum") && !compares)
                    || OTHER_TOOLS.iter().any(|tool| command.contains(tool))
            })
            .map(|command| command.trim().to_string())
            .collect()
    };
    let mut problems = Vec::new();
    for (name, body) in jobs(text) {
        let made = hashes(&body);
        if !makes_files(&body) {
            for command in made {
                problems.push(format!(
                    "job {name} built nothing and may only compare: {command}"
                ));
            }
            continue;
        }
        let hash = made.first().and_then(|command| body.find(command));
        let upload = body.find("actions/upload-artifact@");
        if hash.is_none() || upload.is_none() || hash > upload {
            problems.push(format!(
                "job {name} builds: it makes the SHA-256, then uploads"
            ));
        }
        for line in shell_lines(&body) {
            if line.contains("cargo build") && !line.contains("--locked") {
                problems.push(format!("job {name}: not --locked: {line}"));
            }
        }
    }
    problems
}

/// `cargo-audit` is checked against a SHA-256 kept in the workflow, and then runs with
/// `--deny yanked` only (a yanked version in Cargo.lock fails the build): the exceptions are in
/// `.cargo/audit.toml`, with reasons, and nowhere else.
fn build_audit(text: &str) -> Vec<String> {
    let audit = job(text, "audit");
    let pin: Vec<_> = entries(&audit)
        .into_iter()
        .filter(|e| e.key == "VERSION" || e.key == "SHA256")
        .map(|e| e.line)
        .collect();
    let mut problems = difference(
        "the pin of cargo-audit (the list CARGO_AUDIT)",
        &pin,
        &strings(&CARGO_AUDIT),
    );
    let shell = shell_lines(&audit);
    let line = |wanted: &str| shell.iter().position(|line| line == wanted);
    let compare = line("echo \"$SHA256  cargo-audit.tgz\" | sha256sum -c -");
    let run = line("cargo audit --deny yanked");
    if compare.is_none() || run.is_none() || compare > run {
        problems.push(
            "cargo-audit is compared with its SHA-256, then `cargo audit --deny yanked` runs"
                .into(),
        );
    }
    problems
}

/// Both `readelf` checks stop the job, and the build runs in the worker image's Rust image.
fn build_static(text: &str) -> Vec<String> {
    let linux = job(text, "linux");
    let shell = shell_lines(&linux);
    let mut problems = Vec::new();
    for lines in [
        [
            "segments=\"$(readelf -lW \"out/$FILE\")\"",
            "if grep -q INTERP <<< \"$segments\"; then",
            "echo \"$FILE is not static\" >&2; exit 1",
        ],
        [
            "machine=\"$(readelf -h \"out/$FILE\" | sed -n 's/^ *Machine: *//p')\"",
            "if [ \"$machine\" != \"$MACHINE\" ]; then",
            "echo \"$FILE is built for '$machine', not '$MACHINE'\" >&2; exit 1",
        ],
    ] {
        if !shell.windows(3).any(|window| window == lines) {
            problems.push(format!("the Linux job lost a check that fails: {lines:?}"));
        }
    }
    let builds = |line: &String| {
        line.starts_with("docker run ")
            && line.contains("-v \"$PWD:/src:ro\"")
            && line.ends_with(" \"$BUILDER\" sh -euc '")
    };
    if shell.iter().filter(|line| line.contains("docker")).count() != 1 || !shell.iter().any(builds)
    {
        problems.push("one `docker run … \"$BUILDER\" sh -euc '`, the source read-only".into());
    }
    let worker = read("client/worker-image/Dockerfile");
    let image = worker
        .split_whitespace()
        .find(|word| word.starts_with("rust:"))
        .unwrap_or_default();
    let digest = image
        .split_once("@sha256:")
        .map_or("", |(_, digest)| digest);
    let builder: Vec<_> = entries(text)
        .into_iter()
        .filter(|e| e.key == "BUILDER")
        .map(|e| e.value)
        .collect();
    if digest.len() != 64 || builder != [image] {
        problems.push(format!(
            "BUILDER is {builder:?}, client/worker-image/Dockerfile builds with {image}"
        ));
    }
    problems
}

/// The job summary claims a start only for a file that was started.
fn build_summary(text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let macos = shell_lines(&job(text, "macos"));
    let honest = "echo \"- cosmea-darwin-x64: built, not run\" >> \"$GITHUB_STEP_SUMMARY\"";
    if !macos.iter().any(|line| line == honest) {
        problems.push("the summary must say `cosmea-darwin-x64: built, not run`".to_string());
    }
    for (name, _) in SCRIPTS {
        let shell = shell_lines(&job(text, name));
        for line in &shell {
            let claims = line.contains(" run") || line.contains("version");
            if line.contains("darwin-x64") && claims && line != honest {
                problems.push(format!("the x64 file is not started on arm64: {line}"));
            }
            if name == "macos"
                && line.contains("built and run")
                && !line.contains("- cosmea-darwin-arm64: built and run ($version)")
            {
                problems.push(format!("only the arm64 file is started: {line}"));
            }
        }
        let summary = shell.iter().any(|l| l.contains("GITHUB_STEP_SUMMARY"));
        let commit = shell.iter().any(|l| l.contains("commit $GITHUB_SHA"));
        if summary && !commit {
            problems.push(format!("job {name}: the summary names no commit"));
        }
    }
    problems
}

fn build_toolchain(text: &str) -> Vec<String> {
    let toolchain = read("rust-toolchain.toml");
    let version = toolchain
        .lines()
        .find_map(|line| line.strip_prefix("channel = "))
        .unwrap_or_default()
        .trim_matches('"');
    let used: Vec<_> = entries(text)
        .into_iter()
        .filter(|e| e.key == "RUSTUP_TOOLCHAIN")
        .map(|e| e.value)
        .collect();
    if version.is_empty() || used != [version] {
        return vec![format!(
            "RUSTUP_TOOLCHAIN is {used:?}, rust-toolchain.toml says {version}"
        )];
    }
    Vec::new()
}

// --- Checkers for ci.yml ---

/// Exactly one job calls the build, only when the release files changed, and hands it nothing.
fn ci_caller(text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    // By the file's name, so that a quoted or oddly written call counts too.
    let calls: Vec<_> = entries(text)
        .into_iter()
        .filter(|e| e.line.contains("build-release.yml"))
        .map(|e| e.line)
        .collect();
    problems.extend(difference(
        "the calls of build-release.yml",
        &calls,
        &strings(&CALLER[3..]),
    ));
    let body = job(text, "release-build");
    let lines: Vec<_> = entries(&body).into_iter().map(|e| e.line).collect();
    problems.extend(difference(
        "the job release-build",
        &lines,
        &strings(&CALLER),
    ));
    problems
}

fn ci_trigger(text: &str) -> Vec<String> {
    difference(
        "`on:` of ci.yml (the list CI_ON)",
        &top(text, "on"),
        &strings(&CI_ON),
    )
}

fn ci_jobs(text: &str) -> Vec<String> {
    let found: Vec<_> = jobs(text).into_iter().map(|(name, _)| name).collect();
    difference(
        "the jobs of ci.yml (the list CI_JOBS)",
        &found,
        &strings(&CI_JOBS),
    )
}

/// By the word, so that a quoted key or a value on the same line counts too.
fn ci_permissions(text: &str) -> Vec<String> {
    let blocks = |place: &str, all: &[Entry]| -> Vec<String> {
        let named = |entry: &Entry| entry.line.contains("permissions");
        let at = (0..all.len()).filter(|at| named(&all[*at]));
        at.map(|at| {
            let lines: Vec<_> = below(all, at).iter().map(|e| e.line.as_str()).collect();
            format!("{place}: {} {}", all[at].line, lines.join(", "))
        })
        .collect()
    };
    let head: Vec<&str> = text
        .lines()
        .take_while(|line| line.trim_end() != "jobs:")
        .collect();
    let mut found = blocks("top", &entries(&head.join("\n")));
    for (name, body) in jobs(text) {
        found.extend(blocks(&name, &entries(&body)));
    }
    difference(
        "the permissions of ci.yml (the list CI_PERMISSIONS)",
        &found,
        &strings(&CI_PERMISSIONS),
    )
}

/// The call of the build is not in this list: `ci_caller` pins its whole job.
fn ci_uses(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (name, body) in jobs(text) {
        for entry in entries(&body) {
            if entry.line.contains("uses") && entry.line != CALLER[3] {
                let value = entry.line.strip_prefix("uses: ").unwrap_or(&entry.line);
                found.push(format!("{name}: {value}"));
            }
        }
    }
    difference(
        "the actions of ci.yml (the list CI_USES)",
        &found,
        &strings(&CI_USES),
    )
}

/// Every action of every workflow, a called local workflow aside, is `owner/repo@` and a
/// 40-character commit, written as one plain `uses:`. A tag or a branch can be moved to other
/// code by whoever holds the action's repository; a commit cannot.
fn pinned_problems(name: &str, text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    for entry in entries(text) {
        if !entry.line.contains("uses") || entry.value.starts_with("./") {
            continue;
        }
        let (action, commit) = entry.value.split_once('@').unwrap_or_default();
        let pinned =
            commit.len() == 40 && commit.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'));
        if entry.key != "uses" || action.split('/').count() < 2 || !pinned {
            problems.push(format!(
                "{name}: not a plain `uses: owner/repo@<40-character commit>`: {}",
                entry.line
            ));
        }
    }
    problems
}

/// The Rust action, by its master commit, is told the version of `rust-toolchain.toml` each
/// time: without `toolchain:` it stops with an error.
fn ci_toolchain(text: &str) -> Vec<String> {
    let channel = read("rust-toolchain.toml")
        .lines()
        .find_map(|line| {
            line.strip_prefix("channel = ")
                .map(|v| v.trim_matches('"').to_string())
        })
        .unwrap_or_default();
    let all = entries(text);
    let mut problems = Vec::new();
    let mut found = 0;
    for (at, entry) in all.iter().enumerate() {
        if !entry.value.starts_with("dtolnay/rust-toolchain@") {
            continue;
        }
        found += 1;
        let with: Vec<&Entry> = all[at + 1..].iter().take_while(|e| !e.item).collect();
        let toolchain = with.iter().find(|e| e.key == "toolchain");
        if entry.value != RUST_TOOLCHAIN || toolchain.map(|e| e.value.as_str()) != Some(&channel) {
            problems.push(format!(
                "`uses: {RUST_TOOLCHAIN}` with `toolchain: {channel}` (rust-toolchain.toml): {}",
                entry.line
            ));
        }
    }
    if found != 2 {
        problems.push(format!("the Rust action {found} times in ci.yml, not 2"));
    }
    problems
}

fn ci_never(text: &str) -> Vec<String> {
    never_problems_but(text, &CI_MAY_NAME)
        .into_iter()
        .map(|problem| format!("ci.yml, {problem}\n  (the lists NEVER and CI_MAY_NAME); {UPDATE}"))
        .collect()
}

fn ci_compare(text: &str) -> Vec<String> {
    let body = job(text, "release-files");
    let mut problems = form_problems(&body);
    let keys: Vec<&str> = COMPARE_KEYS.iter().copied().chain(["run"]).collect();
    problems.extend(key_problems(&body, &keys));
    problems.extend(uses_problems(&body, &[CHECKOUT]));
    problems.extend(expression_problems(&body, &COMPARE_EXPRESSIONS));
    problems.extend(secret_problems(&body));
    problems.extend(script_problems(&body));
    problems.extend(ignored_failure_problems(&body));
    let lines: Vec<_> = entries(&body).into_iter().map(|e| e.line).collect();
    for wanted in [
        "if: github.event_name == 'pull_request'",
        "persist-credentials: false",
        "changed: ${{ steps.diff.outputs.changed }}",
    ] {
        if !lines.iter().any(|line| line == wanted) {
            problems.push(format!("the job release-files lost `{wanted}`"));
        }
    }
    let shell = shell_lines(&body);
    let diff = shell
        .iter()
        .find(|line| line.starts_with("files=\"$(git diff --name-only "))
        .cloned()
        .unwrap_or_default();
    for file in RELEASE_FILES {
        if !diff.split([' ', ')', '"']).any(|word| word == file) {
            problems.push(format!("a change of {file} must start the dry run"));
        }
    }
    problems
}

/// The lines that name a secret or the token are the listed ones. A comment counts only with a
/// `${{ … }}`, which GitHub fills in inside a script.
fn ci_secrets(text: &str) -> Vec<String> {
    difference(
        "the secrets of ci.yml",
        &secret_lines(text),
        &strings(&CI_SECRETS),
    )
}

/// The lines that name a secret or the token, trimmed.
fn secret_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#') || line.contains("${{"))
        .filter(|line| !secret_problems(line).is_empty())
        .map(str::to_string)
        .collect()
}

// --- Checkers for release.yml ---

fn release_form(text: &str) -> Vec<String> {
    let mut problems = form_problems(text);
    problems.extend(key_problems(text, &RELEASE_KEYS));
    problems
}

fn release_trigger(text: &str) -> Vec<String> {
    difference(
        "`on:` holds a push of a `v*` tag and nothing else",
        &top(text, "on"),
        &strings(&["push:", "tags: ['v*']"]),
    )
}

/// `release.yml` without the body of its publish job (its `publish:` line stays).
fn without_publish(text: &str) -> String {
    let publish = job(text, "publish");
    if publish.is_empty() {
        return text.to_string();
    }
    text.replacen(&publish, "", 1)
}

/// The steps of a job body, each with its lines.
fn steps(body: &str) -> Vec<String> {
    let mut steps: Vec<String> = Vec::new();
    let mut open = false;
    for line in body.lines() {
        if indent(line) == 6 && line.trim_start().starts_with("- ") {
            steps.push(String::new());
            open = true;
        } else if indent(line) <= 4 && !line.trim().is_empty() {
            open = false;
        }
        if let (true, Some(step)) = (open, steps.last_mut()) {
            step.push_str(line);
            step.push('\n');
        }
    }
    steps
}

/// No expression outside the publish job; in it, only the listed ones.
fn release_expressions(text: &str) -> Vec<String> {
    let mut problems = expression_problems(&without_publish(text), &[]);
    problems.extend(expression_problems(
        &job(text, "publish"),
        &PUBLISH_EXPRESSIONS,
    ));
    problems
}

/// The token is named once, in the step that creates the draft, and nowhere else: not in the
/// job's `env:`, where the download steps would see it too.
fn release_secrets(text: &str) -> Vec<String> {
    let mut problems = difference(
        "the lines of release.yml that name a secret or the token",
        &secret_lines(text),
        &strings(&RELEASE_SECRETS),
    );
    let holders: Vec<String> = steps(&job(text, "publish"))
        .into_iter()
        .filter(|step| step.contains(RELEASE_SECRETS[0]))
        .collect();
    if holders.len() != 1 || !holders[0].contains("gh release create ") {
        problems.push(format!(
            "`{}` belongs to the step that runs `gh release create`, and to no other",
            RELEASE_SECRETS[0]
        ));
    }
    problems
}

/// `contents: read` at the top and in every job but `publish`, whose only permissions are
/// `PUBLISH_PERMISSIONS`: `contents: write`, and what its provenance step needs.
fn release_permissions(text: &str) -> Vec<String> {
    let mut problems = read_only_problems(&without_publish(text));
    let all = entries(&job(text, "publish"));
    let found: Vec<usize> = (0..all.len())
        .filter(|&at| all[at].key == "permissions")
        .collect();
    if let [at] = found[..] {
        let mut lines: Vec<String> = below(&all, at).iter().map(|e| e.line.clone()).collect();
        if !all[at].value.is_empty() {
            lines.push(all[at].line.clone());
        }
        problems.extend(difference(
            "the permissions of the publish job",
            &lines,
            &strings(&PUBLISH_PERMISSIONS),
        ));
    } else {
        problems.push("the publish job has exactly one `permissions:`".to_string());
    }
    let writes = all.iter().filter(|e| e.line.contains("write")).count();
    if writes != PUBLISH_PERMISSIONS.len() {
        problems.push(format!(
            "`write` {writes} times in the publish job, not {}",
            PUBLISH_PERMISSIONS.len()
        ));
    }
    for entry in &all {
        for word in ["packages", "artifact-metadata", "-all"] {
            if entry.line.contains(word) {
                problems.push(format!("`{word}` is not allowed here: {}", entry.line));
            }
        }
    }
    problems
}

/// The head of the publish job, the files it fetches, and that it is the last job and the only
/// one with an `if:`.
fn release_publish(text: &str) -> Vec<String> {
    let all = entries(&job(text, "publish"));
    let steps_at = all.iter().position(|e| e.key == "steps");
    let head: Vec<String> = all[..steps_at.map_or(all.len(), |at| at + 1)]
        .iter()
        .map(|e| e.line.clone())
        .collect();
    let mut problems = difference(
        "the head of the publish job",
        &head,
        &strings(&PUBLISH_HEAD),
    );
    let mut downloads = Vec::new();
    // Every action of the job but the provenance step, which `release_attest` rules.
    let fetches = |e: &&Entry| e.key == "uses" && e.value != ATTEST;
    for (at, entry) in all.iter().enumerate().filter(|(_, e)| fetches(e)) {
        let with: Vec<&Entry> = all[at + 1..].iter().take_while(|e| !e.item).collect();
        let value = |key: &str| {
            let found = with.iter().find(|e| e.key == key);
            found.map_or(String::new(), |e| e.value.clone())
        };
        let action = entry.value.split('@').next().unwrap_or_default();
        downloads.push(format!("{action} {}: {}", value("name"), value("path")));
    }
    problems.extend(difference(
        "what the publish job fetches",
        &downloads,
        &strings(&PUBLISH_DOWNLOADS),
    ));
    if jobs(text).last().map(|(name, _)| name.as_str()) != Some("publish") {
        problems.push("the publish job is the last job".to_string());
    }
    let conditions = entries(text).iter().filter(|e| e.key == "if").count();
    if conditions != 1 {
        problems.push(format!(
            "{conditions} `if:` in release.yml; only the publish job has one"
        ));
    }
    problems
}

/// The provenance step: once in `release.yml`, in the publish job (the one gated on a tag
/// pushed here), by commit, with `subject-path: out/*` and nothing else. It comes after the step
/// that checks the files against SHA256SUMS and fills `out/`, and before the step that runs
/// `gh release create` on every file of `out/`: a failed signature leaves no draft.
fn release_attest(text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let uses = text.matches("actions/attest").count();
    if uses != 1 {
        problems.push(format!(
            "`actions/attest` {uses} times in release.yml, not once"
        ));
    }
    let all = steps(&job(text, "publish"));
    let at = |what: &str| all.iter().position(|step| step.contains(what));
    let attest = at(&format!("uses: {ATTEST}"));
    let checked = at("sha256sum --strict -c SHA256SUMS");
    let create = at("gh release create ");
    match (checked, attest, create) {
        (Some(checked), Some(attest), Some(create)) if checked < attest && attest < create => {
            let step = entries(&all[attest]);
            let lines: Vec<String> = step
                .iter()
                .skip_while(|e| e.key != "with")
                .map(|e| e.line.clone())
                .collect();
            problems.extend(difference(
                "the inputs of the provenance step",
                &lines,
                &strings(&ATTEST_WITH),
            ));
            if !all[checked].contains("mkdir out") {
                problems.push("the checked files are put in out/ by the checking step".into());
            }
            let folder = "working-directory: out";
            let whole = "find . -mindepth 1 -maxdepth 1 -printf './%P\\n'";
            if !all[create].contains(folder) || !all[create].contains(whole) {
                problems.push("the draft attaches every file of out/, as the provenance step signs them".into());
            }
        }
        _ => problems.push(format!(
            "the provenance step `uses: {ATTEST}` is in the publish job, after the check of the files and before `gh release create`"
        )),
    }
    problems
}

/// `NEVER` but `gh release`, which `gh_release_problems` rules. In the publish job, also
/// `attest` and `id-token`: its provenance step (`release_attest`, `release_permissions`).
fn release_never(text: &str) -> Vec<String> {
    let mut problems = never_problems_but(&without_publish(text), &["gh release"]);
    problems.extend(never_problems_but(
        &job(text, "publish"),
        &["gh release", "attest", "id-token"],
    ));
    problems
}

fn release_gh(text: &str) -> Vec<String> {
    gh_release_problems(RELEASE, text)
}

/// `gh` runs only as `gh release create` and `gh release list`, both in the publish job of
/// `release.yml`; `create` is there exactly once, with `--draft` and `--verify-tag`. What would
/// change, replace or publish a release is refused in every file.
fn gh_release_problems(file: &str, text: &str) -> Vec<String> {
    let tight = |line: &str| {
        line.to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let publish: Vec<String> = if file == RELEASE {
        job(text, "publish").lines().map(tight).collect()
    } else {
        Vec::new()
    };
    let mut problems = Vec::new();
    let mut creates = 0;
    for line in text.lines().map(tight) {
        for word in GH_RELEASE_NEVER {
            if line.contains(word) {
                problems.push(format!(
                    "{file}: `{word}` has no place in any workflow: {line}"
                ));
            }
        }
        // Words as the shell could see them: `"$(gh` holds the command `gh` too.
        let words: Vec<&str> = line
            .split(|c: char| !(c.is_ascii_alphanumeric() || "-_=./".contains(c)))
            .filter(|word| !word.is_empty())
            .collect();
        for at in (0..words.len()).filter(|&at| words[at] == "gh") {
            let command = words[at + 1..].iter().take(2).copied().collect::<Vec<_>>();
            let in_publish = publish.contains(&line);
            match command[..] {
                ["release", "create"] => {
                    creates += 1;
                    let flags = words.contains(&"--draft") && words.contains(&"--verify-tag");
                    if !in_publish || !flags {
                        problems.push(format!(
                            "{file}: `gh release create` only in the publish job, with `--draft` and `--verify-tag`: {line}"
                        ));
                    }
                }
                ["release", "list"] if in_publish => {}
                // Not a command: the release notes tell the user how to verify a file. The
                // notes script is pinned whole (`RELEASE_SCRIPTS`).
                ["attestation", "verify"] if in_publish && line.starts_with("echo '") => {}
                _ => problems.push(format!(
                    "{file}: `gh` only as `gh release create` or `gh release list` in the publish job: {line}"
                )),
            }
        }
    }
    let wanted = usize::from(file == RELEASE);
    if creates != wanted {
        problems.push(format!(
            "{file}: `gh release create` {creates} times, not {wanted}"
        ));
    }
    problems
}

/// No workflow pushes an image or logs in to a registry.
fn image_push_problems(text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    for line in text.to_lowercase().lines() {
        for word in IMAGE_PUSH.iter().filter(|word| line.contains(**word)) {
            problems.push(format!("no image is pushed, `{word}`: {}", line.trim()));
        }
    }
    problems
}

/// The checkout and the downloads by commit, and the one call of the local build workflow. The
/// downloads are the publish job's alone, the one upload (`NOTES_UPLOAD`) the version job's.
fn release_uses(text: &str) -> Vec<String> {
    let call = RELEASE_BUILD[2];
    let (calls, others): (Vec<&str>, Vec<&str>) =
        text.lines().partition(|line| line.trim() == call);
    let mut problems = uses_problems(
        &others.join("\n"),
        &[CHECKOUT, DOWNLOAD, UPLOAD_ARTIFACT, ATTEST],
    );
    if calls.len() != 1 {
        problems.push(format!("`{call}` is there {} times, not once", calls.len()));
    }
    if without_publish(text).contains("download-artifact") {
        problems.push("only the publish job downloads artifacts".to_string());
    }
    if job(text, "publish").contains("actions/checkout") {
        problems
            .push("the publish job needs no checkout: it attaches only built files".to_string());
    }
    let uploads: Vec<String> = steps(&job(text, "version"))
        .iter()
        .filter(|step| step.contains("upload-artifact"))
        .flat_map(|step| entries(step).into_iter().map(|e| e.line))
        .collect();
    problems.extend(difference(
        "the upload of the version job",
        &uploads,
        &strings(&NOTES_UPLOAD),
    ));
    if text.matches("upload-artifact").count() != 1 {
        problems.push("one upload in release.yml, the version job's".to_string());
    }
    problems
}

/// The publish job runs no code of the repository. Every program one of its steps starts could
/// get a signing certificate in the name of this workflow (`id-token: write`), change what the
/// later steps run (`GITHUB_PATH`, `GITHUB_ENV`), the step with the token among them, or change
/// the files before they are signed. `RELEASE_SCRIPTS` pins its lines; this says why, to whoever
/// updates them.
///
/// Every command starts a program or a builtin of `PUBLISH_COMMANDS`: so no path, no interpreter,
/// no `.`, `source` or `eval`, and nothing that starts the program named after it. The listed
/// ones that can start another by their arguments, their environment or a variable they fill are
/// held to the few forms the job uses (`starts_another`), `${…}` to `PUBLISH_EXPANSIONS`.
///
/// It understands of the shell: words, the three plain ways to quote, `$(…)`, backticks,
/// `<(…)`, redirections, the separators, `SHELL_KEYWORDS` and assignments before a command. What
/// it knows to be more (`$'…'`, an open quote) it refuses. It does not follow what a variable
/// holds, a file that is written and read later, or a program it does not name here (`diff`,
/// `cp`, `grep`). So it is no proof: the real guard is the pin of every line, `RELEASE_SCRIPTS`.
fn release_runs_no_repository_code(text: &str) -> Vec<String> {
    let named = [
        "scripts/",
        ".sh",
        "GITHUB_WORKSPACE",
        "GITHUB_ENV",
        "GITHUB_PATH",
    ];
    let mut problems = Vec::new();
    for line in shell_lines(&job(text, "publish")) {
        let mut commands = Vec::new();
        let whole = read_commands(&mut line.chars().peekable(), None, &mut commands);
        let expansion = |part: &str| part.split('}').next().unwrap_or_default().to_string();
        let mut expansions = line.split("${").skip(1).map(expansion);
        if !whole
            || expansions.any(|inside| !PUBLISH_EXPANSIONS.contains(&inside.as_str()))
            || named.iter().any(|word| line.contains(word))
            || commands.iter().any(|words| foreign(words))
        {
            problems.push(format!(
                "the publish job runs no code of the repository, only `PUBLISH_COMMANDS`: {line}"
            ));
        }
    }
    problems
}

/// Whether a command, given as its words, starts something that `PUBLISH_COMMANDS` does not list,
/// or makes a listed program start another one.
fn foreign(words: &[String]) -> bool {
    /// The name in `name=value` or `name+=value`.
    fn assigned(word: &str) -> Option<&str> {
        let (name, _) = word.split_once('=')?;
        let name = name.strip_suffix('+').unwrap_or(name);
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
        (!name.is_empty() && name.chars().all(plain)).then_some(name)
    }
    let words: Vec<&str> = words
        .iter()
        .map(String::as_str)
        .skip_while(|word| SHELL_KEYWORDS.contains(word))
        .collect();
    let set = words.iter().take_while(|word| assigned(word).is_some());
    let (set, command) = words.split_at(set.count());
    let Some((program, arguments)) = command.split_first() else {
        // The script's own variables have small letters. The others (`PATH`, `BASH_ENV`, `IFS`,
        // `GIT_…`) say what a name means, or what a program starts.
        let own = |name: &str| !name.contains(|c: char| c.is_ascii_uppercase());
        return !set.iter().filter_map(|word| assigned(word)).all(own);
    };
    set.iter().any(|word| *word != "LC_ALL=C")
        || !PUBLISH_COMMANDS.contains(program)
        || starts_another(program, arguments)
}

/// Whether a program of `PUBLISH_COMMANDS` is used in another way than the publish job does,
/// where another way could start a program: an option, a script or a remote of its own, a
/// variable like `PATH` filled, or text read as arithmetic, which can hold a `$(…)`.
fn starts_another(program: &str, arguments: &[&str]) -> bool {
    let any = |bad: &dyn Fn(&str) -> bool| arguments.iter().any(|word| bad(word));
    let allowed = match program {
        "awk" => matches!(arguments, ["-v", set, script]
            if set.starts_with("ref=") && *script == PUBLISH_AWK),
        "sed" => arguments.first() == Some(&PUBLISH_SED) && !any(&|word| word.starts_with('-')),
        "git" => {
            matches!(arguments, ["ls-remote", "$GITHUB_SERVER_URL/$GH_REPO", refs @ ..]
                if refs.iter().all(|word| word.starts_with("refs/")))
        }
        "gh" => arguments.first() == Some(&"release"),
        "sort" => arguments.is_empty(),
        "mapfile" => arguments == ["-t", "files"],
        "read" => arguments == ["-r", "sum", "name"],
        // `-v` fills a variable. After `--`, or a first word that is no option, there is none.
        "printf" => {
            matches!(arguments, [first, ..] if *first == "--" || !first.starts_with(['-', '$']))
        }
        "find" => !any(&|word| word.starts_with("-exec") || word.starts_with("-ok")),
        // `-v` reads the index of an array as arithmetic, and `[[` both sides of `-eq` too.
        "[" | "[[" | "test" => !any(&|word| {
            word == "-v"
                || word.contains("$(")
                || word.contains('`')
                || (program == "[[" && ["-eq", "-ne", "-lt", "-le", "-gt", "-ge"].contains(&word))
        }),
        _ => true,
    };
    !allowed
}

/// Reads shell text up to `end` (or its own end) and adds every simple command in it to `found`,
/// those inside `$(…)`, `` `…` ``, `<(…)` and `"…"` included. A command is its words without the
/// quotes, redirections left out. False when a quote or a bracket stays open, or at a `$'…'` or
/// `$"…"`: that is then not a line this test reads.
fn read_commands(
    rest: &mut Peekable<Chars>,
    end: Option<char>,
    found: &mut Vec<Vec<String>>,
) -> bool {
    /// The end of a word: one more of the command, or where a redirection goes.
    fn close(word: &mut Option<String>, target: &mut bool, words: &mut Vec<String>) {
        if let Some(word) = word.take() {
            if !std::mem::take(target) {
                words.push(word);
            }
        }
    }
    let mut words: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    let mut target = false;
    let mut quoted = false;
    let whole = loop {
        let Some(c) = rest.next() else {
            break end.is_none() && !quoted;
        };
        if !quoted && Some(c) == end {
            break true;
        }
        // `$'…'` has escapes, `\'` among them, and `$"…"` is translated: neither is read here.
        if c == '$' && !quoted && matches!(rest.peek(), Some('\'' | '"')) {
            break false;
        }
        let inner = match c {
            '`' => Some('`'),
            '$' if rest.peek() == Some(&'(') => Some(')'),
            '<' | '>' if !quoted && rest.peek() == Some(&'(') => Some(')'),
            _ => None,
        };
        if let Some(inner) = inner {
            if inner == ')' {
                rest.next();
            }
            // Kept as a mark: a command whose name another command prints is none of the listed.
            word.get_or_insert_default().push(c);
            if !read_commands(rest, Some(inner), found) {
                break false;
            }
            continue;
        }
        match c {
            '"' => {
                quoted = !quoted;
                word.get_or_insert_default();
            }
            '\\' => word.get_or_insert_default().extend(rest.next()),
            _ if quoted => word.get_or_insert_default().push(c),
            '\'' => {
                let word = word.get_or_insert_default();
                let mut closed = false;
                for c in rest.by_ref() {
                    if c == '\'' {
                        closed = true;
                        break;
                    }
                    word.push(c);
                }
                if !closed {
                    break false;
                }
            }
            ' ' | '\t' => close(&mut word, &mut target, &mut words),
            '<' | '>' => {
                // The number of a descriptor: `2>`.
                if matches!(&word, Some(w) if w.chars().all(|c| c.is_ascii_digit())) {
                    word = None;
                }
                close(&mut word, &mut target, &mut words);
                while rest.next_if(|c| "<>&|".contains(*c)).is_some() {}
                target = true;
            }
            // `&>` is a redirection.
            '&' if rest.peek() == Some(&'>') => close(&mut word, &mut target, &mut words),
            ';' | '|' | '&' | '(' | ')' => {
                close(&mut word, &mut target, &mut words);
                found.push(std::mem::take(&mut words));
                target = false;
                if c == '(' && !read_commands(rest, Some(')'), found) {
                    break false;
                }
            }
            // A comment, up to the end of the line.
            '#' if word.is_none() => {
                rest.by_ref().for_each(drop);
                break end.is_none();
            }
            _ => word.get_or_insert_default().push(c),
        }
    };
    close(&mut word, &mut target, &mut words);
    found.push(words);
    whole
}

fn release_jobs(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut problems = Vec::new();
    for (name, body) in jobs(text) {
        let all = entries(&body);
        let runner = all.iter().find(|e| e.key == "runs-on");
        found.push(format!("{name} on {}", runner.map_or("", |e| &e.value)));
        if name == "build" {
            let lines: Vec<_> = all.into_iter().map(|e| e.line).collect();
            problems.extend(difference(
                "the job build of release.yml",
                &lines,
                &strings(&RELEASE_BUILD),
            ));
        } else if !all.iter().any(|e| e.key == "timeout-minutes") {
            problems.push(format!("job {name} has no timeout"));
        }
    }
    problems.extend(difference(
        "the jobs of release.yml",
        &found,
        &strings(&RELEASE_JOBS),
    ));
    problems
}

fn release_scripts(text: &str) -> Vec<String> {
    listed_script_problems(text, &RELEASE_SCRIPTS)
}

/// The scan reads every commit behind the tag, with the image named by its digest.
fn release_scan(text: &str) -> Vec<String> {
    let scan = job(text, "secret-scan");
    let all = entries(&scan);
    let mut problems = Vec::new();
    if !all.iter().any(|e| e.line == "fetch-depth: 0") {
        problems.push("the secret scan needs the whole history: `fetch-depth: 0`".to_string());
    }
    let images: Vec<_> = entries(text)
        .into_iter()
        .filter(|e| e.key == "GITLEAKS")
        .map(|e| e.value)
        .collect();
    problems.extend(difference(
        "the gitleaks image",
        &images,
        &strings(&[GITLEAKS]),
    ));
    let docker: Vec<_> = shell_lines(text)
        .into_iter()
        .filter(|line| line.contains("docker"))
        .collect();
    let pinned = |line: &String| {
        line.starts_with("docker run ")
            && line.contains(" -v \"$PWD:/repo:ro\" ")
            && line.contains(" \"$GITLEAKS\" git ")
    };
    if docker.len() != 1 || !docker.iter().all(pinned) {
        problems.push("one `docker run … \"$GITLEAKS\" git …`, the source read-only".to_string());
    }
    problems
}

// --- The files as they are ---

#[track_caller]
fn none(problems: Vec<String>) {
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn the_build_holds_only_listed_keys_in_plain_form() {
    none(build_form(&read(BUILD)));
}

#[test]
fn the_build_is_only_called_by_other_workflows() {
    none(build_trigger(&read(BUILD)));
}

#[test]
fn the_build_reads_no_secret() {
    none(secret_problems(&read(BUILD)));
    none(build_expressions(&read(BUILD)));
}

#[test]
fn the_build_can_only_read_the_source() {
    none(read_only_problems(&read(BUILD)));
}

#[test]
fn the_build_uses_only_listed_actions_by_commit() {
    none(build_uses(&read(BUILD)));
}

#[test]
fn the_build_has_only_the_listed_jobs_and_runners() {
    none(build_jobs(&read(BUILD)));
}

#[test]
fn the_build_runs_only_the_listed_scripts() {
    none(build_scripts(&read(BUILD)));
    none(script_problems(&read(BUILD)));
}

#[test]
fn the_build_restores_and_publishes_nothing() {
    none(never_problems(&read(BUILD)));
}

#[test]
fn the_build_hides_no_failure() {
    none(ignored_failure_problems(&read(BUILD)));
}

#[test]
fn artifacts_hold_named_files() {
    none(build_artifacts(&read(BUILD)));
}

#[test]
fn checksums_are_made_where_the_files_are_built() {
    none(build_checksums(&read(BUILD)));
}

#[test]
fn every_build_waits_for_an_audit_that_denies_yanked_versions() {
    none(build_audit(&read(BUILD)));
}

#[test]
fn the_linux_files_are_checked_to_be_static() {
    none(build_static(&read(BUILD)));
}

#[test]
fn the_summary_says_what_was_started() {
    none(build_summary(&read(BUILD)));
}

#[test]
fn the_build_uses_the_workspace_rust() {
    none(build_toolchain(&read(BUILD)));
}

#[test]
fn ci_calls_the_build_only_when_release_files_changed() {
    none(ci_caller(&read(CI)));
}

#[test]
fn ci_starts_on_pull_requests_and_main_only() {
    none(ci_trigger(&read(CI)));
}

#[test]
fn ci_has_only_the_listed_jobs_permissions_and_actions() {
    none(ci_jobs(&read(CI)));
    none(ci_permissions(&read(CI)));
    none(ci_uses(&read(CI)));
}

#[test]
fn every_action_of_every_workflow_is_pinned_by_commit() {
    let mut problems = Vec::new();
    for name in WORKFLOWS {
        problems.extend(pinned_problems(
            name,
            &read(&format!(".github/workflows/{name}")),
        ));
    }
    none(problems);
}

#[test]
fn ci_installs_the_workspace_rust_by_a_pinned_action() {
    none(ci_toolchain(&read(CI)));
}

#[test]
fn the_pinning_check_refuses_tags_branches_and_short_commits() {
    for line in [
        "      - uses: actions/checkout@v5\n",
        "      - uses: dtolnay/rust-toolchain@1.99.1\n",
        "      - uses: Swatinem/rust-cache@master\n",
        "      - uses: actions/checkout@3d3c42e\n",
        "      - uses: actions/checkout@3D3C42E5AAC5BA805825DA76410C181273BA90B1\n",
        "      - uses: actions/checkout\n",
        "      - { uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 }\n",
        "      - uses: docker://alpine:3\n",
    ] {
        assert!(!pinned_problems("t", line).is_empty(), "{line}");
    }
    for line in [
        "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1  # v7.0.1\n",
        "    uses: ./.github/workflows/build-release.yml\n",
    ] {
        assert!(pinned_problems("t", line).is_empty(), "{line}");
    }
    let unpinned = read(CI).replace(
        "rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0",
        "rust-cache@v2",
    );
    assert!(!pinned_problems("ci.yml", &unpinned).is_empty());
    let no_input = read(CI).replace("toolchain: 1.99.1", "");
    assert!(!ci_toolchain(&no_input).is_empty());
}

#[test]
fn ci_publishes_nothing() {
    none(ci_never(&read(CI)));
}

#[test]
fn ci_compares_the_release_files_without_foreign_code() {
    none(ci_compare(&read(CI)));
}

#[test]
fn the_release_holds_only_listed_keys_in_plain_form() {
    none(release_form(&read(RELEASE)));
}

#[test]
fn only_a_version_tag_starts_the_release() {
    none(release_trigger(&read(RELEASE)));
}

#[test]
fn the_release_names_only_the_token_of_the_draft_step_and_the_tag() {
    none(release_secrets(&read(RELEASE)));
    none(release_expressions(&read(RELEASE)));
}

#[test]
fn the_release_writes_only_in_the_publish_job() {
    none(release_permissions(&read(RELEASE)));
}

#[test]
fn the_publish_job_starts_only_on_a_tag_here_after_the_whole_build() {
    none(release_publish(&read(RELEASE)));
}

#[test]
fn only_the_publish_job_attests_the_attached_files_before_the_draft() {
    none(release_attest(&read(RELEASE)));
    // After the draft, it would sign files of a release that is already there.
    let good = read(RELEASE);
    let attest = "      - name: Attest the build provenance of the files\n        uses: actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6  # v4.2.2\n        with:\n          subject-path: out/*\n";
    let last = "\" >> \"$GITHUB_STEP_SUMMARY\"\n";
    assert!(good.contains(attest) && good.ends_with(last));
    let late = format!("{}{attest}", good.replacen(attest, "", 1));
    assert!(!release_attest(&late).is_empty());
}

#[test]
fn only_the_publish_job_creates_a_release_and_only_a_draft() {
    for name in WORKFLOWS {
        let file = format!(".github/workflows/{name}");
        none(gh_release_problems(&file, &read(&file)));
    }
}

#[test]
fn no_workflow_pushes_an_image_or_logs_in_to_a_registry() {
    for name in WORKFLOWS {
        none(image_push_problems(&read(&format!(
            ".github/workflows/{name}"
        ))));
    }
}

#[test]
fn the_release_uses_only_the_pinned_checkout_and_the_local_build() {
    none(release_uses(&read(RELEASE)));
}

#[test]
fn the_publish_job_runs_no_code_of_the_repository() {
    none(release_runs_no_repository_code(&read(RELEASE)));
}

#[test]
fn the_release_builds_only_after_the_scan_and_the_version_check() {
    none(release_jobs(&read(RELEASE)));
}

#[test]
fn the_release_runs_only_the_listed_scripts() {
    none(release_scripts(&read(RELEASE)));
    none(script_problems(&read(RELEASE)));
    none(ignored_failure_problems(&read(RELEASE)));
}

#[test]
fn the_release_scans_the_whole_history_with_a_pinned_image() {
    none(release_scan(&read(RELEASE)));
}

#[test]
fn the_release_publishes_nothing_but_a_draft() {
    none(release_never(&read(RELEASE)));
    none(release_gh(&read(RELEASE)));
}

#[test]
fn there_is_no_other_workflow_file() {
    let folder = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.github/workflows"));
    let mut found: Vec<String> = std::fs::read_dir(folder)
        .expect("the workflows folder")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    found.sort();
    none(workflow_files_problems(&found));
}

#[test]
fn no_workflow_has_an_environment_or_an_unlisted_secret() {
    for name in WORKFLOWS {
        none(environment_problems(&read(&format!(
            ".github/workflows/{name}"
        ))));
    }
    // The build names none at all, release.yml the token once: see their own tests.
    none(ci_secrets(&read(CI)));
}

// --- The checkers themselves ---

type Checker = fn(&str) -> Vec<String>;

/// Each line: the checker that must object, a text of the real file, what replaces it (once).
/// More than one checker may object; the named one has to.
#[track_caller]
fn bites(file: &str, samples: &[(Checker, &str, &str)]) {
    let good = read(file);
    for (check, from, to) in samples {
        assert!(good.contains(from), "{file} no longer has {from:?}");
        let sample = good.replacen(from, to, 1);
        assert!(
            !check(&sample).is_empty(),
            "accepted in {file}: {from:?} -> {to:?}"
        );
    }
}

const STEP: &str = "      - name: Audit Cargo.lock\n        run: cargo audit --deny yanked\n";
const UPLOAD: &str = "uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9";

#[test]
fn the_checkers_bite_on_the_build() {
    bites(
        BUILD,
        &[
            // Triggers.
            (
                build_trigger,
                "  workflow_call:\n",
                "  workflow_call:\n  push:\n",
            ),
            (
                build_trigger,
                "  workflow_call:\n",
                "  pull_request_target:\n",
            ),
            (
                build_trigger,
                "  workflow_call:\n",
                "  workflow_call:\n    secrets:\n",
            ),
            (build_trigger, "on:\n  workflow_call:\n", "on: [push]\n"),
            // Secrets and the token, in any spelling.
            (secret_problems, STEP, "        K: ${{ secrets.X }}\n"),
            (secret_problems, STEP, "        K: ${{ SECRETS['X'] }}\n"),
            (secret_problems, STEP, "        # ${{ secrets.X }}\n"),
            (secret_problems, STEP, "        K: ${{ GitHub.Token }}\n"),
            (secret_problems, STEP, "        K: ${{ github['token'] }}\n"),
            (secret_problems, STEP, "        K: ${{ github ['token'] }}\n"),
            (secret_problems, STEP, "        K: ${{ toJSON( github ) }}\n"),
            (build_expressions, STEP, "        K: ${{ github.actor }}\n"),
            (build_expressions, "matrix.machine }}", "env.X }}"),
            // Permissions.
            (read_only_problems, "contents: read", "contents: write"),
            (
                read_only_problems,
                "  contents: read\n",
                "  contents: read\n  id-token: write\n",
            ),
            (
                read_only_problems,
                "  contents: read\n",
                "  contents: read\n  actions: read\n",
            ),
            (
                read_only_problems,
                "permissions:\n  contents: read\n",
                "permissions: write-all\n",
            ),
            (
                read_only_problems,
                "    needs: audit\n",
                "    needs: audit\n    permissions:\n      contents: read\n",
            ),
            (
                read_only_problems,
                "persist-credentials: false",
                "persist-credentials: true",
            ),
            // Actions.
            (
                build_uses,
                "@3d3c42e5aac5ba805825da76410c181273ba90b1",
                "@v7",
            ),
            (
                build_uses,
                "@3d3c42e5aac5ba805825da76410c181273ba90b1",
                "@3D3C42E5AAC5BA805825DA76410C181273BA90B1",
            ),
            (
                build_uses,
                UPLOAD,
                "uses: other/action@cf430e030ddbb5b0abf93d22962f4752f3646cd9",
            ),
            (build_uses, UPLOAD, "\"uses\": other/action@v1"),
            (build_uses, UPLOAD, "uses : other/action@v1"),
            (build_uses, UPLOAD, "{ uses: other/action@v1 }"),
            (build_uses, UPLOAD, "uses: ./local"),
            (
                build_uses,
                CHECKOUT,
                "actions/checkout@0000000000000000000000000000000000000000",
            ),
            // Forms and keys.
            (build_form, UPLOAD, "'uses': other/action@v1"),
            (build_form, "        run: |\n", "        run: >\n"),
            (build_form, "        run: |\n", "        run: |-\n"),
            (build_form, "        run: |\n", "        \"run\": |\n"),
            (
                build_form,
                "    needs: audit\n",
                "    needs: audit\n    if: false\n",
            ),
            (
                build_form,
                "    needs: audit\n",
                "    needs: audit\n    container: alpine\n",
            ),
            (
                build_form,
                "          path: in/darwin\n",
                "          path: in\n          merge-multiple: true\n",
            ),
            // Jobs and runners.
            (
                build_jobs,
                "  checksums:\n",
                "  extra:\n    runs-on: ubuntu-24.04\n    timeout-minutes: 5\n  checksums:\n",
            ),
            (build_jobs, "runs-on: macos-15", "runs-on: self-hosted"),
            (build_jobs, "runs-on: macos-15", "runs-on: macos-latest"),
            (
                build_jobs,
                "runner: ubuntu-24.04-arm",
                "runner: self-hosted",
            ),
            (build_jobs, "    needs: audit\n", ""),
            (
                build_jobs,
                "    name: Pack the wrappers\n    needs: audit\n",
                "    name: Pack the wrappers\n",
            ),
            (
                build_jobs,
                "needs: [macos, linux, wrappers]",
                "needs: [macos, linux]",
            ),
            (build_jobs, "    timeout-minutes: 40\n", ""),
            // Scripts: every line is listed.
            (
                build_scripts,
                "          mkdir out\n",
                "          mkdir out\n          curl -T out x\n",
            ),
            (
                build_scripts,
                "run: cargo audit --deny yanked",
                "run: cargo audit --deny yanked || true",
            ),
            (
                build_scripts,
                "run: cargo audit --deny yanked",
                "run: cargo audit",
            ),
            (
                build_scripts,
                "          cat in/*/SHA256SUMS.* > out/SHA256SUMS\n",
                "",
            ),
            (
                build_scripts,
                "          sha256sum --strict -c SHA256SUMS\n",
                "",
            ),
            (
                build_scripts,
                "          test \"$(LC_ALL=C ls -A | xargs)\" = \"$listed\"\n",
                "",
            ),
            (
                build_scripts,
                "          check wrappers cosmea-claude-plugin.tar.gz cosmea-codex-plugin.tar.gz cosmea-gemini-plugin.tar.gz cosmea-skill.tar.gz LICENSE.md THIRD_PARTY_LICENSES.md\n",
                "",
            ),
            (
                build_scripts,
                "          gemini=\"cosmea-gemini-plugin.tar.gz\"\n",
                "          gemini=\"\"\n",
            ),
            (
                build_scripts,
                "run: scripts/release/pack-wrappers.sh out",
                "run: scripts/release/pack-wrappers.sh out extra",
            ),
            (
                build_scripts,
                "            test \"$present\" = \"$expected\"\n",
                "",
            ),
            (build_scripts, "          test ! -L \"out/$FILE\"\n", ""),
            (build_scripts, "    shell: bash\n", "    shell: sh\n"),
            // Expressions inside scripts, in every kind of block and behind a `#`.
            (
                script_problems,
                STEP,
                "      - run: echo ${{ github.head_ref }}\n",
            ),
            (
                script_problems,
                STEP,
                "      - run: |\n          echo ${{ github.head_ref }}\n",
            ),
            (
                script_problems,
                STEP,
                "      - run: |-\n          echo ${{ github.head_ref }}\n",
            ),
            (
                script_problems,
                STEP,
                "      - run: |+\n\n          echo ${{ github.head_ref }}\n",
            ),
            (
                script_problems,
                STEP,
                "      - run: >\n          echo ${{ github.head_ref }}\n",
            ),
            (
                script_problems,
                STEP,
                "      - run: >-\n          echo ${{ github.head_ref }}\n",
            ),
            (
                script_problems,
                STEP,
                "      - run: |\n          echo \"a # ${{ github.head_ref }}\"\n",
            ),
            (
                script_problems,
                STEP,
                "      - run: |\n          # ${{ github.head_ref }}\n",
            ),
            (
                script_problems,
                STEP,
                "      - run: \"echo ' # ${{ github.head_ref }}'\"\n",
            ),
            // Restoring and publishing.
            (never_problems, STEP, "      - uses: actions/cache@v4\n"),
            (never_problems, STEP, "      - uses: Swatinem/rust-cache@v2\n"),
            (never_problems, STEP, "          cache-from: type=gha\n"),
            (never_problems, STEP, "      - run: gh release create v1\n"),
            (
                never_problems,
                STEP,
                "      - uses: softprops/action-gh-release@v2\n",
            ),
            (never_problems, STEP, "          push: true\n"),
            // Failures that would not count.
            (
                ignored_failure_problems,
                "run: cargo audit --deny yanked",
                "run: cargo audit --deny yanked || true",
            ),
            (
                ignored_failure_problems,
                "sha256sum --strict -c SHA256SUMS\n",
                "sha256sum --strict -c SHA256SUMS || true\n",
            ),
            (
                ignored_failure_problems,
                "run: cargo audit --deny yanked",
                "continue-on-error: true\n        run: cargo audit --deny yanked",
            ),
            (
                ignored_failure_problems,
                "          mkdir out\n",
                "          set +e\n          mkdir out\n",
            ),
            // Artifacts.
            (
                build_artifacts,
                "            out/SHA256SUMS.darwin\n",
                "            out/SHA256SUMS.darwin\n            target/\n",
            ),
            (build_artifacts, "path: out/SHA256SUMS\n", "path: out/\n"),
            (build_artifacts, "path: in/linux-x64", "path: in/darwin"),
            (build_artifacts, "            out/cosmea-skill.tar.gz\n", ""),
            (
                build_artifacts,
                "            out/cosmea-codex-plugin.tar.gz\n",
                "",
            ),
            (
                build_artifacts,
                "            out/cosmea-gemini-plugin.tar.gz\n",
                "",
            ),
            (build_artifacts, "path: in/wrappers", "path: in/darwin"),
            (
                build_artifacts,
                "name: build-linux-arm64\n",
                "name: other\n",
            ),
            // Checksums.
            (
                build_checksums,
                "run: shasum -a 256 cosmea-darwin-arm64 cosmea-darwin-x64 | tee SHA256SUMS.darwin",
                "run: true",
            ),
            (
                build_checksums,
                "run: sha256sum \"$FILE\"",
                "run: sha256sum -c \"$FILE\"",
            ),
            (
                build_checksums,
                "sha256sum cosmea-claude-plugin.tar.gz cosmea-codex-plugin.tar.gz cosmea-gemini-plugin.tar.gz cosmea-skill.tar.gz LICENSE.md THIRD_PARTY_LICENSES.md \\\n            | tee SHA256SUMS.wrappers\n",
                "touch SHA256SUMS.wrappers\n",
            ),
            (
                build_checksums,
                "sha256sum --strict -c SHA256SUMS\n",
                "sha256sum cosmea-* > SHA256SUMS\n",
            ),
            (
                build_checksums,
                "sha256sum --strict -c SHA256SUMS\n",
                "sha256sum cosmea-* > S; sha256sum -c S\n",
            ),
            (
                build_checksums,
                "sha256sum --strict -c SHA256SUMS\n",
                "openssl dgst -sha256 -r cosmea-* > SHA256SUMS\n",
            ),
            (
                build_checksums,
                "sha256sum --strict -c SHA256SUMS\n",
                "shasum -a 256 -c SHA256SUMS\n",
            ),
            (
                build_checksums,
                "cargo build --release --locked",
                "cargo build --release",
            ),
            // The pin of cargo-audit.
            (build_audit, " | sha256sum -c -\n", " > /dev/null\n"),
            (build_audit, "SHA256: 4f01c74e", "SHA256: "),
            (build_audit, "SHA256: 4f01c74e", "SHA256: 00000000"),
            (build_audit, "VERSION: 0.23.0", "VERSION: 0.22.0"),
            (
                build_audit,
                "run: cargo audit --deny yanked",
                "run: cargo audit --deny yanked || true",
            ),
            (
                build_audit,
                "run: cargo audit --deny yanked",
                "run: cargo audit --deny yanked --ignore RUSTSEC-2026-0001",
            ),
            // A yanked version in Cargo.lock must fail the build, not only warn.
            (
                build_audit,
                "run: cargo audit --deny yanked",
                "run: cargo audit",
            ),
            (
                build_audit,
                "run: cargo audit --deny yanked",
                "run: cargo audit --deny unsound",
            ),
            (
                build_audit,
                "run: cargo audit --deny yanked",
                "run: cargo audit --no-yanked --deny yanked",
            ),
            // The static check and the build image.
            (
                build_static,
                "echo \"$FILE is not static\" >&2; exit 1",
                "echo \"$FILE is not static\" >&2",
            ),
            (
                build_static,
                "not '$MACHINE'\" >&2; exit 1",
                "not '$MACHINE'\" >&2",
            ),
            (build_static, "\"$BUILDER\" sh -euc '", "alpine sh -euc '"),
            (build_static, "$PWD:/src:ro", "$PWD:/src"),
            (
                build_static,
                "BUILDER: rust:1.99.1-alpine@sha256:44819b27",
                "BUILDER: rust:1.99.1-alpine@sha256:00000000",
            ),
            // What the summary claims.
            (
                build_summary,
                "cosmea-darwin-x64: built, not run",
                "cosmea-darwin-x64: built and run",
            ),
            (
                build_summary,
                "          echo \"- cosmea-darwin-x64: built, not run\"",
                "          echo \"- cosmea-darwin-x64: built and run\" >> \"$GITHUB_STEP_SUMMARY\"\n          echo \"- cosmea-darwin-x64: built, not run\"",
            ),
            (build_summary, "macOS files, commit $GITHUB_SHA", "macOS files"),
            (build_summary, "packed, commit $GITHUB_SHA", "packed"),
            // The Rust version.
            (
                build_toolchain,
                "RUSTUP_TOOLCHAIN: 1.99.1",
                "RUSTUP_TOOLCHAIN: stable",
            ),
        ],
    );
}

#[test]
fn the_checkers_bite_on_ci() {
    let docker = "  docker:\n";
    let last = "  release-build:\n";
    let publish = "  publish:
    runs-on: ubuntu-latest
    permissions:
      contents: write
      id-token: write
    steps:
      - uses: softprops/action-gh-release@v2
  release-build:
";
    let call = "    uses: ./.github/workflows/build-release.yml\n";
    let compare = "    if: github.event_name == 'pull_request'\n";
    let step = "      - name: Compare with the base branch\n";
    bites(
        CI,
        &[
            (
                ci_caller,
                call,
                "    uses: ./.github/workflows/build-release.yml\n    secrets: inherit\n",
            ),
            (
                ci_caller,
                call,
                "    uses: ./.github/workflows/build-release.yml\n    permissions:\n      contents: write\n",
            ),
            (
                ci_caller,
                call,
                "    uses: ./.github/workflows/build-release.yml\n  second:\n    \"uses\": \"./.github/workflows/build-release.yml\"\n",
            ),
            (
                ci_caller,
                call,
                "    uses: './.github/workflows/build-release.yml'\n",
            ),
            (
                ci_caller,
                "    if: needs.release-files.outputs.changed == 'true'\n",
                "",
            ),
            (ci_caller, "    needs: release-files\n", ""),
            // Triggers.
            (
                ci_trigger,
                "  pull_request:\n",
                "  pull_request:\n  workflow_dispatch:\n",
            ),
            (
                ci_trigger,
                "    branches: [main]\n",
                "    branches: [main]\n    tags: ['v*']\n",
            ),
            (ci_trigger, "  pull_request:\n", "  pull_request_target:\n"),
            (ci_never, "  pull_request:\n", "  pull_request_target:\n"),
            // A publish job: each of the four objects by itself.
            (ci_jobs, last, publish),
            (ci_permissions, last, publish),
            (ci_uses, last, publish),
            (ci_never, last, publish),
            // Permissions, at the top and in a job.
            (
                ci_permissions,
                "permissions:\n  contents: read\n",
                "permissions:\n  contents: write\n",
            ),
            (
                ci_permissions,
                "permissions:\n  contents: read\n",
                "permissions:\n  contents: read\n  packages: write\n",
            ),
            (ci_permissions, "permissions:\n  contents: read\n", ""),
            (
                ci_permissions,
                docker,
                "  docker:\n    permissions:\n      contents: write\n",
            ),
            (
                ci_permissions,
                docker,
                "  docker:\n    permissions: write-all\n",
            ),
            (
                ci_permissions,
                docker,
                "  docker:\n    \"permissions\": { contents: write }\n",
            ),
            (
                ci_permissions,
                "      pull-requests: read\n",
                "      pull-requests: write\n",
            ),
            // Actions.
            (ci_uses, step, "      - uses: other/action@v1\n      - name: x\n"),
            (
                ci_uses,
                step,
                "      - { \"uses\": other/action@v1 }\n      - name: x\n",
            ),
            (
                ci_uses,
                "Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0",
                "Swatinem/rust-cache@v2",
            ),
            (ci_toolchain, "toolchain: 1.99.1", "toolchain: stable"),
            (
                ci_toolchain,
                RUST_TOOLCHAIN,
                "dtolnay/rust-toolchain@d7828c2ed39c218db364800868e9ed9d0a58324c",
            ),
            (
                // The compare job's checkout; the jobs before it use the same commit.
                ci_compare,
                "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1  # v7.0.1\n        with:\n          # The whole history: the comparison",
                "actions/checkout@0000000000000000000000000000000000000000  # v7.0.1\n        with:\n          # The whole history: the comparison",
            ),
            // Publishing from a job that is there.
            (ci_never, "          push: false\n", "          push: true\n"),
            (
                ci_never,
                step,
                "      - run: gh release create v1\n      - name: x\n",
            ),
            (ci_compare, compare, ""),
            (
                ci_compare,
                compare,
                "    if: github.event_name == 'pull_request'\n    permissions:\n      contents: write\n",
            ),
            (ci_compare, step, "      - uses: other/changed-files@v1\n      - name: x\n"),
            (
                ci_compare,
                "git diff --name-only --no-renames \"$BASE_SHA...",
                "git diff --name-only --no-renames \"${{ github.event.pull_request.base.sha }}...",
            ),
            (ci_compare, "            .cargo/audit.toml \\\n", ""),
            (ci_compare, "            Cargo.lock \\\n", ""),
            (ci_compare, "            store/Cargo.toml)\"", "            x)\""),
            (
                ci_secrets,
                step,
                "      - env:\n          K: ${{ secrets.OTHER }}\n      - name: x\n",
            ),
            (
                ci_secrets,
                step,
                "      - run: |\n          # ${{ secrets.OTHER }}\n      - name: x\n",
            ),
            (
                ci_secrets,
                "${{ secrets.GITHUB_TOKEN }}",
                "${{ secrets.OTHER }}",
            ),
            (
                ci_secrets,
                call,
                "    uses: ./.github/workflows/build-release.yml\n    secrets: inherit\n",
            ),
            (
                environment_problems,
                compare,
                "    environment: release\n",
            ),
            (
                environment_problems,
                compare,
                "    \"environment\":\n      name: release\n",
            ),
        ],
    );
}

#[test]
fn the_checkers_bite_on_the_release() {
    let call = "    uses: ./.github/workflows/build-release.yml\n";
    let tags = "    tags: ['v*']\n";
    let checkout = "uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1";
    let step = "      - name: Compare the tag with the version\n";
    let notes = "      - name: Make the release notes\n";
    let cat = "              cat ../notes/upgrading.md\n";
    let build = "  build:\n";
    bites(
        RELEASE,
        &[
            // Triggers.
            (release_trigger, tags, "    tags: ['*']\n"),
            (release_trigger, tags, "    tags: ['v*', 'x*']\n"),
            (release_trigger, tags, "    branches: [main]\n"),
            (
                release_trigger,
                tags,
                "    tags: ['v*']\n    branches: [main]\n",
            ),
            (
                release_trigger,
                tags,
                "    tags: ['v*']\n  pull_request:\n",
            ),
            (
                release_trigger,
                tags,
                "    tags: ['v*']\n  pull_request_target:\n",
            ),
            (
                release_trigger,
                tags,
                "    tags: ['v*']\n  workflow_dispatch:\n",
            ),
            (
                release_trigger,
                tags,
                "    tags: ['v*']\n  workflow_run:\n    workflows: [CI]\n",
            ),
            (
                release_trigger,
                tags,
                "    tags: ['v*']\n  schedule:\n    - cron: '0 0 * * *'\n",
            ),
            (
                release_trigger,
                "on:\n  push:\n    tags: ['v*']\n",
                "on: push\n",
            ),
            // Permissions.
            (release_permissions, "contents: read", "contents: write"),
            (
                release_permissions,
                "  contents: read\n",
                "  contents: read\n  id-token: write\n",
            ),
            (
                release_permissions,
                "  contents: read\n",
                "  contents: read\n  actions: read\n",
            ),
            (
                release_permissions,
                "permissions:\n  contents: read\n",
                "",
            ),
            (
                release_permissions,
                call,
                "    uses: ./.github/workflows/build-release.yml\n    permissions:\n      contents: read\n",
            ),
            (
                release_permissions,
                "          persist-credentials: false\n",
                "",
            ),
            // The publish job may write contents, and nothing else may write.
            (
                release_permissions,
                "    timeout-minutes: 5\n",
                "    timeout-minutes: 5\n    permissions:\n      contents: write\n",
            ),
            (
                release_permissions,
                call,
                "    uses: ./.github/workflows/build-release.yml\n    permissions:\n      contents: write\n",
            ),
            (
                release_permissions,
                "    timeout-minutes: 5\n",
                "    timeout-minutes: 5\n    permissions:\n      id-token: write\n",
            ),
            (
                release_permissions,
                "    timeout-minutes: 5\n",
                "    timeout-minutes: 5\n    permissions:\n      attestations: write\n",
            ),
            (
                release_permissions,
                "      attestations: write\n",
                "      attestations: write\n      artifact-metadata: write\n",
            ),
            (release_permissions, "      id-token: write\n", ""),
            (release_publish, "      attestations: write\n", ""),
            // The provenance step: once, in the publish job, of the files of out/ only.
            (
                release_attest,
                "          subject-path: out/*\n",
                "          subject-path: out/cosmea-*\n",
            ),
            (
                release_attest,
                "          subject-path: out/*\n",
                "          subject-path: out/*\n          push-to-registry: true\n",
            ),
            (
                release_attest,
                "        uses: actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6",
                "        uses: actions/attest@v4",
            ),
            (
                release_uses,
                "        uses: actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6",
                "        uses: actions/attest@v4",
            ),
            (
                release_attest,
                step,
                "      - uses: actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6\n        with:\n          subject-path: out/*\n",
            ),
            (release_attest, "      - name: Attest the build provenance of the files\n        uses: actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6  # v4.2.2\n        with:\n          subject-path: out/*\n", ""),
            (
                release_attest,
                "          mapfile -t files < <(find . -mindepth 1 -maxdepth 1 -printf './%P\\n' | LC_ALL=C sort)\n",
                "          mapfile -t files < <(find . -mindepth 1 -maxdepth 1 -name 'cosmea-*' -printf './%P\\n' | LC_ALL=C sort)\n",
            ),
            (
                release_permissions,
                "      contents: write\n",
                "      contents: write\n      packages: write\n",
            ),
            (
                release_permissions,
                "    permissions:\n      contents: write\n",
                "    permissions: write-all\n",
            ),
            (release_permissions, "    permissions:\n      contents: write\n", ""),
            // Secrets, the token, an environment, any expression.
            (release_secrets, step, "        K: ${{ secrets.X }}\n"),
            (release_secrets, step, "        K: ${{ github.token }}\n"),
            (release_secrets, step, "      - run: echo \"$GITHUB_TOKEN\"\n"),
            (
                release_secrets,
                "      GH_REPO: bluelang1/cosmea\n",
                "      GH_REPO: bluelang1/cosmea\n      GH_TOKEN: ${{ github.token }}\n",
            ),
            (
                release_secrets,
                "        env:\n          GH_TOKEN: ${{ github.token }}\n",
                "",
            ),
            (
                release_secrets,
                "          GH_TOKEN: ${{ github.token }}\n",
                "          GH_TOKEN: ${{ secrets.OWNER_TOKEN }}\n",
            ),
            (
                release_expressions,
                "      TAG: ${{ github.ref_name }}\n",
                "      TAG: ${{ github.event.head_commit.message }}\n",
            ),
            (
                release_secrets,
                call,
                "    uses: ./.github/workflows/build-release.yml\n    secrets: inherit\n",
            ),
            (
                release_expressions,
                step,
                "        K: ${{ github.ref_name }}\n",
            ),
            (
                environment_problems,
                "    timeout-minutes: 5\n",
                "    environment: release\n",
            ),
            (
                release_form,
                "    timeout-minutes: 5\n",
                "    environment: release\n",
            ),
            (
                release_publish,
                "    timeout-minutes: 5\n",
                "    if: always()\n",
            ),
            // The head of the publish job: who starts it, after what.
            (
                release_publish,
                " && github.repository == 'bluelang1/cosmea'",
                "",
            ),
            (
                release_publish,
                "github.event_name == 'push'",
                "github.event_name == 'pull_request'",
            ),
            (
                release_publish,
                "startsWith(github.ref, 'refs/tags/v')",
                "startsWith(github.ref, 'refs/')",
            ),
            (
                release_publish,
                "    if: github.event_name == 'push'",
                "    if: always() || github.event_name == 'push'",
            ),
            (
                release_publish,
                "needs: [secret-scan, version, build]",
                "needs: [secret-scan, version]",
            ),
            (
                release_publish,
                "needs: [secret-scan, version, build]",
                "needs: build",
            ),
            (
                release_publish,
                "      GH_REPO: bluelang1/cosmea\n",
                "      GH_REPO: other/cosmea\n",
            ),
            (
                release_publish,
                "path: in/sums",
                "path: in/wrappers",
            ),
            (release_publish, "name: SHA256SUMS\n", "name: build-darwin\n"),
            (
                release_publish,
                "by hand\" >> \"$GITHUB_STEP_SUMMARY\"\n",
                "by hand\" >> \"$GITHUB_STEP_SUMMARY\"\n  late:\n    runs-on: ubuntu-24.04\n    timeout-minutes: 5\n",
            ),
            (
                release_form,
                "    timeout-minutes: 5\n",
                "    container: alpine\n",
            ),
            (release_form, step, "      - \"uses\": other/action@v1\n"),
            // Actions and the one call.
            (release_uses, checkout, "uses: actions/checkout@v7"),
            (
                release_uses,
                CHECKOUT,
                "actions/checkout@0000000000000000000000000000000000000000",
            ),
            (
                release_uses,
                checkout,
                "uses: other/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
            ),
            (release_uses, step, "      - uses: gitleaks/gitleaks-action@v2\n"),
            (release_uses, step, "      - uses: ./local\n"),
            (
                release_uses,
                call,
                "    uses: other/repo/.github/workflows/build-release.yml@main\n",
            ),
            (
                release_uses,
                build,
                "  again:\n    uses: ./.github/workflows/build-release.yml\n  build:\n",
            ),
            // Jobs.
            (
                release_jobs,
                build,
                "  publish:\n    runs-on: ubuntu-24.04\n    timeout-minutes: 5\n  build:\n",
            ),
            (release_jobs, "runs-on: ubuntu-24.04", "runs-on: self-hosted"),
            (release_jobs, "    timeout-minutes: 5\n", ""),
            (
                release_jobs,
                "needs: [secret-scan, version]",
                "needs: version",
            ),
            (
                release_jobs,
                "needs: [secret-scan, version]",
                "needs: secret-scan",
            ),
            (release_jobs, "    needs: [secret-scan, version]\n", ""),
            (
                release_jobs,
                call,
                "    uses: ./.github/workflows/build-release.yml\n    with:\n      publish: true\n",
            ),
            (
                release_jobs,
                call,
                "    uses: ./.github/workflows/build-release.yml\n    secrets: inherit\n",
            ),
            // Scripts.
            (
                release_scripts,
                "          scripts/release/stamp-version.sh --check\n",
                "",
            ),
            (release_scripts, ">&2; exit 1\n", ">&2\n"),
            (release_scripts, "\"v$version\" ]", "\"v$version\" -a x ]"),
            (release_scripts, step, "      - run: curl -T out x\n"),
            (release_scripts, "    shell: bash\n", "    shell: sh\n"),
            (
                script_problems,
                "\"$GITHUB_REF_NAME\" !=",
                "\"${{ github.ref_name }}\" !=",
            ),
            (
                ignored_failure_problems,
                "stamp-version.sh --check\n",
                "stamp-version.sh --check || true\n",
            ),
            (
                ignored_failure_problems,
                step,
                "      - continue-on-error: true\n",
            ),
            // The scan.
            (release_scan, "          fetch-depth: 0\n", ""),
            (release_scan, "fetch-depth: 0", "fetch-depth: 1"),
            (release_scan, "v8.24.3@sha256:e1b35e12", "v8.24.3@sha256:00000000"),
            (
                release_scan,
                "@sha256:e1b35e12a8c6fa8901f060459cfb6b2fc4c484d3afbe3b029733a3bbfab07055",
                "",
            ),
            (
                release_scan,
                "\"$GITLEAKS\" \\\n",
                "zricethezav/gitleaks:latest \\\n",
            ),
            (release_scan, "$PWD:/repo:ro", "$PWD:/repo"),
            (release_scan, step, "      - run: docker run alpine\n"),
            (release_scripts, "--full-history HEAD", "-1 HEAD"),
            // Publishing and restoring.
            (release_gh, step, "      - run: gh release create v1\n"),
            (
                release_gh,
                step,
                "      - run: gh release create v1 --draft --verify-tag\n",
            ),
            (
                release_never,
                step,
                "      - uses: softprops/action-gh-release@v2\n",
            ),
            (
                release_never,
                step,
                "      - uses: actions/upload-release-asset@v1\n",
            ),
            (release_never, step, "      - run: git push origin x\n"),
            (release_never, step, "      - run: docker push x\n"),
            (release_never, step, "      - run: cargo publish\n"),
            (release_never, step, "      - run: npm publish\n"),
            (
                release_never,
                step,
                "      - run: curl -T x https://uploads.github.com/x\n",
            ),
            (release_never, step, "      - uses: actions/attest@v4\n"),
            (release_never, step, "      - uses: actions/cache@v4\n"),
            (release_never, "          mapfile", "          gh api x\n          mapfile"),
            // The one `gh release create`: a draft of a tag that exists, in the publish job.
            (release_gh, "--draft --prerelease", "--prerelease"),
            (release_gh, "--draft --prerelease", "--draft=false --prerelease"),
            (release_gh, "--draft --prerelease", "--draft false --prerelease"),
            (release_gh, " --verify-tag", ""),
            (release_gh, "--verify-tag", "--verify-tag --clobber"),
            (release_gh, "gh release create", "gh release upload"),
            (release_gh, "gh release create", "gh  release   upload"),
            (
                release_gh,
                "          mapfile",
                "          gh release create \"$TAG\" --draft --verify-tag\n          mapfile",
            ),
            (
                release_gh,
                "          mapfile",
                "          gh release edit \"$TAG\" --draft=false\n          mapfile",
            ),
            (
                release_gh,
                "          mapfile",
                "          gh release delete \"$TAG\" --yes\n          mapfile",
            ),
            (release_gh, "          mapfile", "          gh repo view\n          mapfile"),
            (
                release_gh,
                "gh release list --limit",
                "gh release view --limit",
            ),
            // The checks before the draft.
            (release_scripts, "          sha256sum --strict -c SHA256SUMS\n", ""),
            (
                release_scripts,
                "          diff -u -- \"$RUNNER_TEMP/summed\" \"$RUNNER_TEMP/attached\"\n",
                "",
            ),
            (
                release_scripts,
                "          diff -u -- \"$RUNNER_TEMP/expected\" \"$RUNNER_TEMP/parts\"\n",
                "",
            ),
            (
                release_scripts,
                "            diff -u -- \"$RUNNER_TEMP/expected\" \"$RUNNER_TEMP/present\"\n",
                "            cmp -s -- \"$RUNNER_TEMP/expected\" \"$RUNNER_TEMP/present\" || true\n",
            ),
            (
                release_scripts,
                "'%y %P\\n' | LC_ALL=C sort > \"$RUNNER_TEMP/attached\"",
                "'%P\\n' | LC_ALL=C sort > \"$RUNNER_TEMP/attached\"",
            ),
            (release_scripts, " | cmp - in/sums/SHA256SUMS", ""),
            (release_scripts, "-eq 11\n", "-ge 1\n"),
            // `set -u` in every script of the publish job; the file names never read as options.
            (release_scripts, "          set -u\n", ""),
            (
                release_scripts,
                "--notes-file \"$RUNNER_TEMP/notes.md\" -- ",
                "--notes-file \"$RUNNER_TEMP/notes.md\" ",
            ),
            (release_scripts, "-printf './%P\\n'", "-printf '%P\\n'"),
            (release_scripts, "cp -- in/darwin/", "cp in/darwin/"),
            // The form of the tag, in the version job before the build and again before the draft.
            (
                release_scripts,
                "[[ ! \"$GITHUB_REF_NAME\" =~ ^v0\\.",
                "[[ ! \"$GITHUB_REF_NAME\" =~ ^v[0-9]+\\.",
            ),
            (release_scripts, "[[ ! \"$TAG\" =~ ^v0\\.", "[[ ! \"$TAG\" =~ ^v[0-9]+\\."),
            // The tag still names the built commit, an annotated tag through its `^{}` line.
            (
                release_scripts,
                "          if [ \"$tagged\" != \"$GITHUB_SHA\" ]; then\n",
                "          if false; then\n",
            ),
            (release_scripts, " \"refs/tags/$TAG^{}\")\"", ")\""),
            (release_scripts, "tagged=\"${peeled:-$direct}\"", "tagged=\"$direct\""),
            (
                release_scripts,
                "\"$GITHUB_SERVER_URL/$GH_REPO\"",
                "\"$GITHUB_SERVER_URL/$GITHUB_ACTOR/cosmea\"",
            ),
            (
                release_scripts,
                "          if grep -Fxq -- \"$TAG\" <<< \"$releases\"; then\n",
                "          if false; then\n",
            ),
            (release_scripts, "'Pre-release: interfaces may change.'", "'Stable.'"),
            (release_scripts, "--draft --prerelease", "--draft"),
            (
                release_scripts,
                "\"refs/tags/$TAG\" ]",
                "\"refs/tags/$TAG\" -o x ]",
            ),
            (
                script_problems,
                "gh release create \"$TAG\"",
                "gh release create \"${{ github.ref_name }}\"",
            ),
            (
                release_uses,
                "      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333",
                "      - uses: actions/download-artifact@v8",
            ),
            (
                release_uses,
                step,
                "      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333\n",
            ),
            (
                release_uses,
                "      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333",
                "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333",
            ),
            // No code of the repository in the publish job, with a checkout or without one.
            (
                release_uses,
                notes,
                "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n        with:\n          persist-credentials: false\n          path: source\n      - name: Make the release notes\n",
            ),
            // The commands themselves: `the_check_of_the_publish_commands_bites`.
            (release_scripts, cat, "              ../notes/upgrading.md\n"),
            // The tagged commit is on main. With a `--depth`, an older commit of main would not be.
            (
                release_scripts,
                "          git fetch --no-tags origin +refs/heads/main:refs/remotes/origin/main\n",
                "",
            ),
            (release_scripts, "--no-tags origin", "--no-tags --depth=1 origin"),
            (
                release_scripts,
                "+refs/heads/main:refs/remotes/origin/main",
                "+refs/heads/dev:refs/remotes/origin/main",
            ),
            (
                release_scripts,
                "          if git merge-base --is-ancestor \"$GITHUB_SHA^{commit}\" refs/remotes/origin/main; then\n",
                "          if true; then\n",
            ),
            (
                release_scripts,
                "--is-ancestor \"$GITHUB_SHA^{commit}\" refs/remotes/origin/main",
                "--is-ancestor refs/remotes/origin/main \"$GITHUB_SHA^{commit}\"",
            ),
            (release_scripts, "if git merge-base", "if ! git merge-base"),
            (
                release_scripts,
                "names $GITHUB_SHA\" >&2; exit 1\n",
                "names $GITHUB_SHA\" >&2\n",
            ),
            // Git that failed gave no answer: neither a yes nor a no.
            (release_scripts, "elif [ \"$?\" -eq 1 ]", "elif [ \"$?\" -ge 1 ]"),
            (
                release_scripts,
                "commit is on main: git failed\" >&2; exit 1\n",
                "commit is on main: git failed\" >&2\n",
            ),
            // Before a script of that commit runs.
            (
                release_scripts,
                "      - name: The tagged commit is on main\n",
                "      - run: scripts/release/stamp-version.sh --check\n      - name: The tagged commit is on main\n",
            ),
            // The Upgrading text: one upload, by the version job, fetched beside in/ and out/.
            (release_publish, "path: notes\n", "path: in/notes\n"),
            (release_publish, "path: notes\n", "path: out\n"),
            (
                release_uses,
                "          path: notes/upgrading.md\n",
                "          path: .\n",
            ),
            (
                release_uses,
                notes,
                "      - uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9\n      - name: Make the release notes\n",
            ),
            (
                release_uses,
                "uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9",
                "uses: actions/upload-artifact@v7",
            ),
            // One small plain file, or no draft.
            (
                release_scripts,
                "          echo 'f upgrading.md' | diff -u -- - \"$RUNNER_TEMP/notes-present\"\n",
                "",
            ),
            (release_scripts, "find notes -mindepth 1 -printf '%y %P\\n'", "find notes -mindepth 1 -printf 'f %P\\n'"),
            (release_scripts, "-ge 65536 ]", "-ge 655360000 ]"),
            // The changelog's entry, before anything is built, and its link at the tag.
            (
                release_scripts,
                "          scripts/release/changelog-section.sh \"$version\" Upgrading > notes/upgrading.md\n",
                "",
            ),
            (release_scripts, "/blob/$TAG/", "/blob/main/"),
        ],
    );
}

/// Each way to start a program in the publish job, or to read a file as commands, put in the
/// place of one line of its notes script.
#[test]
fn the_check_of_the_publish_commands_bites() {
    let good = read(RELEASE);
    let cat = "              cat ../notes/upgrading.md\n";
    assert_eq!(good.matches(cat).count(), 1, "release.yml no longer has it");
    let with = |command: &str| good.replacen(cat, &format!("              {command}\n"), 1);
    let refused = |command: &str| !release_runs_no_repository_code(&with(command)).is_empty();
    let accepted: Vec<&str> = [
        // A path, by itself and in every place a command can stand.
        "../notes/upgrading.md",
        "../source/scripts/release/changelog-section.sh 0.1.3 Upgrading",
        "./x",
        "/tmp/x",
        "../source/x",
        "\"../source/x\" y",
        "'../source/x' y",
        "..\\/x",
        "if ../x; then echo; fi",
        "if echo; then ../x; fi",
        "if echo; then echo; elif ../x; then echo; else echo; fi",
        "if echo; then echo; else ../x; fi",
        "while ../x; do echo; done",
        "until ../x; do echo; done",
        "while read -r a; do ../x; done",
        "! ../x",
        "if ! ../x; then echo; fi",
        "time ../x",
        "{ ../x; }",
        "(../x)",
        "x() { ../x; }",
        "case a in a) ../x ;; esac",
        "A=1 ../x",
        "A=\"b c\" B=2 ../x",
        "> y ../x",
        "2>&1 ../x",
        "echo a > y; ../x",
        "true && ./x",
        "echo && ./x",
        "echo&&./x",
        "echo; ./x",
        "echo | ./x",
        "echo |& ./x",
        "echo & ./x",
        // Inside a value or a text.
        "echo \"$(../x)\"",
        "echo \"$(echo; ../x)\"",
        "echo \"a (`../x`)\"",
        "a=\"$(../x)\"",
        "echo \"${a:-$(../x)}\"",
        "cat <(../x)",
        // A program that runs a file, or a text, as commands.
        "sh x",
        "bash x",
        "bash -e x",
        "dash x",
        "zsh x",
        "python x",
        "python3 x",
        "python3.12 x",
        "perl x",
        "ruby x",
        "node x",
        "make",
        "cat ../notes/upgrading.md | bash",
        "if bash x; then echo; fi",
        "/bin/sh x",
        ". ../notes/upgrading.md",
        ". x",
        "source x",
        "eval x",
        "eval \"$(cat ../notes/upgrading.md)\"",
        "true && . x",
        "awk -f x",
        "sed -f x",
        "sed -nf x y",
        "sed --file=x y",
        "awk 'BEGIN { system(\"../x\") }'",
        // A program that starts the one named after it.
        "exec ../x",
        "command ../x",
        "builtin source x",
        "env ../x",
        "xargs ../x",
        "timeout 5 ../x",
        "nohup ../x",
        "sudo x",
        "trap ../x EXIT",
        "find . -exec ../x ';'",
        "find . -execdir ../x ';'",
        "find . -ok ../x ';'",
        // A listed program that starts another one by its arguments or its environment.
        "awk 'BEGIN { print \"a\" | \"../x\" }'",
        "awk 'BEGIN { \"../x\" | getline }'",
        "awk -v ref=a 'BEGIN { \"../x\" | getline }'",
        "awk -v ref=a -f ../x",
        "sed '1e ../x'",
        "sed 's/a/b/e'",
        "sed 's/a/b/' -f x",
        "git -c alias.y='!../x' y",
        "git --exec-path=../x ls-remote y",
        "git ls-remote --upload-pack=../x \"$GITHUB_SERVER_URL/$GH_REPO\"",
        "git ls-remote ../x",
        "git ls-remote ext::../x",
        "git diff",
        "GIT_EXTERNAL_DIFF=../x git diff",
        "GIT_SSH_COMMAND=../x git ls-remote \"$GITHUB_SERVER_URL/$GH_REPO\"",
        "GIT_SSH_COMMAND=../x",
        "A=1 cat y",
        "LC_ALL=C A=1 sort",
        "gh alias set y '!../x'",
        "gh y",
        "sort --compress-program=../x",
        "sort --compress-program ../x",
        "mapfile -C ../x",
        "mapfile -t -C ../x -c 1 files",
        "mapfile -t PATH < f",
        "read -r PATH < f",
        "read -r BASH_ENV < f",
        "read -r sum IFS < f",
        "printf -v PATH x",
        "printf -vPATH x",
        "ENV=x",
        "IFS=x",
        // Text that the shell reads as arithmetic, and in it as a command.
        "[[ 'a[$(../x)]' -eq 0 ]]",
        "[[ 0 -lt 'a[`../x`]' ]]",
        "[[ $y -eq 0 ]]",
        "[ -v 'a[$(../x)]' ]",
        "test -v \"$y\"",
        "echo $(('a[$(../x)]'))",
        "echo \"${a['$(../x)']}\"",
        "echo \"${a:'b[$(../x)]'}\"",
        "echo \"${a@P}\"",
        // Quotes with escapes: the shell ends them elsewhere than a plain quote.
        "echo $'\\'' ; ../x # '",
        "cat ../x; echo $'\\'' ; bash ../x # '",
        "echo $'a'",
        "echo $\"a\"",
        "echo \"$(echo $'\\'' ; ../x # ')\"",
        // Not to be read here: a name the shell makes up, another PATH, an open quote.
        "$x",
        "\"$x\" y",
        "\"${x[@]}\"",
        "$(echo ../x)",
        "../*",
        "PATH=../source",
        "PATH=../source cat x",
        "BASH_ENV=x cat y",
        "echo \"a",
        "echo 'a",
        // Where the shell of the later steps comes from.
        "echo x >> \"$GITHUB_PATH\"",
        "echo x >> \"$GITHUB_ENV\"",
    ]
    .into_iter()
    .filter(|command| !refused(command))
    .collect();
    assert!(accepted.is_empty(), "accepted: {accepted:#?}");

    // Paths and names that start nothing.
    let objected: Vec<&str> = [
        "cat ../notes/upgrading.md",
        "cat ../notes/upgrading.md > ../x",
        "cat < ../x",
        "> ../x",
        "2> ../x cat y",
        "echo '; ../x' \"| ../x (../x) & bash x\" \\; ../x",
        "echo a # ; ../x",
        "echo '`../x`' '$(../x)'",
        "LC_ALL=C cat ../x",
        "a=../x",
        "if grep -q sh ../x; then cat bash; fi",
        "echo \"$(cat ../x | grep y)\" ../x",
        "echo \"a$\" 'b$' $ \"$\"",
        "[[ ! \"$TAG\" =~ ^v0 ]]",
        "printf -- '-v %s' ../x",
    ]
    .into_iter()
    .filter(|command| refused(command))
    .collect();
    assert!(objected.is_empty(), "refused: {objected:#?}");
}

/// `gh release` and image pushes in the build and in ci.yml, where neither has a place.
#[test]
fn the_release_and_image_checkers_bite_on_the_other_workflows() {
    let ci_steps = "    steps:\n";
    let draft = "      - run: gh release create v1 --draft --verify-tag\n";
    bites(
        BUILD,
        &[
            (|t| gh_release_problems(BUILD, t), STEP, draft),
            (
                |t| gh_release_problems(BUILD, t),
                STEP,
                "      - run: gh release list\n",
            ),
            (image_push_problems, STEP, "      - run: docker push x\n"),
            (
                image_push_problems,
                STEP,
                "      - run: docker buildx build --push .\n",
            ),
            (
                image_push_problems,
                STEP,
                "      - run: echo x | docker login -u y --password-stdin\n",
            ),
        ],
    );
    bites(
        CI,
        &[
            (
                |t| gh_release_problems(CI, t),
                ci_steps,
                "    steps:\n      - run: gh release create v1 --draft --verify-tag\n",
            ),
            (image_push_problems, "          push: false\n", "          push: true\n"),
            (
                image_push_problems,
                ci_steps,
                "    steps:\n      - uses: docker/login-action@v3\n",
            ),
            (
                image_push_problems,
                ci_steps,
                "    steps:\n      - run: skopeo copy a b\n",
            ),
            (
                image_push_problems,
                ci_steps,
                "    steps:\n      - run: echo x\n        env:\n          OUT: type=registry,push=true\n",
            ),
        ],
    );
    bites(
        RELEASE,
        &[
            (
                image_push_problems,
                "      - name: Create the draft release\n",
                "      - run: podman push x\n      - name: Create the draft release\n",
            ),
            (
                image_push_problems,
                "      - name: Create the draft release\n",
                "      - run: buildah push x\n      - name: Create the draft release\n",
            ),
        ],
    );
}

// --- THIRD_PARTY_LICENSES.md against the dependency graph ---

const REGENERATE: &str = "run sh scripts/release/third-party-licenses.sh";

/// The test that the release build's audit job runs; the wrappers job, which uploads
/// THIRD_PARTY_LICENSES.md, needs that job. `cargo test` with a name that matches no test
/// passes, so the name must stay that of a test in this file.
const NOTICES_TEST: &str = "the_third_party_notices_match_the_dependency_graph";

fn notices_step_problems(build: &str, this_file: &str) -> Vec<String> {
    let step = format!(
        "      - name: THIRD_PARTY_LICENSES.md matches the dependency graph\n        run: cargo test -p cosmea --test release_files {NOTICES_TEST} --locked\n"
    );
    let mut problems = Vec::new();
    if !job(build, "audit").contains(&step) {
        problems.push(format!(
            "the audit job does not run {NOTICES_TEST}: {UPDATE}"
        ));
    }
    if !job(build, "wrappers").contains("\n    needs: audit\n") {
        problems.push("the wrappers job does not need the audit job".to_string());
    }
    if !this_file.contains(&format!("\nfn {NOTICES_TEST}() {{\n")) {
        problems.push(format!("{NOTICES_TEST} is not a test in release_files.rs"));
    }
    problems
}

/// The server image ships the binary's license and the notices beside it: in its last stage
/// (the one that is the image), and the build context does not leave them out.
fn image_notices_problems(dockerfile: &str, dockerignore: &str) -> Vec<String> {
    let copy = "COPY LICENSE.md THIRD_PARTY_LICENSES.md /usr/share/doc/barycenter/";
    let last_stage = dockerfile.rsplit("\nFROM ").next().unwrap_or_default();
    let mut problems = Vec::new();
    if !last_stage.lines().any(|line| line == copy) {
        problems.push(format!("the last stage of Dockerfile lacks `{copy}`"));
    }
    for name in ["LICENSE.md", "THIRD_PARTY_LICENSES.md"] {
        if dockerignore
            .lines()
            .any(|line| line.trim() == name || line.trim() == "*.md")
        {
            problems.push(format!(".dockerignore leaves out {name}"));
        }
    }
    problems
}

#[test]
fn the_server_image_ships_the_notices() {
    let dockerfile = read("Dockerfile");
    let dockerignore = read(".dockerignore");
    none(image_notices_problems(&dockerfile, &dockerignore));
    let copy = "COPY LICENSE.md THIRD_PARTY_LICENSES.md /usr/share/doc/barycenter/\n";
    let builder = "FROM debian:trixie-slim\n";
    let changed = [
        dockerfile.replace(copy, ""),
        dockerfile.replace(copy, "COPY LICENSE.md /usr/share/doc/barycenter/\n"),
        // Copied into the builder stage only: not in the image.
        dockerfile
            .replace(copy, "")
            .replace(builder, &format!("{copy}{builder}")),
    ];
    for text in changed {
        assert!(!image_notices_problems(&text, &dockerignore).is_empty());
    }
    let ignored = format!("{dockerignore}THIRD_PARTY_LICENSES.md\n");
    assert!(!image_notices_problems(&dockerfile, &ignored).is_empty());
}

// --- The worker image builds the client from a partial copy of the tree ---

const WORKER_IMAGE: &str = "client/worker-image/Dockerfile";
const WORKER_IMAGE_IGNORE: &str = "client/worker-image/Dockerfile.dockerignore";

/// Whether an attribute keeps the item after it out of a release build.
fn test_only(attribute: &str) -> bool {
    attribute == "#[cfg(test)]" || attribute.starts_with("#[cfg(all(test, ")
}

/// `relative` (an `include_str!` argument) from the folder of `file`, both from the repository
/// root.
fn resolve(file: &str, relative: &str) -> String {
    let mut parts: Vec<&str> = file.split('/').collect();
    parts.pop();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// The files that `source` (the text of `file`, a path from the repository root) embeds in a
/// release build with `include_str!` or `include_bytes!`. An item under a test-only `#[cfg]` is
/// skipped to its end: the first line ending in `;`, or after a line ending in `{`, the closing
/// brace at the item's own indentation (rustfmt's layout). A test item that seems to end early
/// only adds a file to check, it never hides one.
fn embedded_files(file: &str, source: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut lines = source.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        if test_only(trimmed.trim_end()) {
            let close = format!("{}}}", &line[..line.len() - trimmed.len()]);
            let mut body = false;
            for line in lines.by_ref() {
                if body {
                    if line == close || line == format!("{close};") {
                        break;
                    }
                } else if line.trim_end().ends_with('{') {
                    body = true;
                } else if line.trim_end().ends_with(';') {
                    break;
                }
            }
            continue;
        }
        for start in ["include_str!(\"", "include_bytes!(\""] {
            for (i, _) in line.match_indices(start) {
                let argument = &line[i + start.len()..];
                let path = argument.split('"').next().unwrap_or_default();
                found.push(resolve(file, path));
            }
        }
    }
    found
}

/// Every file outside client/src that the `cosmea` program embeds (client/src is copied whole).
fn client_embedded_files() -> Vec<String> {
    fn walk(folder: &Path, root: &Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(folder).expect("client/src") {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, root, found);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let name = path.strip_prefix(root).unwrap().to_string_lossy();
                let name = name.replace('\\', "/");
                found.extend(embedded_files(&name, &read(&name)));
            }
        }
    }
    let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
    let mut found = Vec::new();
    walk(&root.join("client/src"), root, &mut found);
    found.retain(|path| !path.starts_with("client/src/"));
    found.sort();
    found.dedup();
    found
}

/// Each embedded file is copied to its own path by the Dockerfile's `cosmea` stage
/// (`COPY <path or a folder of it> ./<the same>`) and let in by the image's own .dockerignore
/// (an allow-list: `!<path or a folder of it>`).
fn worker_image_problems(embedded: &[String], dockerfile: &str, ignore: &str) -> Vec<String> {
    let stage = dockerfile
        .split("\nFROM ")
        .find(|stage| {
            stage
                .lines()
                .next()
                .is_some_and(|l| l.ends_with(" AS cosmea"))
        })
        .unwrap_or_default();
    let under = |path: &str, top: &str| path == top || path.starts_with(&format!("{top}/"));
    let mut problems = Vec::new();
    for path in embedded {
        let copied = stage.lines().any(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            matches!(words[..], ["COPY", from, to] if to == format!("./{from}") && under(path, from))
        });
        if !copied {
            problems.push(format!(
                "the `cosmea` stage of {WORKER_IMAGE} does not copy {path} (embedded)"
            ));
        }
        let let_in = ignore.lines().any(|line| {
            line.strip_prefix('!')
                .is_some_and(|top| under(path, top.trim()))
        });
        if !let_in {
            problems.push(format!(
                "{WORKER_IMAGE_IGNORE} leaves out {path} (embedded)"
            ));
        }
    }
    problems
}

#[test]
fn the_worker_image_copies_every_file_the_client_embeds() {
    let embedded = client_embedded_files();
    for path in [
        "client/rules/cosmea-scan.yml",
        "plugins/gemini/gemini-extension.json",
        "skill/cosmea/SKILL.md",
    ] {
        assert!(embedded.iter().any(|e| e == path), "{path}: {embedded:?}");
    }
    // A unit test reads the server's source: not part of a release build.
    assert!(
        !embedded.iter().any(|e| e.starts_with("server/")),
        "{embedded:?}"
    );
    let dockerfile = read(WORKER_IMAGE);
    let ignore = read(WORKER_IMAGE_IGNORE);
    none(worker_image_problems(&embedded, &dockerfile, &ignore));
    let copy = "COPY plugins/gemini/gemini-extension.json ./plugins/gemini/gemini-extension.json\n";
    let allowed = "!plugins/gemini/gemini-extension.json\n";
    assert!(dockerfile.contains(copy) && ignore.contains(allowed));
    for (dockerfile, ignore) in [
        (dockerfile.replace(copy, ""), ignore.clone()),
        // Copied by the last stage, not the one that builds.
        (
            format!("{}{copy}", dockerfile.replace(copy, "")),
            ignore.clone(),
        ),
        // Copied to another place.
        (
            dockerfile.replace(copy, "COPY plugins/gemini/gemini-extension.json ./\n"),
            ignore.clone(),
        ),
        (dockerfile.clone(), ignore.replace(allowed, "")),
    ] {
        assert!(!worker_image_problems(&embedded, &dockerfile, &ignore).is_empty());
    }
}

#[test]
fn test_only_items_embed_nothing_in_a_release_build() {
    let source = r#"const A: &str = include_str!("../../plugins/a.json");
#[cfg(any(test, target_os = "linux"))]
const B: &[u8] = include_bytes!("../rules/b.yml");
#[cfg(test)]
const C: &str = include_str!("../../c.md");
#[cfg(all(test, unix))]
fn d() -> &'static str {
    include_str!("../../d.md")
}
#[cfg(test)]
mod tests {
    #[test]
    fn e() {
        let e = include_str!("../../../server/src/e.rs");
        assert!(!e.is_empty());
    }
}
const F: &str = include_str!("./f.txt");
"#;
    assert_eq!(
        embedded_files("client/src/runner/x.rs", source),
        [
            "client/plugins/a.json",
            "client/src/rules/b.yml",
            "client/src/runner/f.txt"
        ]
    );
}

#[test]
fn the_release_build_checks_the_notices_before_shipping_them() {
    let build = read(BUILD);
    let this_file = read("client/tests/release_files.rs");
    none(notices_step_problems(&build, &this_file));
    let step = format!(" release_files {NOTICES_TEST} --locked");
    let renamed = this_file.replace(&format!("fn {NOTICES_TEST}()"), "fn renamed()");
    for (build, this_file) in [
        (
            build.replace(&step, " release_files --locked"),
            this_file.clone(),
        ),
        (
            build.replace(&step, " release_files other --locked"),
            this_file.clone(),
        ),
        (build.replace("    needs: audit\n", ""), this_file.clone()),
        (build.clone(), renamed),
    ] {
        assert!(!notices_step_problems(&build, &this_file).is_empty());
    }
}

/// `name version` of every registry package in the dependency graph that cargo itself resolves
/// for `selection` (`-p cosmea -p barycenter`, or `--workspace`): `cargo tree --edges
/// normal,build --target all`, so normal dependencies and build-dependencies, for every platform
/// (no edge is dropped for the host's `cfg`), dev-dependencies left out.
///
/// Why `cargo tree` and not a walk of `cargo metadata`: the features in `cargo metadata`'s
/// resolve are unified with what dev-dependencies turn on, so a walk of its non-dev edges still
/// reaches 36 packages that no shipped build has (sqlx-mysql, quinn, rsa, ...). `cargo tree`
/// without dev edges runs cargo's own feature resolver as a build does, so a feature turned on in
/// a manifest, or a dev-dependency moved to a normal one, shows up here although Cargo.lock does
/// not change.
///
/// Build-dependencies (and the proc-macros, which are normal edges) count because the generator
/// counts them: cargo-about drops only dev-dependencies (`ignore-dev-dependencies` in
/// about.toml; `ignore-build-dependencies` is left off) and sets no `targets`.
fn cargo_tree(selection: &[&str]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    // One tree per selected package, with a blank line between them.
    for line in tree_lines(selection, &[], "{p}").unwrap_or_else(|e| panic!("{e}")) {
        let line = line
            .trim_end_matches(" (*)")
            .trim_end_matches(" (proc-macro)");
        // A workspace (path) or git package names its source in brackets: not from a registry.
        if line.contains(" (") {
            continue;
        }
        let (name, version) = line.split_once(" v").expect("cargo tree line");
        found.insert(format!("{name} {version}"));
    }
    for (package, parent, feature) in NEVER_BUILT {
        // `-i parent` prints `parent` first, with the features the graph turns on for it.
        // A `parent` not in the graph is the one failure that means "off"; any other panics.
        let lines = match tree_lines(selection, &["--invert", parent], "{p} [{f}]") {
            Ok(lines) => Some(lines),
            Err(e) if e.contains("did not match any packages") => None,
            Err(e) => panic!("{e}"),
        };
        let first = lines.as_ref().and_then(|lines| lines.first());
        let features = first
            .and_then(|line| line.rsplit_once(" ["))
            .map(|(_, f)| f);
        let on = features.is_some_and(|f| f.trim_end_matches(']').split(',').any(|f| f == feature));
        if !on {
            found.retain(|p| !p.starts_with(&format!("{package} ")));
        }
    }
    found
}

/// `(package, parent, feature)`: `--target all` takes every `cfg` as true, also `cfg(any())`,
/// which no platform has. zerocopy pins zerocopy-derive's version with a
/// `[target.'cfg(any())'.dependencies]` entry, so zerocopy-derive is built only when zerocopy's
/// `derive` feature is on; `cargo_tree` leaves it out only while that feature is off (cargo-about
/// leaves it out as well).
const NEVER_BUILT: [(&str, &str, &str); 1] = [("zerocopy-derive", "zerocopy", "derive")];

/// The non-blank lines of `cargo tree --edges normal,build --target all --prefix none` for
/// `selection`, or the command, its exit status and cargo's whole stderr when it fails.
///
/// Not `--offline`: `--target all` needs the packages of every platform (windows-sys,
/// android_system_properties, ...), and a fresh clone or CI runner has downloaded only its own
/// platform's; cargo fetches what is missing (`--locked`: the versions of Cargo.lock only). Two
/// tests running this at once wait on cargo's package cache lock; there is no timeout here.
///
/// Plain text whatever the caller's environment: CI sets `CARGO_TERM_COLOR: always`, which
/// colours the ` (*)` marker and so defeats the trimming in `cargo_tree`. `--color never` wins
/// over that variable and over `term.color` in a cargo config; the two colour variables are
/// removed as well. The other settings that could change this output are already fixed by the
/// arguments: `--target all` overrides `CARGO_BUILD_TARGET`, `--prefix none` makes
/// `CARGO_TERM_UNICODE` moot, and `RUSTFLAGS` and `CARGO_TERM_VERBOSE`/`QUIET` change neither
/// the graph nor stdout.
fn tree_lines(selection: &[&str], more: &[&str], format: &str) -> Result<Vec<String>, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = std::process::Command::new(cargo);
    command
        .args(["tree", "--locked", "--color", "never"])
        .args(["--edges", "normal,build"])
        .args(["--target", "all", "--prefix", "none", "--format", format])
        .args(selection)
        .args(more)
        .env_remove("CARGO_TERM_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
    let out = command.output().expect("cargo tree did not start");
    if !out.status.success() {
        return Err(format!(
            "{command:?} failed ({}):\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    // A colour code left in would turn into "missing package" reports; say what it is instead.
    assert!(
        !stdout.contains('\u{1b}'),
        "{command:?} printed terminal escape codes"
    );
    Ok(stdout
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// `name version` of every row of the package table in THIRD_PARTY_LICENSES.md.
fn noticed_packages(notices: &str) -> Vec<String> {
    let table = notices
        .lines()
        .skip_while(|line| *line != "## Packages")
        .take_while(|line| !line.starts_with("## License texts"))
        .filter(|line| line.starts_with("| ") && !line.starts_with("| Package |"))
        .filter(|line| !line.starts_with("| ---"));
    table
        .map(|line| {
            let cells: Vec<_> = line.split(" | ").collect();
            format!("{} {}", cells[0].trim_start_matches("| "), cells[1])
        })
        .collect()
}

/// `shipped` is what the two binaries are built with (`cargo_tree` of `-p cosmea -p barycenter`),
/// `workspace` what the generator lists (`cargo_tree` of `--workspace`, as `cargo about
/// generate --workspace` reads it). The workspace graph is a superset of each binary's: it adds
/// the store's default `sqlite` feature (rusqlite, libsqlite3-sys and their dependencies), which
/// `barycenter` turns off (`board-store` with `default-features = false, features = ["pg"]`).
/// So the file must hold every shipped package (the check that matters: no built-in package
/// without its notice) and otherwise equal the workspace graph (no stale row, nothing the
/// generator would add).
fn notices_problems(
    shipped: &BTreeSet<String>,
    workspace: &BTreeSet<String>,
    notices: &str,
) -> Vec<String> {
    let rows = noticed_packages(notices);
    let noticed: BTreeSet<_> = rows.iter().cloned().collect();
    let mut problems = Vec::new();
    if noticed.len() != rows.len() {
        problems.push("THIRD_PARTY_LICENSES.md lists a package twice".to_string());
    }
    let mut report = |what: &str, packages: Vec<&String>| {
        if !packages.is_empty() {
            let names: Vec<_> = packages.iter().map(|p| p.as_str()).collect();
            problems.push(format!("{what}: {}: {REGENERATE}", names.join(", ")));
        }
    };
    report(
        "built into cosmea or barycenter but not in THIRD_PARTY_LICENSES.md",
        shipped.difference(&noticed).collect(),
    );
    report(
        "in the workspace dependency graph but not in THIRD_PARTY_LICENSES.md",
        workspace
            .difference(&noticed)
            .filter(|p| !shipped.contains(*p))
            .collect(),
    );
    report(
        "in THIRD_PARTY_LICENSES.md but not in the workspace dependency graph",
        noticed.difference(workspace).collect(),
    );
    problems
}

#[test]
fn the_third_party_notices_match_the_dependency_graph() {
    let notices = read("THIRD_PARTY_LICENSES.md");
    assert!(
        noticed_packages(&notices).len() > 200,
        "the package table was not found"
    );
    let shipped = cargo_tree(&["-p", "cosmea", "-p", "barycenter"]);
    let workspace = cargo_tree(&["--workspace"]);
    assert!(shipped.len() > 200 && shipped.is_subset(&workspace));
    none(notices_problems(&shipped, &workspace, &notices));
}

#[test]
fn the_notices_check_bites() {
    let shipped = cargo_tree(&["-p", "cosmea", "-p", "barycenter"]);
    let workspace = cargo_tree(&["--workspace"]);
    let notices = read("THIRD_PARTY_LICENSES.md");
    let first = noticed_packages(&notices).remove(0);
    let (name, version) = first.split_once(' ').unwrap();
    let row = format!("| {name} | {version} |");
    let changed = [
        // A bumped package, a dropped row, a row left over from an older Cargo.lock.
        notices.replacen(&row, &format!("| {name} | 0.0.0-old |"), 1),
        notices.replacen(&row, "| gone |", 1),
        notices.replacen(
            "## License texts",
            "| stale | 9.9.9 | MIT |\n\n## License texts",
            1,
        ),
    ];
    for text in changed {
        assert!(!notices_problems(&shipped, &workspace, &text).is_empty());
    }
    // A package that a feature or a moved dev-dependency newly builds in.
    let mut more = shipped.clone();
    more.insert("new 1.0.0".to_string());
    let problems = notices_problems(&more, &workspace, &notices);
    assert!(problems
        .iter()
        .any(|p| p.contains("new 1.0.0") && p.contains(REGENERATE)));
}

#[test]
fn the_file_list_bites() {
    let names = strings(&WORKFLOWS);
    none(workflow_files_problems(&names));
    assert!(!workflow_files_problems(&names[..2]).is_empty());
    let more = [names, strings(&["publish.yml"])].concat();
    assert!(!workflow_files_problems(&more).is_empty());
}
