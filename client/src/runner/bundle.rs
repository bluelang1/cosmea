//! Stage M4k step C-W2: the git bundle primitives of a write-only foreign task
//! (stage M4k C-W2 design notes, not in this repository). Nothing calls them yet: the
//! executor's job (step C-W4) imports the base and makes the result, the issuer's relay
//! (step C-W5) checks the result.
//!
//! - [`read_header`] reads a bundle's header from a file without trusting it (bounded),
//!   [`check_base_header`] and [`check_result_header`] apply the rules of each kind.
//! - [`import_base`] makes a fresh per-task repository holding only the base ref, checked
//!   (fsck while fetching, `git fsck --strict`, [`check_tree`], no `.git` entry, no filter).
//! - [`make_result`] writes the result bundle of a task repository: one ref, `base..tip`.
//! - [`check_result`] is the issuer's check of a result bundle against its own repository.
//! - [`DownloadSink`], [`HashingReader`] and [`file_digest`] check an artifact's SHA-256 and
//!   declared size while it streams (the HTTP calls come with C-W4/C-W5).
//!
//! Every refusal is a [`BundleRefusal`]; its [`BundleRefusal::reason`] is a fixed short text
//! for the board and never holds bundle contents. The details some variants carry are for the
//! local log only.
//!
//! Every git call goes through [`git_command`] (hooks, fsmonitor, filters, `file://` off). The
//! one exception to the hardening is the bundle fetch, which switches the `file` transport on
//! for that call only: the source is a regular file this module has just read as a bundle.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::job::{git_command, run_git, GitError, GIT_TIMEOUT};
use super::remote::{
    attributes_effect, bad_link, check_tree, fold_path, run_capped, scan_range, TreeRefusal,
    MAX_ATTRIBUTES_BYTES, MAX_LINK_BYTES, MAX_TREE_ENTRIES,
};

/// Most bytes of a bundle's header read (signature, capabilities, prerequisites, refs and the
/// blank line). A file without the blank line within them is refused unread past them.
pub const HEADER_MAX: usize = 64 * 1024;

/// Most lines of a header (capabilities, prerequisites and refs together).
pub const HEADER_LINES_MAX: usize = 64;

/// Longest header line (a ref line is an object id, a space and a ref name).
pub const LINE_MAX: usize = 512;

/// Where a base bundle's one ref lives.
pub const BASE_REF_PREFIX: &str = "refs/cosmea/base/";

/// Where the imported base sits in a task repository.
pub const BASE_REF: &str = "refs/cosmea/base";

/// Where the issuer's check puts a result before it is landed.
pub const QUARANTINE_PREFIX: &str = "refs/cosmea/quarantine/";

/// Most commits one result may carry (the same as the push scan's).
pub const MAX_RESULT_COMMITS: usize = super::remote::MAX_SCAN_COMMITS;

/// Most bytes of `ls-tree` output read when listing a tree for the `.git` and filter checks.
pub const MAX_LIST_BYTES: usize = 64 * 1024 * 1024;

/// Oldest git the issuer's result check runs with. Below it a fetch from a bundle may not
/// apply `fetch.fsckObjects` (unverified figure, see the notes), and the result side has no
/// whole-repository fsck of its own.
pub const RESULT_MIN_GIT: (u32, u32) = (2, 46);

/// Most link and `.gitattributes` blobs the per-commit pass of a result reads.
pub const MAX_PASS_BLOBS: usize = 10_000;

