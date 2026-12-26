//! Outside scanners read returned work on the issuer's computer before
//! it lands.
//!
//! [`run_scans`] runs, on a throwaway copy of a returned checkpoint (`tree`, never changed
//! here), each scanner the user installed: gitleaks (secrets), the project's own rules
//! ([`RULES`], `client/rules/cosmea-scan.yml`) in the Semgrep or Opengrep engine, OSV-Scanner
//! (known-vulnerable dependencies; only when a dependency manifest or lock file changed, and
//! only offline) and GuardDog (malicious-package patterns; only when dependencies changed,
//! local scan only). Nothing is bundled or downloaded: a tool is found at its `[scanners]` path
//! or by its usual name in PATH (absolute PATH entries only), and a missing one is listed in
//! [`ScanReport::not_run`], not an error. A cosmea check of its own always runs: a changed
//! scanner settings or ignore file ([`CONTROL_FILES`]) is a finding, since it could tell a
//! scanner to look away.
//!
//! Each tool runs as its own process group with a time limit (`[scanners] run_secs`, and never
//! past the caller's deadline), stdin closed, its working folder a fresh scratch folder, and an
//! environment holding nothing of the runner's: PATH, HOME and TMPDIR inside the scratch folder,
//! the proxy variables pointed at a closed local port (`127.0.0.1:9`, so a tool that tries the
//! network fails at once instead of reaching anything), and the tool's own off switches
//! (metrics, version checks). Offline flags are passed where the tool has them; OSV-Scanner
//! runs only with a local database (`[scanners] osv_db`), otherwise it is listed as not run
//! ([`NEEDS_NETWORK`]). The runner itself makes no network call here. The proxy trick is best
//! effort: a tool that ignores proxy variables could still reach the network (no firewall is
//! set up).
//!
//! Reports go to files in the scratch folder (GuardDog's to stdout), read up to
//! [`REPORT_MAX_BYTES`]. From a report only a rule id, a path and a line are kept, never the
//! matched text: rule ids are limited to a small character set, paths are relative to `tree`,
//! and both are cleaned ([`super::review::clean_finding`]), masked
//! ([`super::profile::mask_secrets`], per path part) and capped; at most [`MAX_FINDINGS`]
//! findings are kept (the rest counted).
//!
//! The tools read the whole copy (the base and the result), but only a finding in a changed
//! path counts (OSV-Scanner's: in a changed dependency file), matched on the path as the tool
//! reported it, before cleaning: the base's own content never holds a result. A second cosmea
//! check needs no tool: a changed file with a comment that tells a scanner to skip a line
//! (`gitleaks:allow`, `nosemgrep`, `osv-scanner: ignore`) is a finding ([`SILENCER_RULE`]).
//!
//! Holding ([`ScanReport::held`]): any finding of any tool holds the work for a person
//! (gitleaks and the project rules; OSV-Scanner and GuardDog too, since a
//! known-vulnerable or suspicious dependency added by another account is for a person to
//! accept). A present tool that crashes, writes no readable report, reports errors of its own,
//! says by its exit code that it found something its report does not show, writes too much or
//! runs past its limit also holds the work: hostile input can be made to crash or stall a
//! scanner to skip it. So does a changed file cosmea's own check cannot read, or one whose name
//! is not UTF-8 (it cannot be looked up). A missing tool, a tool the change does not need (no
//! dependency change), OSV-Scanner without a local database, and `scans = false` do not hold.
//!
//! Blocking: call it with `spawn_blocking`.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::marks::{self, Change, Kind};
use super::profile::mask_secrets;
use super::review::clean_finding;
use super::settings::ScannerSettings;

/// The project's own rule file (Semgrep syntax), written into the scratch folder at run time.
pub const RULES: &str = include_str!("../../rules/cosmea-scan.yml");

/// The rule ids of [`RULES`]; a reported id is kept only if its last dotted part is one of
/// these (otherwise it is reported as `unknown`).
pub const RULE_IDS: [&str; 5] = [
    "cosmea-network-send",
    "cosmea-env-dump",
    "cosmea-string-exec",
    "cosmea-encoded-blob",
    "cosmea-scanner-silencer",
];

/// File names (last path part, compared without case) that change what a scanner reports.
pub const CONTROL_FILES: [&str; 5] = [
    ".gitleaks.toml",
    ".gitleaksignore",
    ".semgrepignore",
    "osv-scanner.toml",
    ".osv-scanner.toml",
];

/// The rule id of a changed [`CONTROL_FILES`] entry.
pub const CONTROL_RULE: &str = "scanner-settings-changed";

/// The most bytes of one report (file or stdout) read; more is [`TOO_MUCH`].
pub const REPORT_MAX_BYTES: usize = 8 * 1024 * 1024;
/// The most findings kept; the rest are counted in [`ScanReport::more`].
pub const MAX_FINDINGS: usize = 100;
/// The most characters of a kept path.
pub const MAX_PATH_CHARS: usize = 200;
/// The most characters of a kept rule id.
pub const MAX_RULE_CHARS: usize = 100;
/// A tool is not started with less time than this left before the deadline ([`NO_TIME`]).
pub const MIN_TIME: Duration = Duration::from_millis(200);
/// Where the proxy variables of a tool point: a closed local port.
pub const NO_NETWORK_PROXY: &str = "http://127.0.0.1:9";