/// How long removing a refused result's quarantine ref may take (its own deadline, so a
/// refusal by timeout still cleans up).
pub const CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a bundle (or an artifact's bytes) is refused. [`reason`](Self::reason) is what may be
/// shown; the strings inside are git's stderr or paths, for the local log only.
#[derive(Debug, Clone, PartialEq)]
pub enum BundleRefusal {
    /// Not a regular file, or no bundle signature.
    NotBundle,
    /// A signature other than v2 or v3.
    Version,
    /// A v3 `@object-format` other than `sha1`.
    ObjectFormat,
    /// A v3 `@filter` capability: a partial bundle.
    Filter,
    /// Any other v3 capability.
    Capability,
    /// No blank line within [`HEADER_MAX`] bytes, a line over [`LINE_MAX`], or more than
    /// [`HEADER_LINES_MAX`] lines.
    HeaderTooLarge,
    /// A line that is neither a prerequisite nor a ref.
    BadHeader,
    /// Prerequisites other than the kind's (none for a base, exactly the base for a result).
    Prerequisites,
    /// Not exactly one ref.
    RefCount,
    /// A ref outside the kind's name rule.
    RefName,
    /// Nothing that starts like a pack after the header.
    NoPack,
    /// The fetch from the file failed (a cut-off pack, a missing prerequisite, …).
    Import(String),
    /// An object failed git's checks (while fetching, or `git fsck --strict`).
    Fsck(String),
    /// The ref names something other than a commit (a tag, a tree, …).
    NotCommit,
    /// The tip's tree fails the checkout check ([`check_tree`]).
    Tree(TreeRefusal),
    /// A tree entry named `.git` in some spelling (path for the log).
    DotGit(String),
    /// A `.gitattributes` asking for a filter driver (path for the log).
    AttributeFilter(String),
    /// A `.gitmodules` file added or changed by a result (path for the log).
    Gitmodules(String),
    /// A path with an empty, `.` or `..` component (path for the log).
    BadPath(String),
    /// The bundle's folder is not a private folder of this user ([`private_bundle_dir`]).
    NotPrivate,
    /// This computer's git is older than [`RESULT_MIN_GIT`].
    GitTooOld,
    /// The issuer's repository does not hold the base commit.
    BaseMissing,
    /// The result's tip does not descend from the base.
    NotDescendant,
    /// A merge commit in `base..tip`.
    Merge,
    /// More than [`MAX_RESULT_COMMITS`] commits.
    TooManyCommits,
    /// The secret scan found something: (file, pattern name), never the text.
    Secret(String, &'static str),
    /// The secret scan could not finish (fails closed).
    ScanFailed(String),
    /// The tip is the base: nothing to bundle.
    Empty,
    /// A git call failed or ran out of time.
    Git(String),
    /// A file could not be read or written.
    Io(String),
    /// The expected SHA-256 is not 64 lower-case hex digits.
    DigestFormat,
    /// The bytes' SHA-256 is not the expected one.
    HashMismatch,
    /// Fewer bytes than declared.
    LengthMismatch,
    /// More bytes than declared (or than allowed).
    Oversize,
}

impl BundleRefusal {
    /// The fixed text shown on the board.
    pub fn reason(&self) -> &'static str {
        use BundleRefusal::*;
        match self {
            NotBundle => "not a git bundle",
            Version => "bundle version not accepted",
            ObjectFormat => "bundle object format is not sha1",
            Filter => "partial (filtered) bundle",
            Capability => "unknown bundle capability",
            HeaderTooLarge => "bundle header too large",
            BadHeader => "unreadable bundle header",
            Prerequisites => "bundle prerequisites not accepted",
            RefCount => "bundle must hold exactly one ref",
            RefName => "bundle ref name not accepted",
            NoPack => "bundle holds no pack",
            Import(_) => "bundle could not be imported",
            Fsck(_) => "bundle objects fail git fsck",
            NotCommit => "bundle ref is not a commit",
            Tree(t) => match t {
                TreeRefusal::TooLarge(_) => "tree too large to check out",
                TreeRefusal::TooMany(_) => "tree has too many files",
                TreeRefusal::Gitlink(_) => "tree holds a gitlink (submodule)",
                TreeRefusal::OutsideLink(_) => "tree holds a link leaving it",
                TreeRefusal::Attributes(_) => "tree attributes change files at checkout",
                TreeRefusal::Colliding(_) => "tree paths collide when case is folded",
                TreeRefusal::Failed(_) => "tree check failed",
            },
            DotGit(_) => "tree holds a .git entry",
            AttributeFilter(_) => "tree asks for a filter driver",
            Gitmodules(_) => "result adds a .gitmodules file",
            BadPath(_) => "tree holds a path not accepted",
            NotPrivate => "bundle folder is not private",
            GitTooOld => "git too old to check a result (2.46 needed)",
            BaseMissing => "base commit missing",
            NotDescendant => "result does not descend from the base",
            Merge => "result holds a merge commit",
            TooManyCommits => "result holds more than 1000 commits",
            Secret(_, _) => "result holds secret-looking content",
            ScanFailed(_) => "secret scan could not finish",
            Empty => "no new commits",
            Git(_) => "git failed",
            Io(_) => "file error",
            DigestFormat => "expected sha256 not well formed",
            HashMismatch => "sha256 does not match",
            LengthMismatch => "size does not match the declared size",
            Oversize => "larger than declared",
        }
    }
}

impl std::fmt::Display for BundleRefusal {
    /// Only the fixed reason.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}

fn git_err(e: GitError) -> BundleRefusal {
    BundleRefusal::Git(String::from(e))
}

// ---------------------------------------------------------------------------------------------
// Header

/// A bundle header as read (only syntax checked; the kind's rules come after).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub version: u8,
    /// Prerequisite commits (`-<oid>` lines), comments dropped.
    pub prerequisites: Vec<String>,
    /// (object id, ref name).
    pub refs: Vec<(String, String)>,
    /// Where the pack starts (the byte after the blank line).
    pub pack_offset: usize,
}

fn is_oid(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Parse the first bytes of a bundle (at most [`HEADER_MAX`] are looked at). Pure.
pub fn parse_header(bytes: &[u8]) -> Result<Header, BundleRefusal> {
    let bytes = &bytes[..bytes.len().min(HEADER_MAX)];
    let first = bytes
        .iter()
        .position(|b| *b == b'\n')
        .ok_or(BundleRefusal::NotBundle)?;
    let version = match &bytes[..first] {
        b"# v2 git bundle" => 2u8,
        b"# v3 git bundle" => 3u8,
        s if s.starts_with(b"# v") && s.ends_with(b" git bundle") => {
            return Err(BundleRefusal::Version)
        }
        _ => return Err(BundleRefusal::NotBundle),
    };
    let mut at = first + 1;
    let mut lines = 0usize;
    let mut caps_done = version == 2;
    let mut h = Header {
        version,
        prerequisites: Vec::new(),
        refs: Vec::new(),
        pack_offset: 0,
    };
    loop {
        let Some(len) = bytes[at..].iter().position(|b| *b == b'\n') else {
            return Err(BundleRefusal::HeaderTooLarge);
        };
        let line = &bytes[at..at + len];
        at += len + 1;
        if line.is_empty() {
            h.pack_offset = at;
            return Ok(h);
        }
        lines += 1;
        if lines > HEADER_LINES_MAX || line.len() > LINE_MAX {
            return Err(BundleRefusal::HeaderTooLarge);
        }
        let line = std::str::from_utf8(line).map_err(|_| BundleRefusal::BadHeader)?;
        if let Some(cap) = line.strip_prefix('@') {
            if caps_done {
                return Err(BundleRefusal::BadHeader);
            }
            match cap.split_once('=') {
                Some(("object-format", "sha1")) => {}
                Some(("object-format", _)) => return Err(BundleRefusal::ObjectFormat),
                Some(("filter", _)) => return Err(BundleRefusal::Filter),
                _ if cap == "filter" => return Err(BundleRefusal::Filter),
                _ => return Err(BundleRefusal::Capability),
            }
            continue;
        }
        caps_done = true;
        if let Some(rest) = line.strip_prefix('-') {
            let oid = rest.split(' ').next().unwrap_or("");
            if !is_oid(oid) {
                return Err(BundleRefusal::BadHeader);
            }
            h.prerequisites.push(oid.to_string());
            continue;
        }
        match line.split_once(' ') {
            Some((oid, name)) if is_oid(oid) && !name.is_empty() => {
                h.refs.push((oid.to_string(), name.to_string()));
            }
            _ => return Err(BundleRefusal::BadHeader),
        }
    }
}

/// Read and parse a bundle's header from `file` (a regular file, never followed through a
/// link), reading at most [`HEADER_MAX`] bytes, and check that a pack follows it.
pub fn read_header(file: &Path) -> Result<Header, BundleRefusal> {
    let meta = std::fs::symlink_metadata(file).map_err(|e| BundleRefusal::Io(e.to_string()))?;
    if !meta.file_type().is_file() {
        return Err(BundleRefusal::NotBundle);
    }
    let f = std::fs::File::open(file).map_err(|e| BundleRefusal::Io(e.to_string()))?;
    let mut buf = Vec::with_capacity(4096);
    f.take(HEADER_MAX as u64 + 4)
        .read_to_end(&mut buf)
        .map_err(|e| BundleRefusal::Io(e.to_string()))?;
    let h = parse_header(&buf)?;
    let pack = buf.get(h.pack_offset..).unwrap_or(&[]);
    if pack.len() < 4 || &pack[..4] != b"PACK" {
        return Err(BundleRefusal::NoPack);
    }
    Ok(h)
}

/// A base ref's name rule: `refs/cosmea/base/<name>`, one component of ASCII letters, digits,
/// `.`, `_` and `-`, at most 100 long, not starting with `.` or `-`, no `..`, not `.lock`.
pub fn base_ref_ok(name: &str) -> bool {
    let Some(n) = name.strip_prefix(BASE_REF_PREFIX) else {
        return false;
    };
    !n.is_empty()
        && n.len() <= 100
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
        && !n.starts_with(['.', '-'])
        && !n.contains("..")
        && !n.ends_with(".lock")
}

/// A base bundle: no prerequisites and exactly one ref, under [`BASE_REF_PREFIX`].
/// Ok((ref, commit id)).
pub fn check_base_header(h: &Header) -> Result<(String, String), BundleRefusal> {
    if !h.prerequisites.is_empty() {
        return Err(BundleRefusal::Prerequisites);
    }
    let [(oid, name)] = h.refs.as_slice() else {
        return Err(BundleRefusal::RefCount);
    };
    if !base_ref_ok(name) {
        return Err(BundleRefusal::RefName);
    }
    Ok((name.clone(), oid.clone()))
}

/// The result ref of task `seq` of `team`: `refs/heads/agent/<team>-<seq>-<hex>`, `hex` 4 to
/// 64 lower-case hex digits. `team` itself must be lower-case letters, digits and `-`.
pub fn result_ref_ok(name: &str, team: &str, seq: i64) -> bool {
    let team_ok = !team.is_empty()
        && team.len() <= 64
        && team
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let Some(hex) = name.strip_prefix(&format!("refs/heads/agent/{team}-{seq}-")) else {
        return false;
    };
    team_ok
        && seq > 0
        && (4..=64).contains(&hex.len())
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A result bundle: exactly one ref named by [`result_ref_ok`] and exactly `base` as its
/// prerequisite. Ok((ref, tip)).
pub fn check_result_header(
    h: &Header,
    base: &str,
    team: &str,
    seq: i64,
) -> Result<(String, String), BundleRefusal> {
    if h.prerequisites.len() != 1 || h.prerequisites[0] != base {
        return Err(BundleRefusal::Prerequisites);
    }
    let [(oid, name)] = h.refs.as_slice() else {
        return Err(BundleRefusal::RefCount);
    };
    if !result_ref_ok(name, team, seq) {
        return Err(BundleRefusal::RefName);
    }
    Ok((name.clone(), oid.clone()))
}

// ---------------------------------------------------------------------------------------------
// Import and checks

/// [`git_command`] for this module's own calls: also no system or global (user) configuration
/// (`GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_GLOBAL=/dev/null`), so a user's `fsck.*`,
/// `fetch.fsck.*`, `url.*.insteadOf` or `init.defaultObjectFormat` can neither weaken nor
/// break the checks. The shared helpers this module calls (`check_tree`, `scan_range`) keep the
/// shared hardening only.
fn bgit(dir: &Path) -> std::process::Command {
    let mut cmd = git_command(dir);
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd
}

/// Whether `version` (from `git --version`) may run the result check.
pub fn result_git_ok(version: Option<(u32, u32)>) -> bool {
    version.is_some_and(|v| v >= RESULT_MIN_GIT)
}

/// The folder bundle files live in: a real folder (not a link) owned by this user and closed
/// to everyone else (made 0700 when missing, through `job::private_dir`). Files in it are
/// re-opened by path (by git and by this module) after [`read_header`]; only this user can
/// swap them in between.
pub fn private_bundle_dir(dir: &Path) -> Result<(), BundleRefusal> {
    use std::os::unix::fs::MetadataExt;
    super::job::private_dir(dir).map_err(|_| BundleRefusal::NotPrivate)?;
    let m = std::fs::symlink_metadata(dir).map_err(|_| BundleRefusal::NotPrivate)?;
    // The current user: the owner of a file this process makes in it (no unsafe code for
    // getuid in this crate, as in `approvals`).
    let probe = dir.join(format!(
        ".uid-{}",
        super::worker::random_hex(6).map_err(|_| BundleRefusal::NotPrivate)?
    ));
    let made = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .and_then(|f| f.metadata());
    let _ = std::fs::remove_file(&probe);
    let uid = made.map_err(|_| BundleRefusal::NotPrivate)?.uid();
    if !m.file_type().is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 {
        return Err(BundleRefusal::NotPrivate);
    }
    Ok(())
}

/// [`private_bundle_dir`] of an existing bundle file's folder.
fn in_private_dir(file: &Path) -> Result<(), BundleRefusal> {
    match file.parent() {
        Some(d) if !d.as_os_str().is_empty() && std::fs::symlink_metadata(d).is_ok() => {
            private_bundle_dir(d)
        }
        _ => Err(BundleRefusal::NotPrivate),
    }
}

/// Fetch `src_ref` from the bundle `file` into `dst_ref` of `repo`, every incoming object
/// checked (`fetch.fsckObjects`). The `file` transport is allowed for this call only.
fn fetch_from_bundle(
    repo: &Path,
    file: &Path,
    src_ref: &str,
    dst_ref: &str,
    deadline: Instant,
) -> Result<(), BundleRefusal> {
    let mut cmd = bgit(repo);
    cmd.args([
        "-c",
        "protocol.file.allow=always",
        "-c",
        "fetch.fsckObjects=true",
        "-c",
        "transfer.fsckObjects=true",
        "-c",
        "gc.auto=0",
        "-c",
        "maintenance.auto=false",
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-recurse-submodules",
        "--no-write-fetch-head",
        "--end-of-options",
    ])
    .arg(file)
    .arg(format!("+{src_ref}:{dst_ref}"));
    let out = run_git(cmd, None, deadline).map_err(git_err)?;
    if out.status.success() {
        return Ok(());
    }
    let e: String = String::from_utf8_lossy(&out.stderr)
        .trim()
        .chars()
        .take(300)
        .collect();
    if e.contains("fsck") {
        Err(BundleRefusal::Fsck(e))
    } else {
        Err(BundleRefusal::Import(e))
    }
}

/// `git <args>` in `repo`; Ok(stdout trimmed).
fn git_in(repo: &Path, args: &[&str], deadline: Instant) -> Result<String, BundleRefusal> {
    let mut cmd = bgit(repo);
    cmd.args(args);
    let out = run_git(cmd, None, deadline).map_err(git_err)?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(BundleRefusal::Git(
            String::from_utf8_lossy(&out.stderr)
                .trim()
                .chars()
                .take(300)
                .collect(),
        ))
    }
}

/// A blob's bytes when it is at most `max` bytes (Ok(None) when larger, never read whole).
fn blob_capped(
    repo: &Path,
    oid: &str,
    max: u64,
    deadline: Instant,
) -> Result<Option<Vec<u8>>, BundleRefusal> {
    let size: u64 = git_in(repo, &["cat-file", "-s", "--end-of-options", oid], deadline)?
        .parse()
        .map_err(|_| BundleRefusal::Git("unreadable cat-file size".into()))?;
    if size > max {
        return Ok(None);
    }
    let mut cmd = bgit(repo);
    cmd.args(["cat-file", "blob", "--end-of-options", oid]);
    let out = run_capped(cmd, max as usize + 1, deadline)
        .map_err(git_err)?
        .ok_or(BundleRefusal::Git("blob larger than its size".into()))?;
    if !out.status.success() {
        return Err(BundleRefusal::Git("cat-file failed".into()));
    }
    Ok(Some(out.stdout))
}

/// Whether `oid` in `repo` is a commit.
fn is_commit(repo: &Path, oid: &str, deadline: Instant) -> bool {
    git_in(repo, &["cat-file", "-t", "--end-of-options", oid], deadline)
        .is_ok_and(|t| t == "commit")
}

/// A path component that a checkout would treat as the repository's own `.git`: `.git` in
/// any case or Unicode normalisation, with trailing dots or spaces (Windows drops them) or as
/// the short name `git~1`. `git fsck --strict` and the fetch's object checks refuse these
/// too; this check does not depend on the git version.
pub fn is_dot_git(component: &str) -> bool {
    let f = checkout_name(component);
    f == ".git" || f == "git~1"
}

/// Whether a path component names `.gitmodules` as a checkout would (same folding as
/// [`is_dot_git`], and the short name `gitmod~1`).
pub fn is_gitmodules(component: &str) -> bool {
    let f = checkout_name(component);
    f == ".gitmodules" || f == "gitmod~1"
}

/// A name as case-insensitive, normalising file systems see it: [`fold_path`], trailing dots
/// and spaces dropped (NTFS), characters HFS+ ignores dropped.
fn checkout_name(component: &str) -> String {
    let f = fold_path(component.trim_end_matches(['.', ' ']));
    // Characters HFS+ ignores in names (git's `is_hfs_dotgit` list).
    let f: String = f
        .chars()
        .filter(|c| {
            !matches!(
                *c,
                '\u{200c}'
                    | '\u{200d}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{206a}'..='\u{206f}'
                    | '\u{feff}'
            )
        })
        .collect();
    f
}

/// Whether a `.gitattributes` text asks for a filter driver anywhere (`filter=<x>` or a set
/// `filter`, also inside a macro definition), whatever the local configuration defines: a
/// bundle's tree is refused for asking, not only when the driver exists here.
pub fn asks_for_filter(text: &str) -> bool {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .any(|l| {
            l.split_whitespace().skip(1).any(|w| {
                !w.starts_with(['-', '!'])
                    && w.split('=')
                        .next()
                        .is_some_and(|n| n.eq_ignore_ascii_case("filter"))
            })
        })
}

/// The checks of a tip's tree besides [`check_tree`]: no `.git` entry ([`is_dot_git`]) in any
/// path component, no `.gitattributes` asking for a filter ([`asks_for_filter`]). Run after
/// [`check_tree`] (which caps the entries and the attribute files' sizes).
fn check_names_and_filters(
    repo: &Path,
    commit: &str,
    deadline: Instant,
) -> Result<(), BundleRefusal> {
    let mut cmd = bgit(repo);
    cmd.args([
        "ls-tree",
        "-r",
        "-t",
        "-z",
        "--full-tree",
        "--end-of-options",
        commit,
    ]);
    let out = run_capped(cmd, MAX_LIST_BYTES, deadline)
        .map_err(git_err)?
        .ok_or(BundleRefusal::Tree(TreeRefusal::TooMany(0)))?;
    if !out.status.success() {
        return Err(BundleRefusal::Git(
            String::from_utf8_lossy(&out.stderr)
                .chars()
                .take(300)
                .collect(),
        ));
    }
    let list = String::from_utf8_lossy(&out.stdout);
    let mut attrs: Vec<(String, String)> = Vec::new();
    for e in list.split('\0').filter(|e| !e.is_empty()) {
        let Some((meta, path)) = e.split_once('\t') else {
            return Err(BundleRefusal::Git("unreadable ls-tree line".into()));
        };
        if path.split('/').any(is_dot_git) {
            return Err(BundleRefusal::DotGit(path.to_string()));
        }
        let f: Vec<&str> = meta.split_whitespace().collect();
        if let [_, "blob", oid] = f.as_slice() {
            if path
                .rsplit('/')
                .next()
                .is_some_and(|n| n.eq_ignore_ascii_case(".gitattributes"))
            {
                attrs.push((path.to_string(), oid.to_string()));
            }
        }
    }
    for (path, oid) in attrs {
        let text = blob_capped(repo, &oid, MAX_ATTRIBUTES_BYTES, deadline)?
            .ok_or(BundleRefusal::Tree(TreeRefusal::Attributes(path.clone())))?;
        if asks_for_filter(&String::from_utf8_lossy(&text)) {
            return Err(BundleRefusal::AttributeFilter(path));
        }
    }
    Ok(())
}

/// The path rules applied to every commit of a result (not only its tip): each entry a commit
/// adds or changes against its parent (`git diff-tree -r`, no rename detection, deletions
/// skipped) may have no `.git` component ([`is_dot_git`]), no empty, `.` or `..` component,
/// may not be a gitlink or a `.gitmodules`, a link must be plainly downward on its own
/// ([`bad_link`] of that one link: with no `..` and no absolute target, no chain of links
/// leaves the tree), a `.gitattributes` may not change files at checkout
/// ([`attributes_effect`]) nor ask for a filter ([`asks_for_filter`]). `rows` are
/// (commit, parent). Entries are capped at [`MAX_TREE_ENTRIES`] over the whole pass and blobs
/// read at [`MAX_PASS_BLOBS`].
fn check_every_commit(
    repo: &Path,
    rows: &[(String, String)],
    deadline: Instant,
) -> Result<(), BundleRefusal> {
    let mut entries = 0usize;
    let mut blobs = 0usize;
    for (commit, parent) in rows {
        let mut cmd = bgit(repo);
        cmd.args([
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--no-ext-diff",
            "--no-textconv",
            "--diff-filter=d",
            "--end-of-options",
            parent,
            commit,
        ]);
        let out = run_capped(cmd, MAX_LIST_BYTES, deadline)
            .map_err(git_err)?
            .ok_or(BundleRefusal::Tree(TreeRefusal::TooMany(entries)))?;
        if !out.status.success() {
            return Err(BundleRefusal::Git(
                String::from_utf8_lossy(&out.stderr)
                    .chars()
                    .take(300)
                    .collect(),
            ));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut parts = text.split('\0').filter(|t| !t.is_empty());
        while let Some(meta) = parts.next() {
            let path = parts
                .next()
                .ok_or(BundleRefusal::Git("unreadable diff-tree line".into()))?;
            entries += 1;
            if entries > MAX_TREE_ENTRIES {
                return Err(BundleRefusal::Tree(TreeRefusal::TooMany(entries)));
            }
            // `:<old mode> <new mode> <old id> <new id> <status>`
            let f: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            let [_, mode, _, oid, _] = f.as_slice() else {
                return Err(BundleRefusal::Git("unreadable diff-tree line".into()));
            };
            let comps: Vec<&str> = path.split('/').collect();
            if comps
                .iter()
                .any(|c| c.is_empty() || *c == "." || *c == "..")
            {
                return Err(BundleRefusal::BadPath(path.to_string()));
            }
            if comps.iter().any(|c| is_dot_git(c)) {
                return Err(BundleRefusal::DotGit(path.to_string()));
            }
            let last = comps.last().copied().unwrap_or_default();
            if is_gitmodules(last) {
                return Err(BundleRefusal::Gitmodules(path.to_string()));
            }
            if *mode == "160000" {
                return Err(BundleRefusal::Tree(TreeRefusal::Gitlink(path.to_string())));
            }
            let attrs = checkout_name(last) == ".gitattributes";
            if *mode != "120000" && !attrs {
                continue;
            }
            blobs += 1;
            if blobs > MAX_PASS_BLOBS {
                return Err(BundleRefusal::Tree(TreeRefusal::TooMany(entries)));
            }
            if *mode == "120000" {
                let target = blob_capped(repo, oid, MAX_LINK_BYTES, deadline)?.ok_or(
                    BundleRefusal::Tree(TreeRefusal::OutsideLink(path.to_string())),
                )?;
                let one = [(
                    path.to_string(),
                    String::from_utf8_lossy(&target).into_owned(),
                )];
                if bad_link(&one).is_some() {
                    return Err(BundleRefusal::Tree(TreeRefusal::OutsideLink(
                        path.to_string(),
                    )));
                }
                continue;
            }
            let text = blob_capped(repo, oid, MAX_ATTRIBUTES_BYTES, deadline)?.ok_or(
                BundleRefusal::Tree(TreeRefusal::Attributes(path.to_string())),
            )?;
            let text = String::from_utf8_lossy(&text);
            if attributes_effect(&text).is_err() {
                return Err(BundleRefusal::Tree(TreeRefusal::Attributes(
                    path.to_string(),
                )));
            }
            if asks_for_filter(&text) {
                return Err(BundleRefusal::AttributeFilter(path.to_string()));
            }
        }
    }
    Ok(())
}

/// The tip checks shared by both kinds: [`check_tree`] with `max_bytes`, then
/// [`check_names_and_filters`].
fn check_tip(
    repo: &Path,
    commit: &str,
    max_bytes: u64,
    deadline: Instant,
) -> Result<(), BundleRefusal> {
    check_tree(repo, commit, max_bytes).map_err(BundleRefusal::Tree)?;
    check_names_and_filters(repo, commit, deadline)
}

/// A base imported into a task repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedBase {
    /// The bundle's ref (`refs/cosmea/base/<name>`).
    pub bundle_ref: String,
    /// The base commit, now at [`BASE_REF`].
    pub commit: String,
}

/// Make a fresh bare task repository at `repo` (which must not exist; its parent must) and
/// import the base bundle `file` into it: header rules ([`check_base_header`]), a fetch of
/// that one ref with every object checked, `git fsck --strict` over the whole repository,
/// the ref must be a commit, then the tip checks ([`check_tree`] with `max_bytes`, no `.git`
/// entry, no filter). The repository's configuration is the runner's own (nothing from the
/// bundle), hooks never run. On any refusal `repo` is removed.
pub fn import_base(
    file: &Path,
    repo: &Path,
    max_bytes: u64,
) -> Result<ImportedBase, BundleRefusal> {
    let h = read_header(file)?;
    let (bundle_ref, commit) = check_base_header(&h)?;
    in_private_dir(file)?;
    if std::fs::symlink_metadata(repo).is_ok() {
        return Err(BundleRefusal::Io(
            "the task repository already exists".into(),
        ));
    }
    let parent = repo
        .parent()
        .ok_or_else(|| BundleRefusal::Io("no parent directory".into()))?;
    let file = std::fs::canonicalize(file).map_err(|e| BundleRefusal::Io(e.to_string()))?;
    let deadline = Instant::now() + GIT_TIMEOUT;
    let mut init = bgit(parent);
    init.args([
        "init",
        "--bare",
        "--quiet",
        "--template=",
        "--object-format=sha1",
        "--",
    ])
    .arg(repo);
    let out = run_git(init, None, deadline).map_err(git_err)?;
    if !out.status.success() {
        return Err(BundleRefusal::Git(
            String::from_utf8_lossy(&out.stderr)
                .chars()
                .take(300)
                .collect(),
        ));
    }
    let r = (|| {
        for (k, v) in [
            ("gc.auto", "0"),
            ("maintenance.auto", "false"),
            ("core.logAllRefUpdates", "false"),
            ("receive.denyCurrentBranch", "refuse"),
        ] {
            git_in(repo, &["config", k, v], deadline)?;
        }
        fetch_from_bundle(repo, &file, &bundle_ref, BASE_REF, deadline)?;
        let got = git_in(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                BASE_REF,
            ],
            deadline,
        )?;
        if got != commit || !is_commit(repo, &commit, deadline) {
            return Err(BundleRefusal::NotCommit);
        }
        let mut fsck = bgit(repo);
        fsck.args([
            "fsck",
            "--strict",
            "--no-dangling",
            "--no-reflogs",
            "--no-progress",
        ]);
        let out = run_git(fsck, None, deadline).map_err(git_err)?;
        if !out.status.success() {
            return Err(BundleRefusal::Fsck(
                String::from_utf8_lossy(&out.stderr)
                    .chars()
                    .take(300)
                    .collect(),
            ));
        }
        check_tip(repo, &commit, max_bytes, deadline)?;
        Ok(ImportedBase {
            bundle_ref: bundle_ref.clone(),
            commit: commit.clone(),
        })
    })();
    if r.is_err() {
        let _ = std::fs::remove_dir_all(repo);
    }
    r
}

/// Stage M4l C-W5: the issuer's base bundle of `commit` in `repo` (the mirror), written to `out`
/// (which must not exist, in a private folder): exactly one ref `refs/cosmea/base/<name>` and
/// no prerequisites. The commit's tree first passes the same tip checks [`import_base`] runs
/// ([`check_tree`] with `max_bytes`, no `.git` entry, no filter), so nothing the executor would
/// refuse leaves this computer. The ref is set in `repo`; the written header is read back and
/// checked with [`check_base_header`] (the rules `import_base` applies). Every call reads no
/// system or user configuration ([`bgit`]).
pub fn make_base(
    repo: &Path,
    commit: &str,
    name: &str,
    out: &Path,
    max_bytes: u64,
) -> Result<PathBuf, BundleRefusal> {
    let ref_name = format!("{BASE_REF_PREFIX}{name}");
    if !base_ref_ok(&ref_name) {
        return Err(BundleRefusal::RefName);
    }
    if !is_oid(commit) {
        return Err(BundleRefusal::BadHeader);
    }
    if std::fs::symlink_metadata(out).is_ok() {
        return Err(BundleRefusal::Io("the base file already exists".into()));
    }
    match out.parent() {
        Some(d) if !d.as_os_str().is_empty() => private_bundle_dir(d)?,
        _ => return Err(BundleRefusal::NotPrivate),
    }
    let deadline = Instant::now() + GIT_TIMEOUT;
    if !is_commit(repo, commit, deadline) {
        return Err(BundleRefusal::NotCommit);
    }
    check_tip(repo, commit, max_bytes, deadline)?;
    git_in(
        repo,
        &["update-ref", "--no-deref", &ref_name, commit],
        deadline,
    )?;
    let mut cmd = bgit(repo);
    cmd.args(["bundle", "create", "--quiet", "--version=2"])
        .arg(out)
        .arg(&ref_name);
    let o = run_git(cmd, None, deadline).map_err(git_err)?;
    if !o.status.success() {
        let _ = std::fs::remove_file(out);
        return Err(BundleRefusal::Git(
            String::from_utf8_lossy(&o.stderr)
                .trim()
                .chars()
                .take(300)
                .collect(),
        ));
    }
    match read_header(out).and_then(|h| check_base_header(&h)) {
        Ok((r, c)) if r == ref_name && c == commit => Ok(out.to_path_buf()),
        Ok(_) => {
            let _ = std::fs::remove_file(out);
            Err(BundleRefusal::RefCount)
        }
        Err(e) => {
            let _ = std::fs::remove_file(out);
            Err(e)
        }
    }
}

/// Write the result bundle of `repo` to `out` (which must not exist): the one ref
/// `refs/heads/agent/<team>-<seq>-<hex>` at `tip`, holding `base..tip`. The ref is set in
/// `repo` first. The written header is read back and checked ([`check_result_header`]).
pub fn make_result(
    repo: &Path,
    base: &str,
    tip: &str,
    team: &str,
    seq: i64,
    hex: &str,
    out: &Path,
) -> Result<PathBuf, BundleRefusal> {
    let name = format!("refs/heads/agent/{team}-{seq}-{hex}");
    if !result_ref_ok(&name, team, seq) {
        return Err(BundleRefusal::RefName);
    }
    if !is_oid(base) || !is_oid(tip) {
        return Err(BundleRefusal::BadHeader);
    }
    if base == tip {
        return Err(BundleRefusal::Empty);
    }
    if std::fs::symlink_metadata(out).is_ok() {
        return Err(BundleRefusal::Io("the result file already exists".into()));
    }
    let deadline = Instant::now() + GIT_TIMEOUT;
    git_in(repo, &["update-ref", "--no-deref", &name, tip], deadline)?;
    match out.parent() {
        Some(d) if !d.as_os_str().is_empty() => private_bundle_dir(d)?,
        _ => return Err(BundleRefusal::NotPrivate),
    }
    let mut cmd = bgit(repo);
    cmd.args(["bundle", "create", "--quiet", "--version=2"])
        .arg(out)
        .arg(&name)
        .arg(format!("^{base}"));
    let o = run_git(cmd, None, deadline).map_err(git_err)?;
    if !o.status.success() {
        let _ = std::fs::remove_file(out);
        return Err(BundleRefusal::Git(
            String::from_utf8_lossy(&o.stderr)
                .chars()
                .take(300)
                .collect(),
        ));
    }
    let checked = read_header(out).and_then(|h| check_result_header(&h, base, team, seq));
    match checked {
        Ok((_, t)) if t == tip => Ok(out.to_path_buf()),
        Ok(_) => {
            let _ = std::fs::remove_file(out);
            Err(BundleRefusal::RefCount)
        }
        Err(e) => {
            let _ = std::fs::remove_file(out);
            Err(e)
        }
    }
}

/// A result that passed [`check_result`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedResult {
    /// The bundle's ref (`refs/heads/agent/…`), as the bundle named it.
    pub bundle_ref: String,
    /// Where it sits now in the issuer's repository: [`QUARANTINE_PREFIX`] and a random name
    /// chosen here, never derived from the bundle.
    pub quarantine_ref: String,
    /// The checked tip: land this id (with an expected old value), not the ref.
    pub tip: String,
    /// Commits in `base..tip`.
    pub commits: usize,
}