/// Not run, not held: the tool is not installed here.
pub const NOT_INSTALLED: &str = "not installed on this computer";
/// Not run, not held: `scans = false` for this remote.
pub const TURNED_OFF: &str = "scans are off for this remote (scans = false)";
/// Not run, not held: OSV-Scanner and GuardDog when no dependency file changed.
pub const NO_DEPENDENCY_CHANGE: &str = "no dependency manifest or lock file changed";
/// Not run, not held: GuardDog when no changed dependency file is of a kind it reads.
pub const NO_KNOWN_ECOSYSTEM: &str = "no changed dependency file is of a kind it reads";
/// Not run, not held: OSV-Scanner without a local database.
pub const NEEDS_NETWORK: &str =
    "needs the network: no offline vulnerability database is set ([scanners] osv_db)";
/// Not run, held: the deadline came before the tool could start.
pub const NO_TIME: &str = "no time was left before the deadline";
/// Not run, held: the tool ran past its time limit and was stopped.
pub const TIME_LIMIT: &str = "ran past its time limit and was stopped";
/// Not run, held: the tool could not start, crashed, or wrote no readable report (none at all, or
/// one without the findings its exit code tells of); for cosmea's own check, a changed file could
/// not be read.
pub const FAILED: &str = "failed: it could not start, crashed, or wrote no readable report";
/// Not run, held: the tool wrote more than [`REPORT_MAX_BYTES`].
pub const TOO_MUCH: &str = "wrote more output than allowed";
/// Not run, held: the scratch folder could not be prepared.
pub const LOCAL_FAILED: &str = "its scratch folder could not be prepared on this computer";
/// Not run reason (holds): the rules engine or GuardDog reported errors, or the rules engine did
/// not read a changed text file.
pub const INCOMPLETE: &str = "reported errors or did not read every changed file";
/// Not run reason (holds): OSV-Scanner found no packages though a changed file is of a kind it
/// reads.
pub const NOTHING_READ: &str = "found no packages though a changed file is of a kind it reads";
/// cosmea's own rule: a changed file holds a comment that tells a scanner to skip a line.
pub const SILENCER_RULE: &str = "scanner-silencer";
/// The exit code gitleaks is asked to end with when it found something (`--exit-code`). Not 1,
/// its default: it ends with 1 on an error of its own too.
const GITLEAKS_FOUND: i32 = 7;
/// OSV-Scanner's exit code when it found something.
const OSV_FOUND: i32 = 1;
/// The silencer check reads a file in chunks of this many bytes (memory bound; any length).
const SILENCER_CHUNK: usize = 64 * 1024;
/// Bytes of a chunk kept for the next one, so a silencer across two chunks is still seen.
const SILENCER_TAIL: usize = 256;

/// A scanner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tool {
    /// cosmea's own check of changed scanner settings files (always runs).
    Cosmea,
    Gitleaks,
    /// The project's rules in the Semgrep or Opengrep engine.
    Rules,
    OsvScanner,
    GuardDog,
}

impl Tool {
    pub fn name(self) -> &'static str {
        match self {
            Tool::Cosmea => "cosmea",
            Tool::Gitleaks => "gitleaks",
            Tool::Rules => "rules",
            Tool::OsvScanner => "osv-scanner",
            Tool::GuardDog => "guarddog",
        }
    }
}

/// One finding: which tool and rule, where. Never the matched text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub tool: Tool,
    pub rule: String,
    /// Relative to the scanned tree; empty when the tool named no file.
    pub path: String,
    pub line: Option<u64>,
}

/// A tool that did not run (or whose run counts for nothing), with a fixed reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotRun {
    pub tool: Tool,
    pub reason: &'static str,
    /// Whether this holds the work for a person (a present tool that failed).
    pub holds: bool,
}

/// What [`run_scans`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanReport {
    /// The tools that ran to the end with a readable report, in run order.
    pub ran: Vec<Tool>,
    pub not_run: Vec<NotRun>,
    /// At most [`MAX_FINDINGS`].
    pub findings: Vec<Finding>,
    /// Findings past [`MAX_FINDINGS`], counted only.
    pub more: usize,
}

impl ScanReport {
    /// Whether the work is held for a person: any finding, or a present tool that failed.
    pub fn held(&self) -> bool {
        !self.findings.is_empty() || self.more > 0 || self.not_run.iter().any(|n| n.holds)
    }

    /// The report as short lines (for the review's data and the local record): one per
    /// finding, one per tool not run, and the count of findings not kept.
    pub fn lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .findings
            .iter()
            .map(|f| {
                let at = match (f.path.is_empty(), f.line) {
                    (true, _) => String::new(),
                    (false, Some(l)) => format!(" at {}:{l}", f.path),
                    (false, None) => format!(" at {}", f.path),
                };
                format!("{}: {}{at}", f.tool.name(), f.rule)
            })
            .collect();
        if self.more > 0 {
            out.push(format!("{} more findings not listed", self.more));
        }
        for n in &self.not_run {
            out.push(format!("not run: {}: {}", n.tool.name(), n.reason));
        }
        out
    }

    fn skip(&mut self, tool: Tool, reason: &'static str) {
        let holds = [
            NO_TIME,
            TIME_LIMIT,
            FAILED,
            TOO_MUCH,
            LOCAL_FAILED,
            INCOMPLETE,
            NOTHING_READ,
        ]
        .contains(&reason);
        self.not_run.push(NotRun {
            tool,
            reason,
            holds,
        });
    }

    fn add(&mut self, f: Finding) {
        if self.findings.len() < MAX_FINDINGS {
            self.findings.push(f);
        } else {
            self.more += 1;
        }
    }
}