/// The issuer's check of a result bundle `file` for task `seq` of `team` against its own
/// `repo` (which holds `base`): git at least [`RESULT_MIN_GIT`], header rules
/// ([`check_result_header`]), the bundle in a private folder, a fetch into a fresh random
/// quarantine ref with every object checked, the tip descends from `base`, no merge, at most
/// [`MAX_RESULT_COMMITS`] commits, the path rules on every commit ([`check_every_commit`]), the
/// tip checks ([`check_tree`] with `max_bytes`, no `.git` entry, no filter) and the secret scan
/// over every commit ([`scan_range`]). On a refusal the quarantine ref is removed with its own
/// deadline, and only while it still holds what this check fetched (fetched objects stay
/// unreachable until git's own clean-up).
pub fn check_result(
    repo: &Path,
    file: &Path,
    base: &str,
    team: &str,
    seq: i64,
    max_bytes: u64,
) -> Result<CheckedResult, BundleRefusal> {
    let deadline = Instant::now() + GIT_TIMEOUT;
    check_result_until(repo, file, base, team, seq, max_bytes, deadline, deadline)
}

/// [`check_result`] with the fetch's and the checks' deadlines given (tests end the checks'
/// early to see the clean-up after a timeout).
#[allow(clippy::too_many_arguments)]
fn check_result_until(
    repo: &Path,
    file: &Path,
    base: &str,
    team: &str,
    seq: i64,
    max_bytes: u64,
    fetch_deadline: Instant,
    deadline: Instant,
) -> Result<CheckedResult, BundleRefusal> {
    if !result_git_ok(super::remote::git_version()) {
        return Err(BundleRefusal::GitTooOld);
    }
    let h = read_header(file)?;
    let (bundle_ref, tip) = check_result_header(&h, base, team, seq)?;
    in_private_dir(file)?;
    if !is_commit(repo, base, fetch_deadline) {
        return Err(BundleRefusal::BaseMissing);
    }
    let file = std::fs::canonicalize(file).map_err(|e| BundleRefusal::Io(e.to_string()))?;
    let quarantine_ref = format!(
        "{QUARANTINE_PREFIX}{}",
        super::worker::random_hex(8).map_err(BundleRefusal::Io)?
    );
    let mut fetched: Option<String> = None;
    let r = (|| {
        fetch_from_bundle(repo, &file, &bundle_ref, &quarantine_ref, fetch_deadline)?;
        fetched = Some(tip.clone());
        let got = git_in(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &quarantine_ref,
            ],
            deadline,
        )?;
        fetched = Some(got.clone());
        if got != tip || !is_commit(repo, &tip, deadline) {
            return Err(BundleRefusal::NotCommit);
        }
        if tip == base {
            return Err(BundleRefusal::Empty);
        }
        let mut anc = bgit(repo);
        anc.args([
            "merge-base",
            "--is-ancestor",
            "--end-of-options",
            base,
            &tip,
        ]);
        let o = run_git(anc, None, deadline).map_err(git_err)?;
        match o.status.code() {
            Some(0) => {}
            Some(1) => return Err(BundleRefusal::NotDescendant),
            _ => {
                return Err(BundleRefusal::Git(
                    String::from_utf8_lossy(&o.stderr)
                        .chars()
                        .take(300)
                        .collect(),
                ))
            }
        }
        let max = (MAX_RESULT_COMMITS + 1).to_string();
        let list = git_in(
            repo,
            &[
                "rev-list",
                "--parents",
                "--max-count",
                &max,
                "--end-of-options",
                &tip,
                &format!("^{base}"),
            ],
            deadline,
        )?;
        let lines: Vec<&str> = list.lines().filter(|l| !l.trim().is_empty()).collect();
        if lines.len() > MAX_RESULT_COMMITS {
            return Err(BundleRefusal::TooManyCommits);
        }
        let mut rows: Vec<(String, String)> = Vec::new();
        for row in &lines {
            match row.split_whitespace().collect::<Vec<_>>().as_slice() {
                [c, p] => rows.push((c.to_string(), p.to_string())),
                [_] => return Err(BundleRefusal::NotDescendant),
                _ => return Err(BundleRefusal::Merge),
            }
        }
        check_every_commit(repo, &rows, deadline)?;
        check_tip(repo, &tip, max_bytes, deadline)?;
        match scan_range(repo, base, &tip, deadline) {
            Ok(None) => {}
            Ok(Some((file, pattern))) => return Err(BundleRefusal::Secret(file, pattern)),
            Err(e) => return Err(BundleRefusal::ScanFailed(e)),
        }
        Ok(CheckedResult {
            bundle_ref: bundle_ref.clone(),
            quarantine_ref: quarantine_ref.clone(),
            tip: tip.clone(),
            commits: rows.len(),
        })
    })();
    if r.is_err() {
        // A fresh deadline: a refusal by timeout still cleans up. Only what this check put
        // there is removed (expected old value).
        let expect = fetched.unwrap_or_else(|| tip.clone());
        let _ = git_in(
            repo,
            &["update-ref", "-d", "--no-deref", &quarantine_ref, &expect],
            Instant::now() + CLEANUP_TIMEOUT,
        );
    }
    r
}