/// The settings of one run: `[[remote]] scans` and `[scanners]`.
#[derive(Debug, Clone, Default)]
pub struct ScanSettings {
    /// `[[remote]] scans` (false: nothing runs, nothing is held).
    pub on: bool,
    pub tools: ScannerSettings,
    /// Where tools without a configured path are looked for (None: this process's PATH).
    pub search_path: Option<OsString>,
    /// The folder the scratch folder is made in (None: the system's temporary folder).
    pub scratch_in: Option<PathBuf>,
}

impl ScanSettings {
    /// The settings for returned work of the remote `r`.
    pub fn for_remote(
        s: &super::settings::Settings,
        r: &super::remote::RemoteEntry,
    ) -> ScanSettings {
        ScanSettings {
            on: r.scans,
            tools: s.scanners.clone(),
            search_path: None,
            scratch_in: None,
        }
    }
}

/// Whether `p` is a file with an execute bit.
fn executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// A tool's program: the configured path (absolute, or a name looked up in PATH), or the
/// first of `names` found in PATH. Relative PATH entries are skipped.
pub fn locate(
    configured: Option<&Path>,
    names: &[&str],
    search: Option<&OsString>,
) -> Option<PathBuf> {
    let wanted: Vec<PathBuf> = match configured {
        Some(p) => vec![p.to_path_buf()],
        None => names.iter().map(PathBuf::from).collect(),
    };
    let path = search.cloned().or_else(|| std::env::var_os("PATH"));
    for w in wanted {
        if w.is_absolute() {
            if executable(&w) {
                return Some(w);
            }
            continue;
        }
        let Some(path) = &path else { continue };
        for dir in std::env::split_paths(path) {
            if dir.is_absolute() && executable(&dir.join(&w)) {
                return Some(dir.join(&w));
            }
        }
    }
    None
}

/// The changed paths that are dependency manifests, lock files or registry settings
/// ([`marks::marks`]' `dependencies` kind).
pub fn dependency_paths(changed: &[String]) -> Vec<String> {
    let changes: Vec<Change> = changed
        .iter()
        .map(|p| Change {
            path: p.clone(),
            old_mode: Some(0o100644),
            new_mode: Some(0o100644),
        })
        .collect();
    let mut out: Vec<String> = marks::marks(&changes)
        .into_iter()
        .filter(|m| m.kind == Kind::Dependencies)
        .map(|m| m.path)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Whether OSV-Scanner reads a file of this name (its lock files and manifests with pinned
/// versions). A changed one makes "no packages found" a failure, not a clean result.
pub fn osv_reads(p: &str) -> bool {
    let n = last_part(p);
    (n.starts_with("requirements") && n.ends_with(".txt"))
        || n.ends_with(".deps.json")
        || matches!(
            n.as_str(),
            "cargo.lock"
                | "package-lock.json"
                | "npm-shrinkwrap.json"
                | "yarn.lock"
                | "pnpm-lock.yaml"
                | "bun.lock"
                | "composer.lock"
                | "gemfile.lock"
                | "gems.locked"
                | "go.mod"
                | "mix.lock"
                | "poetry.lock"
                | "pipfile.lock"
                | "pdm.lock"
                | "uv.lock"
                | "pubspec.lock"
                | "pom.xml"
                | "gradle.lockfile"
                | "buildscript-gradle.lockfile"
                | "verification-metadata.xml"
                | "packages.lock.json"
                | "conan.lock"
                | "renv.lock"
                | "cabal.project.freeze"
                | "stack.yaml.lock"
        )
}

/// What [`find_silencer`] saw in a chunk.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    /// A silencer starts here.
    At(usize),
    /// `osv-scanner:` starts here and only white space follows to the chunk's end (the rest
    /// decides).
    Open(usize),
    Nothing,
}

/// The first scanner silencer in `hay` (ASCII lowercase): `gitleaks:allow`, `nosemgrep`, or
/// `osv-scanner:` then any white space then `ignore` (the project rule's patterns, as plain
/// text).
fn find_silencer(hay: &[u8]) -> Seen {
    let find = |needle: &[u8], from: usize| {
        hay.get(from..)?
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|i| i + from)
    };
    let mut best = [find(b"gitleaks:allow", 0), find(b"nosemgrep", 0)]
        .into_iter()
        .flatten()
        .min();
    let osv = b"osv-scanner:";
    let mut from = 0;
    while let Some(at) = find(osv, from) {
        if best.is_some_and(|b| b < at) {
            break;
        }
        let rest = &hay[at + osv.len()..];
        let ws = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
        if ws == rest.len() {
            return best.map_or(Seen::Open(at), Seen::At);
        }
        if rest[ws..].starts_with(b"ignore") {
            best = Some(at);
            break;
        }
        from = at + 1;
    }
    best.map_or(Seen::Nothing, Seen::At)
}

/// The first line (from 1) of the file `p` holding a scanner silencer (ASCII case ignored), read
/// in chunks of [`SILENCER_CHUNK`] bytes whatever its length. None: none, a deleted file (its
/// folder may be gone too, or be a file now), or not a plain file. Err: it could not be read, so
/// nothing is known about it. `osv-scanner:` followed by more than [`SILENCER_CHUNK`] bytes of
/// white space counts as one.
pub fn silencer_line(p: &Path) -> std::io::Result<Option<u64>> {
    use std::io::ErrorKind;
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Ok(None),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None)
        }
        Err(e) => return Err(e),
    }
    let mut f = std::fs::File::open(p)?;
    let mut buf = vec![0u8; SILENCER_CHUNK];
    let mut carry: Vec<u8> = Vec::new();
    // The line `carry` starts on.
    let mut line: u64 = 1;
    let lines = |b: &[u8]| b.iter().filter(|c| **c == b'\n').count() as u64;
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let mut hay = std::mem::take(&mut carry);
        hay.extend(buf[..n].iter().map(u8::to_ascii_lowercase));
        let keep = match find_silencer(&hay) {
            Seen::At(at) => return Ok(Some(line + lines(&hay[..at]))),
            Seen::Open(at) if hay.len() - at > SILENCER_CHUNK => {
                return Ok(Some(line + lines(&hay[..at])))
            }
            Seen::Open(at) => at,
            Seen::Nothing => hay.len().saturating_sub(SILENCER_TAIL),
        };
        line += lines(&hay[..keep]);
        carry = hay[keep..].to_vec();
    }
}

fn last_part(p: &str) -> String {
    p.rsplit('/').next().unwrap_or("").to_lowercase()
}

/// GuardDog's ecosystems for changed dependency files (`pypi`, `npm`, `go`), sorted.
pub fn ecosystems(deps: &[String]) -> Vec<&'static str> {
    let mut out = std::collections::BTreeSet::new();
    for d in deps {
        let n = last_part(d);
        let eco = if n.starts_with("requirements") && n.ends_with(".txt")
            || matches!(
                n.as_str(),
                "setup.py"
                    | "setup.cfg"
                    | "pyproject.toml"
                    | "pipfile"
                    | "pipfile.lock"
                    | "poetry.lock"
                    | "uv.lock"
            ) {
            "pypi"
        } else if matches!(
            n.as_str(),
            "package.json"
                | "package-lock.json"
                | "npm-shrinkwrap.json"
                | "yarn.lock"
                | "pnpm-lock.yaml"
        ) {
            "npm"
        } else if matches!(n.as_str(), "go.mod" | "go.sum") {
            "go"
        } else {
            continue;
        };
        out.insert(eco);
    }
    out.into_iter().collect()
}

/// A rule id as kept: cleaned, only `A-Z a-z 0-9 . _ : / @ + -`, capped, masked; `unknown`
/// when nothing is left.
pub fn clean_rule(raw: &str) -> String {
    let t: String = clean_finding(raw)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "._:/@+-".contains(*c))
        .take(MAX_RULE_CHARS)
        .collect();
    let t = mask_secrets(&t);
    if t.is_empty() {
        "unknown".into()
    } else {
        t
    }
}

/// A reported path as kept: relative to `tree` (also its resolved form), cleaned, each part
/// masked, capped.
pub fn clean_path(tree: &Path, raw: &str) -> String {
    let p = rel_path(tree, raw);
    let masked: Vec<String> = clean_finding(&p).split('/').map(mask_secrets).collect();
    masked.join("/").chars().take(MAX_PATH_CHARS).collect()
}

/// A reported path relative to `tree` (also its resolved form) as the tool wrote it, not
/// cleaned: what is matched against the changed paths.
pub fn rel_path(tree: &Path, raw: &str) -> String {
    let mut p = raw;
    let mut roots = vec![tree.to_string_lossy().into_owned()];
    if let Ok(c) = tree.canonicalize() {
        roots.push(c.to_string_lossy().into_owned());
    }
    for r in &roots {
        if let Some(rest) = p.strip_prefix(r.as_str()) {
            if rest.is_empty() || rest.starts_with('/') {
                p = rest;
                break;
            }
        }
    }
    let mut p = p.trim_start_matches('/');
    while let Some(rest) = p.strip_prefix("./") {
        p = rest;
    }
    p.to_string()
}

/// A finding with the reported path relative to the tree, not cleaned (empty: no file named).
type Located = (String, Finding);

/// A changed path that is a non-empty plain file of `tree` with no NUL byte in its first 8000
/// bytes (a text file every engine reads).
fn changed_text_file(tree: &Path, p: &str) -> bool {
    let f = tree.join(p);
    if !std::fs::symlink_metadata(&f).is_ok_and(|m| m.is_file() && m.len() > 0) {
        return false;
    }
    let Ok(file) = std::fs::File::open(&f) else {
        return false;
    };
    let (head, _) = read_capped(file.take(8000), 8000);
    !head.contains(&0)
}

/// The rule id of the project's rules from a reported `check_id` (the engines prefix the
/// config file's folder, dotted).
fn rule_id(check_id: &str) -> String {
    let last = check_id.rsplit('.').next().unwrap_or("");
    if RULE_IDS.contains(&last) {
        last.to_string()
    } else {
        "unknown".into()
    }
}

/// How a tool's process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Exit(i32),
    Failed,
    TimedOut,
}

/// At most `cap` bytes of a stream (the rest read and dropped); whether there was more.
fn read_capped(mut r: impl Read, cap: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut over = false;
    let mut b = [0u8; 8192];
    loop {
        match r.read(&mut b) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = cap.saturating_sub(out.len());
                if n > room {
                    over = true;
                }
                out.extend_from_slice(&b[..n.min(room)]);
            }
        }
    }
    (out, over)
}