// ---------------------------------------------------------------------------------------------
// Artifact streams

/// Whether `s` is a SHA-256 as the artifact store writes it: 64 lower-case hex digits.
pub fn digest_ok(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// The SHA-256 (lower-case hex) and length of `file`, refusing one over `max` bytes (read at
/// most `max + 1`): the upload's `X-Artifact-Sha256` and `X-Artifact-Size`.
pub fn file_digest(file: &Path, max: u64) -> Result<(String, u64), BundleRefusal> {
    let f = std::fs::File::open(file).map_err(|e| BundleRefusal::Io(e.to_string()))?;
    let mut r = HashingReader::new(f.take(max.saturating_add(1)));
    std::io::copy(&mut r, &mut std::io::sink()).map_err(|e| BundleRefusal::Io(e.to_string()))?;
    let (d, n) = r.finish();
    if n > max {
        return Err(BundleRefusal::Oversize);
    }
    Ok((d, n))
}

/// A reader that hashes what passes through it (an upload's body): after the last byte,
/// [`finish`](Self::finish) gives the SHA-256 and the count, to compare with the headers sent.
pub struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
    count: u64,
}

impl<R: Read> HashingReader<R> {
    pub fn new(inner: R) -> Self {
        HashingReader {
            inner,
            hasher: Sha256::new(),
            count: 0,
        }
    }