/// Run `program args` in `cwd` with only `env`, for at most `limit`. stdout is kept (at most
/// [`REPORT_MAX_BYTES`]; the bool: there was more), stderr is dropped. At the limit the
/// process group is killed.
fn run_tool(
    program: &Path,
    args: &[OsString],
    env: &[(String, OsString)],
    cwd: &Path,
    limit: Duration,
) -> (End, Vec<u8>, bool) {
    use std::os::unix::process::CommandExt;
    let mut c = Command::new(program);
    c.args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let Ok(mut child) = c.spawn() else {
        return (End::Failed, Vec::new(), false);
    };
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let out = child.stdout.take().map(|r| {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let got = read_capped(r, REPORT_MAX_BYTES);
            let _ = tx.send(());
            got
        })
    });
    let mut readers = usize::from(out.is_some());
    if let Some(r) = child.stderr.take() {
        readers += 1;
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = read_capped(r, 0);
            let _ = tx.send(());
        });
    }
    drop(tx);
    let deadline = Instant::now() + limit;
    let end = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().map_or(End::Failed, End::Exit),
            Ok(None) => {}
            Err(_) => {
                super::worker::claude::kill_group(pid);
                let _ = child.wait();
                break End::Failed;
            }
        }
        if Instant::now() >= deadline {
            super::worker::claude::kill_group(pid);
            let _ = child.wait();
            break End::TimedOut;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // Whatever the tool left running in its group (a background child) goes with it, however
    // it ended. The group's id stays taken while any member lives, so this reaches nothing else.
    super::worker::claude::kill_group(pid);
    // The readers end when the pipes close; a leftover process of the group holding one is
    // killed after a bounded wait.
    let mut done = 0;
    let wait_end = Instant::now() + Duration::from_secs(5);
    while done < readers {
        let left = wait_end.saturating_duration_since(Instant::now());
        if rx.recv_timeout(left).is_err() {
            super::worker::claude::kill_group(pid);
            break;
        }
        done += 1;
    }
    let (stdout, over) = match out {
        Some(h) if done == readers || h.is_finished() => h.join().unwrap_or_default(),
        _ => (Vec::new(), false),
    };
    let end = if done < readers && end != End::TimedOut {
        End::Failed
    } else {
        end
    };
    (end, stdout, over)
}

/// A report file: at most [`REPORT_MAX_BYTES`], a plain file. None for a missing file.
fn read_report(p: &Path) -> Result<Option<Vec<u8>>, &'static str> {
    let m = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(FAILED),
    };
    if !m.is_file() {
        return Err(FAILED);
    }
    if m.len() > REPORT_MAX_BYTES as u64 {
        return Err(TOO_MUCH);
    }
    let f = std::fs::File::open(p).map_err(|_| FAILED)?;
    let (b, over) = read_capped(f, REPORT_MAX_BYTES);
    if over {
        return Err(TOO_MUCH);
    }
    Ok(Some(b))
}

fn json_of(b: &[u8]) -> Result<Value, &'static str> {
    serde_json::from_slice(b).map_err(|_| FAILED)
}

fn line_of(v: &Value) -> Option<u64> {
    v.as_u64().filter(|l| *l > 0)
}

/// gitleaks' JSON report: an array of `{RuleID, File, StartLine, ...}`.
fn parse_gitleaks(tree: &Path, v: &Value) -> Result<Vec<Located>, &'static str> {
    let a = v.as_array().ok_or(FAILED)?;
    Ok(a.iter()
        .map(|f| {
            let raw = f["File"].as_str().unwrap_or("");
            (
                rel_path(tree, raw),
                Finding {
                    tool: Tool::Gitleaks,
                    rule: clean_rule(f["RuleID"].as_str().unwrap_or("")),
                    path: clean_path(tree, raw),
                    line: line_of(&f["StartLine"]),
                },
            )
        })
        .collect())
}

/// Semgrep's or Opengrep's JSON report: `{results: [{check_id, path, start: {line}}], errors:
/// [...], paths: {scanned: [...]}}`. Errors, or a changed text file not among the scanned
/// paths (when the report lists them), fail the run ([`INCOMPLETE`]): a file the engine
/// skipped (too large, unreadable, ignored) was not checked.
fn parse_rules(tree: &Path, v: &Value, changed: &[String]) -> Result<Vec<Located>, &'static str> {
    let a = v["results"].as_array().ok_or(FAILED)?;
    if v["errors"].as_array().is_some_and(|e| !e.is_empty()) {
        return Err(INCOMPLETE);
    }
    if let Some(scanned) = v["paths"]["scanned"].as_array() {
        let seen: std::collections::BTreeSet<String> = scanned
            .iter()
            .filter_map(Value::as_str)
            .map(|s| rel_path(tree, s))
            .collect();
        if changed
            .iter()
            .any(|c| !seen.contains(c) && changed_text_file(tree, c))
        {
            return Err(INCOMPLETE);
        }
    }
    Ok(a.iter()
        .map(|f| {
            let raw = f["path"].as_str().unwrap_or("");
            (
                rel_path(tree, raw),
                Finding {
                    tool: Tool::Rules,
                    rule: rule_id(f["check_id"].as_str().unwrap_or("")),
                    path: clean_path(tree, raw),
                    line: line_of(&f["start"]["line"]),
                },
            )
        })
        .collect())
}

/// OSV-Scanner's JSON report: `{results: [{source: {path}, packages: [{package: {name},
/// vulnerabilities: [{id}]}]}]}`. A finding per vulnerability: `<id>:<package>`.
fn parse_osv(tree: &Path, v: &Value) -> Result<Vec<Located>, &'static str> {
    let empty = Vec::new();
    let results = match &v["results"] {
        Value::Null => &empty,
        r => r.as_array().ok_or(FAILED)?,
    };
    let mut out = Vec::new();
    for r in results {
        let raw = r["source"]["path"].as_str().unwrap_or("");
        let (at, path) = (rel_path(tree, raw), clean_path(tree, raw));
        for p in r["packages"].as_array().unwrap_or(&empty) {
            let name = p["package"]["name"].as_str().unwrap_or("");
            for vuln in p["vulnerabilities"].as_array().unwrap_or(&empty) {
                let id = vuln["id"].as_str().unwrap_or("");
                out.push((
                    at.clone(),
                    Finding {
                        tool: Tool::OsvScanner,
                        rule: clean_rule(&format!("{id}:{name}")),
                        path: path.clone(),
                        line: None,
                    },
                ));
            }
        }
    }
    Ok(out)
}

/// GuardDog's JSON report of a local scan: `{results: {rule: [{location: "file:line"}] | text
/// | null}}`. A list item is a finding at its location; other non-empty values a finding with
/// no file. The code and message are never kept. A non-empty `errors` (an object by rule, or a
/// list) fails the run ([`INCOMPLETE`]): a rule that did not run found nothing.
fn parse_guarddog(tree: &Path, v: &Value) -> Result<Vec<Located>, &'static str> {
    let results = v["results"].as_object().ok_or(FAILED)?;
    let clean = match &v["errors"] {
        Value::Null => true,
        Value::Object(o) => o.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    };
    if !clean {
        return Err(INCOMPLETE);
    }
    let mut out = Vec::new();
    for (rule, val) in results {
        let rule = clean_rule(rule);
        match val {
            Value::Array(items) => {
                for i in items {
                    let loc = i["location"].as_str().unwrap_or("");
                    let (file, line) = match loc.rsplit_once(':') {
                        Some((f, l)) if l.parse::<u64>().is_ok() => (f, l.parse().ok()),
                        _ => (loc, None),
                    };
                    out.push((
                        rel_path(tree, file),
                        Finding {
                            tool: Tool::GuardDog,
                            rule: rule.clone(),
                            path: clean_path(tree, file),
                            line: line.filter(|l| *l > 0),
                        },
                    ));
                }
            }
            Value::Null | Value::Bool(false) => {}
            Value::String(s) if s.is_empty() => {}
            Value::Object(o) if o.is_empty() => {}
            _ => out.push((
                String::new(),
                Finding {
                    tool: Tool::GuardDog,
                    rule,
                    path: String::new(),
                    line: None,
                },
            )),
        }
    }
    Ok(out)
}