    /// (lower-case hex SHA-256, bytes read).
    pub fn finish(self) -> (String, u64) {
        (hex(&self.hasher.finalize()), self.count)
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.count += n as u64;
        Ok(n)
    }
}

/// A download being written to a new file (mode 0600), checked as it streams: a chunk that
/// takes it past the declared size is refused at once; [`finish`](Self::finish) needs exactly
/// the declared size and the expected SHA-256. Every refusal, and a drop without `finish`,
/// removes the file.
pub struct DownloadSink {
    path: PathBuf,
    file: Option<std::fs::File>,
    hasher: Sha256,
    count: u64,
    declared: u64,
    expected: String,
}

impl DownloadSink {
    /// Start writing `path` (which must not exist). `declared` is the artifact's size from the
    /// listing, `expected` its SHA-256, `hard_max` the most this runner takes whatever is
    /// declared (a declared size above it is refused before anything is written).
    pub fn create(
        path: &Path,
        declared: u64,
        expected: &str,
        hard_max: u64,
    ) -> Result<Self, BundleRefusal> {
        if !digest_ok(expected) {
            return Err(BundleRefusal::DigestFormat);
        }
        if declared > hard_max {
            return Err(BundleRefusal::Oversize);
        }
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| BundleRefusal::Io(e.to_string()))?;
        Ok(DownloadSink {
            path: path.to_path_buf(),
            file: Some(file),
            hasher: Sha256::new(),
            count: 0,
            declared,
            expected: expected.to_string(),
        })
    }

    fn fail(&mut self, e: BundleRefusal) -> BundleRefusal {
        self.file = None;
        let _ = std::fs::remove_file(&self.path);
        e
    }

    /// Write one chunk.
    pub fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), BundleRefusal> {
        if self.file.is_none() {
            return Err(BundleRefusal::Io("download already ended".into()));
        }
        let next = self.count.saturating_add(chunk.len() as u64);
        if next > self.declared {
            return Err(self.fail(BundleRefusal::Oversize));
        }
        let w = self.file.as_mut().map(|f| f.write_all(chunk));
        if let Some(Err(e)) = w {
            return Err(self.fail(BundleRefusal::Io(e.to_string())));
        }
        self.hasher.update(chunk);
        self.count = next;
        Ok(())
    }

    /// End the download: exactly the declared size and the expected SHA-256, else refused and
    /// the file removed. Ok: the file's path (synced to disk).
    pub fn finish(mut self) -> Result<PathBuf, BundleRefusal> {
        if self.count != self.declared {
            return Err(self.fail(BundleRefusal::LengthMismatch));
        }
        let got = hex(&std::mem::take(&mut self.hasher).finalize());
        if got != self.expected {
            return Err(self.fail(BundleRefusal::HashMismatch));
        }
        if let Some(Err(e)) = self.file.take().map(|f| f.sync_all()) {
            return Err(self.fail(BundleRefusal::Io(e.to_string())));
        }
        Ok(std::mem::take(&mut self.path))
    }
}

impl Drop for DownloadSink {
    fn drop(&mut self) {
        if self.file.is_some() {
            self.file = None;
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// [`DownloadSink`] fed from a blocking reader in 64 KiB chunks; reads at most one chunk past
/// the declared size before refusing.
pub fn download_to(
    mut src: impl Read,
    path: &Path,
    declared: u64,
    expected: &str,
    hard_max: u64,
) -> Result<PathBuf, BundleRefusal> {
    let mut sink = DownloadSink::create(path, declared, expected, hard_max)?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(sink.fail(BundleRefusal::Io(e.to_string()))),
        };
        sink.write_chunk(&buf[..n])?;
    }
    sink.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: u64 = 1 << 20;
    const TEAM: &str = "core";
    const SEQ: i64 = 7;
    const HARD: u64 = 1 << 30;

    fn scratch() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "cosmea-bundle-{}",
            super::super::worker::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    fn gi(dir: &Path, args: &[&str], input: Option<&str>) -> String {
        use std::process::Stdio;
        let mut c = std::process::Command::new("git");
        c.arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut ch = c.spawn().unwrap();
        if let Some(i) = input {
            ch.stdin.take().unwrap().write_all(i.as_bytes()).unwrap();
        }
        drop(ch.stdin.take());
        let out = ch.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn g(dir: &Path, args: &[&str]) -> String {
        gi(dir, args, None)
    }

    /// A source repository (the issuer's) with `files` committed on `main` and that commit at
    /// `refs/cosmea/base/core-7`. Returns (src, commit).
    fn source(d: &Path, files: &[(&str, &str)]) -> (PathBuf, String) {
        let src = d.join("src");
        std::fs::create_dir_all(&src).unwrap();
        g(&src, &["init", "-q", "-b", "main"]);
        for (p, t) in files {
            let f = src.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, t).unwrap();
        }
        g(&src, &["add", "-A"]);
        g(&src, &["commit", "-q", "-m", "base"]);
        let c = g(&src, &["rev-parse", "HEAD"]);
        g(&src, &["update-ref", "refs/cosmea/base/core-7", &c]);
        (src, c)
    }

    fn bundle(src: &Path, out: &Path, args: &[&str]) -> PathBuf {
        let mut a = vec!["bundle", "create", "-q", out.to_str().unwrap()];
        a.extend_from_slice(args);
        g(src, &a);
        out.to_path_buf()
    }

    /// A base bundle whose commit's tree is made with `git mktree` from `entries`
    /// (`<mode> <type> <oid>\t<name>` lines; `{blob:<text>}` is replaced by that blob's id).
    fn tree_base(d: &Path, name: &str, entries: &[(&str, &str, &str)]) -> PathBuf {
        let src = d.join(format!("t-{name}"));
        std::fs::create_dir_all(&src).unwrap();
        g(&src, &["init", "-q", "-b", "main"]);
        let mut lines = String::new();
        for (mode, path, content) in entries {
            let (kind, oid) = if *mode == "160000" {
                ("commit", content.to_string())
            } else if *mode == "040000" {
                let b = gi(&src, &["hash-object", "-w", "--stdin"], Some("x\n"));
                let t = gi(&src, &["mktree"], Some(&format!("100644 blob {b}\tf\n")));
                ("tree", t)
            } else {
                (
                    "blob",
                    gi(&src, &["hash-object", "-w", "--stdin"], Some(content)),
                )
            };
            lines.push_str(&format!("{mode} {kind} {oid}\t{path}\n"));
        }
        let tree = gi(&src, &["mktree", "--missing"], Some(&lines));
        let c = g(&src, &["commit-tree", "-m", "hostile", &tree]);
        g(&src, &["update-ref", "refs/cosmea/base/core-7", &c]);
        bundle(
            &src,
            &d.join(format!("{name}.bundle")),
            &["refs/cosmea/base/core-7"],
        )
    }

    fn import(d: &Path, b: &Path) -> Result<ImportedBase, BundleRefusal> {
        let repo = d.join(format!(
            "task-{}",
            super::super::worker::random_hex(3).unwrap()
        ));
        let r = import_base(b, &repo, MAX);
        if r.is_err() {
            assert!(!repo.exists(), "a refused import leaves no repository");
        }
        r
    }

    /// A task repository with the base imported and a worktree on it. Returns (repo, wt).
    fn task(d: &Path, b: &Path) -> (PathBuf, PathBuf) {
        let repo = d.join("task");
        import_base(b, &repo, MAX).unwrap();
        let wt = d.join("wt");
        g(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                wt.to_str().unwrap(),
                BASE_REF,
            ],
        );
        (repo, wt)
    }

    fn commit(wt: &Path, file: &str, text: Option<&str>, msg: &str) -> String {
        match text {
            Some(t) => std::fs::write(wt.join(file), t).unwrap(),
            None => {
                let _ = std::fs::remove_file(wt.join(file));
            }
        }
        g(wt, &["add", "-A"]);
        g(wt, &["commit", "-q", "--allow-empty", "-m", msg]);
        g(wt, &["rev-parse", "HEAD"])
    }