/// The scratch folder of one run: `home/`, `tmp/`, `ignore/`, the rule file, gitleaks'
/// settings and an empty `.semgrepignore`. Mode 0700.
fn make_scratch(parent: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let d = parent.join(format!(
        "cosmea-scan-{}-{nanos}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let mut b = std::fs::DirBuilder::new();
    b.mode(0o700);
    b.create(&d)?;
    let fill = || -> std::io::Result<()> {
        for sub in ["home", "tmp", "ignore"] {
            b.create(d.join(sub))?;
        }
        std::fs::write(d.join("cosmea-scan.yml"), RULES)?;
        // gitleaks' own rules; a `.gitleaks.toml` of the scanned tree is never read.
        std::fs::write(d.join("gitleaks.toml"), "[extend]\nuseDefault = true\n")?;
        // Semgrep reads `.semgrepignore` from where it runs: an empty one keeps its default
        // list (tests, vendored code...) from being skipped.
        std::fs::write(d.join(".semgrepignore"), SEMGREPIGNORE)?;
        Ok(())
    };
    if let Err(e) = fill() {
        super::checks::remove_tree(&d);
        return Err(e);
    }
    Ok(d)
}

/// The empty `.semgrepignore` written in the scratch folder and at the root of the scanned copy
/// (Semgrep reads one from where it runs and from the scan's root; an empty one replaces its
/// default list of tests, vendored and minified files, which would otherwise be skipped).
pub const SEMGREPIGNORE: &str = "# scan everything\n";

/// The environment of a tool: nothing of this process's but PATH.
fn tool_env(scratch: &Path, extra: &[(&str, OsString)]) -> Vec<(String, OsString)> {
    let mut env: Vec<(String, OsString)> = vec![
        (
            "PATH".into(),
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        ),
        ("HOME".into(), scratch.join("home").into()),
        ("TMPDIR".into(), scratch.join("tmp").into()),
        ("LANG".into(), "C.UTF-8".into()),
        ("NO_COLOR".into(), "1".into()),
    ];
    for k in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        env.push((k.into(), NO_NETWORK_PROXY.into()));
    }
    for (k, v) in extra {
        env.push(((*k).into(), v.clone()));
    }
    env
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// Run one tool to a report: the time left, the run, the exit codes it may end with.
/// `report`: the report file (None: stdout). The exit code and the report.
fn run_one(
    program: &Path,
    args: Vec<OsString>,
    env: Vec<(String, OsString)>,
    scratch: &Path,
    report: Option<&Path>,
    ok_codes: &[i32],
    limit: Option<Duration>,
) -> Result<(i32, Option<Value>), &'static str> {
    let limit = limit.ok_or(NO_TIME)?;
    let (end, stdout, over) = run_tool(program, &args, &env, scratch, limit);
    let code = match end {
        End::TimedOut => return Err(TIME_LIMIT),
        End::Failed => return Err(FAILED),
        End::Exit(c) if !ok_codes.contains(&c) => return Err(FAILED),
        End::Exit(c) => c,
    };
    let bytes = match report {
        Some(p) => read_report(p)?,
        None if over => return Err(TOO_MUCH),
        None if stdout.iter().all(u8::is_ascii_whitespace) => None,
        None => Some(stdout),
    };
    Ok((code, bytes.map(|b| json_of(&b)).transpose()?))
}

/// Run the scanners on `tree` (a throwaway copy of returned work; read, never changed) for the
/// `changed` paths (relative, `/`-separated), each tool within `[scanners] run_secs` and all
/// before `deadline`. Blocking. See the module documentation for what holds the work.
pub fn run_scans(
    settings: &ScanSettings,
    tree: &Path,
    changed: &[String],
    deadline: Instant,
) -> ScanReport {
    let mut rep = ScanReport::default();
    let order = [
        Tool::Gitleaks,
        Tool::Rules,
        Tool::OsvScanner,
        Tool::GuardDog,
    ];
    if !settings.on {
        for t in order {
            rep.skip(t, TURNED_OFF);
        }
        return rep;
    }
    // cosmea's own checks, no tool needed: a changed scanner settings or ignore file, and a
    // changed file with a comment that tells a scanner to skip a line (seen whichever tools
    // are installed). A changed file that cannot be read fails the check, once for all files.
    let mut unread = false;
    for p in changed {
        // The mark of a name that is not UTF-8 (the paths come from git's bytes by a lossy
        // conversion): the file is not found under this text, or another one is.
        unread |= p.contains(char::REPLACEMENT_CHARACTER);
        if CONTROL_FILES.contains(&last_part(p).as_str()) {
            rep.add(Finding {
                tool: Tool::Cosmea,
                rule: CONTROL_RULE.into(),
                path: clean_path(tree, p),
                line: None,
            });
        }
        match silencer_line(&tree.join(p)) {
            Ok(None) => {}
            Ok(Some(line)) => rep.add(Finding {
                tool: Tool::Cosmea,
                rule: SILENCER_RULE.into(),
                path: clean_path(tree, p),
                line: Some(line),
            }),
            Err(_) => unread = true,
        }
    }
    if unread {
        rep.skip(Tool::Cosmea, FAILED);
    } else {
        rep.ran.push(Tool::Cosmea);
    }
    // A tool reads the whole copy (base and result); only what it reports in a changed file
    // counts, so the base's own content never holds a result. OSV-Scanner's findings count
    // only in a changed dependency file. A finding that names no file counts (it cannot be
    // placed, so it is for a person).
    let changed_set: std::collections::BTreeSet<&str> =
        changed.iter().map(String::as_str).collect();
    let deps = dependency_paths(changed);
    let dep_set: std::collections::BTreeSet<&str> = deps.iter().map(String::as_str).collect();
    let osv_read = deps.iter().any(|d| osv_reads(d));
    let ecos = ecosystems(&deps);
    let k = &settings.tools;
    let search = settings.search_path.as_ref();
    let parent = settings
        .scratch_in
        .clone()
        .unwrap_or_else(std::env::temp_dir);
    let scratch = make_scratch(&parent).ok();
    let limit = || {
        let left = deadline.saturating_duration_since(Instant::now());
        (left >= MIN_TIME).then(|| left.min(Duration::from_secs(k.run_secs)))
    };
    for tool in order {
        // What the change needs, before looking for the program.
        match tool {
            Tool::OsvScanner if deps.is_empty() => {
                rep.skip(tool, NO_DEPENDENCY_CHANGE);
                continue;
            }
            Tool::OsvScanner if k.osv_db.is_none() => {
                rep.skip(tool, NEEDS_NETWORK);
                continue;
            }
            Tool::GuardDog if deps.is_empty() => {
                rep.skip(tool, NO_DEPENDENCY_CHANGE);
                continue;
            }
            Tool::GuardDog if ecos.is_empty() => {
                rep.skip(tool, NO_KNOWN_ECOSYSTEM);
                continue;
            }
            _ => {}
        }
        let program = match tool {
            Tool::Gitleaks => locate(k.gitleaks.as_deref(), &["gitleaks"], search),
            Tool::Rules => locate(k.semgrep.as_deref(), &["semgrep", "opengrep"], search),
            Tool::OsvScanner => locate(k.osv_scanner.as_deref(), &["osv-scanner"], search),
            Tool::GuardDog => locate(k.guarddog.as_deref(), &["guarddog"], search),
            Tool::Cosmea => continue,
        };
        let Some(program) = program else {
            rep.skip(tool, NOT_INSTALLED);
            continue;
        };
        let Some(scratch) = scratch.as_deref() else {
            rep.skip(tool, LOCAL_FAILED);
            continue;
        };
        let got = match tool {
            Tool::Gitleaks => run_gitleaks(&program, tree, scratch, limit()),
            Tool::Rules => run_rules(&program, tree, scratch, changed, limit()),
            Tool::OsvScanner => {
                let db = k.osv_db.clone().unwrap_or_default();
                run_osv(&program, tree, scratch, &db, osv_read, limit())
            }
            Tool::GuardDog => {
                let mut all = Vec::new();
                let mut err = None;
                for eco in &ecos {
                    match run_guarddog(&program, tree, scratch, eco, limit()) {
                        Ok(f) => all.extend(f),
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                err.map_or(Ok(all), Err)
            }
            Tool::Cosmea => continue,
        };
        match got {
            Ok(findings) => {
                rep.ran.push(tool);
                let wanted = if tool == Tool::OsvScanner {
                    &dep_set
                } else {
                    &changed_set
                };
                for (at, f) in findings {
                    if at.is_empty() || wanted.contains(at.as_str()) {
                        rep.add(f);
                    }
                }
            }
            Err(reason) => rep.skip(tool, reason),
        }
    }
    if let Some(s) = scratch {
        super::checks::remove_tree(&s);
    }
    rep
}

fn run_gitleaks(
    program: &Path,
    tree: &Path,
    scratch: &Path,
    limit: Option<Duration>,
) -> Result<Vec<Located>, &'static str> {
    let report = scratch.join("gitleaks.json");
    // `dir` (gitleaks 8.19 and later; `detect --no-git` is the older, deprecated form).
    let mut args = os(&["dir"]);
    args.push(tree.into());
    args.extend(os(&["--report-format", "json", "--report-path"]));
    args.push(report.clone().into());
    args.extend(os(&["--config"]));
    args.push(scratch.join("gitleaks.toml").into());
    args.extend(os(&["--gitleaks-ignore-path"]));
    args.push(scratch.join("ignore").into());
    args.extend(os(&[
        // A `gitleaks:allow` comment of the result would hide the secret on its line (the
        // comment is a finding of its own too, [`SILENCER_RULE`]).
        "--ignore-gitleaks-allow",
        "--redact",
        "--no-banner",
        "--log-level",
        "error",
        "--exit-code",
    ]));
    args.push(GITLEAKS_FOUND.to_string().into());
    let env = tool_env(scratch, &[]);
    // Exit 1 is an error, whatever the report holds.
    let ok = [0, GITLEAKS_FOUND];
    let (code, v) = run_one(program, args, env, scratch, Some(&report), &ok, limit)?;
    // gitleaks always writes its report ("[]" when nothing is found).
    agrees(
        code,
        GITLEAKS_FOUND,
        parse_gitleaks(tree, &v.ok_or(FAILED)?)?,
    )
}

/// The findings of a tool that exits with `found_code` when it found something: that code with
/// none in the whole report (before any look at which files changed) is a failed run, not a
/// clean one.
fn agrees(code: i32, found_code: i32, found: Vec<Located>) -> Result<Vec<Located>, &'static str> {
    if code == found_code && found.is_empty() {
        return Err(FAILED);
    }
    Ok(found)
}

fn run_rules(
    program: &Path,
    tree: &Path,
    scratch: &Path,
    changed: &[String],
    limit: Option<Duration>,
) -> Result<Vec<Located>, &'static str> {
    let report = scratch.join("rules.json");
    // The copy is ours (thrown away after the scans): an empty ignore file at its root too, so
    // the engine's default list (or one the result brought, itself a finding) skips nothing.
    std::fs::write(tree.join(".semgrepignore"), SEMGREPIGNORE).map_err(|_| LOCAL_FAILED)?;
    let opengrep = program
        .file_name()
        .is_some_and(|n| n.to_string_lossy().contains("opengrep"));
    let mut args = os(&["scan", "--config"]);
    args.push(scratch.join("cosmea-scan.yml").into());
    args.extend(os(&["--json", "--output"]));
    args.push(report.clone().into());
    args.extend(os(&[
        "--disable-nosem",
        "--no-git-ignore",
        "--quiet",
        // 0: no size limit (a larger changed file would be skipped unseen).
        "--max-target-bytes",
        "0",
    ]));
    if !opengrep {
        args.extend(os(&["--metrics=off", "--disable-version-check"]));
    }
    args.push(tree.into());
    let env = tool_env(
        scratch,
        &[
            ("SEMGREP_SEND_METRICS", "off".into()),
            ("SEMGREP_ENABLE_VERSION_CHECK", "0".into()),
        ],
    );
    let (_, v) = run_one(program, args, env, scratch, Some(&report), &[0, 1], limit)?;
    parse_rules(tree, &v.ok_or(FAILED)?, changed)
}