    fn quarantined(src: &Path) -> bool {
        g(
            src,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/cosmea/quarantine/",
            ],
        )
        .contains("quarantine")
    }

    #[test]
    fn header_rules_are_read_without_trusting_the_file() {
        let o = "0123456789abcdef0123456789abcdef01234567";
        let base_ok = format!("# v2 git bundle\n{o} refs/cosmea/base/core-7\n\nPACK");
        let h = parse_header(base_ok.as_bytes()).unwrap();
        assert_eq!(h.version, 2);
        assert_eq!(&base_ok.as_bytes()[h.pack_offset..], b"PACK");
        assert_eq!(
            check_base_header(&h).unwrap(),
            ("refs/cosmea/base/core-7".to_string(), o.to_string())
        );
        let v3 = format!("# v3 git bundle\n@object-format=sha1\n{o} refs/cosmea/base/x\n\n");
        assert!(check_base_header(&parse_header(v3.as_bytes()).unwrap()).is_ok());
        for (text, want) in [
            ("hello\n".to_string(), BundleRefusal::NotBundle),
            ("".to_string(), BundleRefusal::NotBundle),
            ("# v4 git bundle\n\n".to_string(), BundleRefusal::Version),
            (
                "# v3 git bundle\n@object-format=sha256\n\n".to_string(),
                BundleRefusal::ObjectFormat,
            ),
            (
                "# v3 git bundle\n@filter=blob:none\n\n".to_string(),
                BundleRefusal::Filter,
            ),
            (
                "# v3 git bundle\n@filter\n\n".to_string(),
                BundleRefusal::Filter,
            ),
            (
                "# v3 git bundle\n@other=1\n\n".to_string(),
                BundleRefusal::Capability,
            ),
            // A v2 file cannot carry capabilities, nor a v3 one after its refs.
            (
                format!("# v2 git bundle\n@object-format=sha1\n{o} refs/x\n\n"),
                BundleRefusal::BadHeader,
            ),
            (
                format!("# v3 git bundle\n{o} refs/x\n@filter=blob:none\n\n"),
                BundleRefusal::BadHeader,
            ),
            (
                format!("# v2 git bundle\n{} refs/x\n\n", &o[..39]),
                BundleRefusal::BadHeader,
            ),
            (
                format!("# v2 git bundle\n{} refs/x\n\n", o.to_uppercase()),
                BundleRefusal::BadHeader,
            ),
            (
                format!("# v2 git bundle\n{o}\n\n"),
                BundleRefusal::BadHeader,
            ),
            (
                format!("# v2 git bundle\n{o} refs/x\n"),
                BundleRefusal::HeaderTooLarge,
            ),
            (
                format!("# v2 git bundle\n{o} refs/{}\n\n", "x".repeat(LINE_MAX)),
                BundleRefusal::HeaderTooLarge,
            ),
            (
                format!(
                    "# v2 git bundle\n{}\n",
                    format!("{o} refs/x\n").repeat(HEADER_LINES_MAX + 1)
                ),
                BundleRefusal::HeaderTooLarge,
            ),
        ] {
            assert_eq!(parse_header(text.as_bytes()).unwrap_err(), want, "{text:?}");
        }
        // A hostile file with no end of header: only HEADER_MAX bytes are looked at.
        let endless = format!("# v2 git bundle\n{}", "y".repeat(10 * HEADER_MAX));
        assert_eq!(
            parse_header(endless.as_bytes()).unwrap_err(),
            BundleRefusal::HeaderTooLarge
        );
        let many = format!("# v2 git bundle\n{}", format!("{o} r\n").repeat(100_000));
        assert_eq!(
            parse_header(many.as_bytes()).unwrap_err(),
            BundleRefusal::HeaderTooLarge
        );
        // The kinds' rules.
        let p = |s: String| parse_header(s.as_bytes()).unwrap();
        assert_eq!(
            check_base_header(&p(format!(
                "# v2 git bundle\n-{o} c\n{o} refs/cosmea/base/x\n\n"
            ))),
            Err(BundleRefusal::Prerequisites)
        );
        assert_eq!(
            check_base_header(&p("# v2 git bundle\n\n".into())),
            Err(BundleRefusal::RefCount)
        );
        for name in [
            "HEAD",
            "refs/heads/main",
            "refs/cosmea/base/",
            "refs/cosmea/base/a/b",
            "refs/cosmea/base/-x",
            "refs/cosmea/base/a..b",
            "refs/cosmea/base/x.lock",
            "refs/cosmea/basex",
        ] {
            assert_eq!(
                check_base_header(&p(format!("# v2 git bundle\n{o} {name}\n\n"))),
                Err(BundleRefusal::RefName),
                "{name}"
            );
        }
        let b = "1111111111111111111111111111111111111111";
        let res = |pre: &str, refs: &str| p(format!("# v2 git bundle\n{pre}{refs}\n"));
        let good = format!("{o} refs/heads/agent/core-7-a1b2c3d4\n");
        assert!(check_result_header(&res(&format!("-{b}\n"), &good), b, TEAM, SEQ).is_ok());
        for (pre, refs, want) in [
            (String::new(), good.clone(), BundleRefusal::Prerequisites),
            (
                format!("-{o}\n"),
                good.clone(),
                BundleRefusal::Prerequisites,
            ),
            (
                format!("-{b}\n-{o}\n"),
                good.clone(),
                BundleRefusal::Prerequisites,
            ),
            (
                format!("-{b}\n"),
                format!("{good}{o} refs/heads/agent/core-7-ffff\n"),
                BundleRefusal::RefCount,
            ),
            (
                format!("-{b}\n"),
                format!("{o} refs/heads/agent/core-8-a1b2c3d4\n"),
                BundleRefusal::RefName,
            ),
            (
                format!("-{b}\n"),
                format!("{o} refs/heads/agent/other-7-a1b2\n"),
                BundleRefusal::RefName,
            ),
            (
                format!("-{b}\n"),
                format!("{o} refs/tags/agent/core-7-a1b2\n"),
                BundleRefusal::RefName,
            ),
            (
                format!("-{b}\n"),
                format!("{o} refs/heads/agent/core-7-A1B2\n"),
                BundleRefusal::RefName,
            ),
            (
                format!("-{b}\n"),
                format!("{o} refs/heads/agent/core-7-a1b\n"),
                BundleRefusal::RefName,
            ),
        ] {
            assert_eq!(
                check_result_header(&res(&pre, &refs), b, TEAM, SEQ),
                Err(want),
                "{pre}{refs}"
            );
        }
        assert!(!result_ref_ok("refs/heads/agent/Core-7-abcd", "Core", 7));
        assert!(!result_ref_ok("refs/heads/agent/core-0-abcd", "core", 0));
        // `.git` in every spelling a checkout would use, and only those.
        for n in [
            ".git",
            ".GIT",
            ".Git",
            ".git.",
            ".git ",
            ".git. .",
            "GIT~1",
            ".g\u{200c}it",
            "\u{feff}.git",
        ] {
            assert!(is_dot_git(n), "{n:?}");
        }
        for n in [
            "git",
            ".gitignore",
            ".git2",
            "x.git",
            ".github",
            ".gitattributes",
        ] {
            assert!(!is_dot_git(n), "{n:?}");
        }
        assert!(asks_for_filter("* filter=lfs\n"));
        assert!(asks_for_filter("*.bin text FILTER=x\n"));
        assert!(asks_for_filter("[attr]m filter=y\n"));
        assert!(!asks_for_filter(
            "# * filter=lfs\n*.rs text eol=lf\n* -filter\n* !filter\n"
        ));
        // Board texts are fixed.
        assert_eq!(
            BundleRefusal::Import("secret stderr".into()).to_string(),
            "bundle could not be imported"
        );
        assert_eq!(
            BundleRefusal::Secret("k.md".into(), "x").reason(),
            "result holds secret-looking content"
        );
    }

    #[test]
    fn an_honest_base_imports_and_its_result_passes_the_check() {
        let d = scratch();
        let (src, base) = source(&d, &[("a.md", "one\n"), ("dir/b.rs", "fn main() {}\n")]);
        let b = bundle(&src, &d.join("base.bundle"), &["refs/cosmea/base/core-7"]);
        let (repo, wt) = task(&d, &b);
        assert_eq!(g(&repo, &["rev-parse", BASE_REF]), base);
        // The task repository's configuration is the runner's, nothing from the bundle.
        assert_eq!(g(&repo, &["config", "gc.auto"]), "0");
        assert_eq!(g(&wt, &["cat-file", "-p", "HEAD:a.md"]), "one");
        commit(&wt, "a.md", Some("two\n"), "change");
        let tip = commit(&wt, "c.md", Some("three\n"), "add");
        assert_eq!(
            make_result(&repo, &base, &base, TEAM, SEQ, "a1b2", &d.join("e.bundle")),
            Err(BundleRefusal::Empty)
        );
        let out = make_result(
            &repo,
            &base,
            &tip,
            TEAM,
            SEQ,
            "a1b2c3d4",
            &d.join("r.bundle"),
        )
        .unwrap();
        let h = read_header(&out).unwrap();
        assert_eq!(h.prerequisites, vec![base.clone()]);
        assert_eq!(
            h.refs,
            vec![(tip.clone(), "refs/heads/agent/core-7-a1b2c3d4".to_string())]
        );
        // The issuer's side, in its own repository holding the base.
        let ok = check_result(&src, &out, &base, TEAM, SEQ, MAX).unwrap();
        assert_eq!(ok.tip, tip);
        assert_eq!(ok.commits, 2);
        // A random name of our own, not the bundle's.
        assert!(ok.quarantine_ref.starts_with(QUARANTINE_PREFIX));
        assert!(!ok.quarantine_ref.contains("agent"));
        assert_eq!(g(&src, &["rev-parse", &ok.quarantine_ref]), tip);
        // Checked for another task: refused before anything is fetched.
        assert_eq!(
            check_result(&src, &out, &base, TEAM, 8, MAX),
            Err(BundleRefusal::RefName)
        );
        // An issuer without the base.
        let other = d.join("other");
        g(&d, &["init", "-q", "--bare", other.to_str().unwrap()]);
        assert_eq!(
            check_result(&other, &out, &base, TEAM, SEQ, MAX),
            Err(BundleRefusal::BaseMissing)
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn hostile_base_bundles_are_refused_by_their_header_or_import() {
        let d = scratch();
        let (src, base) = source(&d, &[("a.md", "one\n")]);
        g(&src, &["tag", "-a", "-m", "t", "v1"]);
        let r = |name: &str, args: &[&str]| import(&d, &bundle(&src, &d.join(name), args));
        let base_ref = "refs/cosmea/base/core-7";
        assert_eq!(
            r("extra.bundle", &[base_ref, "refs/heads/main"]),
            Err(BundleRefusal::RefCount)
        );
        assert_eq!(
            r("tag.bundle", &[base_ref, "refs/tags/v1"]),
            Err(BundleRefusal::RefCount)
        );
        assert_eq!(
            r("head.bundle", &[base_ref, "HEAD"]),
            Err(BundleRefusal::RefCount)
        );
        assert_eq!(r("onlyhead.bundle", &["HEAD"]), Err(BundleRefusal::RefName));
        // The one base ref naming an annotated tag, not a commit.
        let tag = g(&src, &["rev-parse", "v1"]);
        g(&src, &["update-ref", "refs/cosmea/base/tagged", &tag]);
        assert_eq!(
            r("tagref.bundle", &["refs/cosmea/base/tagged"]),
            Err(BundleRefusal::NotCommit)
        );
        // A prerequisite: the base is not whole.
        std::fs::write(src.join("b.md"), "two\n").unwrap();
        g(&src, &["add", "-A"]);
        g(&src, &["commit", "-q", "-m", "second"]);
        g(&src, &["update-ref", "refs/cosmea/base/next", "HEAD"]);
        assert_eq!(
            r(
                "prereq.bundle",
                &["refs/cosmea/base/next", &format!("^{base}")]
            ),
            Err(BundleRefusal::Prerequisites)
        );
        // A partial bundle (v3 `@filter`).
        assert_eq!(
            r("filter.bundle", &["--filter=blob:none", base_ref]),
            Err(BundleRefusal::Filter)
        );
        // Another object format.
        let s = d.join("s256");
        g(
            &d,
            &[
                "init",
                "-q",
                "--object-format=sha256",
                "-b",
                "main",
                s.to_str().unwrap(),
            ],
        );
        std::fs::write(s.join("a"), "a\n").unwrap();
        g(&s, &["add", "-A"]);
        g(&s, &["commit", "-q", "-m", "x"]);
        g(&s, &["update-ref", base_ref, "HEAD"]);
        assert_eq!(
            import(&d, &bundle(&s, &d.join("s.bundle"), &[base_ref])),
            Err(BundleRefusal::ObjectFormat)
        );
        // A pack cut off, and no pack at all.
        let whole = std::fs::read(bundle(&src, &d.join("whole.bundle"), &[base_ref])).unwrap();
        let off = parse_header(&whole).unwrap().pack_offset;
        std::fs::write(d.join("cut.bundle"), &whole[..off + 40]).unwrap();
        assert!(matches!(
            import(&d, &d.join("cut.bundle")),
            Err(BundleRefusal::Import(_))
        ));
        std::fs::write(d.join("nopack.bundle"), &whole[..off]).unwrap();
        assert_eq!(
            import(&d, &d.join("nopack.bundle")),
            Err(BundleRefusal::NoPack)
        );
        // A link to a bundle is not followed; a directory is not a bundle.
        std::os::unix::fs::symlink(d.join("whole.bundle"), d.join("link.bundle")).unwrap();
        assert_eq!(
            import(&d, &d.join("link.bundle")),
            Err(BundleRefusal::NotBundle)
        );
        assert_eq!(import(&d, &src), Err(BundleRefusal::NotBundle));
        // The whole one imports.
        assert_eq!(import(&d, &d.join("whole.bundle")).unwrap().commit, base);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn hostile_base_trees_are_refused_after_import() {
        let d = scratch();
        let any_commit = "0123456789abcdef0123456789abcdef01234567";
        for name in [".git", ".GIT", "GIT~1"] {
            let b = tree_base(
                &d,
                &format!("dot{}", name.replace('~', "")),
                &[
                    ("100644", "ok.md", "fine\n"),
                    ("100644", name, "[core]\n\tfsmonitor = touch /tmp/x\n"),
                ],
            );
            let e = import(&d, &b).unwrap_err();
            assert!(
                matches!(e, BundleRefusal::Fsck(_) | BundleRefusal::DotGit(_)),
                "{name}: {e:?}"
            );
        }
        // `.git` as a directory deeper down.
        let b = tree_base(&d, "deep", &[("040000", ".Git", "")]);
        let e = import(&d, &b).unwrap_err();
        assert!(
            matches!(e, BundleRefusal::Fsck(_) | BundleRefusal::DotGit(_)),
            "{e:?}"
        );
        let b = tree_base(
            &d,
            "gitlink",
            &[("100644", "ok.md", "x\n"), ("160000", "sub", any_commit)],
        );
        assert!(matches!(
            import(&d, &b),
            Err(BundleRefusal::Tree(TreeRefusal::Gitlink(_)))
        ));
        let b = tree_base(&d, "link", &[("120000", "up", "../../etc/passwd")]);
        assert!(matches!(
            import(&d, &b),
            Err(BundleRefusal::Tree(TreeRefusal::OutsideLink(_)))
        ));
        let b = tree_base(&d, "abs", &[("120000", "abs", "/etc/passwd")]);
        assert!(matches!(
            import(&d, &b),
            Err(BundleRefusal::Tree(TreeRefusal::OutsideLink(_)))
        ));
        // Stage M4k C-W4 review item 5: paths that differ only by case pass fsck, but a
        // case-insensitive checkout (macOS) shows a phantom change: refused by the tree check.
        let b = tree_base(
            &d,
            "case",
            &[("100644", "A", "one\n"), ("100644", "a", "two\n")],
        );
        let e = import(&d, &b).unwrap_err();
        assert!(
            matches!(e, BundleRefusal::Tree(TreeRefusal::Colliding(_))),
            "{e:?}"
        );
        assert_eq!(e.reason(), "tree paths collide when case is folded");
        // A filter whether or not this computer defines the driver.
        let b = tree_base(
            &d,
            "filter",
            &[
                ("100644", ".gitattributes", "*.md filter=evil\n"),
                ("100644", "a.md", "x\n"),
            ],
        );
        assert!(matches!(
            import(&d, &b),
            Err(BundleRefusal::AttributeFilter(_))
        ));
        let b = tree_base(&d, "ident", &[("100644", ".gitattributes", "* ident\n")]);
        assert!(matches!(
            import(&d, &b),
            Err(BundleRefusal::Tree(TreeRefusal::Attributes(_)))
        ));
        let big = "x".repeat(MAX as usize + 1);
        let b = tree_base(&d, "big", &[("100644", "big.bin", &big)]);
        assert!(matches!(
            import(&d, &b),
            Err(BundleRefusal::Tree(TreeRefusal::TooLarge(_)))
        ));
        assert_eq!(
            import(&d, &b).unwrap_err().reason(),
            "tree too large to check out"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn hostile_result_bundles_are_refused_and_leave_no_quarantine_ref() {
        let d = scratch();
        let (src, base) = source(&d, &[("a.md", "one\n")]);
        let b = bundle(&src, &d.join("base.bundle"), &["refs/cosmea/base/core-7"]);
        let (repo, wt) = task(&d, &b);
        let check = |f: &Path| {
            let r = check_result(&src, f, &base, TEAM, SEQ, MAX);
            assert!(!quarantined(&src), "{r:?}");
            r
        };
        let name = "refs/heads/agent/core-7-a1b2c3d4";
        // Two refs.
        let t1 = commit(&wt, "x.md", Some("x\n"), "x");
        g(&repo, &["update-ref", name, &t1]);
        g(&repo, &["update-ref", "refs/heads/other", &t1]);
        let two = bundle(
            &repo,
            &d.join("two.bundle"),
            &[name, "refs/heads/other", &format!("^{base}")],
        );
        assert_eq!(check(&two), Err(BundleRefusal::RefCount));
        // An unrelated root, with a header claiming the base as its prerequisite.
        g(&wt, &["checkout", "-q", "--orphan", "lone"]);
        let root = commit(&wt, "r.md", Some("r\n"), "root");
        g(&repo, &["update-ref", name, &root]);
        let lone = std::fs::read(bundle(&repo, &d.join("lone0.bundle"), &[name])).unwrap();
        let nl = lone.iter().position(|b| *b == b'\n').unwrap() + 1;
        let mut forged = lone[..nl].to_vec();
        forged.extend_from_slice(format!("-{base} base\n").as_bytes());
        forged.extend_from_slice(&lone[nl..]);
        std::fs::write(d.join("lone.bundle"), forged).unwrap();
        assert_eq!(
            check(&d.join("lone.bundle")),
            Err(BundleRefusal::NotDescendant)
        );
        // A merge of two lines from the base.
        g(&wt, &["checkout", "-q", "--detach", &base]);
        let side = commit(&wt, "s.md", Some("s\n"), "side");
        g(&wt, &["checkout", "-q", "--detach", &base]);
        commit(&wt, "m.md", Some("m\n"), "main line");
        g(&wt, &["merge", "-q", "--no-ff", "-m", "merge", &side]);
        let merge = g(&wt, &["rev-parse", "HEAD"]);
        let m = make_result(
            &repo,
            &base,
            &merge,
            TEAM,
            SEQ,
            "beef",
            &d.join("merge.bundle"),
        )
        .unwrap();
        assert_eq!(check(&m), Err(BundleRefusal::Merge));
        // A secret only in a middle commit: the tip's tree is clean.
        g(&wt, &["checkout", "-q", "--detach", &base]);
        let key = concat!("-----BEGIN OPENSSH ", "PRIVATE KEY-----\nAAAA\n");
        commit(&wt, "k.md", Some(key), "with");
        commit(&wt, "k.md", None, "without");
        let tip = commit(&wt, "ok.md", Some("fine\n"), "clean");
        let s = make_result(
            &repo,
            &base,
            &tip,
            TEAM,
            SEQ,
            "cafe",
            &d.join("secret.bundle"),
        )
        .unwrap();
        let e = check(&s).unwrap_err();
        assert!(
            matches!(e, BundleRefusal::Secret(ref f, _) if f == "k.md"),
            "{e:?}"
        );
        assert!(!e.to_string().contains("PRIVATE"));
        // A gitlink in the result's tip.
        g(&wt, &["checkout", "-q", "--detach", &base]);
        let blob = gi(&wt, &["hash-object", "-w", "--stdin"], Some("x\n"));
        let tree = gi(
            &wt,
            &["mktree", "--missing"],
            Some(&format!(
                "100644 blob {blob}\ta.md\n160000 commit {base}\tsub\n"
            )),
        );
        let gl = g(&wt, &["commit-tree", "-p", &base, "-m", "gitlink", &tree]);
        let s = make_result(
            &repo,
            &base,
            &gl,
            TEAM,
            SEQ,
            "f00d",
            &d.join("gitlink.bundle"),
        )
        .unwrap();
        assert!(matches!(
            check(&s),
            Err(BundleRefusal::Tree(TreeRefusal::Gitlink(_)))
        ));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn downloads_are_checked_while_they_stream() {
        let d = scratch();
        let data = b"bundle bytes".repeat(10_000);
        let sum = hex(&Sha256::digest(&data));
        let n = data.len() as u64;
        let p = |x: &str| d.join(x);
        assert_eq!(
            download_to(&data[..], &p("ok"), n, &sum, HARD).unwrap(),
            p("ok")
        );
        assert_eq!(std::fs::read(p("ok")).unwrap(), data);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(p("ok")).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(file_digest(&p("ok"), n).unwrap(), (sum.clone(), n));
        assert_eq!(file_digest(&p("ok"), n - 1), Err(BundleRefusal::Oversize));
        // An existing file is never overwritten.
        assert!(matches!(
            download_to(&data[..], &p("ok"), n, &sum, HARD),
            Err(BundleRefusal::Io(_))
        ));
        let other = hex(&Sha256::digest(b"other"));
        assert_eq!(
            download_to(&data[..], &p("bad"), n, &other, HARD),
            Err(BundleRefusal::HashMismatch)
        );
        assert!(!p("bad").exists());
        assert_eq!(
            download_to(&data[..], &p("short"), n + 1, &sum, HARD),
            Err(BundleRefusal::LengthMismatch)
        );
        assert!(!p("short").exists());
        assert_eq!(
            download_to(&data[..], &p("bad"), 10, &sum, HARD),
            Err(BundleRefusal::Oversize)
        );
        assert!(!p("bad").exists());
        assert_eq!(
            download_to(&data[..], &p("x"), n, &sum.to_uppercase(), HARD),
            Err(BundleRefusal::DigestFormat)
        );
        // Larger than declared: refused at the chunk that passes it, never read whole.
        struct Endless(u64);
        impl Read for Endless {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                self.0 += b.len() as u64;
                b.fill(b'z');
                Ok(b.len())
            }
        }
        let mut src = Endless(0);
        assert_eq!(
            download_to(&mut src, &p("big"), 100_000, &sum, HARD),
            Err(BundleRefusal::Oversize)
        );
        assert!(src.0 <= 100_000 + 64 * 1024);
        assert!(!p("big").exists());
        // A sink dropped half way leaves nothing.
        let mut s = DownloadSink::create(&p("half"), n, &sum, HARD).unwrap();
        s.write_chunk(&data[..10]).unwrap();
        drop(s);
        assert!(!p("half").exists());
        // The upload side: what passed through is what was hashed.
        let mut r = HashingReader::new(&data[..]);
        std::io::copy(&mut r, &mut std::io::sink()).unwrap();
        assert_eq!(r.finish(), (sum, n));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// (mode, path, content) of a tree entry made by [`on_top`].
    type Entry<'a> = (&'a str, &'a str, &'a str);

    /// A commit on `parent` in `repo` whose tree is `base`'s tree plus `extra` (mktree lines;
    /// `{blob:x}` becomes a blob of `x`, `{tree:name:x}` a subtree holding file `name` = `x`).
    fn on_top(repo: &Path, base: &str, parent: &str, extra: &[(&str, &str, &str)]) -> String {
        let mut lines = g(repo, &["ls-tree", base]);
        lines.push('\n');
        for (mode, path, what) in extra {
            let (kind, oid) = match *mode {
                "160000" => ("commit", what.to_string()),
                "040000" => {
                    let (n, t) = what.split_once(':').unwrap();
                    let b = gi(repo, &["hash-object", "-w", "--stdin"], Some(t));
                    (
                        "tree",
                        gi(repo, &["mktree"], Some(&format!("100644 blob {b}\t{n}\n"))),
                    )
                }
                _ => (
                    "blob",
                    gi(repo, &["hash-object", "-w", "--stdin"], Some(what)),
                ),
            };
            lines.push_str(&format!("{mode} {kind} {oid}\t{path}\n"));
        }
        let tree = gi(repo, &["mktree", "--missing"], Some(&lines));
        g(repo, &["commit-tree", "-p", parent, "-m", "step", &tree])
    }

    #[test]
    fn hostile_paths_in_any_result_commit_are_refused_not_only_at_the_tip() {
        let d = scratch();
        let (src, base) = source(&d, &[("a.md", "one\n")]);
        let b = bundle(&src, &d.join("base.bundle"), &["refs/cosmea/base/core-7"]);
        let (repo, _wt) = task(&d, &b);
        let base_tree = format!("{base}^{{tree}}");
        let cases: Vec<(&str, Vec<Entry>)> = vec![
            (
                "dotgit",
                vec![("040000", ".GIT", "config:[core]\n\tfsmonitor = x\n")],
            ),
            ("gitlink", vec![("160000", "sub", base.as_str())]),
            (
                "gitmodules",
                vec![(
                    "100644",
                    ".gitmodules",
                    "[submodule \"s\"]\n\tpath = s\n\turl = ./s\n",
                )],
            ),
            ("uplink", vec![("120000", "up", "../../etc")]),
            ("abslink", vec![("120000", "abs", "/etc")]),
            (
                "filter",
                vec![("100644", ".gitattributes", "*.md filter=evil\n")],
            ),
            ("ident", vec![("100644", ".gitattributes", "* ident\n")]),
        ];
        for (i, (name, extra)) in cases.iter().enumerate() {
            // The hostile entry in a middle commit, removed again: the tip's tree is clean.
            let mid = on_top(&repo, &base, &base, extra);
            let tip = g(
                &repo,
                &["commit-tree", "-p", &mid, "-m", "clean", &base_tree],
            );
            let hex = format!("{:04x}", 0xa000 + i);
            let f = make_result(
                &repo,
                &base,
                &tip,
                TEAM,
                SEQ,
                &hex,
                &d.join(format!("{name}.bundle")),
            )
            .unwrap();
            let e = check_result(&src, &f, &base, TEAM, SEQ, MAX).unwrap_err();
            assert!(!quarantined(&src), "{name}: {e:?}");
            let ok = match *name {
                // git's own fetch checks may refuse it first (they did with git 2.50).
                "dotgit" => matches!(e, BundleRefusal::DotGit(_) | BundleRefusal::Fsck(_)),
                "gitlink" => matches!(e, BundleRefusal::Tree(TreeRefusal::Gitlink(_))),
                "gitmodules" => matches!(e, BundleRefusal::Gitmodules(_)),
                "uplink" | "abslink" => {
                    matches!(e, BundleRefusal::Tree(TreeRefusal::OutsideLink(_)))
                }
                "filter" => matches!(e, BundleRefusal::AttributeFilter(_)),
                _ => matches!(e, BundleRefusal::Tree(TreeRefusal::Attributes(_))),
            };
            assert!(ok, "{name}: {e:?}");
            // The per-commit pass on its own (no fetch, so no fsck in front of it): every case
            // is refused by the pass itself, `.git` by `is_dot_git`.
            g(
                &src,
                &[
                    "fetch",
                    "-q",
                    repo.to_str().unwrap(),
                    &format!("+{tip}:refs/t/{name}"),
                ],
            );
            let rows = vec![(mid.clone(), base.clone()), (tip.clone(), mid.clone())];
            let dl = Instant::now() + Duration::from_secs(60);
            let e = check_every_commit(&src, &rows, dl).unwrap_err();
            let ok = match *name {
                "dotgit" => matches!(e, BundleRefusal::DotGit(ref p) if p == ".GIT/config"),
                "gitlink" => matches!(e, BundleRefusal::Tree(TreeRefusal::Gitlink(_))),
                "gitmodules" => matches!(e, BundleRefusal::Gitmodules(_)),
                "uplink" | "abslink" => {
                    matches!(e, BundleRefusal::Tree(TreeRefusal::OutsideLink(_)))
                }
                "filter" => matches!(e, BundleRefusal::AttributeFilter(_)),
                _ => matches!(e, BundleRefusal::Tree(TreeRefusal::Attributes(_))),
            };
            assert!(ok, "pass {name}: {e:?}");
        }
        // `.git` at the tip of a result.
        let tip = on_top(&repo, &base, &base, &[("100644", ".git", "x\n")]);
        let f = make_result(
            &repo,
            &base,
            &tip,
            TEAM,
            SEQ,
            "dddd",
            &d.join("tipgit.bundle"),
        )
        .unwrap();
        let e = check_result(&src, &f, &base, TEAM, SEQ, MAX).unwrap_err();
        assert!(
            matches!(e, BundleRefusal::DotGit(_) | BundleRefusal::Fsck(_)),
            "{e:?}"
        );
        assert!(!quarantined(&src));
        // A clean middle and tip pass the pass.
        let ok_mid = on_top(
            &repo,
            &base,
            &base,
            &[
                ("120000", "down", "a.md"),
                ("100644", ".gitattributes", "*.md text eol=lf\n"),
            ],
        );
        g(
            &src,
            &[
                "fetch",
                "-q",
                repo.to_str().unwrap(),
                &format!("+{ok_mid}:refs/t/ok"),
            ],
        );
        assert!(check_every_commit(
            &src,
            &[(ok_mid, base.clone())],
            Instant::now() + Duration::from_secs(60)
        )
        .is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_refusal_by_timeout_still_removes_the_quarantine_ref() {
        let d = scratch();
        let (src, base) = source(&d, &[("a.md", "one\n")]);
        let b = bundle(&src, &d.join("base.bundle"), &["refs/cosmea/base/core-7"]);
        let (repo, wt) = task(&d, &b);
        let tip = commit(&wt, "x.md", Some("x\n"), "x");
        let f = make_result(&repo, &base, &tip, TEAM, SEQ, "abcd", &d.join("r.bundle")).unwrap();
        // The fetch gets its time; the checks' deadline has already passed.
        let fetch = Instant::now() + Duration::from_secs(60);
        let r = check_result_until(&src, &f, &base, TEAM, SEQ, MAX, fetch, Instant::now());
        assert!(matches!(r, Err(BundleRefusal::Git(_))), "{r:?}");
        assert!(!quarantined(&src));
        // Then it passes with time.
        assert_eq!(
            check_result(&src, &f, &base, TEAM, SEQ, MAX).unwrap().tip,
            tip
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bundles_outside_a_private_folder_and_old_git_are_refused() {
        let d = scratch();
        let (src, base) = source(&d, &[("a.md", "one\n")]);
        let open = d.join("open");
        std::fs::create_dir(&open).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        let b = bundle(
            &src,
            &open.join("base.bundle"),
            &["refs/cosmea/base/core-7"],
        );
        assert_eq!(import(&d, &b), Err(BundleRefusal::NotPrivate));
        assert_eq!(private_bundle_dir(&open), Err(BundleRefusal::NotPrivate));
        // Made private when missing.
        let made = d.join("made/deeper");
        private_bundle_dir(&made).unwrap();
        assert_eq!(
            std::fs::metadata(&made).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let ok = bundle(&src, &d.join("ok.bundle"), &["refs/cosmea/base/core-7"]);
        let (repo, wt) = task(&d, &ok);
        // The task repository's object format is sha1 and it has no hooks folder copied in.
        assert_eq!(g(&repo, &["rev-parse", "--show-object-format"]), "sha1");
        assert!(!repo.join("hooks").exists());
        let tip = commit(&wt, "x.md", Some("x\n"), "x");
        assert_eq!(
            make_result(
                &repo,
                &base,
                &tip,
                TEAM,
                SEQ,
                "abcd",
                &open.join("r.bundle")
            ),
            Err(BundleRefusal::NotPrivate)
        );
        assert!(!result_git_ok(None));
        assert!(!result_git_ok(Some((2, 40))));
        assert!(!result_git_ok(Some((2, 45))));
        assert!(result_git_ok(Some((2, 46))));
        assert!(result_git_ok(Some((3, 0))));
        assert_eq!(
            BundleRefusal::GitTooOld.reason(),
            "git too old to check a result (2.46 needed)"
        );
        // The download's own upper limit, before anything is written.
        let sum = "0".repeat(64);
        assert!(matches!(
            DownloadSink::create(&d.join("h"), 11, &sum, 10),
            Err(BundleRefusal::Oversize)
        ));
        assert!(!d.join("h").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Stage M4l C-W5: a base made by `make_base` passes `import_base`'s rules (round trip),
    /// and a tree the executor would refuse is refused before any bundle is written.
    #[test]
    fn make_base_round_trips_through_import_base_and_refuses_what_import_would() {
        let d = scratch();
        let (src, c) = source(&d, &[("README.md", "hi\n"), ("src/a.rs", "fn a() {}\n")]);
        let bdir = d.join("bundles");
        private_bundle_dir(&bdir).unwrap();
        let out = make_base(&src, &c, "core-7", &bdir.join("b.bundle"), MAX).unwrap();
        let h = read_header(&out).unwrap();
        assert!(h.prerequisites.is_empty());
        assert_eq!(
            check_base_header(&h).unwrap(),
            ("refs/cosmea/base/core-7".to_string(), c.clone())
        );
        let got = import(&d, &out).unwrap();
        assert_eq!(got.commit, c);
        // An existing file, a bad name, a missing commit.
        assert!(matches!(
            make_base(&src, &c, "core-7", &out, MAX),
            Err(BundleRefusal::Io(_))
        ));
        assert_eq!(
            make_base(&src, &c, "../x", &bdir.join("n.bundle"), MAX),
            Err(BundleRefusal::RefName)
        );
        assert_eq!(
            make_base(
                &src,
                "0123456789abcdef0123456789abcdef01234567",
                "core-7",
                &bdir.join("m.bundle"),
                MAX
            ),
            Err(BundleRefusal::NotCommit)
        );
        // A folder others can read is refused.
        let open = d.join("open");
        std::fs::create_dir_all(&open).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            make_base(&src, &c, "core-7", &open.join("b.bundle"), MAX),
            Err(BundleRefusal::NotPrivate)
        );
        // Trees the executor refuses are not exported: a gitlink, a link leaving the tree, a
        // filter attribute; nothing is written.
        for (name, entries) in [
            (
                "gitlink",
                vec![("160000", "sub", "0123456789abcdef0123456789abcdef01234567")],
            ),
            ("link", vec![("120000", "l", "../../etc/passwd")]),
            ("filter", vec![("100644", ".gitattributes", "* filter=x\n")]),
        ] {
            let b = tree_base(&d, name, &entries);
            let repo = d.join(format!("t-{name}"));
            let h = read_header(&b).unwrap();
            let commit = h.refs[0].0.clone();
            let o = bdir.join(format!("{name}.bundle"));
            let r = make_base(&repo, &commit, "core-7", &o, MAX);
            assert!(
                matches!(
                    r,
                    Err(BundleRefusal::Tree(_)) | Err(BundleRefusal::AttributeFilter(_))
                ),
                "{name}: {r:?}"
            );
            assert!(!o.exists(), "{name}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