/// `reads`: a changed dependency file is of a kind OSV-Scanner reads ([`osv_reads`]); then
/// "no packages found" (exit 128) fails the run ([`NOTHING_READ`]) instead of being clean.
fn run_osv(
    program: &Path,
    tree: &Path,
    scratch: &Path,
    db: &Path,
    reads: bool,
    limit: Option<Duration>,
) -> Result<Vec<Located>, &'static str> {
    let report = scratch.join("osv.json");
    let mut args = os(&[
        "scan",
        "source",
        "--offline",
        "--offline-vulnerabilities",
        "--recursive",
        // Files a `.gitignore` of the result names are read too.
        "--no-ignore",
        // No call analysis: it would run the result's build tools (Rust build scripts).
        "--no-call-analysis=all",
        "--format",
        "json",
        // `--output` is the older, deprecated name (checked with OSV-Scanner 2.8.0).
        "--output-file",
    ]);
    args.push(report.clone().into());
    args.push(tree.into());
    let env = tool_env(
        scratch,
        &[("OSV_SCANNER_LOCAL_DB_CACHE_DIRECTORY", db.into())],
    );
    // 0: nothing found, 1: vulnerabilities found, 128: no packages found.
    let (code, v) = run_one(
        program,
        args,
        env,
        scratch,
        Some(&report),
        &[0, OSV_FOUND, 128],
        limit,
    )?;
    if code == 128 {
        return if reads {
            Err(NOTHING_READ)
        } else {
            Ok(Vec::new())
        };
    }
    agrees(code, OSV_FOUND, parse_osv(tree, &v.ok_or(FAILED)?)?)
}

fn run_guarddog(
    program: &Path,
    tree: &Path,
    scratch: &Path,
    eco: &str,
    limit: Option<Duration>,
) -> Result<Vec<Located>, &'static str> {
    let mut args = os(&[eco, "scan"]);
    args.push(tree.into());
    args.extend(os(&["--output-format", "json"]));
    let env = tool_env(scratch, &[]);
    let (_, v) = run_one(program, args, env, scratch, None, &[0, 1], limit)?;
    parse_guarddog(tree, &v.ok_or(FAILED)?)
}
