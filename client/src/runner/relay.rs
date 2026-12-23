//! Stage M4l step C-W5: the issuer's runner relays its own account's write-only (`bundle`)
//! tasks (stage M4l C-W5 design notes, not in this repository).
//!
//! - **Export:** for an open `bundle` task of this runner's account with `baseReady = false`
//!   whose repository names a `[[remote]]` with `bundle = true`: the base is fetched into the
//!   mirror (the same `fetch_base` own git jobs use), checked and written as a base bundle by
//!   [`bundle::make_base`], then uploaded as the task's `base` artifact.
//! - **Landing (local only):** every stored `result` artifact of such a task is downloaded into
//!   a private folder, checked by [`bundle::check_result`] in a temporary repository that
//!   borrows the mirror's objects (deleted afterwards, so a refused result's objects never
//!   enter the mirror), marked ([`marks`]), and its checked tip is put on a new branch
//!   `agent/<team>-<n>-<hex>` in the mirror with an expected old value of "none" (an existing
//!   branch is never overwritten; the hex is chosen here). Nothing is pushed and nothing runs.
//!   One fixed-text note says where it landed or why it was refused.
//!
//! The relay runs in its own task: every git call is on a blocking thread, so lease ticks and
//! presence never wait for it. What was exported or handled is kept in `relay/state.json` in
//! the runner's folder (restarts and repeated change rows do nothing twice).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use super::bundle::{self, BundleRefusal};
use super::job::{git_command, run_git, IsolatedGit, CACHE_DIR, DOWNLOAD_IDLE, GIT_TIMEOUT};
use super::log::Log;
use super::marks;
use super::remote::{FetchError, NetLimits, RemoteEntry};
use super::SharedStatus;
use crate::api::{explain, Api};
use crate::Token;

/// The relay's folder in the runner's folder (state file, bundle folder, temporary checks).
pub const RELAY_DIR: &str = "relay";
/// What was exported and handled (JSON).
pub const STATE_FILE: &str = "state.json";
/// Every open and in-review task is looked at again this often (change rows are the fast path).
pub const RESWEEP: Duration = Duration::from_secs(300);
/// A step that failed for a local or network reason is tried again after this long.
pub const RETRY: Duration = Duration::from_secs(20);
/// Most tries of one step for a local or network reason before it waits for the next sweep.
pub const TRIES: u32 = 3;
/// Most relay entries in the status.
pub const STATUS_MAX: usize = 50;
/// Most handled results kept in the state file (oldest dropped first).
pub const STATE_MAX: usize = 10_000;
/// Random bytes of a landed branch's hex part: 12 hex digits, never the 8 of a task folder's
/// own `agent/<team>-<n>-<8 hex>` branch.
pub const BRANCH_HEX_BYTES: usize = 6;
/// Names tried for one landed branch before giving up (each is new: an existing branch is
/// never moved).
pub const BRANCH_TRIES: usize = 4;
/// The all-zero id: `update-ref <ref> <new> <zero>` creates the ref only when it does not exist.
pub const ZERO_ID: &str = "0000000000000000000000000000000000000000";

/// Test seam: (server origin, hex) pairs; a landing for that server takes the first matching hex
/// as its first branch name (tests force a collision). Empty by default.
#[doc(hidden)]
pub static TEST_HEX: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// Test seam: (server origin, wait): an export for that server waits this long before its
/// upload (tests stop the runner in the middle of an export). Empty by default.
#[doc(hidden)]
pub static TEST_EXPORT_HOLD: std::sync::Mutex<Vec<(String, Duration)>> =
    std::sync::Mutex::new(Vec::new());

/// What the relay needs from the runner.
#[derive(Clone)]
pub struct Relay {
    pub api: Api,
    pub token: Token,
    /// This runner's account uid: only tasks it issued are relayed.
    pub account: String,
    pub teams: Vec<String>,
    /// The `[[remote]]` entries with `bundle = true`.
    pub remotes: Vec<RemoteEntry>,
    /// The runner's own folder (mirrors under `cache/`, the relay under `relay/`).
    pub work_dir: PathBuf,
    pub net: NetLimits,
    /// Most bytes of one result bundle downloaded.
    pub result_max: u64,
    pub log: Log,
    pub status: SharedStatus,
    /// Stage M4l C-R4: the product that reviews returned work (the runner's own; None: no
    /// review can run, every result is held).
    pub product: Option<std::sync::Arc<dyn super::worker::Product>>,
    /// Stage M4l C-R4: this program (`cosmea`), started as `cosmea review-mcp`.
    pub program: Vec<String>,
    /// Stage M4l C-R4: `[review]`.
    pub review: super::settings::ReviewSettings,
    /// Stage M4l C-R4: the runner's hook and worker socket for the review worker (None: no
    /// review can run, every result is held).
    pub hook: Option<super::review::HookCtx>,
    /// Stage M4l C-R2: how check containers start (None: no relayed remote names a `check`;
    /// checks are then refused). Its user and group ids are read at the relay's start.
    pub checks: Option<super::isolation::CheckSpec>,
    /// Stage M4l C-R5: this runner's uid (`/v1/me`): the check writes' idempotency keys, and
    /// which `running` checks this runner claimed.
    pub runner_uid: String,
    /// Piece G: `[scanners]` (each relayed remote's `scans` turns them on or off).
    pub scanners: super::settings::ScannerSettings,
}

/// Stage M4l C-R4: most failed posts of one result's landing record (refused by the server or
/// not answered) before the relay stops posting it in this process.
pub const RECORD_MAX: u32 = 10;

/// Stage M4l C-R4: what one more failed post of a landing record means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordTry {
    /// Under [`RECORD_MAX`]: post it again later.
    Again,
    /// The [`RECORD_MAX`]th failure: give up now (status, one note, one error line).
    GiveUp,
    /// Given up before: nothing more (no second note).
    AlreadyGaveUp,
}

/// Stage M4l C-R4: failed posts of landing records per result in this process.
#[derive(Debug, Default)]
pub struct RecordTries {
    failed: HashMap<String, u32>,
    gave_up: HashSet<String>,
}

impl RecordTries {
    /// Count one failed post of result `id`'s record.
    pub fn failed(&mut self, id: &str) -> RecordTry {
        if self.gave_up.contains(id) {
            return RecordTry::AlreadyGaveUp;
        }
        let n = self.failed.entry(id.to_string()).or_insert(0);
        *n += 1;
        if *n < RECORD_MAX {
            return RecordTry::Again;
        }
        self.failed.remove(id);
        self.gave_up.insert(id.to_string());
        RecordTry::GiveUp
    }

    /// Whether result `id`'s record is no longer posted in this process.
    pub fn gave_up(&self, id: &str) -> bool {
        self.gave_up.contains(id)
    }
}

/// Stage M4l C-R4: the status of a landing record the relay gave up posting.
pub const RECORD_FAILED_HERE: &str = "landing record not accepted";

/// Stage M4l C-R4: the one note on a landing record the relay gave up posting (fixed text).
pub fn record_failed_note(id: &str) -> String {
    format!(
        "The issuer's runner could not record the landing of result artifact {id} after {RECORD_MAX} tries; it tries again only after that runner restarts. The task cannot be approved until the record is there."
    )
}

/// Stage M4l C-R4: the held result's ref in the mirror (never a branch, never pushed).
pub const HELD_PREFIX: &str = "refs/cosmea/held/";

/// Stage M4l C-R4: the states of a handled result (`Handled::state`).
pub mod st {
    /// Checked, reviewed and clean: its branch is being made (moment only).
    pub const CLEAN: &str = "clean";
    /// Waits for a person of this account (the held ref holds the checked tip).
    pub const HELD: &str = "held";
    /// A person confirmed it: its branch is being made.
    pub const CONFIRMED: &str = "confirmed";
    /// On a branch in the mirror.
    pub const LANDED: &str = "landed";
    /// Refused by the checks (final).
    pub const REFUSED: &str = "refused";
    /// The person rejected it or the task's review ended (superseded): the held ref is gone.
    pub const DROPPED: &str = "dropped";
}

/// One exported (or refused) base.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct Export {
    /// The base commit (None: not fetched).
    pub base: Option<String>,
    /// The stored base artifact (None: not stored by this runner).
    pub artifact: Option<String>,
    /// Why it was not exported (fixed text), for this base commit.
    pub refused: Option<String>,
    /// The synthetic commit sent in its place (one commit, the base's tree, no history).
    #[serde(default)]
    pub synthetic: Option<String>,
    /// Stage M4l C-R4: the note that the task changed during the export was posted.
    #[serde(default)]
    pub changed_noted: bool,
}

/// One handled result artifact.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct Handled {
    /// `team#n`.
    pub task: String,
    pub landed: bool,
    pub branch: Option<String>,
    pub commit: Option<String>,
    /// Why it was not landed (fixed text).
    pub reason: Option<String>,
    /// Unix seconds.
    pub at: u64,
    /// Stage M4l C-R4: one of [`st`] (None: handled before C-R4, final).
    #[serde(default)]
    pub state: Option<String>,
    /// The artifact's SHA-256 as the server listed it (the landing record names it).
    #[serde(default)]
    pub sha256: Option<String>,
    /// The `[[remote]]` name (its mirror holds the held ref).
    #[serde(default)]
    pub remote: Option<String>,
    /// The checked (grafted) tip kept at `refs/cosmea/held/<id>` until it lands or is dropped.
    #[serde(default)]
    pub held: Option<String>,
    /// Marks as (kind, path).
    #[serde(default)]
    pub marks: Vec<(String, String)>,
    /// Changed paths outside the task's allowed paths.
    #[serde(default)]
    pub outside: Vec<String>,
    /// The security review (kept: a restart never reviews a result twice).
    #[serde(default)]
    pub review: Option<super::review::Review>,
    /// The landing record state the server last accepted from this runner.
    #[serde(default)]
    pub posted: Option<String>,
    /// Whether a person confirmed it (its landing note says so).
    #[serde(default)]
    pub confirmed: bool,
    /// Stage M4l C-R4 review: every mark by kind ([`Self::marks`] keeps at most
    /// `RECORD_MAX_LIST`; empty in entries saved before this field: counted from the list).
    #[serde(default)]
    pub mark_kinds: BTreeMap<String, usize>,
    /// Every changed path outside the allowed ones ([`Self::outside`] keeps at most
    /// `RECORD_MAX_LIST`; 0 in entries saved before this field: the list's length).
    #[serde(default)]
    pub outside_count: usize,
    /// Piece G: the outside scanners' report (None: handled before piece G).
    #[serde(default)]
    pub scans: Option<ScanRecord>,
}

/// Piece G: what the outside scanners reported on one result, as kept in the relay's state:
/// counts and the report's short lines ([`super::scanners::ScanReport::lines`]: tool, rule,
/// path and line, already masked; never the matched text).
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScanRecord {
    /// Whether the report holds the result for a person.
    pub held: bool,
    /// Findings, the ones not listed included.
    pub findings: usize,
    /// The tools that ran to the end.
    pub ran: Vec<String>,
    /// The tools that did not run, with their reasons, as "tool: reason".
    pub not_run: Vec<String>,
    /// At most [`SCAN_MAX_LINES`] lines of at most [`SCAN_MAX_LINE_CHARS`] characters.
    pub lines: Vec<String>,
}

/// Piece G: most report lines kept (in the state, the review's brief and the record).
pub const SCAN_MAX_LINES: usize = 120;
/// Piece G: longest report line kept (characters).
pub const SCAN_MAX_LINE_CHARS: usize = 400;
/// Piece G: longest scanner finding in a landing record (characters; the server allows 2000).
pub const SCAN_FINDING_MAX_CHARS: usize = 1500;
/// Piece G: the start of the one finding a held scan adds to the landing record (fixed text).
pub const SCAN_FINDING_PREFIX: &str =
    "outside scanners on the issuer's computer held this result (scanner output may be wrong):";

impl ScanRecord {
    /// The record of `rep`, capped. Pure.
    pub fn of(rep: &super::scanners::ScanReport) -> ScanRecord {
        ScanRecord {
            held: rep.held(),
            findings: rep.findings.len() + rep.more,
            ran: rep.ran.iter().map(|t| t.name().to_string()).collect(),
            not_run: rep
                .not_run
                .iter()
                .map(|n| format!("{}: {}", n.tool.name(), n.reason))
                .collect(),
            lines: rep
                .lines()
                .iter()
                .take(SCAN_MAX_LINES)
                .map(|l| l.chars().take(SCAN_MAX_LINE_CHARS).collect())
                .collect(),
        }
    }

    /// The one-line log summary (counts only, never a path or a rule). Pure.
    pub fn summary(&self) -> String {
        format!(
            "{} finding(s), {} tool(s) ran, {} not run{}",
            self.findings,
            self.ran.len(),
            self.not_run.len(),
            if self.held { "; held for a person" } else { "" }
        )
    }

    /// The one finding a held scan adds to the landing record (None: not held): the fixed
    /// prefix, then the report's lines joined, cut to [`SCAN_FINDING_MAX_CHARS`]. Only the
    /// issuer's account and the task's decider read findings (the server's `details_shown`;
    /// never the executor), every member their count: one finding whatever the report says.
    /// Pure.
    pub fn finding(&self) -> Option<String> {
        if !self.held {
            return None;
        }
        let mut s = format!("{SCAN_FINDING_PREFIX} {}", self.lines.join("; "));
        if s.chars().count() > SCAN_FINDING_MAX_CHARS {
            s = s.chars().take(SCAN_FINDING_MAX_CHARS - 4).collect();
            s.push_str(" ...");
        }
        Some(s)
    }
}

impl Handled {
    /// Keep `marks` and `outside` as the record posts them (at most `RECORD_MAX_LIST` each, a
    /// path cut to `RECORD_MAX_PATH` characters) and their full counts: a result with many
    /// files cannot grow the state file past what the relay reads back.
    pub fn set_lists(&mut self, marks: Vec<(String, String)>, outside: Vec<String>) {
        let cut = |p: &str| -> String { p.chars().take(RECORD_MAX_PATH).collect() };
        self.mark_kinds = BTreeMap::new();
        for (k, _) in &marks {
            *self.mark_kinds.entry(k.clone()).or_insert(0) += 1;
        }
        self.outside_count = outside.len();
        self.marks = marks
            .iter()
            .take(RECORD_MAX_LIST)
            .map(|(k, p)| (k.clone(), cut(p)))
            .collect();
        self.outside = outside
            .iter()
            .take(RECORD_MAX_LIST)
            .map(|p| cut(p))
            .collect();
    }

    /// Every mark by kind (the full counts).
    pub fn kinds(&self) -> BTreeMap<String, usize> {
        if !self.mark_kinds.is_empty() {
            return self.mark_kinds.clone();
        }
        let mut by = BTreeMap::new();
        for (k, _) in &self.marks {
            *by.entry(k.clone()).or_insert(0) += 1;
        }
        by
    }

    /// How many changed paths were outside the allowed ones (the full count).
    pub fn outside_total(&self) -> usize {
        self.outside_count.max(self.outside.len())
    }

    /// Still followed on the server (held, or a landing or record not finished).
    pub fn pending(&self) -> bool {
        match self.state.as_deref() {
            Some(st::HELD | st::CLEAN | st::CONFIRMED) => true,
            Some(s @ (st::LANDED | st::REFUSED)) => self.posted.as_deref() != Some(s),
            _ => false,
        }
    }
}

/// Stage M4l C-R4: the held note's counts (marks by kind, paths outside, the verdict). Pure.
pub fn held_counts(h: &Handled) -> String {
    let by = h.kinds();
    let marks = if by.is_empty() {
        "no marks".to_string()
    } else {
        format!(
            "marks: {}",
            by.iter()
                .map(|(k, n)| format!("{k} {n}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let verdict = h.review.as_ref().map_or("none", |r| r.verdict.as_str());
    format!(
        "{marks}; {} path(s) outside the allowed ones; review: {verdict}",
        h.outside_total()
    )
}

/// Stage M4l C-R4: the note on a held result (fixed text; no findings, no file contents).
pub fn held_note(id: &str, h: &Handled) -> String {
    format!(
        "The issuer's runner held result artifact {id}: it waits for a person of this account to confirm on the task page — {}. Nothing from it is on a branch yet and nothing was run.",
        held_counts(h)
    )
}

/// The server's caps on a landing record (S-R2): marks and paths outside, findings.
const RECORD_MAX_LIST: usize = 500;
const RECORD_MAX_PATH: usize = 1024;
const RECORD_MAX_FINDINGS: usize = 50;

/// Stage M4l C-R4: the landing record body of result `id` in state `wire` (`landed`, `held`
/// or `refused`). `plain`: paths and findings replaced by fixed text (a second try after the
/// server's text rules refused one). Pure.
pub fn record_body(id: &str, sha: &str, wire: &str, h: &Handled, plain: bool) -> Value {
    let mut v = json!({ "resultArtifact": id, "sha256": sha, "state": wire });
    if wire == "refused" {
        v["reason"] = json!(h
            .reason
            .as_deref()
            .unwrap_or("refused by the issuer's runner"));
        return v;
    }
    let shown = |p: &str| -> String {
        if plain {
            "(path not shown)".into()
        } else {
            p.chars().take(RECORD_MAX_PATH).collect()
        }
    };
    v["marks"] = json!(h
        .marks
        .iter()
        .take(RECORD_MAX_LIST)
        .map(|(k, p)| json!({ "kind": k, "path": shown(p) }))
        .collect::<Vec<_>>());
    v["outsideAllowed"] = json!(h
        .outside
        .iter()
        .take(RECORD_MAX_LIST)
        .map(|p| shown(p))
        .collect::<Vec<_>>());
    if let Some(r) = &h.review {
        let findings: Vec<String> = if plain {
            vec!["findings not shown: the server's text rules refused them".into()]
        } else {
            // Piece G: a held scan adds one finding (the review's own are at most 20).
            let scan = h.scans.as_ref().and_then(ScanRecord::finding);
            r.findings
                .iter()
                .take(RECORD_MAX_FINDINGS - usize::from(scan.is_some()))
                .cloned()
                .chain(scan)
                .collect()
        };
        v["review"] = json!({ "verdict": r.verdict, "findings": findings });
    }
    if wire == "landed" {
        v["branch"] = json!(h.branch);
        v["commit"] = json!(h.commit);
    }
    v
}

/// Stage M4l C-R4: the note on a result landed after a person confirmed it.
pub fn confirmed_note(id: &str, branch: &str, tip: &str, number: usize) -> String {
    let newest = if number > 1 {
        format!(" This is result {number} landed for this task and the newest; earlier branches are left as they were.")
    } else {
        " This is the first result landed for this task.".to_string()
    };
    format!(
        "Landed locally by the issuer's runner after a person of this account confirmed it: branch {branch} in its mirror, commit {tip} (result artifact {id}). Nothing was pushed and nothing was run.{newest}"
    )
}

/// Stage M4l C-R4 (item 7): the note when the task's base ref or repository changed between
/// the export's read and its upload (the stored base stays; the server cannot replace it).
pub fn base_changed_note(from: &str) -> String {
    format!(
        "The issuer's runner notes: the base was exported from {from} before the task was changed. The stored base stays as exported."
    )
}

/// The relay's local record (`relay/state.json`).
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct State {
    /// By `team#n`.
    #[serde(default)]
    pub exported: BTreeMap<String, Export>,
    /// By result artifact id.
    #[serde(default)]
    pub handled: BTreeMap<String, Handled>,
}

/// Stage M4l C-R4: how many results are held for a person (the status count). Pure.
pub fn held_count(s: &State) -> usize {
    s.handled
        .values()
        .filter(|h| h.state.as_deref() == Some(st::HELD))
        .count()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The largest state file the relay reads.
pub const STATE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Read the state: a missing file is the empty state (the first run). A file that exists but
/// cannot be read, is over [`STATE_MAX_BYTES`] or does not parse is an error: starting empty
/// would review held results again and could land one the server holds for a person. The
/// file is left as it is.
pub fn load_state(dir: &Path) -> Result<State, String> {
    use std::io::Read;
    let path = dir.join(STATE_FILE);
    let f = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
        Err(e) => return Err(format!("it cannot be opened ({e})")),
    };
    let mut b = Vec::new();
    f.take(STATE_MAX_BYTES + 1)
        .read_to_end(&mut b)
        .map_err(|e| format!("it cannot be read ({e})"))?;
    if b.len() as u64 > STATE_MAX_BYTES {
        return Err(format!("it is over {STATE_MAX_BYTES} bytes"));
    }
    serde_json::from_slice(&b).map_err(|e| format!("it does not parse ({e})"))
}

/// The status and log line when the state file stops the relay (`why` from [`load_state`]).
pub fn state_unreadable(path: &Path, why: &str) -> String {
    format!(
        "bundle relay off: its state file {} is unreadable: {why}. Nothing is reviewed or landed until a person looks at that file (it is left as it is; moving it away starts the relay empty, and results the server holds stay held)",
        path.display()
    )
}

/// Write the state (0600, a new file renamed into place).
pub fn save_state(dir: &Path, s: &State) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = dir.join(format!(".{STATE_FILE}.{}", super::worker::random_hex(4)?));
    let body = serde_json::to_vec(s).map_err(|e| e.to_string())?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    let r = f
        .write_all(&body)
        .and_then(|_| f.sync_all())
        .and_then(|_| std::fs::rename(&tmp, dir.join(STATE_FILE)));
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

/// The note on a result that was not landed (fixed text; `id` is a checked artifact id).
pub fn refused_note(id: &str, reason: &str) -> String {
    format!(
        "The issuer's runner did not land result artifact {id}: {reason}. Nothing from it entered the issuer's repository."
    )
}

/// The note on a base that was not exported (fixed text).
pub fn export_refused_note(reason: &str) -> String {
    format!(
        "The issuer's runner did not export this task's base: {reason}. No other account's runner can take this task until a base is stored."
    )
}

/// The note on a landed result: the mechanical check first when it marked anything (so a
/// person sees the marks before using the branch), then where it landed. `number` counts the
/// results landed for this task, this one included.
pub fn landed_note(
    id: &str,
    branch: &str,
    tip: &str,
    verdict: &marks::Verdict,
    number: usize,
) -> String {
    let place = format!(
        "Landed locally by the issuer's runner: branch {branch} in its mirror, commit {tip} (result artifact {id}). Nothing was pushed and nothing was run."
    );
    let newest = if number > 1 {
        format!(" This is result {number} landed for this task and the newest; earlier branches are left as they were.")
    } else {
        " This is the first result landed for this task.".to_string()
    };
    if verdict.lands_automatically() {
        format!("{place}{newest}\n{}", verdict.note())
    } else {
        // The marks come first. Local landing runs and pushes nothing, so a marked result is
        // still put on a branch; the later review step (C-R4) holds such results instead.
        format!(
            "{}Still landed locally, as nothing runs or is pushed here: look at the marks above before using this branch. {place}{newest}",
            verdict.note()
        )
    }
}

/// The changes of `git diff-tree -r -z --no-renames` raw output (`:<old> <new> <oid> <oid>
/// <status>\0<path>\0` …) as [`marks::Change`]s. Pure.
pub fn parse_raw_diff(out: &[u8]) -> Result<Vec<marks::Change>, String> {
    let mut parts = out.split(|b| *b == 0);
    let mut v = Vec::new();
    while let Some(meta) = parts.next() {
        if meta.is_empty() {
            continue;
        }
        let meta = std::str::from_utf8(meta).map_err(|_| "unreadable diff line")?;
        let m = meta.strip_prefix(':').ok_or("unexpected diff line")?;
        let f: Vec<&str> = m.split(' ').collect();
        if f.len() < 5 {
            return Err("unexpected diff line".into());
        }
        let mode = |s: &str| -> Result<Option<u32>, String> {
            let n = u32::from_str_radix(s, 8).map_err(|_| "unreadable mode".to_string())?;
            Ok((n != 0).then_some(n))
        };
        let path = parts
            .next()
            .filter(|p| !p.is_empty())
            .ok_or("diff line without a path")?;
        v.push(marks::Change {
            path: String::from_utf8_lossy(path).into_owned(),
            old_mode: mode(f[0])?,
            new_mode: mode(f[1])?,
        });
    }
    Ok(v)
}

/// The verdict of `changes` against the task's allowed paths: None (the task view carries
/// none) is no restriction; a list the rules refuse puts every changed path outside.
pub fn verdict_of(changes: &[marks::Change], allowed: Option<&[String]>) -> marks::Verdict {
    let none: [&str; 0] = [];
    match allowed.map(marks::AllowedPaths::parse) {
        None => marks::verdict(
            changes,
            &marks::AllowedPaths::parse(&none).unwrap_or_default(),
        ),
        Some(Ok(a)) => marks::verdict(changes, &a),
        Some(Err(_)) => marks::Verdict {
            marks: marks::marks(changes),
            outside_allowed: changes.iter().map(|c| c.path.clone()).collect(),
        },
    }
}

/// The allowed paths of a task view (`allowedPaths`; absent or null: None).
pub fn allowed_of(t: &Value) -> Option<Vec<String>> {
    let a = t.get("allowedPaths")?.as_array()?;
    Some(
        a.iter()
            .take(marks::MAX_ALLOWED + 1)
            .map(|x| x.as_str().unwrap_or("").to_string())
            .collect(),
    )
}

/// An artifact id as the store makes it (only such a value goes into a URL or a note).
fn artifact_id_ok(id: &str) -> bool {
    (id.len() == 32 || id.len() == 36)
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
}

/// A git call of the landing on this thread (the caller holds [`IsolatedGit`]): Ok(stdout).
fn rgit(dir: &Path, args: &[&str], deadline: Instant) -> Result<Vec<u8>, BundleRefusal> {
    let mut cmd = git_command(dir);
    cmd.args(args);
    let out = run_git(cmd, None, deadline).map_err(|e| BundleRefusal::Git(String::from(e)))?;
    if out.status.success() {
        Ok(out.stdout)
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

fn rgit_s(dir: &Path, args: &[&str], deadline: Instant) -> Result<String, BundleRefusal> {
    rgit(dir, args, deadline).map(|b| String::from_utf8_lossy(&b).trim().to_string())
}

/// Where the export records the real base commit a synthetic base stands for.
pub const REAL_REF_PREFIX: &str = "refs/cosmea/basereal/";
/// git's empty tree (sha1): the base tree is scanned as a diff from it.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// Commits of the remote's base ref searched for the real base (a runner that did not export).
pub const BASE_SEARCH: usize = 500;
/// Fixed reasons of this module (notes).
pub const NO_REAL_BASE: &str =
    "this runner cannot find the base commit; the runner that exported it can land";
pub const SECRET_IN_BASE: &str = "a secret pattern was found in the base";
pub const BASE_TOO_LARGE_TO_SCAN: &str = "the base is too large to scan for secrets";

/// The base's whole tree (the synthetic commit `synthetic` in `mirror`, a diff from the empty
/// tree) through the push scanner with the diff cap `cap` (blocking; the caller holds
/// [`IsolatedGit`]). A hit is [`ExportFail::Secret`] with its own reason: a diff over the cap
/// is [`BASE_TOO_LARGE_TO_SCAN`], anything else [`SECRET_IN_BASE`] (never the file or text).
fn scan_base(
    mirror: &Path,
    synthetic: &str,
    real: &str,
    message: &str,
    cap: usize,
    deadline: Instant,
) -> Result<(), ExportFail> {
    match super::remote::scan_capped(mirror, EMPTY_TREE, synthetic, message, deadline, cap) {
        Ok(None) => Ok(()),
        Ok(Some((_, p))) if p == super::remote::SCAN_TOO_LARGE => {
            Err(ExportFail::Secret(real.to_string(), BASE_TOO_LARGE_TO_SCAN))
        }
        Ok(Some(_)) => Err(ExportFail::Secret(real.to_string(), SECRET_IN_BASE)),
        Err(e) => Err(ExportFail::Bundle(BundleRefusal::ScanFailed(e))),
    }
}
pub const BASE_NOT_OFFERED: &str = "this base ref is not offered for bundle work";

/// The message of a task's synthetic base commit: a fixed text and the task key only.
pub fn synthetic_message(team: &str, seq: i64) -> String {
    format!("Cosmea base for task {team}#{seq}\n")
}

/// The fixed last line of every grafted commit message.
pub fn origin_line(team: &str, seq: i64) -> String {
    format!("Written by another account through Cosmea (task {team}#{seq}).")
}

/// `bytes` as text the way `git commit-tree` stores a message that is not UTF-8 (git's
/// `verify_utf8`): valid UTF-8 is kept, every other byte is read as Latin-1. Pure.
pub fn normalise_message(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                out.push_str(s);
                break;
            }
            Err(e) => {
                let ok = e.valid_up_to();
                out.push_str(std::str::from_utf8(&rest[..ok]).unwrap_or_default());
                out.push(char::from(rest[ok]));
                rest = &rest[ok + 1..];
            }
        }
    }
    out
}

/// Whether `line` is a `<token>-by:` trailer line (`Signed-off-by:`, `Co-authored-by:`, …):
/// after leading whitespace, letters, digits and `-` ending in `-by:`, any case. Pure.
fn is_by_trailer(line: &str) -> bool {
    let t = line.trim_start();
    let Some(colon) = t.find(':') else {
        return false;
    };
    let key = &t[..colon];
    key.len() > 3
        && key.to_ascii_lowercase().ends_with("-by")
        && !key.starts_with('-')
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Closing keywords hosting sites act on (`close[sd]?`, `fix(e[sd])?`, `resolve[sd]?`).
const CLOSING: [&str; 9] = [
    "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
];

/// The length of an issue reference at the start of `s` (`#N`, `owner/repo#N`, or a URL
/// starting `http://` or `https://`), or None. Pure.
fn issue_ref_len(s: &str) -> Option<usize> {
    let starts = |p: &str| s.get(..p.len()).is_some_and(|x| x.eq_ignore_ascii_case(p));
    if starts("http://") || starts("https://") {
        return Some(s.find(char::is_whitespace).unwrap_or(s.len()));
    }
    let name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    let b = s.as_bytes();
    let mut i = 0;
    if b.first() != Some(&b'#') {
        // owner/repo#N
        let o = b.iter().take_while(|c| name(**c)).count();
        if o == 0 || b.get(o) != Some(&b'/') {
            return None;
        }
        let r = b[o + 1..].iter().take_while(|c| name(**c)).count();
        if r == 0 || b.get(o + 1 + r) != Some(&b'#') {
            return None;
        }
        i = o + 1 + r;
    }
    let d = b[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
    (d > 0).then_some(i + 1 + d)
}

/// One line with every closing keyword that precedes an issue reference quoted: the keyword
/// (with its colon, if any) is put in backticks, so it no longer directly precedes the
/// reference (`Fixes #12` → `` `Fixes` #12 ``, `fixes: org/repo#3` → `` `fixes:` org/repo#3 ``).
/// Anywhere in the line, any case; the keyword must start the line or follow a character that
/// is not an ASCII letter, digit or `_` (so `éfixes #1` is quoted too); it must be followed by a
/// colon or whitespace. Everything else is kept. Pure.
fn quote_closing(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 8);
    let mut i = 0;
    'scan: while i < line.len() {
        let rest = &line[i..];
        let before_ok = line[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        if before_ok {
            // Longest keyword first (CLOSING is sorted short to long within each word).
            for k in CLOSING.iter().rev() {
                if !rest
                    .get(..k.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(k))
                {
                    continue;
                }
                let mut j = k.len();
                if rest[j..].starts_with(':') {
                    j += 1;
                }
                let ws = rest[j..]
                    .chars()
                    .take_while(|c| *c != '\n' && c.is_whitespace())
                    .map(char::len_utf8)
                    .sum::<usize>();
                // A keyword must be followed by a colon or whitespace.
                if ws == 0 && j == k.len() {
                    continue;
                }
                if issue_ref_len(&rest[j + ws..]).is_some() {
                    out.push('`');
                    out.push_str(&rest[..j]);
                    out.push('`');
                    i += j;
                    continue 'scan;
                }
            }
        }
        let c = rest.chars().next().unwrap_or_default();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// A result commit's message as the graft writes it (pure): normalised as `git commit-tree`
/// would ([`normalise_message`]); every `<token>-by:` trailer line kept but prefixed with `> `
/// (hosting sites no longer read it as a trailer); every closing keyword before an issue
/// reference quoted ([`quote_closing`]); then a blank line and [`origin_line`]. Otherwise the
/// executor's text.
pub fn graft_message(raw: &[u8], team: &str, seq: i64) -> String {
    let text = normalise_message(raw);
    let mut out = String::with_capacity(text.len() + 80);
    for line in text.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        if is_by_trailer(body) {
            out.push_str("> ");
            out.push_str(body);
        } else {
            out.push_str(&quote_closing(body));
        }
        out.push_str(nl);
    }
    let kept = out.trim_end_matches('\n');
    let mut msg = String::with_capacity(kept.len() + 80);
    if !kept.is_empty() {
        msg.push_str(kept);
        msg.push_str("\n\n");
    }
    msg.push_str(&origin_line(team, seq));
    msg.push('\n');
    msg
}

/// Whether `full` is a branch this relay makes for task `seq` of `team`:
/// `refs/heads/agent/<team>-<seq>-<12 lower-case hex>`. Pure.
pub fn landed_branch_ok(full: &str, team: &str, seq: i64) -> bool {
    full.strip_prefix(&format!("refs/heads/agent/{team}-{seq}-"))
        .is_some_and(|h| {
            h.len() == 2 * BRANCH_HEX_BYTES
                && h.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

/// `git commit-tree` in `dir` (the caller holds [`IsolatedGit`]): the neutral identity, the
/// given dates (`@<unix> +0000`), `message` exactly as given on standard input. The new id.
fn commit_tree(
    dir: &Path,
    tree: &str,
    parents: &[&str],
    message: &[u8],
    (author_date, committer_date): (&str, &str),
    deadline: Instant,
) -> Result<String, BundleRefusal> {
    let mut cmd = git_command(dir);
    cmd.env("GIT_AUTHOR_DATE", author_date)
        .env("GIT_COMMITTER_DATE", committer_date)
        .args(["commit-tree", tree]);
    for p in parents {
        cmd.args(["-p", p]);
    }
    let out =
        run_git(cmd, Some(message), deadline).map_err(|e| BundleRefusal::Git(String::from(e)))?;
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || id.len() != 40 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(BundleRefusal::Git(
            String::from_utf8_lossy(&out.stderr)
                .trim()
                .chars()
                .take(300)
                .collect(),
        ));
    }
    Ok(id)
}

/// The tree of commit `c` in `dir` (a failure is this computer's: [`LandFail::Local`]).
fn tree_of(dir: &Path, c: &str, deadline: Instant) -> Result<String, LandFail> {
    rgit_s(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{c}^{{tree}}"),
        ],
        deadline,
    )
    .map_err(|e| LandFail::Local(format!("the tree of a commit: {e:?}")))
}

/// The task view's creation time in Unix seconds (`createdAt` is milliseconds); missing or
/// negative: 0. Pure.
pub fn created_secs(t: &Value) -> u64 {
    t["createdAt"]
        .as_i64()
        .filter(|ms| *ms >= 0)
        .map(|ms| ms as u64 / 1000)
        .unwrap_or(0)
}

/// The synthetic base of task `seq` of `team` for the real base commit `real` in `mirror`
/// (blocking; the caller holds [`IsolatedGit`]): one commit without parent whose tree is
/// `real`'s, the neutral identity, both dates `created` (the task's creation time, Unix
/// seconds, UTC: nothing about the repository) and the message [`synthetic_message`]. The same
/// base of the same task always gives the same id. No history goes with it.
pub fn synthetic_base(
    mirror: &Path,
    real: &str,
    team: &str,
    seq: i64,
    created: u64,
    deadline: Instant,
) -> Result<String, BundleRefusal> {
    let tree = rgit_s(
        mirror,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{real}^{{tree}}"),
        ],
        deadline,
    )?;
    let date = format!("@{created} +0000");
    commit_tree(
        mirror,
        &tree,
        &[],
        synthetic_message(team, seq).as_bytes(),
        (&date, &date),
        deadline,
    )
}

/// The checked result `base..tip` (one parent each, checked) made again on the real history
/// in `repo` (blocking; the caller holds [`IsolatedGit`]): for each commit in order a new one
/// with the same tree, its message as [`graft_message`] writes it (trailers and closing
/// keywords neutralised, the origin line appended), the neutral identity, the dates the result
/// commit carries, and the previous new commit as its parent (the first: `real`). Only `git
/// commit-tree`: nothing is checked out, merged or run. The new tip's tree must equal `tip`'s.
pub fn graft(
    repo: &Path,
    base: &str,
    real: &str,
    tip: &str,
    (team, seq): (&str, i64),
) -> Result<String, LandFail> {
    let deadline = Instant::now() + GIT_TIMEOUT;
    let local = |what: &str, e: BundleRefusal| LandFail::Local(format!("{what}: {e:?}"));
    let list = rgit_s(
        repo,
        &[
            "rev-list",
            "--reverse",
            "--parents",
            "--end-of-options",
            tip,
            &format!("^{base}"),
        ],
        deadline,
    )
    .map_err(|e| local("the result's commits", e))?;
    let mut prev = real.to_string();
    let mut expect_parent = base.to_string();
    for row in list.lines().filter(|l| !l.trim().is_empty()) {
        let ids: Vec<&str> = row.split_whitespace().collect();
        let [c, p] = ids.as_slice() else {
            return Err(LandFail::Local("an unexpected commit in the result".into()));
        };
        if *p != expect_parent {
            return Err(LandFail::Local(
                "the result's commits are not a line".into(),
            ));
        }
        let raw = rgit(repo, &["cat-file", "commit", c], deadline)
            .map_err(|e| local("a result commit", e))?;
        let message = graft_message(
            raw.windows(2)
                .position(|w| w == b"\n\n")
                .map(|i| &raw[i + 2..])
                .unwrap_or_default(),
            team,
            seq,
        );
        let dates = rgit_s(
            repo,
            &["show", "-s", "--format=%at %ct", "--end-of-options", c],
            deadline,
        )
        .map_err(|e| local("a result commit's dates", e))?;
        let (at, ct) = dates
            .split_once(' ')
            .filter(|(a, c)| {
                !a.is_empty()
                    && !c.is_empty()
                    && a.bytes().chain(c.bytes()).all(|b| b.is_ascii_digit())
            })
            .ok_or_else(|| LandFail::Local("a result commit's dates".into()))?;
        let tree = tree_of(repo, c, deadline)?;
        prev = commit_tree(
            repo,
            &tree,
            &[&prev],
            message.as_bytes(),
            (&format!("@{at} +0000"), &format!("@{ct} +0000")),
            deadline,
        )
        .map_err(|e| local("a grafted commit", e))?;
        expect_parent = c.to_string();
    }
    if prev == real || tree_of(repo, &prev, deadline)? != tree_of(repo, tip, deadline)? {
        return Err(LandFail::Local(
            "the grafted tip's tree is not the result's".into(),
        ));
    }
    Ok(prev)
}

/// A landed result.
#[derive(Debug, Clone, PartialEq)]
pub struct Landed {
    pub branch: String,
    pub tip: String,
    pub verdict: marks::Verdict,
    /// The branch already held this tip (a landing done before a restart): nothing new made.
    pub again: bool,
}

/// Why a landing did not happen.
#[derive(Debug, Clone, PartialEq)]
pub enum LandFail {
    /// The result (or its base) is refused: final, the note names the reason.
    Refused(BundleRefusal),
    /// A local reason (files, the mirror's lock, no branch name free): tried again later.
    Local(String),
    /// Not now, already scheduled again (or nothing to say): no note, nothing recorded.
    Later,
    /// This runner cannot land it (fixed reason of this module): recorded, one note.
    Unlandable(&'static str),
}

/// The result artifact a task's current review attempt named in its submit: the task is in
/// `review` and its result names `artifacts.result` (a well-formed id). Anything merely
/// uploaded, or a task that left review (rejected, reworked, cancelled), gives None. Pure.
pub fn submitted_result(t: &Value) -> Option<String> {
    if t["state"].as_str() != Some("review") {
        return None;
    }
    t["result"]["artifacts"]["result"]
        .as_str()
        .filter(|id| artifact_id_ok(id))
        .map(String::from)
}

/// The real base commit behind the synthetic base `refs/cosmea/base/<team>-<seq>` of `mirror`,
/// on a runner that did not record it (blocking): the task's base ref is fetched from the remote
/// as own git jobs fetch it (under the mirror's lock), and the first of its newest
/// [`BASE_SEARCH`] commits whose tree equals the synthetic base's tree is recorded as
/// `refs/cosmea/basereal/<team>-<seq>`. None found: [`NO_REAL_BASE`].
pub fn find_real_blocking(
    mirror: &Path,
    entry: &RemoteEntry,
    base_ref: Option<&str>,
    team: &str,
    seq: i64,
    limits: &NetLimits,
) -> Result<String, LandFail> {
    let task = format!("relay-{team}-{seq}");
    super::remote::MirrorLock::with_stop(
        mirror,
        limits.lock_wait,
        || false,
        || {
            let head = match super::remote::fetch_base(mirror, entry, base_ref, &task, limits) {
                Ok(h) => h,
                Err(FetchError::RefMissing) => return Err(LandFail::Unlandable(NO_REAL_BASE)),
                Err(e) => return Err(LandFail::Local(format!("fetch: {e:?}"))),
            };
            let _iso = IsolatedGit::on();
            let deadline = Instant::now() + GIT_TIMEOUT;
            let r = (|| {
                let want = tree_of(
                    mirror,
                    &format!("{}{team}-{seq}", bundle::BASE_REF_PREFIX),
                    deadline,
                )?;
                let n = BASE_SEARCH.to_string();
                let list = rgit_s(
                    mirror,
                    &[
                        "rev-list",
                        "--max-count",
                        &n,
                        "--format=%T",
                        "--end-of-options",
                        &head,
                    ],
                    deadline,
                )
                .map_err(|e| LandFail::Local(format!("the base search: {e:?}")))?;
                // `rev-list --format` prints `commit <id>` and then the format line.
                let mut commit: Option<&str> = None;
                for l in list.lines() {
                    if let Some(c) = l.strip_prefix("commit ") {
                        commit = Some(c.trim());
                    } else if l.trim() == want {
                        if let Some(c) = commit {
                            return Ok(c.to_string());
                        }
                    }
                }
                Err(LandFail::Unlandable(NO_REAL_BASE))
            })();
            if let Ok(real) = &r {
                rgit(
                    mirror,
                    &[
                        "update-ref",
                        "--no-deref",
                        &format!("{REAL_REF_PREFIX}{team}-{seq}"),
                        real,
                    ],
                    deadline,
                )
                .map_err(|e| LandFail::Local(format!("the real base ref: {e:?}")))?;
            }
            let _ = rgit(
                mirror,
                &[
                    "update-ref",
                    "-d",
                    "--no-deref",
                    &format!("refs/cosmea/task/{task}"),
                ],
                Instant::now() + bundle::CLEANUP_TIMEOUT,
            );
            r
        },
    )
    .map_err(|_| LandFail::Local("the mirror is in use".into()))?
}

/// Bring the base the task's stored `base` artifact holds into `mirror` as
/// `refs/cosmea/base/<team>-<seq>` (blocking): the mirror lacks it when it was made again or
/// another runner of this account exported the base. The bundle is imported by
/// [`bundle::import_base`] (every check the executor runs) into a temporary repository under
/// `relay_dir`, its ref must be this task's, and the commit is fetched from there into the
/// mirror under its lock (local only, objects checked again); the temporary repository is
/// removed in every case. Ok(base commit).
pub fn adopt_base_blocking(
    mirror: &Path,
    file: &Path,
    relay_dir: &Path,
    team: &str,
    seq: i64,
    max_bytes: u64,
    lock_wait: Duration,
) -> Result<String, LandFail> {
    let _iso = IsolatedGit::on();
    let hex = super::worker::random_hex(8).map_err(LandFail::Local)?;
    let tmp = relay_dir.join(format!("base-{hex}"));
    let _folder = super::job::BundleFolder::register(&tmp);
    let full = format!("{}{team}-{seq}", bundle::BASE_REF_PREFIX);
    let r = (|| {
        let imp = bundle::import_base(file, &tmp, max_bytes).map_err(LandFail::Refused)?;
        if imp.bundle_ref != full {
            return Err(LandFail::Refused(BundleRefusal::RefName));
        }
        let tmp_s = tmp.display().to_string();
        let spec = format!("{}:{full}", imp.commit);
        super::remote::MirrorLock::with_stop(
            mirror,
            lock_wait,
            || false,
            || {
                let deadline = Instant::now() + GIT_TIMEOUT;
                rgit(
                    mirror,
                    &[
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
                        &tmp_s,
                        &spec,
                    ],
                    deadline,
                )
                .map_err(|e| LandFail::Local(format!("the base into the mirror: {e:?}")))?;
                let got = rgit_s(
                    mirror,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        "--end-of-options",
                        &full,
                    ],
                    deadline,
                )
                .map_err(|_| LandFail::Refused(BundleRefusal::BaseMissing))?;
                if got != imp.commit {
                    return Err(LandFail::Refused(BundleRefusal::BaseMissing));
                }
                Ok(imp.commit.clone())
            },
        )
        .map_err(|_| LandFail::Local("the mirror is in use".into()))?
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    r
}

/// Land the result bundle `file` of task `seq` of `team` in `mirror` (blocking; every git call
/// without system or user configuration, no hooks, no fsmonitor, no submodule, no network):
/// the base is the mirror's `refs/cosmea/base/<team>-<seq>` (set by the export); the check runs
/// in a temporary bare repository under `relay_dir` borrowing the mirror's objects, which is
/// removed afterwards whatever happened; an accepted tip is fetched into the mirror by id under
/// a random quarantine ref, a new branch `agent/<team>-<seq>-<hex>` is made with the expected
/// old value "none" (the first of `hexes` that is free), and the quarantine ref is removed.
#[allow(clippy::too_many_arguments)]
pub fn land_blocking(
    mirror: &Path,
    file: &Path,
    relay_dir: &Path,
    team: &str,
    seq: i64,
    max_bytes: u64,
    hexes: &[String],
    allowed: Option<&[String]>,
    lock_wait: Duration,
) -> Result<Landed, LandFail> {
    let _iso = IsolatedGit::on();
    let deadline = Instant::now() + GIT_TIMEOUT;
    let base_ref = format!("{}{team}-{seq}", bundle::BASE_REF_PREFIX);
    let base = rgit_s(
        mirror,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{base_ref}^{{commit}}"),
        ],
        deadline,
    )
    .map_err(|_| LandFail::Refused(BundleRefusal::BaseMissing))?;
    // The real base the synthetic one stands for (same tree), recorded by the export or found
    // by `find_real_blocking`.
    let real = rgit_s(
        mirror,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{REAL_REF_PREFIX}{team}-{seq}^{{commit}}"),
        ],
        deadline,
    )
    .map_err(|_| LandFail::Unlandable(NO_REAL_BASE))?;
    if tree_of(mirror, &real, deadline)? != tree_of(mirror, &base, deadline)? {
        return Err(LandFail::Unlandable(NO_REAL_BASE));
    }
    let objects = std::fs::canonicalize(mirror.join("objects"))
        .map_err(|e| LandFail::Local(format!("the mirror's objects: {e}")))?;
    let hex = super::worker::random_hex(8).map_err(LandFail::Local)?;
    let tmp = relay_dir.join(format!("check-{hex}"));
    // A git call in it without the isolation trips a debug assertion.
    let _folder = super::job::BundleFolder::register(&tmp);
    let r = (|| {
        rgit(
            relay_dir,
            &[
                "init",
                "--bare",
                "--quiet",
                "--template=",
                "--object-format=sha1",
                "--",
                &tmp.display().to_string(),
            ],
            deadline,
        )
        .map_err(|e| LandFail::Local(format!("the check repository: {e:?}")))?;
        for (k, v) in [
            ("gc.auto", "0"),
            ("maintenance.auto", "false"),
            ("core.logAllRefUpdates", "false"),
        ] {
            rgit(&tmp, &["config", k, v], deadline)
                .map_err(|e| LandFail::Local(format!("the check repository: {e:?}")))?;
        }
        let alt = tmp.join("objects/info");
        std::fs::create_dir_all(&alt)
            .and_then(|_| {
                std::fs::write(alt.join("alternates"), format!("{}\n", objects.display()))
            })
            .map_err(|e| LandFail::Local(format!("the check repository: {e}")))?;
        let checked = bundle::check_result(&tmp, file, &base, team, seq, max_bytes)
            .map_err(LandFail::Refused)?;
        let tip = checked.tip.clone();
        let raw = rgit(
            &tmp,
            &[
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--end-of-options",
                &base,
                &tip,
            ],
            deadline,
        )
        .map_err(|e| LandFail::Local(format!("the changed paths: {e:?}")))?;
        let changes = parse_raw_diff(&raw).map_err(LandFail::Local)?;
        let verdict = verdict_of(&changes, allowed);
        // The checked commits again on the real history (same trees and messages), in the
        // check repository; nothing is checked out or run.
        let grafted = graft(&tmp, &base, &real, &tip, (team, seq))?;
        let moved = super::remote::MirrorLock::with_stop(
            mirror,
            lock_wait,
            || false,
            || move_in(mirror, &tmp, &grafted, team, seq, hexes),
        )
        .map_err(|_| LandFail::Local("the mirror is in use".into()))??;
        Ok(Landed {
            branch: moved.0,
            tip: grafted,
            verdict,
            again: moved.1,
        })
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    r
}

/// The accepted `tip` from the check repository `tmp` into `mirror` (its lock held): by id
/// into a fresh quarantine ref (objects checked again), then the branch, then the quarantine
/// ref removed. Ok((branch, whether an earlier landing of this tip was found)).
fn move_in(
    mirror: &Path,
    tmp: &Path,
    tip: &str,
    team: &str,
    seq: i64,
    hexes: &[String],
) -> Result<(String, bool), LandFail> {
    // Its own deadline: the check before it had its own budget.
    let deadline = Instant::now() + GIT_TIMEOUT;
    let q = format!(
        "{}{}",
        bundle::QUARANTINE_PREFIX,
        super::worker::random_hex(8).map_err(LandFail::Local)?
    );
    let tmp_s = tmp.display().to_string();
    let spec = format!("+{tip}:{q}");
    // Every failure from here on is this computer's (time, disk, locks): the tip already
    // passed every check, so it is tried again, never reported as refused.
    let fetched = rgit(
        mirror,
        &[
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
            &tmp_s,
            &spec,
        ],
        deadline,
    );
    let local = |what: &str, e: BundleRefusal| LandFail::Local(format!("{what}: {e:?}"));
    let out = (|| {
        fetched.map_err(|e| local("the fetch into the mirror", e))?;
        let got = rgit_s(
            mirror,
            &["rev-parse", "--verify", "--quiet", "--end-of-options", &q],
            deadline,
        )
        .map_err(|e| local("the quarantine ref", e))?;
        if got != tip {
            return Err(LandFail::Local(
                "the quarantine ref does not hold the checked tip".into(),
            ));
        }
        // The unused-mirror cleanup keeps a mirror holding landed branches (written before the
        // branch, so a crash in between keeps the mirror rather than losing a branch).
        super::remote::mark_landed(mirror)
            .map_err(|e| LandFail::Local(format!("the mirror's landing mark: {e}")))?;
        make_branch(mirror, tip, team, seq, hexes, deadline)
    })();
    let _ = rgit(
        mirror,
        &["update-ref", "-d", "--no-deref", &q, tip],
        Instant::now() + bundle::CLEANUP_TIMEOUT,
    );
    if out.is_ok() {
        super::remote::touch_used(mirror);
    }
    out
}

/// A new branch `agent/<team>-<seq>-<hex>` at `tip` in `mirror` (its lock held, the tip's
/// objects already there): an existing branch of this relay at the tip is reused (a landing
/// before a restart); otherwise the first free name of `hexes`, with the expected old value
/// "none" (an existing branch is never moved). Ok((branch, reused)).
fn make_branch(
    mirror: &Path,
    tip: &str,
    team: &str,
    seq: i64,
    hexes: &[String],
    deadline: Instant,
) -> Result<(String, bool), LandFail> {
    let local = |what: &str, e: BundleRefusal| LandFail::Local(format!("{what}: {e:?}"));
    {
        // Landed before (a restart between the branch and the state file): the same branch.
        // (A for-each-ref pattern matches whole names or up to a `/`, so a glob is needed; only
        // names this relay makes count: exactly 12 lower-case hex digits.)
        let glob = format!("refs/heads/agent/{team}-{seq}-*");
        let same = rgit_s(
            mirror,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--points-at",
                tip,
                &glob,
            ],
            deadline,
        )
        .map_err(|e| local("the earlier landings", e))?;
        if let Some(r) = same
            .lines()
            .find(|r| landed_branch_ok(r, team, seq))
            .and_then(|r| r.strip_prefix("refs/heads/"))
        {
            return Ok((r.to_string(), true));
        }
        for hex in hexes {
            let branch = format!("agent/{team}-{seq}-{hex}");
            let full = format!("refs/heads/{branch}");
            if rgit(
                mirror,
                &["update-ref", "--no-deref", &full, tip, ZERO_ID],
                deadline,
            )
            .is_ok()
            {
                return Ok((branch, false));
            }
        }
        Err(LandFail::Local(
            "no free branch name (an existing branch is never moved)".into(),
        ))
    }
}

/// Stage M4l C-R4: a checked result, held in the mirror until the decision.
#[derive(Debug)]
pub struct Checked {
    /// The grafted tip, at `refs/cosmea/held/<artifact id>` in the mirror.
    pub tip: String,
    pub verdict: marks::Verdict,
    /// Every changed path.
    pub paths: Vec<String>,
    /// The diff base..tip (None: longer than the review's cap, or not asked for).
    pub diff: Option<String>,
    /// The review's private folder (`relay/review-<hex>`) with the result's files in `tree/`
    /// (links as plain files, no `.git`). None: not prepared.
    pub review_dir: Option<PathBuf>,
    /// Piece G: the outside scanners' own throwaway copy (`relay/scan-<hex>`, the result's
    /// files in `tree/` as in `review_dir`). None: scans are off for this remote.
    pub scan_dir: Option<PathBuf>,
}

/// Stage M4l C-R4: the held ref of result `id`.
pub fn held_ref(id: &str) -> String {
    format!("{HELD_PREFIX}{id}")
}

/// Stage M4l C-R4: check the result bundle `file` exactly as [`land_blocking`] does (the base,
/// the check repository borrowing the mirror's objects, `check_result`, marks, the graft), then
/// keep the grafted tip in the mirror as `refs/cosmea/held/<id>` (never a branch) and, when
/// `review_max` is given and the diff fits in it, prepare the review's folder (and, when
/// `scan`, the outside scanners' own copy of the files, piece G). Nothing lands
/// here. The check repository is removed in every case.
#[allow(clippy::too_many_arguments)]
pub fn check_blocking(
    mirror: &Path,
    file: &Path,
    relay_dir: &Path,
    team: &str,
    seq: i64,
    id: &str,
    max_bytes: u64,
    allowed: Option<&[String]>,
    lock_wait: Duration,
    review_max: Option<u64>,
    scan: bool,
) -> Result<Checked, LandFail> {
    if !artifact_id_ok(id) {
        return Err(LandFail::Local("not an artifact id".into()));
    }
    let _iso = IsolatedGit::on();
    let deadline = Instant::now() + GIT_TIMEOUT;
    let base_ref = format!("{}{team}-{seq}", bundle::BASE_REF_PREFIX);
    let base = rgit_s(
        mirror,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{base_ref}^{{commit}}"),
        ],
        deadline,
    )
    .map_err(|_| LandFail::Refused(BundleRefusal::BaseMissing))?;
    let real = rgit_s(
        mirror,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{REAL_REF_PREFIX}{team}-{seq}^{{commit}}"),
        ],
        deadline,
    )
    .map_err(|_| LandFail::Unlandable(NO_REAL_BASE))?;
    if tree_of(mirror, &real, deadline)? != tree_of(mirror, &base, deadline)? {
        return Err(LandFail::Unlandable(NO_REAL_BASE));
    }
    let objects = std::fs::canonicalize(mirror.join("objects"))
        .map_err(|e| LandFail::Local(format!("the mirror's objects: {e}")))?;
    let hex = super::worker::random_hex(8).map_err(LandFail::Local)?;
    let tmp = relay_dir.join(format!("check-{hex}"));
    let _folder = super::job::BundleFolder::register(&tmp);
    let mut review_dir: Option<PathBuf> = None;
    let mut scan_dir: Option<PathBuf> = None;
    let r = (|| {
        rgit(
            relay_dir,
            &[
                "init",
                "--bare",
                "--quiet",
                "--template=",
                "--object-format=sha1",
                "--",
                &tmp.display().to_string(),
            ],
            deadline,
        )
        .map_err(|e| LandFail::Local(format!("the check repository: {e:?}")))?;
        for (k, v) in [
            ("gc.auto", "0"),
            ("maintenance.auto", "false"),
            ("core.logAllRefUpdates", "false"),
        ] {
            rgit(&tmp, &["config", k, v], deadline)
                .map_err(|e| LandFail::Local(format!("the check repository: {e:?}")))?;
        }
        let alt = tmp.join("objects/info");
        std::fs::create_dir_all(&alt)
            .and_then(|_| {
                std::fs::write(alt.join("alternates"), format!("{}\n", objects.display()))
            })
            .map_err(|e| LandFail::Local(format!("the check repository: {e}")))?;
        let checked = bundle::check_result(&tmp, file, &base, team, seq, max_bytes)
            .map_err(LandFail::Refused)?;
        let tip = checked.tip.clone();
        let raw = rgit(
            &tmp,
            &[
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--end-of-options",
                &base,
                &tip,
            ],
            deadline,
        )
        .map_err(|e| LandFail::Local(format!("the changed paths: {e:?}")))?;
        let changes = parse_raw_diff(&raw).map_err(LandFail::Local)?;
        let verdict = verdict_of(&changes, allowed);
        let paths: Vec<String> = changes.iter().map(|c| c.path.clone()).collect();
        let grafted = graft(&tmp, &base, &real, &tip, (team, seq))?;
        // The diff the reviewer reads (text; binary files named only), and the result's
        // files for its read-only tools.
        let mut diff = None;
        if let Some(max) = review_max {
            // Read at most `max` + 1 bytes: a longer diff is not reviewed (and never held in
            // memory whole).
            let d = rgit_capped(
                &tmp,
                &[
                    "-c",
                    "core.quotePath=false",
                    "diff-tree",
                    "-r",
                    "-p",
                    "--no-color",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--end-of-options",
                    &base,
                    &tip,
                ],
                deadline,
                max,
            )?;
            if let Some(d) = d {
                diff = Some(String::from_utf8_lossy(&d).into_owned());
                let dir = relay_dir.join(format!(
                    "review-{}",
                    super::worker::random_hex(6).map_err(LandFail::Local)?
                ));
                review_dir = Some(dir.clone());
                prepare_tree(&tmp, &tip, &dir, deadline)?;
            }
        }
        // Piece G: the scanners' own copy (never the review's: a tool's leftovers there would
        // be read by the reviewer), made even when no review runs or the diff is too long.
        if scan {
            let dir = relay_dir.join(format!(
                "scan-{}",
                super::worker::random_hex(6).map_err(LandFail::Local)?
            ));
            scan_dir = Some(dir.clone());
            prepare_tree(&tmp, &tip, &dir, deadline)?;
        }
        let held = held_ref(id);
        super::remote::MirrorLock::with_stop(
            mirror,
            lock_wait,
            || false,
            || {
                let deadline = Instant::now() + GIT_TIMEOUT;
                let tmp_s = tmp.display().to_string();
                let spec = format!("+{grafted}:{held}");
                rgit(
                    mirror,
                    &[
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
                        &tmp_s,
                        &spec,
                    ],
                    deadline,
                )
                .map_err(|e| LandFail::Local(format!("the held ref: {e:?}")))?;
                let got = rgit_s(
                    mirror,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        "--end-of-options",
                        &held,
                    ],
                    deadline,
                )
                .map_err(|e| LandFail::Local(format!("the held ref: {e:?}")))?;
                if got != grafted {
                    return Err(LandFail::Local(
                        "the held ref does not hold the checked tip".into(),
                    ));
                }
                // The unused-mirror cleanup keeps a mirror holding held results too.
                super::remote::mark_landed(mirror)
                    .map_err(|e| LandFail::Local(format!("the mirror's landing mark: {e}")))
            },
        )
        .map_err(|_| LandFail::Local("the mirror is in use".into()))??;
        Ok(Checked {
            tip: grafted,
            verdict,
            paths,
            diff,
            review_dir: review_dir.clone(),
            scan_dir: scan_dir.clone(),
        })
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    if r.is_err() {
        for d in review_dir.iter().chain(scan_dir.iter()) {
            let _ = std::fs::remove_dir_all(d);
        }
    }
    r
}

/// Stage M4l C-R4: git's output in `dir`, read up to `cap` + 1 bytes: Ok(None) when it is
/// longer than `cap` (git is stopped), Err when git fails or passes `deadline`. Never more
/// than `cap` + 1 bytes are held.
pub fn rgit_capped(
    dir: &Path,
    args: &[&str],
    deadline: Instant,
    cap: u64,
) -> Result<Option<Vec<u8>>, LandFail> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    let fail = |e: String| LandFail::Local(format!("the diff: {e}"));
    let mut cmd = git_command(dir);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    let mut child = cmd.spawn().map_err(|e| fail(e.to_string()))?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let watch = std::thread::spawn(move || {
        let wait = deadline.saturating_duration_since(Instant::now());
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(wait) {
            super::worker::claude::kill_group(pid);
        }
    });
    let mut out = Vec::new();
    let read = child
        .stdout
        .take()
        .map(|s| s.take(cap.saturating_add(1)).read_to_end(&mut out));
    let over = out.len() as u64 > cap;
    if over {
        super::worker::claude::kill_group(pid);
    }
    let status = child.wait();
    drop(tx);
    let _ = watch.join();
    if over {
        return Ok(None);
    }
    match (read, status) {
        (Some(Ok(_)), Ok(s)) if s.success() && Instant::now() < deadline => Ok(Some(out)),
        _ => Err(fail("git failed or did not finish in time".into())),
    }
}

/// The result's files at `tip` of the check repository `repo` into `dir/tree` (a new private
/// folder): `read-tree` into a private index, `checkout-index` with `core.symlinks=false` (a
/// link becomes a plain file holding its target), no `.git` in it.
fn prepare_tree(repo: &Path, tip: &str, dir: &Path, deadline: Instant) -> Result<(), LandFail> {
    let local = |e: String| LandFail::Local(format!("the review's files: {e}"));
    super::job::private_dir(dir).map_err(local)?;
    let tree = dir.join("tree");
    std::fs::create_dir(&tree).map_err(|e| local(e.to_string()))?;
    let index = dir.join("index");
    let wt = format!("--work-tree={}", tree.display());
    for args in [
        vec!["-c", "core.symlinks=false", "read-tree", tip],
        vec![
            wt.as_str(),
            "-c",
            "core.symlinks=false",
            "-c",
            "core.bare=false",
            "checkout-index",
            "-a",
            "-f",
        ],
    ] {
        let mut cmd = git_command(repo);
        cmd.env("GIT_INDEX_FILE", &index).args(&args);
        let out = run_git(cmd, None, deadline).map_err(|e| local(String::from(e)))?;
        if !out.status.success() {
            return Err(local(
                String::from_utf8_lossy(&out.stderr)
                    .chars()
                    .take(300)
                    .collect(),
            ));
        }
    }
    let _ = std::fs::remove_file(&index);
    Ok(())
}

/// Stage M4l C-R2: what [`checkpoint_tree_blocking`] found.
#[derive(Debug)]
pub enum Checkpoint {
    /// Its plain files are in `<folder>/tree` (`folder` is a new `run-<hex>` in the relay's
    /// folder, 0700; the caller removes it).
    Ready(PathBuf),
    /// Not run: it changes execution-granting files (marks), or files outside the allowed
    /// paths. Nothing was written.
    NotRun(marks::Verdict),
}

/// Stage M4l C-R2: check the checkpoint bundle `file` exactly as a result is checked
/// ([`check_blocking`]: the task's exported base, a check repository borrowing the mirror's
/// objects, `bundle::check_result`, marks and allowed paths against that base), then, when it
/// has no mark and nothing outside the allowed paths, write its files into a throwaway folder
/// (no `.git`, links as plain files, no hooks, filters or submodules: the same way the review's
/// tree is made). Nothing is kept in the mirror. Blocking.
pub fn checkpoint_tree_blocking(
    mirror: &Path,
    file: &Path,
    relay_dir: &Path,
    (team, seq): (&str, i64),
    max_bytes: u64,
    allowed: Option<&[String]>,
) -> Result<Checkpoint, LandFail> {
    let _iso = IsolatedGit::on();
    let deadline = Instant::now() + GIT_TIMEOUT;
    let base = rgit_s(
        mirror,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{}{team}-{seq}^{{commit}}", bundle::BASE_REF_PREFIX),
        ],
        deadline,
    )
    .map_err(|_| LandFail::Refused(BundleRefusal::BaseMissing))?;
    let objects = std::fs::canonicalize(mirror.join("objects"))
        .map_err(|e| LandFail::Local(format!("the mirror's objects: {e}")))?;
    let hex = super::worker::random_hex(8).map_err(LandFail::Local)?;
    let tmp = relay_dir.join(format!("check-{hex}"));
    let _folder = super::job::BundleFolder::register(&tmp);
    let run_dir = relay_dir.join(format!("{}{hex}", super::checks::RUN_PREFIX));
    let r = (|| {
        rgit(
            relay_dir,
            &[
                "init",
                "--bare",
                "--quiet",
                "--template=",
                "--object-format=sha1",
                "--",
                &tmp.display().to_string(),
            ],
            deadline,
        )
        .map_err(|e| LandFail::Local(format!("the check repository: {e:?}")))?;
        for (k, v) in [
            ("gc.auto", "0"),
            ("maintenance.auto", "false"),
            ("core.logAllRefUpdates", "false"),
        ] {
            rgit(&tmp, &["config", k, v], deadline)
                .map_err(|e| LandFail::Local(format!("the check repository: {e:?}")))?;
        }
        let alt = tmp.join("objects/info");
        std::fs::create_dir_all(&alt)
            .and_then(|_| {
                std::fs::write(alt.join("alternates"), format!("{}\n", objects.display()))
            })
            .map_err(|e| LandFail::Local(format!("the check repository: {e}")))?;
        let checked = bundle::check_result(&tmp, file, &base, team, seq, max_bytes)
            .map_err(LandFail::Refused)?;
        let raw = rgit(
            &tmp,
            &[
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--end-of-options",
                &base,
                &checked.tip,
            ],
            deadline,
        )
        .map_err(|e| LandFail::Local(format!("the changed paths: {e:?}")))?;
        let changes = parse_raw_diff(&raw).map_err(LandFail::Local)?;
        let verdict = verdict_of(&changes, allowed);
        if !verdict.marks.is_empty() || !verdict.outside_allowed.is_empty() {
            return Ok(Checkpoint::NotRun(verdict));
        }
        prepare_tree(&tmp, &checked.tip, &run_dir, deadline)?;
        Ok(Checkpoint::Ready(run_dir.clone()))
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    if r.is_err() {
        super::checks::remove_tree(&run_dir);
    }
    r
}

/// Stage M4l C-R4: land the held result `id` (blocking, the mirror's lock held): its branch at
/// the held tip ([`make_branch`]), then the held ref removed. Ok((branch, tip, reused)).
pub fn land_held_blocking(
    mirror: &Path,
    id: &str,
    team: &str,
    seq: i64,
    hexes: &[String],
    lock_wait: Duration,
) -> Result<(String, String, bool), LandFail> {
    let _iso = IsolatedGit::on();
    let held = held_ref(id);
    super::remote::MirrorLock::with_stop(
        mirror,
        lock_wait,
        || false,
        || {
            let deadline = Instant::now() + GIT_TIMEOUT;
            let tip = rgit_s(
                mirror,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &format!("{held}^{{commit}}"),
                ],
                deadline,
            )
            .map_err(|_| LandFail::Unlandable(HELD_GONE))?;
            super::remote::mark_landed(mirror)
                .map_err(|e| LandFail::Local(format!("the mirror's landing mark: {e}")))?;
            let (branch, again) = make_branch(mirror, &tip, team, seq, hexes, deadline)?;
            let _ = rgit(
                mirror,
                &["update-ref", "-d", "--no-deref", &held, &tip],
                Instant::now() + bundle::CLEANUP_TIMEOUT,
            );
            super::remote::touch_used(mirror);
            Ok((branch, tip, again))
        },
    )
    .map_err(|_| LandFail::Local("the mirror is in use".into()))?
}

/// Stage M4l C-R4 review: undo a landing the server refused by its rule (blocking, the mirror's
/// lock held): the held ref of result `id` back at `tip`, then the branch `branch` (a name under
/// `refs/heads/`) removed while it is still at `tip`.
pub fn unland_blocking(
    mirror: &Path,
    id: &str,
    branch: &str,
    tip: &str,
    lock_wait: Duration,
) -> Result<(), String> {
    let _iso = IsolatedGit::on();
    let held = held_ref(id);
    let full = format!("refs/heads/{branch}");
    super::remote::MirrorLock::with_stop(
        mirror,
        lock_wait,
        || false,
        || {
            let deadline = Instant::now() + GIT_TIMEOUT;
            rgit(mirror, &["update-ref", "--no-deref", &held, tip], deadline)
                .map_err(|e| format!("the held ref: {e:?}"))?;
            rgit(
                mirror,
                &["update-ref", "-d", "--no-deref", &full, tip],
                deadline,
            )
            .map_err(|e| format!("the branch: {e:?}"))?;
            Ok(())
        },
    )
    .map_err(|_| "the mirror is in use".to_string())?
}

/// Stage M4l C-R4: the reason when a held result's ref is no longer in the mirror.
pub const HELD_GONE: &str = "the held result is no longer on the issuer's computer";

/// Stage M4l C-R4: remove the held ref of result `id` (blocking; missing is fine).
pub fn drop_held_blocking(mirror: &Path, id: &str, lock_wait: Duration) -> Result<(), String> {
    let _iso = IsolatedGit::on();
    let held = held_ref(id);
    super::remote::MirrorLock::with_stop(
        mirror,
        lock_wait,
        || false,
        || {
            rgit(
                mirror,
                &["update-ref", "-d", "--no-deref", &held],
                Instant::now() + GIT_TIMEOUT,
            )
            .map(|_| ())
            .map_err(|e| format!("{e:?}"))
        },
    )
    .map_err(|_| "the mirror is in use".to_string())?
}

/// Why an export stopped.
#[derive(Debug)]
enum ExportFail {
    Fetch(FetchError),
    Bundle(BundleRefusal),
    Local(String),
    /// The scanner stopped the base tree (the real base commit, the fixed reason: a secret
    /// pattern, or too large to scan).
    Secret(String, &'static str),
}

/// An exported base: the real commit, the synthetic one sent, the bundle file.
struct Exported {
    real: String,
    synthetic: String,
    file: PathBuf,
}

/// A blocking export: the base fetched into the mirror (own git jobs' fetch, under the mirror's
/// lock), then the base bundle written by [`bundle::make_base`] without user configuration.
/// `created` is the task's creation time (Unix seconds), the synthetic commit's date.
#[allow(clippy::too_many_arguments)]
fn export_blocking(
    mirror: &Path,
    entry: &RemoteEntry,
    base_ref: Option<&str>,
    team: &str,
    seq: i64,
    created: u64,
    out: &Path,
    limits: &NetLimits,
) -> Result<Exported, ExportFail> {
    let task = format!("relay-{team}-{seq}");
    super::remote::MirrorLock::with_stop(
        mirror,
        limits.lock_wait,
        || false,
        || {
            let commit = super::remote::fetch_base(mirror, entry, base_ref, &task, limits)
                .map_err(ExportFail::Fetch)?;
            let _iso = IsolatedGit::on();
            // No history leaves this computer: one parentless commit with the base's tree,
            // scanned for secrets as a whole tree, is what the bundle holds. The real commit
            // is recorded beside it for the landing.
            let made = (|| {
                let deadline = Instant::now() + GIT_TIMEOUT;
                let synthetic = synthetic_base(mirror, &commit, team, seq, created, deadline)
                    .map_err(ExportFail::Bundle)?;
                let msg = synthetic_message(team, seq);
                scan_base(
                    mirror,
                    &synthetic,
                    &commit,
                    &msg,
                    super::remote::MAX_SCAN_BYTES,
                    deadline,
                )?;
                let file = bundle::make_base(
                    mirror,
                    &synthetic,
                    &format!("{team}-{seq}"),
                    out,
                    limits.checkout_max_bytes,
                )
                .map_err(ExportFail::Bundle)?;
                let real_ref = format!("{REAL_REF_PREFIX}{team}-{seq}");
                if let Err(e) = rgit(
                    mirror,
                    &["update-ref", "--no-deref", &real_ref, &commit],
                    deadline,
                ) {
                    let _ = std::fs::remove_file(&file);
                    return Err(ExportFail::Local(format!("the real base ref: {e:?}")));
                }
                Ok(Exported {
                    real: commit.clone(),
                    synthetic,
                    file,
                })
            })();
            // The fetch's own task ref is not needed once the base refs hold the commits.
            let _ = rgit(
                mirror,
                &[
                    "update-ref",
                    "-d",
                    "--no-deref",
                    &format!("refs/cosmea/task/{task}"),
                ],
                Instant::now() + bundle::CLEANUP_TIMEOUT,
            );
            made
        },
    )
    .map_err(|_| ExportFail::Local("the mirror is in use".into()))?
}

/// The relay's working state in its task.
struct Worker {
    r: Relay,
    dir: PathBuf,
    state: State,
    /// Things logged once (`what key`).
    said: HashSet<String>,
    /// Exports that ended for this process (refused, finished): not tried again until restart.
    export_done: HashSet<String>,
    /// Tasks to look at again after [`RETRY`], and how many local failures each step had.
    retry: BTreeSet<(String, i64)>,
    tries: HashMap<String, u32>,
    /// The runner's stop: no upload starts once it is set.
    shutdown: watch::Receiver<bool>,
    /// Results whose landing failed [`LAND_LOCAL_MAX`] times for a local reason (until restart).
    gave_up: HashSet<String>,
    /// Stage M4l C-R4: the listed SHA-256 of results being landed (the record names it).
    shas: HashMap<String, String>,
    /// Stage M4l C-R4: failed posts of landing records (given up at [`RECORD_MAX`], until
    /// restart).
    record_tries: RecordTries,
    /// Stage M4l C-R2: the check running now (one container at a time per runner); it stays
    /// unfinished until its container is confirmed gone or removal gives up. True at its end:
    /// its folder was kept.
    check_job: Option<tokio::task::JoinHandle<bool>>,
    /// Stage M4l C-R5: the task of the check running now and its wake ([`super::checks::Job`]).
    check_wake: Option<((String, i64), Arc<tokio::sync::Notify>)>,
    /// Stage M4l C-R5: checks whose claim this process sent and got no answer for (every send:
    /// no answer, a 5xx or `in_progress`), by (team, task, check) (check ids are per team). A
    /// `running` check claimed by this runner's uid is claimed again only when it is here: not
    /// one another process with the same token claimed, nor one claimed before a restart (the
    /// server expires those). Taken out once a claim gets an answer.
    checks_unanswered: HashSet<(String, i64, i64)>,
    /// Stage M4l C-R5: chosen once at relay start, part of every claim key
    /// ([`super::checks::claim_key`]): another process with the same token claims under another
    /// key, so the server never replays this process's claim answer to it.
    claim_salt: String,
    /// Stage M4l C-R2: check containers and throwaway folders an earlier run (or a check whose
    /// container was not confirmed gone) may have left are still to be cleared
    /// ([`Worker::clear_leftovers`]).
    leftovers_due: bool,
}

/// Most landings of one result that fail for a local reason before the relay stops trying it
/// in this process.
pub const LAND_LOCAL_MAX: u32 = 10;

/// The status of a landing the relay gave up on after [`LAND_LOCAL_MAX`] local failures.
pub const LANDING_FAILED_HERE: &str = "landing failed on this computer";

/// Why a landing failed on the issuer's computer (a fixed class: never a path or OS text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalCause {
    /// Files, git, the mirror's lock, no free branch name, ...
    DiskOrGit,
    /// The relay's bundle folder is not private.
    NotPrivate,
    /// git is older than a result check needs.
    GitTooOld,
}

impl LocalCause {
    /// The fixed text of the note.
    pub fn text(self) -> &'static str {
        match self {
            LocalCause::DiskOrGit => "disk or git error on the issuer's computer",
            LocalCause::NotPrivate => "the relay's folder on the issuer's computer is not private",
            LocalCause::GitTooOld => {
                "git on the issuer's computer is too old (git 2.46 or newer is needed)"
            }
        }
    }
}

/// The local cause of a refusal that is this computer's fault rather than the result's (a
/// file error, a folder that is not private, git too old); None for a refusal of the result.
/// Pure.
pub fn local_cause_of(r: &BundleRefusal) -> Option<LocalCause> {
    match r {
        BundleRefusal::Io(_) => Some(LocalCause::DiskOrGit),
        BundleRefusal::NotPrivate => Some(LocalCause::NotPrivate),
        BundleRefusal::GitTooOld => Some(LocalCause::GitTooOld),
        _ => None,
    }
}

/// Whether the `tries`-th local failure of one result's landing ends the tries in this process.
/// Pure.
pub fn land_local_gives_up(tries: u32) -> bool {
    tries >= LAND_LOCAL_MAX
}

/// The one note on a result the relay gave up landing (fixed text; `id` is a checked artifact
/// id).
pub fn land_failed_note(id: &str, cause: LocalCause) -> String {
    format!(
        "The issuer's runner could not land result artifact {id} after {LAND_LOCAL_MAX} tries: {}. It tries again only after that runner restarts. Nothing from it entered the issuer's repository.",
        cause.text()
    )
}

/// Run the relay until `shutdown` (or the runner drops the sender): a sweep at start and every
/// [`RESWEEP`], and the tasks the change stream names (`(team, seq)`) as they come.
pub async fn run(
    r: Relay,
    rx: mpsc::UnboundedReceiver<(String, i64)>,
    shutdown: watch::Receiver<bool>,
) {
    let dir = r.work_dir.join(RELAY_DIR);
    let ready = super::job::private_dir(&r.work_dir).and_then(|_| super::job::private_dir(&dir));
    if let Err(e) = ready {
        r.log
            .error(format!("bundle relay off: its folder cannot be made: {e}"));
        return;
    }
    let state = match load_state(&dir) {
        Ok(s) => s,
        Err(e) => {
            let line = state_unreadable(&dir.join(STATE_FILE), &e);
            r.log.error(&line);
            r.status.lock().unwrap_or_else(|e| e.into_inner()).relay_off = Some(line);
            return;
        }
    };
    let mut w = Worker {
        r,
        dir,
        state,
        said: HashSet::new(),
        export_done: HashSet::new(),
        retry: BTreeSet::new(),
        tries: HashMap::new(),
        shutdown: shutdown.clone(),
        gave_up: HashSet::new(),
        shas: HashMap::new(),
        record_tries: RecordTries::default(),
        check_job: None,
        check_wake: None,
        checks_unanswered: HashSet::new(),
        claim_salt: super::checks::process_salt(),
        leftovers_due: true,
    };
    w.count_held();
    w.start_checks().await;
    w.serve(rx, shutdown).await;
    // Stage M4l C-R2: a running check saw the stop too: its container is stopped and removed
    // before the relay ends (bounded).
    if let Some(j) = w.check_job.take() {
        let _ = tokio::time::timeout(Duration::from_secs(60), j).await;
    }
}

impl Worker {
    /// Stage M4l C-R2: the check spec gets this user's ids, then check containers and
    /// throwaway folders an earlier run left are cleared (in every isolation mode).
    async fn start_checks(&mut self) {
        if let Some(spec) = self.r.checks.clone() {
            let got = tokio::task::spawn_blocking(move || {
                let mut spec = spec;
                (spec.uid, spec.gid) = super::isolation::current_ids()?;
                Ok::<_, String>(spec)
            })
            .await
            .unwrap_or_else(|_| Err("the check start did not finish".into()));
            match got {
                Ok(spec) => self.r.checks = Some(spec),
                Err(e) => {
                    self.r
                        .log
                        .error(format!("checks off: this user's ids are unknown: {e}"));
                    self.r.checks = None;
                }
            }
        }
        self.clear_leftovers().await;
    }

    /// A finished check job taken (its end awaited): one that kept its folder makes the
    /// leftovers due. An unfinished one stays.
    async fn take_finished_check_job(&mut self) {
        if self.check_job.as_ref().is_some_and(|j| j.is_finished()) {
            if let Some(j) = self.check_job.take() {
                if j.await.unwrap_or(true) {
                    self.leftovers_due = true;
                }
            }
        }
    }

    /// Stage M4l C-R2: leftover check containers are reaped FIRST; only when that worked are
    /// the throwaway folders (`run-*`) removed, so that no folder is removed while a container
    /// may still write into it. When reaping fails (docker unreachable, or checks off here
    /// while folders are left) the folders are kept until a later sweep (one log line). Never
    /// while a check job is unfinished (its container and folder are its own).
    async fn clear_leftovers(&mut self) {
        if !self.leftovers_due || self.check_job.as_ref().is_some_and(|j| !j.is_finished()) {
            return;
        }
        let (dir, spec) = (self.dir.clone(), self.r.checks.clone());
        let got = tokio::task::spawn_blocking(move || {
            let reaped = match &spec {
                Some(s) => super::isolation::reap_checks(&super::checks::container_spec(s))?,
                None if !super::checks::has_leftovers(&dir) => 0,
                None => return Err("checks are off on this runner".to_string()),
            };
            Ok((reaped, super::checks::remove_leftovers(&dir)))
        })
        .await
        .unwrap_or_else(|_| Err("the check start did not finish".into()));
        match got {
            Ok((reaped, folders)) => {
                self.leftovers_due = false;
                self.said.remove("check leftovers");
                if reaped > 0 {
                    self.r.log.warn(format!(
                        "removed {reaped} check container(s) an earlier run of this runner left"
                    ));
                }
                if folders > 0 {
                    self.r.log.warn(format!(
                        "removed {folders} check folder(s) an earlier run of this runner left"
                    ));
                }
            }
            Err(e) => self.once(
                "check leftovers",
                format!(
                    "check containers not reaped: {e}; their folders are kept until a later sweep"
                ),
            ),
        }
    }

    async fn serve(
        &mut self,
        mut rx: mpsc::UnboundedReceiver<(String, i64)>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let w = self;
        let names: Vec<String> = w.r.remotes.iter().filter_map(|e| e.name.clone()).collect();
        w.r.log.info(format!(
        "bundle relay on for {}: exports this account's bundle task bases, reviews their results and lands clean ones locally (nothing is pushed; review {})",
        names.join(", "),
        if w.r.review.enabled { "on" } else { "off: every result is held for a person" }
    ));
        let mut next_sweep = tokio::time::Instant::now();
        loop {
            if tokio::time::Instant::now() >= next_sweep {
                // Stage M5b: while the server refuses this client the relay does nothing: its
                // steps would only use up their tries ([`TRIES`], [`RECORD_MAX`]) and give up
                // until a restart. What came in meanwhile is kept in `retry`.
                next_sweep = if w.r.api.too_old().is_some() {
                    tokio::time::Instant::now() + RETRY
                } else {
                    w.sweep().await;
                    // Refused during the sweep: its reads failed, so it is done again soon,
                    // not after the long wait.
                    let wait = if w.r.api.too_old().is_some() {
                        RETRY
                    } else {
                        RESWEEP
                    };
                    tokio::time::Instant::now() + wait
                };
            }
            let retry_at = tokio::time::Instant::now() + RETRY;
            let mut keys: BTreeSet<(String, i64)> = BTreeSet::new();
            tokio::select! {
                p = rx.recv() => match p {
                    Some(k) => { keys.insert(k); }
                    None => return,
                },
                _ = tokio::time::sleep_until(next_sweep) => continue,
                _ = tokio::time::sleep_until(retry_at), if !w.retry.is_empty() => {
                    keys.append(&mut w.retry);
                }
                _ = super::wait_true(&mut shutdown) => return,
            }
            while let Ok(k) = rx.try_recv() {
                keys.insert(k);
            }
            if w.r.api.too_old().is_some() {
                w.retry.append(&mut keys);
                continue;
            }
            for (team, seq) in keys {
                if *shutdown.borrow() {
                    return;
                }
                // Stage M4l C-R5: a row of the task whose check runs now (a `check.done`
                // among them) makes that check read its state at once.
                if let Some((_, wake)) = w
                    .check_wake
                    .as_ref()
                    .filter(|(k, _)| k.0 == team && k.1 == seq)
                {
                    wake.notify_one();
                }
                if seq == 0 {
                    w.sweep_team(&team).await;
                } else {
                    w.one(&team, seq).await;
                }
            }
        }
    }
}

impl Worker {
    fn key(team: &str, seq: i64) -> String {
        format!("{team}#{seq}")
    }

    fn once(&mut self, what: &str, text: String) {
        if self.said.insert(what.to_string()) {
            self.r.log.info(text);
        }
    }

    /// A local or network failure: looked at again after [`RETRY`], at most [`TRIES`] times
    /// per step (then at the next sweep).
    fn again(&mut self, team: &str, seq: i64, step: &str, why: String) {
        let k = format!("{step} {}", Self::key(team, seq));
        let n = self.tries.entry(k).or_insert(0);
        *n += 1;
        self.r
            .log
            .warn(format!("{team}#{seq}: {step} not done yet: {why}"));
        if *n <= TRIES {
            self.retry.insert((team.to_string(), seq));
        }
    }

    fn save(&self) {
        if let Err(e) = save_state(&self.dir, &self.state) {
            self.r
                .log
                .error(format!("bundle relay: its state file was not written: {e}"));
        }
        self.count_held();
    }

    /// The status count of held results, from the state (every save updates it).
    fn count_held(&self) {
        let n = held_count(&self.state);
        self.r
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .relay_held = n;
    }

    fn set_status(&self, team: &str, seq: i64, step: &str, result: &str) {
        self.set_status_tokens(team, seq, step, result, None)
    }

    /// [`Self::set_status`] with the step's tokens (stage M4l C-R4: the review's usage).
    fn set_status_tokens(
        &self,
        team: &str,
        seq: i64,
        step: &str,
        result: &str,
        tokens: Option<i64>,
    ) {
        let mut st = self.r.status.lock().unwrap_or_else(|e| e.into_inner());
        let task = Self::key(team, seq);
        st.relay.retain(|e| !(e.task == task && e.step == step));
        st.relay.push(super::RelayStatus {
            task,
            step: step.into(),
            result: result.into(),
            at: super::log::utc_now(),
            tokens,
        });
        let over = st.relay.len().saturating_sub(STATUS_MAX);
        st.relay.drain(..over);
    }

    async fn post_note(&self, team: &str, seq: i64, text: &str) {
        let body = json!({ "kind": "note", "task": seq, "text": text });
        let r = self
            .r
            .api
            .post_json_authed(&format!("/v1/teams/{team}/posts"), &self.r.token, &body)
            .await;
        match r {
            Ok(r) if r.status.is_success() => {}
            Ok(r) => self.r.log.warn(format!(
                "{team}#{seq}: the relay's note was not posted: {}",
                explain(&r)
            )),
            Err(e) => self.r.log.warn(format!(
                "{team}#{seq}: the relay's note was not posted: {e}"
            )),
        }
    }

    /// Whether a landing note for result `id` is already on the board for this task (only
    /// asked when a landing was found from an earlier run). Unreadable: false (post again).
    async fn landing_note_posted(&self, team: &str, seq: i64, id: &str) -> bool {
        let r = self
            .r
            .api
            .get_authed(&format!("/v1/teams/{team}/posts"), &self.r.token)
            .await;
        let Ok(r) = r.map_err(|_| ()).and_then(|r| {
            if r.status.is_success() {
                Ok(r)
            } else {
                Err(())
            }
        }) else {
            return false;
        };
        let needle = format!("(result artifact {id})");
        r.body["posts"].as_array().is_some_and(|ps| {
            ps.iter().any(|p| {
                p["task"].as_i64() == Some(seq)
                    && p["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("Landed locally") && t.contains(&needle))
            })
        })
    }

    async fn sweep(&mut self) {
        // Stage M4l C-R4: held results and unfinished records, also of tasks no longer listed
        // (a cancelled task's held copy is removed here).
        self.follow_pending(None).await;
        // Stage M4l C-R2: a finished check job that kept its folder makes the leftovers due
        // again; they (and any left at the start) are cleared once no check job runs.
        self.take_finished_check_job().await;
        self.clear_leftovers().await;
        for team in self.r.teams.clone() {
            self.sweep_team(&team).await;
        }
    }

    /// Every open, in-review and worked-on task of `team` (at start, every [`RESWEEP`], and
    /// when the runner has read the change head: `(team, 0)` on the channel). Stage M4l C-R2:
    /// the worked-on ones (`claimed`, `blocked`) are listed so that a check requested while this
    /// runner was down is found (its change row came before the head this runner read). Still
    /// one list per team; the board cannot filter it by issuer or by open checks, so
    /// [`Self::view`] reads the checks (one request) of each worked-on task this account issued
    /// whose repository names a bundle remote here, and of no other.
    async fn sweep_team(&mut self, team: &str) {
        {
            let team = team.to_string();
            let path = format!(
                "/v1/teams/{team}/tasks?state=open,review,claimed,blocked&limit={}",
                super::LIST_LIMIT
            );
            let r = match self.r.api.get_authed(&path, &self.r.token).await {
                Ok(r) if r.status.is_success() => r,
                Ok(r) => {
                    self.r
                        .log
                        .warn(format!("bundle relay: {path}: {}", explain(&r)));
                    return;
                }
                Err(e) => {
                    self.r.log.warn(format!("bundle relay: {path}: {e}"));
                    return;
                }
            };
            let tasks: Vec<Value> = r.body["tasks"].as_array().cloned().unwrap_or_default();
            for t in tasks {
                // A task in review is read by itself: its submitted result is in the task view.
                let ours = t["issuer"].as_str() == Some(self.r.account.as_str())
                    && t["workspace"].as_str() == Some("bundle");
                match t["seq"].as_i64() {
                    Some(seq) if ours && t["state"] == "review" => self.one(&team, seq).await,
                    _ => self.view(&team, &t).await,
                }
            }
        }
    }

    async fn one(&mut self, team: &str, seq: i64) {
        let path = format!("/v1/teams/{team}/tasks/{seq}");
        match self.r.api.get_authed(&path, &self.r.token).await {
            Ok(r) if r.status.is_success() => {
                let t = r.body["task"].clone();
                if t["seq"].as_i64() == Some(seq) {
                    self.view(team, &t).await;
                }
            }
            Ok(r) if r.status == reqwest::StatusCode::NOT_FOUND => {}
            Ok(r) => self.again(team, seq, "reading the task", explain(&r)),
            Err(e) => self.again(team, seq, "reading the task", e),
        }
    }

    /// One task view: relayed only when this account issued it, its workspace is `bundle` and
    /// its repository names a `bundle = true` remote here. Only the result the task's review
    /// attempt named in its submit is landed, and only while the task is in review.
    async fn view(&mut self, team: &str, t: &Value) {
        let Some(seq) = t["seq"].as_i64().filter(|n| *n > 0) else {
            return;
        };
        if t["issuer"].as_str() != Some(self.r.account.as_str())
            || t["workspace"].as_str() != Some("bundle")
        {
            return;
        }
        let key = Self::key(team, seq);
        let repo = t["repository"].as_str().unwrap_or("");
        let Some(entry) = self
            .r
            .remotes
            .iter()
            .find(|e| e.bundle && e.name.as_deref() == Some(repo))
            .cloned()
        else {
            self.once(
                &format!("norepo {key}"),
                format!(
                    "{key}: its repository {:?} names no [[remote]] with bundle = true here: its base is not exported and its results are not landed by this runner",
                    crate::login::clean(repo)
                ),
            );
            return;
        };
        // Stage M4l C-R4: this task's held results and unfinished landing records.
        self.follow_pending(Some((team, seq))).await;
        let state = t["state"].as_str().unwrap_or("");
        if state == "open" && !t["baseReady"].as_bool().unwrap_or(false) {
            // Only branches this runner offers (`bundle_refs`): whoever may edit the task's
            // repository or base ref cannot make this runner send another branch.
            let base_ref = t["baseRef"].as_str().filter(|b| !b.is_empty());
            if entry.bundle_ref_allowed(base_ref) {
                self.export(team, seq, t, &entry).await;
            } else if !self.export_done.contains(&key) {
                // One note (kept in the state); an edit to an offered branch still exports.
                self.export_refused(team, seq, None, BASE_NOT_OFFERED).await;
                self.export_done.remove(&key);
            }
        }
        if let Some(id) = submitted_result(t) {
            self.land_submitted(team, seq, t, &entry, &id).await;
        }
        // Stage M4l C-R2: checks of the attempt working on it.
        if matches!(state, "claimed" | "blocked") {
            self.look_at_checks(team, seq, t, &entry).await;
        }
    }

    /// Stage M4l C-R2: the task's `requested` checks: refused at once when its remote names no
    /// `check`; left unclaimed when it names one but checks are off on this runner
    /// ([`super::checks::way_of`]); otherwise claimed, prepared and run (one at a time: a
    /// later one waits for [`RETRY`]).
    async fn look_at_checks(&mut self, team: &str, seq: i64, t: &Value, entry: &RemoteEntry) {
        let path = format!("/v1/teams/{team}/tasks/{seq}/checks");
        let checks = match self.r.api.get_authed(&path, &self.r.token).await {
            Ok(r) if r.status.is_success() => {
                r.body["checks"].as_array().cloned().unwrap_or_default()
            }
            Ok(r) => return self.again(team, seq, "reading the checks", explain(&r)),
            Err(e) => return self.again(team, seq, "reading the checks", e),
        };
        // Stage M4l C-R5: a check of this task no longer `running` (or gone) is no longer
        // taken over; one still `requested` is claimed as any other.
        let running: HashSet<i64> = checks
            .iter()
            .filter(|c| c["state"] == "running")
            .filter_map(|c| c["id"].as_i64())
            .collect();
        self.checks_unanswered
            .retain(|(tm, s, id)| tm != team || *s != seq || running.contains(id));
        for c in checks {
            // Stage M4l C-R5: also a `running` check this runner claimed whose claim this
            // process sent and got no answer for (`checks_unanswered`): the keyed claim sent
            // again gets its first answer back and the check runs.
            let ours = c["state"] == "running"
                && !self.r.runner_uid.is_empty()
                && c["claimedBy"]["runner"].as_str() == Some(self.r.runner_uid.as_str());
            let Some(id) = c["id"].as_i64().filter(|id| {
                c["state"] == "requested"
                    || (ours
                        && self
                            .checks_unanswered
                            .contains(&(team.to_string(), seq, *id)))
            }) else {
                continue;
            };
            use super::checks::Way;
            match super::checks::way_of(entry.check.is_some(), self.r.checks.is_some()) {
                Way::Refuse => {
                    if self.claim_check(team, seq, id).await {
                        let body = json!({ "state": "refused", "output": super::checks::NO_CHECK,
                                           "truncated": false, "durationMs": 0 });
                        self.post_check(team, seq, id, &body).await;
                    }
                    continue;
                }
                Way::Leave => {
                    self.once(
                        &format!("checks off {team}#{seq} {id}"),
                        format!(
                            "{team}#{seq}: check {id} is not taken: checks are off on this runner"
                        ),
                    );
                    continue;
                }
                Way::Run => {}
            }
            let Some(command) = entry.check.clone() else {
                continue;
            };
            if self.check_job.as_ref().is_some_and(|j| !j.is_finished()) {
                self.once(
                    &format!("check busy {team}#{seq} {id}"),
                    format!("{team}#{seq}: check {id} waits for the check running now"),
                );
                self.retry.insert((team.to_string(), seq));
                return;
            }
            // Piece D fix round: an earlier check's container may still be alive until the
            // leftovers are cleared (reaped first); no new check starts meanwhile. A finished
            // job is taken first (it may have kept its folder), then the leftovers cleared.
            self.take_finished_check_job().await;
            if self.leftovers_due {
                self.clear_leftovers().await;
            }
            if self.leftovers_due || self.check_job.is_some() {
                self.once(
                    &format!("check leftovers {team}#{seq} {id}"),
                    format!(
                        "{team}#{seq}: check {id} waits until the leftovers of earlier checks are removed"
                    ),
                );
                self.retry.insert((team.to_string(), seq));
                return;
            }
            if !self.claim_check(team, seq, id).await {
                continue;
            }
            let started = Instant::now();
            let cp = c["checkpoint"].as_str().unwrap_or("").to_string();
            match self.prepare_check(team, seq, t, entry, &cp).await {
                Ok(folder) => self.start_check(team, seq, id, folder, command),
                Err((state, text)) => {
                    self.r
                        .log
                        .info(format!("{team}#{seq}: check {id} not run: {state}"));
                    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                    let body = json!({ "state": state, "output": text, "truncated": false,
                                       "durationMs": ms });
                    self.post_check(team, seq, id, &body).await;
                }
            }
        }
    }

    /// Claim check `id`: false (one log line) when another runner has it or it is over.
    /// Stage M4l C-R5: keyed ([`super::checks::check_key`]) and sent again on no answer, so a
    /// lost answer is answered again instead of refused as already running. When every send
    /// got no answer, the check is noted in `checks_unanswered` and claimed again on a later
    /// pass even though the board shows it `running`.
    async fn claim_check(&mut self, team: &str, seq: i64, id: i64) -> bool {
        use super::checks::Resend;
        let path = format!("/v1/teams/{team}/tasks/{seq}/checks/{id}/claim");
        let (uid, salt) = (&self.r.runner_uid, &self.claim_salt);
        let key = super::checks::claim_key(uid, salt, (team, seq, id));
        let empty = json!({});
        let (api, token) = (&self.r.api, &self.r.token);
        let r = super::checks::post_keyed(api, token, &path, &empty, &key, Resend::short());
        let r = r.await;
        let at = (team.to_string(), seq, id);
        let unanswered = super::checks::send_again(&r);
        if unanswered {
            self.checks_unanswered.insert(at);
        } else {
            self.checks_unanswered.remove(&at);
        }
        match r {
            Ok(r) if r.status.is_success() => true,
            Ok(r) if unanswered => {
                self.again(team, seq, "claiming a check", explain(&r));
                false
            }
            Ok(r) => {
                // A refusal is answered again for 24 h: said once per check.
                self.once(
                    &format!("check not claimed {team}#{seq} {id}"),
                    format!("{team}#{seq}: check {id} not claimed: {}", explain(&r)),
                );
                false
            }
            Err(e) => {
                self.again(team, seq, "claiming a check", e);
                false
            }
        }
    }

    /// A result posted inside the relay's loop ("refused", "not run"): the short resend
    /// ([`super::checks::Resend::short`]) so the relay is not held up.
    async fn post_check(&self, team: &str, seq: i64, id: i64, body: &Value) {
        super::checks::post_result(
            &self.r.api,
            &self.r.token,
            &self.r.log,
            &self.r.runner_uid,
            (team, seq, id),
            body,
            super::checks::Resend::short(),
        )
        .await
    }

    /// The claimed check's checkpoint `cp` downloaded, verified and written into a throwaway
    /// folder. Err: (state, fixed text) to post.
    async fn prepare_check(
        &mut self,
        team: &str,
        seq: i64,
        t: &Value,
        entry: &RemoteEntry,
        cp: &str,
    ) -> Result<PathBuf, (&'static str, String)> {
        use super::checks::{bundle_refusal, LOCAL_FAILED, MARKED, NOT_LISTED, OUTSIDE};
        let local = || ("error", LOCAL_FAILED.to_string());
        let arts = self.artifacts(team, seq).await.map_err(|_| local())?;
        let listed = arts.iter().find(|a| {
            a["kind"] == "checkpoint"
                && a["id"].as_str() == Some(cp)
                && artifact_id_ok(cp)
                && a["storedAt"].as_str().is_some_and(|s| !s.is_empty())
        });
        let Some((size, sha)) =
            listed.and_then(|a| Some((a["size"].as_u64()?, a["sha256"].as_str()?.to_string())))
        else {
            return Err(("refused", NOT_LISTED.to_string()));
        };
        let mirror = self.mirror(entry).await.map_err(|_| local())?;
        let stored: Vec<Value> = arts
            .iter()
            .filter(|a| {
                a["kind"] != "base" || a["storedAt"].as_str().is_some_and(|s| !s.is_empty())
            })
            .cloned()
            .collect();
        match self.ensure_base(team, seq, &mirror, &stored).await {
            Ok(()) => {}
            Err(LandFail::Refused(r)) => return Err(bundle_refusal(&r)),
            Err(_) => return Err(local()),
        }
        let bdir = self.bundle_dir().map_err(|_| local())?;
        let hex = super::worker::random_hex(6).map_err(|_| local())?;
        let file = bdir.join(format!("checkpoint-{hex}.bundle"));
        let max = self.r.result_max;
        let got = self.download(team, seq, (cp, size, &sha), &file, max).await;
        let res = match got {
            Ok(()) => {
                let (m, f, rd, tm, allowed) = (
                    mirror.clone(),
                    file.clone(),
                    self.dir.clone(),
                    team.to_string(),
                    allowed_of(t),
                );
                tokio::task::spawn_blocking(move || {
                    checkpoint_tree_blocking(&m, &f, &rd, (&tm, seq), max, allowed.as_deref())
                })
                .await
                .unwrap_or_else(|_| Err(LandFail::Local("the check step did not finish".into())))
            }
            Err(Some(r)) => Err(LandFail::Refused(r)),
            Err(None) => Err(LandFail::Later),
        };
        let _ = std::fs::remove_file(&file);
        match res {
            Ok(Checkpoint::Ready(dir)) => Ok(dir),
            Ok(Checkpoint::NotRun(v)) if !v.marks.is_empty() => {
                Err(("refused", MARKED.to_string()))
            }
            Ok(Checkpoint::NotRun(_)) => Err(("refused", OUTSIDE.to_string())),
            Err(LandFail::Refused(BundleRefusal::Io(_))) => Err(local()),
            Err(LandFail::Refused(r)) => Err(bundle_refusal(&r)),
            Err(_) => Err(local()),
        }
    }

    /// Start the container of a prepared check on a task of its own.
    fn start_check(
        &mut self,
        team: &str,
        seq: i64,
        id: i64,
        folder: PathBuf,
        command: super::isolation::CheckCommand,
    ) {
        let Some(spec) = self.r.checks.clone() else {
            super::checks::remove_tree(&folder);
            return;
        };
        let launch = super::isolation::CheckLaunch::new(
            &spec.runner_id,
            &format!("{team}-{seq}"),
            &id.to_string(),
            command,
        );
        let launch = match launch {
            Ok(l) => l,
            Err(_) => {
                super::checks::remove_tree(&folder);
                let (api, token, log, tm, uid) = (
                    self.r.api.clone(),
                    self.r.token.clone(),
                    self.r.log.clone(),
                    team.to_string(),
                    self.r.runner_uid.clone(),
                );
                let resend = super::checks::Resend::long(self.shutdown.clone());
                self.check_job = Some(tokio::spawn(async move {
                    let body = json!({ "state": "error", "output": super::checks::LOCAL_FAILED,
                                       "truncated": false, "durationMs": 0 });
                    let at = (tm.as_str(), seq, id);
                    super::checks::post_result(&api, &token, &log, &uid, at, &body, resend).await;
                    false
                }));
                return;
            }
        };
        self.r
            .log
            .info(format!("{team}#{seq}: check {id} runs in a container"));
        let job = super::checks::Job {
            api: self.r.api.clone(),
            token: self.r.token.clone(),
            log: self.r.log.clone(),
            team: team.to_string(),
            seq,
            id,
            args: super::isolation::check_args(&spec, &launch),
            name: launch.name.clone(),
            spec: super::checks::container_spec(&spec),
            limit: Duration::from_secs(spec.limits.run_secs),
            folder,
            work_max: spec.limits.work_mb.saturating_mul(1024 * 1024),
            ids: (spec.uid, spec.gid),
            shutdown: self.shutdown.clone(),
            runner: self.r.runner_uid.clone(),
            wake: Arc::new(tokio::sync::Notify::new()),
        };
        self.check_wake = Some(((team.to_string(), seq), job.wake.clone()));
        self.check_job = Some(tokio::spawn(super::checks::drive(job)));
    }

    /// Whether the task is still in review naming `id` as its submitted result (read again
    /// right before the landing: a task rejected or cancelled meanwhile is not landed).
    async fn still_submitted(&self, team: &str, seq: i64, id: &str) -> bool {
        let path = format!("/v1/teams/{team}/tasks/{seq}");
        match self.r.api.get_authed(&path, &self.r.token).await {
            Ok(r) if r.status.is_success() => {
                submitted_result(&r.body["task"]).as_deref() == Some(id)
            }
            _ => false,
        }
    }

    /// The mirror holds this task's base ref, or it is brought in from the task's stored base
    /// artifact ([`adopt_base_blocking`]).
    async fn ensure_base(
        &mut self,
        team: &str,
        seq: i64,
        mirror: &Path,
        arts: &[Value],
    ) -> Result<(), LandFail> {
        let (m, r) = (
            mirror.to_path_buf(),
            format!("{}{team}-{seq}^{{commit}}", bundle::BASE_REF_PREFIX),
        );
        let has = tokio::task::spawn_blocking(move || {
            let _iso = IsolatedGit::on();
            rgit_s(
                &m,
                &["rev-parse", "--verify", "--quiet", "--end-of-options", &r],
                Instant::now() + GIT_TIMEOUT,
            )
            .is_ok()
        })
        .await
        .unwrap_or(false);
        if has {
            return Ok(());
        }
        let missing = || LandFail::Refused(BundleRefusal::BaseMissing);
        let a = arts
            .iter()
            .find(|a| a["kind"] == "base")
            .ok_or_else(missing)?;
        let (Some(id), Some(size), Some(sha)) = (
            a["id"].as_str().filter(|i| artifact_id_ok(i)),
            a["size"].as_u64(),
            a["sha256"].as_str(),
        ) else {
            return Err(missing());
        };
        let bdir = self.bundle_dir().map_err(LandFail::Local)?;
        let file = bdir.join(format!(
            "base-{}.bundle",
            super::worker::random_hex(6).map_err(LandFail::Local)?
        ));
        let max = self.r.net.checkout_max_bytes;
        let got = self.download(team, seq, (id, size, sha), &file, max).await;
        let res = match got {
            Ok(()) => {
                let (m, f, rd, tm, wait) = (
                    mirror.to_path_buf(),
                    file.clone(),
                    self.dir.clone(),
                    team.to_string(),
                    self.r.net.lock_wait,
                );
                tokio::task::spawn_blocking(move || {
                    adopt_base_blocking(&m, &f, &rd, &tm, seq, max, wait)
                })
                .await
                .unwrap_or_else(|_| Err(LandFail::Local("the base step did not finish".into())))
                .map(|commit| {
                    self.r.log.info(format!(
                        "{team}#{seq}: base {} brought into the mirror from the task's stored base",
                        &commit[..commit.len().min(12)]
                    ));
                })
            }
            Err(None) => Err(LandFail::Later),
            Err(Some(BundleRefusal::Io(_))) => Err(missing()),
            Err(Some(r)) => Err(LandFail::Refused(r)),
        };
        let _ = std::fs::remove_file(&file);
        res
    }

    /// Both bases a landing needs in the mirror: the synthetic one the result was made on
    /// (`refs/cosmea/base/…`, brought in from the task's fully stored base artifact when
    /// missing) and the real commit it stands for (`refs/cosmea/basereal/…`, recorded by the
    /// export; on a runner that did not export, or a mirror made again, found by
    /// [`find_real_blocking`]).
    async fn ensure_bases(
        &mut self,
        team: &str,
        seq: i64,
        mirror: &Path,
        arts: &[Value],
        entry: &RemoteEntry,
        t: &Value,
    ) -> Result<(), LandFail> {
        let stored: Vec<Value> = arts
            .iter()
            .filter(|a| {
                a["kind"] != "base" || a["storedAt"].as_str().is_some_and(|s| !s.is_empty())
            })
            .cloned()
            .collect();
        self.ensure_base(team, seq, mirror, &stored).await?;
        let (m, r) = (
            mirror.to_path_buf(),
            format!("{REAL_REF_PREFIX}{team}-{seq}^{{commit}}"),
        );
        let has = tokio::task::spawn_blocking(move || {
            let _iso = IsolatedGit::on();
            rgit_s(
                &m,
                &["rev-parse", "--verify", "--quiet", "--end-of-options", &r],
                Instant::now() + GIT_TIMEOUT,
            )
            .is_ok()
        })
        .await
        .unwrap_or(false);
        if has {
            return Ok(());
        }
        let base_ref = t["baseRef"]
            .as_str()
            .filter(|b| !b.is_empty())
            .map(String::from);
        let (m, e, limits, tm) = (
            mirror.to_path_buf(),
            entry.clone(),
            self.r.net.clone(),
            team.to_string(),
        );
        let real = tokio::task::spawn_blocking(move || {
            find_real_blocking(&m, &e, base_ref.as_deref(), &tm, seq, &limits)
        })
        .await
        .unwrap_or_else(|_| Err(LandFail::Local("the base search did not finish".into())))?;
        self.r.log.info(format!(
            "{team}#{seq}: real base {} found on the remote for the stored base",
            &real[..real.len().min(12)]
        ));
        Ok(())
    }

    async fn artifacts(&self, team: &str, seq: i64) -> Result<Vec<Value>, String> {
        let r = self
            .r
            .api
            .get_authed(
                &format!("/v1/teams/{team}/tasks/{seq}/artifacts"),
                &self.r.token,
            )
            .await?;
        if !r.status.is_success() {
            return Err(explain(&r));
        }
        Ok(r.body["artifacts"].as_array().cloned().unwrap_or_default())
    }

    async fn mirror(&self, entry: &RemoteEntry) -> Result<PathBuf, String> {
        let (cache, e) = (self.r.work_dir.join(CACHE_DIR), entry.clone());
        tokio::task::spawn_blocking(move || {
            let p = cache.join(e.mirror_name());
            super::remote::MirrorLock::with(&p, || super::remote::ensure_mirror(&cache, &e))
        })
        .await
        .unwrap_or_else(|_| Err("the mirror step did not finish".into()))
    }

    fn bundle_dir(&self) -> Result<PathBuf, String> {
        let d = self.dir.join("bundles");
        bundle::private_bundle_dir(&d).map_err(|r| r.reason().to_string())?;
        Ok(d)
    }

    async fn export(&mut self, team: &str, seq: i64, t: &Value, entry: &RemoteEntry) {
        let key = Self::key(team, seq);
        if self.export_done.contains(&key)
            || self
                .state
                .exported
                .get(&key)
                .is_some_and(|e| e.artifact.is_some())
        {
            return;
        }
        // Already stored (by an earlier run, or before the state file was written): nothing.
        let arts = match self.artifacts(team, seq).await {
            Ok(a) => a,
            Err(e) => return self.again(team, seq, "the base export", e),
        };
        if let Some(a) = arts.iter().find(|a| a["kind"] == "base") {
            let id = a["id"].as_str().unwrap_or("").to_string();
            let e = self.state.exported.entry(key.clone()).or_default();
            e.artifact = Some(id);
            self.save();
            return;
        }
        let mirror = match self.mirror(entry).await {
            Ok(m) => m,
            Err(e) => return self.again(team, seq, "the base export", e),
        };
        let bdir = match self.bundle_dir() {
            Ok(d) => d,
            Err(e) => return self.again(team, seq, "the base export", e),
        };
        let out = bdir.join(format!(
            "base-{team}-{seq}-{}.bundle",
            super::worker::random_hex(4).unwrap_or_default()
        ));
        let base_ref = t["baseRef"]
            .as_str()
            .filter(|b| !b.is_empty())
            .map(String::from);
        let (m, e, o, limits, tm) = (
            mirror.clone(),
            entry.clone(),
            out.clone(),
            self.r.net.clone(),
            team.to_string(),
        );
        let created = created_secs(t);
        let res = tokio::task::spawn_blocking(move || {
            export_blocking(&m, &e, base_ref.as_deref(), &tm, seq, created, &o, &limits)
        })
        .await
        .unwrap_or_else(|_| Err(ExportFail::Local("the export did not finish".into())));
        let x = match res {
            Ok(x) => x,
            Err(f) => {
                let _ = std::fs::remove_file(&out);
                return self.export_failed(team, seq, f).await;
            }
        };
        let r = self.upload_base(team, seq, &x.real, &x.file).await;
        let _ = std::fs::remove_file(&x.file);
        match r {
            Ok(()) => {
                let e = self.state.exported.entry(key.clone()).or_default();
                e.synthetic = Some(x.synthetic);
                self.save();
                self.base_unchanged(team, seq, t).await;
            }
            Err(Some(reason)) => self.export_refused(team, seq, Some(x.real), reason).await,
            Err(None) => {}
        }
    }

    async fn export_failed(&mut self, team: &str, seq: i64, f: ExportFail) {
        let key = Self::key(team, seq);
        match f {
            ExportFail::Fetch(FetchError::RefMissing) => {
                self.export_refused(team, seq, None, "base ref not found on the remote")
                    .await
            }
            ExportFail::Fetch(FetchError::Rewritten(why)) => {
                self.export_done.insert(key.clone());
                self.r.log.error(format!(
                    "{key}: base not exported: {why}; remove that setting or use another URL in [[remote]]"
                ));
            }
            ExportFail::Fetch(other) => {
                self.again(team, seq, "the base export", format!("fetch: {other:?}"))
            }
            ExportFail::Bundle(r @ (BundleRefusal::Io(_) | BundleRefusal::NotPrivate)) => {
                self.again(team, seq, "the base export", format!("{r:?}"))
            }
            ExportFail::Bundle(r) => {
                self.r
                    .log
                    .warn(format!("{key}: base not exported: {} ({r:?})", r.reason()));
                self.export_refused(team, seq, None, r.reason()).await
            }
            ExportFail::Local(e) => self.again(team, seq, "the base export", e),
            ExportFail::Secret(real, reason) => {
                self.export_refused(team, seq, Some(real), reason).await
            }
        }
    }

    /// A base this runner will not export: one note per base commit and reason (kept in the
    /// state, so a restart does not post it again); tried again only after a restart.
    async fn export_refused(
        &mut self,
        team: &str,
        seq: i64,
        commit: Option<String>,
        reason: &'static str,
    ) {
        let key = Self::key(team, seq);
        self.export_done.insert(key.clone());
        let e = self.state.exported.entry(key.clone()).or_default();
        let same = e.refused.as_deref() == Some(reason) && (commit.is_none() || e.base == commit);
        e.refused = Some(reason.to_string());
        if commit.is_some() {
            e.base = commit;
        }
        self.save();
        self.set_status(team, seq, "export", "refused");
        if !same {
            self.r
                .log
                .info(format!("{key}: base not exported: {reason}"));
            self.post_note(team, seq, &export_refused_note(reason))
                .await;
        }
    }

    /// Upload the base bundle `file`. Err(Some(reason)): refused for good (a note follows);
    /// Err(None): nothing more now.
    async fn upload_base(
        &mut self,
        team: &str,
        seq: i64,
        commit: &str,
        file: &Path,
    ) -> Result<(), Option<&'static str>> {
        use sha2::{Digest, Sha256};
        let key = Self::key(team, seq);
        let max = self.r.net.checkout_max_bytes;
        let f = file.to_path_buf();
        let bytes = tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut b = Vec::new();
            std::fs::File::open(&f)
                .and_then(|h| h.take(max.saturating_add(1)).read_to_end(&mut b))
                .map(|_| b)
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|_| Err("the base could not be read".into()));
        let bytes = match bytes {
            Ok(b) => b,
            Err(e) => {
                self.again(team, seq, "the base export", e);
                return Err(None);
            }
        };
        if bytes.len() as u64 > max {
            return Err(Some("base bundle larger than the checkout limit"));
        }
        let hold = TEST_EXPORT_HOLD
            .lock()
            .ok()
            .and_then(|v| v.iter().find(|(s, _)| *s == self.r.api.server).map(|x| x.1));
        if let Some(d) = hold {
            let mut s = self.shutdown.clone();
            tokio::select! {
                _ = tokio::time::sleep(d) => {}
                _ = super::wait_true(&mut s) => {}
            }
        }
        // A runner stopping (or stopped meanwhile) starts no upload: the next start looks again.
        if *self.shutdown.borrow() {
            return Err(None);
        }
        let sha: String = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let n = bytes.len();
        let path = format!("/v1/teams/{team}/tasks/{seq}/artifacts/base");
        let r = tokio::time::timeout(
            GIT_TIMEOUT,
            self.r.api.upload_authed(&path, &self.r.token, &sha, bytes),
        )
        .await
        .unwrap_or_else(|_| Err("no answer in time".into()));
        let r = match r {
            Ok(r) => r,
            Err(e) => {
                self.again(team, seq, "the base export", e);
                return Err(None);
            }
        };
        if r.status.is_success() {
            let a = &r.body["artifact"];
            let id = a["id"].as_str().or(a.as_str()).unwrap_or("").to_string();
            let e = self.state.exported.entry(key.clone()).or_default();
            e.base = Some(commit.to_string());
            e.artifact = Some(id.clone());
            e.refused = None;
            self.save();
            self.set_status(team, seq, "export", "exported");
            self.r.log.info(format!(
                "{key}: base exported (commit {}, {n} bytes, artifact {})",
                &commit[..commit.len().min(12)],
                crate::login::clean(&id)
            ));
            return Ok(());
        }
        match r.error() {
            // The task ended meanwhile: nothing to export any more.
            "task_finished" => {
                self.export_done.insert(key.clone());
                self.r
                    .log
                    .info(format!("{key}: base not exported: the task is finished"));
            }
            // Another account's attempt is open: a later change row tries again.
            "task_held" => self.r.log.info(format!(
                "{key}: base not exported now: another account's attempt is open"
            )),
            _ => self.again(team, seq, "the base export", explain(&r)),
        }
        Err(None)
    }

    /// Land the result artifact `id` the task's review attempt named in its submit (once:
    /// a handled id is skipped). An artifact merely uploaded is never looked at.
    async fn land_submitted(
        &mut self,
        team: &str,
        seq: i64,
        t: &Value,
        entry: &RemoteEntry,
        id: &str,
    ) {
        if self.state.handled.contains_key(id) || self.gave_up.contains(id) {
            return;
        }
        let arts = match self.artifacts(team, seq).await {
            Ok(a) => a,
            Err(e) => return self.again(team, seq, "the landing", e),
        };
        let listed = arts.iter().find(|a| {
            a["kind"] == "result"
                && a["id"].as_str() == Some(id)
                && !a.get("storedAt").is_some_and(Value::is_null)
        });
        let Some((size, sha)) =
            listed.and_then(|a| Some((a["size"].as_u64()?, a["sha256"].as_str()?.to_string())))
        else {
            return self.again(
                team,
                seq,
                "the landing",
                format!("the submitted result {id} is not listed as stored"),
            );
        };
        self.shas.insert(id.to_string(), sha.clone());
        let mirror = match self.mirror(entry).await {
            Ok(m) => m,
            Err(e) => return self.again(team, seq, "the landing", e),
        };
        let res = self.ensure_bases(team, seq, &mirror, &arts, entry, t).await;
        if let Err(f) = res {
            self.landing_ended(team, seq, id, Err(f)).await;
            return;
        }
        let remote = entry.name.clone().unwrap_or_default();
        self.land_one(team, seq, &mirror, (id, size, &sha), t, &remote)
            .await;
    }

    /// Download into the private bundle folder (the listed size and SHA-256, the hard cap
    /// `max`). Err(Some(refusal)): the bytes are refused; Err(None): try again later.
    async fn download(
        &mut self,
        team: &str,
        seq: i64,
        (id, size, sha): (&str, u64, &str),
        file: &Path,
        max: u64,
    ) -> Result<(), Option<BundleRefusal>> {
        let mut sink = bundle::DownloadSink::create(file, size, sha, max).map_err(|r| match r {
            BundleRefusal::Io(e) => {
                self.again(team, seq, "the landing", e);
                None
            }
            r => Some(r),
        })?;
        let path = format!("/v1/teams/{team}/tasks/{seq}/artifacts/{id}");
        let deadline = tokio::time::Instant::now() + GIT_TIMEOUT;
        let res =
            tokio::time::timeout_at(deadline, self.r.api.download_authed(&path, &self.r.token))
                .await
                .unwrap_or_else(|_| Err("no answer in time".into()));
        let mut res = match res {
            Ok(Ok(res)) => res,
            Ok(Err(r)) if r.status == reqwest::StatusCode::NOT_FOUND => {
                // Replaced or removed meanwhile: nothing to land.
                return Err(Some(BundleRefusal::Io("gone".into())));
            }
            Ok(Err(r)) => {
                self.again(team, seq, "the landing", explain(&r));
                return Err(None);
            }
            Err(e) => {
                self.again(team, seq, "the landing", e);
                return Err(None);
            }
        };
        if res.content_length().is_some_and(|n| n > size) {
            return Err(Some(BundleRefusal::Oversize));
        }
        loop {
            let next = tokio::time::Instant::now() + DOWNLOAD_IDLE;
            match tokio::time::timeout_at(next.min(deadline), res.chunk()).await {
                Ok(Ok(Some(chunk))) => sink.write_chunk(&chunk).map_err(Some)?,
                Ok(Ok(None)) => break,
                Ok(Err(_)) | Err(_) => {
                    self.again(team, seq, "the landing", "the download was cut off".into());
                    return Err(None);
                }
            }
        }
        sink.finish().map(|_| ()).map_err(Some)
    }

    /// Land one submitted result: download, read the task again (still in review naming it),
    /// check, hold it in the mirror, review, then land it or leave it held (stage M4l C-R4).
    async fn land_one(
        &mut self,
        team: &str,
        seq: i64,
        mirror: &Path,
        (id, size, sha): (&str, u64, &str),
        t: &Value,
        remote: &str,
    ) {
        let allowed = allowed_of(t);
        let key = Self::key(team, seq);
        let bdir = match self.bundle_dir() {
            Ok(d) => d,
            Err(e) => return self.again(team, seq, "the landing", e),
        };
        let file = bdir.join(format!(
            "result-{}.bundle",
            super::worker::random_hex(6).unwrap_or_default()
        ));
        let max = self.r.result_max;
        let got = self.download(team, seq, (id, size, sha), &file, max).await;
        let res = match got {
            Err(None) => Err(LandFail::Later),
            Err(Some(BundleRefusal::Io(_))) => {
                // Gone from the board: nothing to land and nothing to say.
                let _ = std::fs::remove_file(&file);
                self.state.handled.insert(
                    id.to_string(),
                    Handled {
                        task: key.clone(),
                        reason: Some("gone".into()),
                        at: now_secs(),
                        ..Handled::default()
                    },
                );
                self.save();
                return;
            }
            Err(Some(r)) => Err(LandFail::Refused(r)),
            Ok(()) if !self.still_submitted(team, seq, id).await => {
                // Rejected, reworked or cancelled meanwhile: not landed, nothing recorded (a
                // later submit names its own result).
                self.r.log.info(format!(
                    "{key}: result {id} not landed: the task is no longer in review with it"
                ));
                Err(LandFail::Later)
            }
            Ok(()) => {
                let (m, f, rd, tm, idc, max, wait) = (
                    mirror.to_path_buf(),
                    file.clone(),
                    self.dir.clone(),
                    team.to_string(),
                    id.to_string(),
                    self.r.result_max,
                    self.r.net.lock_wait,
                );
                // The diff and the files are prepared only for a review that will run.
                let review_max = self
                    .r
                    .review
                    .enabled
                    .then_some(self.r.review.max_diff_bytes);
                // Piece G: the scanners' copy only when they are on for this remote.
                let scan = self.scans_on(remote);
                tokio::task::spawn_blocking(move || {
                    check_blocking(
                        &m,
                        &f,
                        &rd,
                        &tm,
                        seq,
                        &idc,
                        max,
                        allowed.as_deref(),
                        wait,
                        review_max,
                        scan,
                    )
                })
                .await
                .unwrap_or_else(|_| Err(LandFail::Local("the check did not finish".into())))
            }
        };
        let _ = std::fs::remove_file(&file);
        match res {
            Ok(c) => {
                self.after_check(team, seq, t, (remote, mirror), id, c)
                    .await
            }
            Err(f) => {
                self.landing_ended(team, seq, id, Err(f)).await;
            }
        }
    }

    /// The branch name parts to try (a test's forced one first).
    fn hexes(&self) -> Vec<String> {
        let mut hexes: Vec<String> = Vec::new();
        if let Ok(mut v) = TEST_HEX.lock() {
            if let Some(i) = v.iter().position(|(s, _)| *s == self.r.api.server) {
                hexes.push(v.remove(i).1);
            }
        }
        while hexes.len() < BRANCH_TRIES {
            match super::worker::random_hex(BRANCH_HEX_BYTES) {
                Ok(h) => hexes.push(h),
                Err(_) => break,
            }
        }
        hexes
    }

    /// Record, say and post how the landing of result `id` ended. False: stop for now.
    async fn landing_ended(
        &mut self,
        team: &str,
        seq: i64,
        id: &str,
        res: Result<Landed, LandFail>,
    ) -> bool {
        let key = Self::key(team, seq);
        match res {
            Ok(l) => {
                let number = self
                    .state
                    .handled
                    .values()
                    .filter(|h| h.task == key && h.landed)
                    .count()
                    + 1;
                self.state.handled.insert(
                    id.to_string(),
                    Handled {
                        task: key.clone(),
                        landed: true,
                        branch: Some(l.branch.clone()),
                        commit: Some(l.tip.clone()),
                        reason: None,
                        at: now_secs(),
                        ..Handled::default()
                    },
                );
                self.prune();
                self.save();
                self.set_status(team, seq, "landing", "landed");
                self.r.log.info(format!(
                    "{key}: result {id} landed locally as {} (commit {}, {} mark(s), {} path(s) outside the allowed ones{})",
                    l.branch,
                    &l.tip[..l.tip.len().min(12)],
                    l.verdict.marks.len(),
                    l.verdict.outside_allowed.len(),
                    if l.again { ", found from an earlier run" } else { "" }
                ));
                // Found from an earlier run (the state file lost or not written): its note may
                // already be on the board; posted only when it is not.
                if !(l.again && self.landing_note_posted(team, seq, id).await) {
                    self.post_note(
                        team,
                        seq,
                        &landed_note(id, &l.branch, &l.tip, &l.verdict, number),
                    )
                    .await;
                }
                true
            }
            Err(LandFail::Unlandable(reason)) => {
                self.state.handled.insert(
                    id.to_string(),
                    Handled {
                        task: key.clone(),
                        landed: false,
                        reason: Some(reason.to_string()),
                        at: now_secs(),
                        state: Some(st::REFUSED.into()),
                        sha256: self.shas.get(id).cloned(),
                        ..Handled::default()
                    },
                );
                self.prune();
                self.save();
                self.set_status(team, seq, "landing", "refused");
                self.r
                    .log
                    .info(format!("{key}: result {id} not landed: {reason}"));
                self.post_note(team, seq, &refused_note(id, reason)).await;
                self.post_record(team, seq, id, true).await;
                true
            }
            Err(LandFail::Refused(r)) if local_cause_of(&r).is_some() => {
                // This computer's fault, not the result's: tried again at each sweep, counted
                // with the local failures below.
                let cause = local_cause_of(&r).unwrap_or(LocalCause::DiskOrGit);
                self.once(
                    &format!("land-local {id}"),
                    format!("{key}: result {id} not landed yet: {} ({r:?})", r.reason()),
                );
                self.land_local_failed(team, seq, id, cause, r.reason().to_string())
                    .await;
                false
            }
            Err(LandFail::Refused(r)) => {
                self.state.handled.insert(
                    id.to_string(),
                    Handled {
                        task: key.clone(),
                        landed: false,
                        reason: Some(r.reason().to_string()),
                        at: now_secs(),
                        state: Some(st::REFUSED.into()),
                        sha256: self.shas.get(id).cloned(),
                        ..Handled::default()
                    },
                );
                self.prune();
                self.save();
                self.set_status(team, seq, "landing", "refused");
                self.r.log.info(format!(
                    "{key}: result {id} not landed: {} ({r:?})",
                    r.reason()
                ));
                self.post_note(team, seq, &refused_note(id, r.reason()))
                    .await;
                self.post_record(team, seq, id, true).await;
                true
            }
            Err(LandFail::Local(e)) => {
                // Not recorded and no note: tried again (20 s, then at each sweep), at most
                // LAND_LOCAL_MAX times for this result in this process.
                if !self
                    .land_local_failed(team, seq, id, LocalCause::DiskOrGit, e.clone())
                    .await
                {
                    self.again(team, seq, "the landing", e);
                }
                false
            }
            Err(LandFail::Later) => false,
        }
    }

    /// Count one failure of result `id`'s landing on this computer. At [`LAND_LOCAL_MAX`] the
    /// relay gives up on it for this process: status [`LANDING_FAILED_HERE`], one fixed note
    /// ([`land_failed_note`]; no path, no error text), an error line in the log. True: given up.
    async fn land_local_failed(
        &mut self,
        team: &str,
        seq: i64,
        id: &str,
        cause: LocalCause,
        why: String,
    ) -> bool {
        let n = self.tries.entry(format!("land-local {id}")).or_insert(0);
        *n += 1;
        if !land_local_gives_up(*n) {
            return false;
        }
        let key = Self::key(team, seq);
        self.gave_up.insert(id.to_string());
        self.set_status(team, seq, "landing", LANDING_FAILED_HERE);
        self.r.log.error(format!(
            "{key}: result {id} not landed after {LAND_LOCAL_MAX} tries on this computer ({why}); it is tried again after a restart"
        ));
        self.post_note(team, seq, &land_failed_note(id, cause))
            .await;
        true
    }

    /// The `[[remote]]` entry named `name` (a relaying one).
    fn entry_named(&self, name: &str) -> Option<RemoteEntry> {
        self.r
            .remotes
            .iter()
            .find(|e| e.bundle && e.name.as_deref() == Some(name))
            .cloned()
    }

    /// Stage M4l C-R4: after the checks: the review, the decision (the server's rule), then the
    /// branch for a clean result, or the held note and record.
    async fn after_check(
        &mut self,
        team: &str,
        seq: i64,
        t: &Value,
        (remote, mirror): (&str, &Path),
        id: &str,
        c: Checked,
    ) {
        let key = Self::key(team, seq);
        // Piece G: the outside scanners first; their lines go to the reviewer as data.
        let scans = self.scan_one(remote, &c).await;
        self.r
            .log
            .info(format!("{key}: result {id} scanned: {}", scans.summary()));
        // Scans off for this remote: no scanner line in the brief (byte for byte the brief of
        // before piece G).
        let scan_lines: &[String] = if c.scan_dir.is_some() {
            &scans.lines
        } else {
            &[]
        };
        let outcome = self
            .review_one(team, seq, t, id, &c, mirror, scan_lines)
            .await;
        if let Some(d) = &c.review_dir {
            let _ = std::fs::remove_dir_all(d);
        }
        let review = outcome.review;
        let marks: Vec<(String, String)> = c
            .verdict
            .marks
            .iter()
            .map(|m| (m.kind.name().to_string(), m.path.clone()))
            .collect();
        // The server's rule, and (piece G, the runner's own) no held scan: a held scan is
        // posted `held` like a mark, which the server always accepts.
        let clean =
            super::review::lands_alone(marks.len(), c.verdict.outside_allowed.len(), &review, None)
                && !scans.held;
        let tokens = outcome.meter.map(|m| {
            let u = m.sum();
            u.input + u.output + u.cache_read + u.cache_write
        });
        self.set_status_tokens(team, seq, "review", &review.verdict, tokens);
        self.r.log.info(format!(
            "{key}: result {id} reviewed: {}{}{}{}",
            review.verdict,
            if outcome.started {
                ""
            } else {
                " (the reviewer was not started)"
            },
            tokens.map_or(String::new(), |n| format!(", {n} tokens")),
            if outcome.refused > 0 {
                format!(", {} tool call(s) refused", outcome.refused)
            } else {
                String::new()
            }
        ));
        let mut entry = Handled {
            task: key.clone(),
            at: now_secs(),
            state: Some(if clean { st::CLEAN } else { st::HELD }.into()),
            sha256: self.shas.get(id).cloned(),
            remote: Some(remote.to_string()),
            held: Some(c.tip.clone()),
            review: Some(review),
            scans: Some(scans),
            ..Handled::default()
        };
        entry.set_lists(marks, c.verdict.outside_allowed.clone());
        self.state.handled.insert(id.to_string(), entry);
        self.prune();
        self.save();
        if clean {
            // Lands only when the server holds no record for a person (a restart that lost its
            // state reviews again; the server's `held` stands). An unread record: tried later.
            self.follow(team, seq, id, false).await;
            return;
        }
        self.say_held(team, seq, id).await;
        self.post_record(team, seq, id, true).await;
    }

    async fn say_held(&mut self, team: &str, seq: i64, id: &str) {
        let Some(h) = self.state.handled.get(id).cloned() else {
            return;
        };
        self.set_status(team, seq, "landing", "held");
        self.r.log.info(format!(
            "{team}#{seq}: result {id} held for a person ({})",
            held_counts(&h)
        ));
        // A restart that lost its state file reviews again; its held note is posted once.
        let needle = format!("held result artifact {id}:");
        let posted = self
            .r
            .api
            .get_authed(&format!("/v1/teams/{team}/posts"), &self.r.token)
            .await
            .ok()
            .filter(|r| r.status.is_success())
            .is_some_and(|r| {
                r.body["posts"].as_array().is_some_and(|ps| {
                    ps.iter().any(|p| {
                        p["task"].as_i64() == Some(seq)
                            && p["text"].as_str().is_some_and(|t| t.contains(&needle))
                    })
                })
            });
        if !posted {
            self.post_note(team, seq, &held_note(id, &h)).await;
        }
    }

    /// Piece G: whether the outside scanners run on returned work of the remote named `remote`
    /// (its `scans`; on when the entry is no longer there).
    fn scans_on(&self, remote: &str) -> bool {
        self.entry_named(remote).is_none_or(|e| e.scans)
    }

    /// Piece G: run the outside scanners on the checked result's own throwaway copy (its
    /// `scan_dir`, removed here), with the changed paths. Every tool within `[scanners]
    /// run_secs` and all within the review's own time limit (`[review] timeout_secs`, 600 s by
    /// default) from now: the scans never take longer than the review may.
    async fn scan_one(&mut self, remote: &str, c: &Checked) -> ScanRecord {
        use super::scanners as sc;
        let settings = sc::ScanSettings {
            on: self.scans_on(remote) && c.scan_dir.is_some(),
            tools: self.r.scanners.clone(),
            search_path: None,
            // The tools' scratch folders (their HOME and TMPDIR) in the relay's private folder.
            scratch_in: Some(self.dir.clone()),
        };
        let Some(dir) = c.scan_dir.clone() else {
            // Off: nothing runs (the report lists every tool as not run).
            return ScanRecord::of(&sc::run_scans(
                &settings,
                Path::new("."),
                &[],
                Instant::now(),
            ));
        };
        let deadline = Instant::now() + self.r.review.timeout;
        let changed = c.paths.clone();
        let d = dir.clone();
        let rep = tokio::task::spawn_blocking(move || {
            sc::run_scans(&settings, &d.join("tree"), &changed, deadline)
        })
        .await
        .unwrap_or_else(|_| {
            // The scan's thread ended without a report: held, as a failed tool is.
            let mut r = sc::ScanReport::default();
            r.not_run.push(sc::NotRun {
                tool: sc::Tool::Cosmea,
                reason: sc::FAILED,
                holds: true,
            });
            r
        });
        let _ = std::fs::remove_dir_all(&dir);
        ScanRecord::of(&rep)
    }

    /// Stage M4l C-R4: the review of a checked result (doubt with a fixed finding when it is
    /// off, the diff is over the cap, or no reviewer can start). `scans`: the outside
    /// scanners' report lines (piece G), given to the reviewer as data.
    #[allow(clippy::too_many_arguments)]
    async fn review_one(
        &mut self,
        team: &str,
        seq: i64,
        t: &Value,
        id: &str,
        c: &Checked,
        mirror: &Path,
        scans: &[String],
    ) -> super::review::Outcome {
        use super::review as rv;
        if !self.r.review.enabled {
            return rv::Outcome::not_run(rv::OFF);
        }
        let (Some(diff), Some(dir)) = (&c.diff, &c.review_dir) else {
            return rv::Outcome::not_run(if c.diff.is_none() {
                rv::TOO_LARGE
            } else {
                rv::NO_TREE
            });
        };
        let Some(product) = self.r.product.clone() else {
            return rv::Outcome::not_run(rv::NOT_STARTED);
        };
        let files: Vec<(String, Vec<String>)> = c
            .paths
            .iter()
            .map(|p| {
                let kinds = c
                    .verdict
                    .marks
                    .iter()
                    .filter(|m| &m.path == p)
                    .map(|m| m.kind.name().to_string())
                    .collect();
                (p.clone(), kinds)
            })
            .collect();
        let tag = super::worker::random_hex(8).unwrap_or_else(|_| "0".repeat(16));
        let brief = rv::brief_with_scans(
            team,
            seq,
            t["title"].as_str().unwrap_or(""),
            t["body"].as_str().unwrap_or(""),
            &files,
            &c.verdict.outside_allowed,
            diff,
            &tag,
            scans,
        );
        self.r
            .log
            .info(format!("{team}#{seq}: reviewing result {id}"));
        let program = self.r.program.clone();
        let hook = self.r.hook.clone();
        rv::run(rv::Job {
            team,
            seq,
            hook: hook.as_ref(),
            mirror,
            product,
            program: &program,
            dir,
            tree: &dir.join("tree"),
            brief: &brief,
            timeout: self.r.review.timeout,
        })
        .await
    }

    /// Stage M4l C-R4: land the held result `id` (clean, or confirmed by a person): its branch,
    /// the note, then the `landed` record.
    async fn land_held(&mut self, team: &str, seq: i64, id: &str) {
        let key = Self::key(team, seq);
        let Some(h) = self.state.handled.get(id).cloned() else {
            return;
        };
        let Some(entry) = h.remote.as_deref().and_then(|n| self.entry_named(n)) else {
            self.once(
                &format!("held-remote {id}"),
                format!("{key}: result {id} is held for a remote no longer relayed here"),
            );
            return;
        };
        let mirror = match self.mirror(&entry).await {
            Ok(m) => m,
            Err(e) => return self.again(team, seq, "the landing", e),
        };
        let hexes = self.hexes();
        let (m, i, tm, wait) = (
            mirror.clone(),
            id.to_string(),
            team.to_string(),
            self.r.net.lock_wait,
        );
        let r =
            tokio::task::spawn_blocking(move || land_held_blocking(&m, &i, &tm, seq, &hexes, wait))
                .await
                .unwrap_or_else(|_| Err(LandFail::Local("the landing did not finish".into())));
        match r {
            Ok((branch, tip, again)) => {
                let number = self
                    .state
                    .handled
                    .values()
                    .filter(|x| x.task == key && x.landed)
                    .count()
                    + 1;
                let confirmed = h.confirmed;
                if let Some(x) = self.state.handled.get_mut(id) {
                    x.state = Some(st::LANDED.into());
                    x.landed = true;
                    x.branch = Some(branch.clone());
                    x.commit = Some(tip.clone());
                    x.held = None;
                    x.at = now_secs();
                }
                self.save();
                self.set_status(team, seq, "landing", "landed");
                self.r.log.info(format!(
                    "{key}: result {id} landed locally as {branch} (commit {}{}{})",
                    &tip[..tip.len().min(12)],
                    if confirmed {
                        ", confirmed by a person"
                    } else {
                        ""
                    },
                    if again {
                        ", found from an earlier run"
                    } else {
                        ""
                    }
                ));
                if !(again && self.landing_note_posted(team, seq, id).await) {
                    let note = if confirmed {
                        confirmed_note(id, &branch, &tip, number)
                    } else {
                        landed_note(id, &branch, &tip, &marks::Verdict::default(), number)
                    };
                    self.post_note(team, seq, &note).await;
                }
                self.post_record(team, seq, id, true).await;
            }
            Err(LandFail::Local(e)) => {
                if !self
                    .land_local_failed(team, seq, id, LocalCause::DiskOrGit, e.clone())
                    .await
                {
                    self.again(team, seq, "the landing", e);
                }
            }
            Err(f) => {
                let reason = match f {
                    LandFail::Unlandable(r) => r,
                    _ => HELD_GONE,
                };
                if let Some(x) = self.state.handled.get_mut(id) {
                    x.state = Some(st::REFUSED.into());
                    x.reason = Some(reason.into());
                    x.held = None;
                }
                self.save();
                self.set_status(team, seq, "landing", "refused");
                self.r
                    .log
                    .info(format!("{key}: result {id} not landed: {reason}"));
                self.post_note(team, seq, &refused_note(id, reason)).await;
                self.post_record(team, seq, id, true).await;
            }
        }
    }

    /// Stage M4l C-R4: the held copy of result `id` goes (a person rejected it, or the task's
    /// review ended); nothing is landed.
    async fn drop_held(&mut self, team: &str, seq: i64, id: &str, why: &str) {
        let key = Self::key(team, seq);
        let Some(h) = self.state.handled.get(id).cloned() else {
            return;
        };
        if let Some(entry) = h.remote.as_deref().and_then(|n| self.entry_named(n)) {
            let mirror = match self.mirror(&entry).await {
                Ok(m) => m,
                Err(e) => return self.again(team, seq, "removing a held result", e),
            };
            let (m, i, wait) = (mirror, id.to_string(), self.r.net.lock_wait);
            let r = tokio::task::spawn_blocking(move || drop_held_blocking(&m, &i, wait))
                .await
                .unwrap_or_else(|_| Err("the step did not finish".into()));
            if let Err(e) = r {
                return self.again(team, seq, "removing a held result", e);
            }
        }
        if let Some(x) = self.state.handled.get_mut(id) {
            x.state = Some(st::DROPPED.into());
            x.held = None;
            x.reason = Some(why.to_string());
        }
        self.save();
        self.set_status(team, seq, "landing", "dropped");
        self.r.log.info(format!(
            "{key}: result {id} not landed: {why}; its held copy is removed"
        ));
    }

    /// Stage M4l C-R4 review: the landed result `id` (handled entry `h`) back to its held ref.
    async fn unland(
        &mut self,
        h: &Handled,
        id: &str,
        branch: &str,
        tip: &str,
    ) -> Result<(), String> {
        let entry = h
            .remote
            .as_deref()
            .and_then(|n| self.entry_named(n))
            .ok_or_else(|| "its remote is no longer relayed here".to_string())?;
        let mirror = self.mirror(&entry).await?;
        let (m, i, b, t, wait) = (
            mirror,
            id.to_string(),
            branch.to_string(),
            tip.to_string(),
            self.r.net.lock_wait,
        );
        tokio::task::spawn_blocking(move || unland_blocking(&m, &i, &b, &t, wait))
            .await
            .unwrap_or_else(|_| Err("the step did not finish".into()))
    }

    /// Stage M4l C-R4 review: result `id` reviewed clean, but the server's landing record says
    /// `server` (`held`: a review before this one held it, and this runner lost its state). It
    /// stays held for a person: its held ref is kept, no branch is made, no `landed` record.
    async fn hold_clean(&mut self, team: &str, seq: i64, id: &str, server: &str) {
        if let Some(e) = self.state.handled.get_mut(id) {
            e.state = Some(st::HELD.into());
            e.posted = (server == "held").then(|| server.to_string());
        }
        self.save();
        self.r.log.warn(format!(
            "{team}#{seq}: result {id} reviewed clean, but the server's landing record is {server}: it stays held for a person"
        ));
        self.say_held(team, seq, id).await;
    }

    /// Stage M4l C-R4: every pending handled result (of one task, or all).
    async fn follow_pending(&mut self, only: Option<(&str, i64)>) {
        let todo: Vec<(String, String, i64)> = self
            .state
            .handled
            .iter()
            .filter(|(id, h)| h.pending() && !self.record_tries.gave_up(id))
            .filter_map(|(id, h)| {
                let (t, n) = h.task.split_once('#')?;
                Some((id.clone(), t.to_string(), n.parse().ok()?))
            })
            .filter(|(_, t, n)| only.is_none_or(|(a, b)| a == t && b == *n))
            .collect();
        for (id, team, seq) in todo {
            if self.r.teams.contains(&team) {
                self.follow(&team, seq, &id, true).await;
            }
        }
    }

    /// Stage M4l C-R4: read the server's landing record of result `id` and act on it once:
    /// confirmed → land; rejected or superseded → drop the held copy; missing or behind → post
    /// this runner's record (`post`).
    async fn follow(&mut self, team: &str, seq: i64, id: &str, post: bool) {
        let Some(h) = self.state.handled.get(id).cloned() else {
            return;
        };
        if !h.pending() {
            return;
        }
        let path = format!("/v1/teams/{team}/tasks/{seq}/landing");
        let rec = match self.r.api.get_authed(&path, &self.r.token).await {
            Ok(r) if r.status.is_success() => r.body["landings"].as_array().and_then(|a| {
                // The record names the id hyphenated, the task view without hyphens.
                a.iter()
                    .find(|x| {
                        x["resultArtifact"]
                            .as_str()
                            .is_some_and(|r| r.replace('-', "") == id.replace('-', ""))
                    })
                    .cloned()
            }),
            Ok(r) if r.status == reqwest::StatusCode::NOT_FOUND => None,
            Ok(r) => return self.again(team, seq, "reading the landing record", explain(&r)),
            Err(e) => return self.again(team, seq, "reading the landing record", e),
        };
        let mine = h.state.as_deref().unwrap_or("");
        let waiting = matches!(mine, st::HELD | st::CLEAN | st::CONFIRMED);
        match rec {
            Some(x) if waiting && x["superseded"] == true => {
                self.drop_held(team, seq, id, "the task's review ended (superseded)")
                    .await
            }
            Some(x) if waiting && x["state"] == "refused" => {
                self.drop_held(team, seq, id, "a person of this account rejected it")
                    .await
            }
            Some(x) if waiting && x["state"] == "confirmed" => {
                if mine != st::CONFIRMED {
                    if let Some(e) = self.state.handled.get_mut(id) {
                        e.state = Some(st::CONFIRMED.into());
                        e.confirmed = true;
                    }
                    self.save();
                    self.r.log.info(format!(
                        "{team}#{seq}: result {id} confirmed by a person of this account"
                    ));
                }
                self.land_held(team, seq, id).await;
            }
            Some(x) if x["state"].as_str() == Some(mine) => {
                if let Some(e) = self.state.handled.get_mut(id) {
                    e.posted = Some(mine.to_string());
                }
                self.save();
            }
            // A clean review lands only with no record or this runner's own `landed` one: any
            // other record (`held`) waits for a person.
            Some(x) if mine == st::CLEAN && x["state"] != "landed" => {
                self.hold_clean(team, seq, id, x["state"].as_str().unwrap_or("?"))
                    .await
            }
            _ if mine == st::CLEAN => self.land_held(team, seq, id).await,
            _ if post => Box::pin(self.post_record(team, seq, id, false)).await,
            _ => {}
        }
    }

    /// Stage M4l C-R4: post this runner's landing record of result `id` (from its handled
    /// entry). On a conflict (`follow`) the current record is read once and acted on; a
    /// `landing_rule` answer to `landed` posts `held` instead (once).
    async fn post_record(&mut self, team: &str, seq: i64, id: &str, follow: bool) {
        if self.record_tries.gave_up(id) {
            return;
        }
        let key = Self::key(team, seq);
        let path = format!("/v1/teams/{team}/tasks/{seq}/landing");
        let mut tries = 0;
        loop {
            tries += 1;
            let Some(h) = self.state.handled.get(id).cloned() else {
                return;
            };
            let Some(mine) = h.state.clone() else { return };
            let wire = match mine.as_str() {
                st::LANDED => "landed",
                st::REFUSED => "refused",
                st::HELD => "held",
                _ => return,
            };
            let Some(sha) = h.sha256.clone() else {
                return;
            };
            let mut r = self
                .r
                .api
                .post_json_authed(
                    &path,
                    &self.r.token,
                    &record_body(id, &sha, wire, &h, false),
                )
                .await;
            if matches!(&r, Ok(x) if x.error() == "invalid") {
                // A path or finding the server's text rules refuse: once more without them.
                r = self
                    .r
                    .api
                    .post_json_authed(&path, &self.r.token, &record_body(id, &sha, wire, &h, true))
                    .await;
            }
            let x = match r {
                Ok(x) => x,
                Err(e) => {
                    if !self.record_failed(team, seq, id).await {
                        self.again(team, seq, "the landing record", e);
                    }
                    return;
                }
            };
            if x.status.is_success() {
                if let Some(e) = self.state.handled.get_mut(id) {
                    e.posted = Some(mine.clone());
                }
                self.save();
                self.r.log.info(format!(
                    "{key}: landing record {wire} posted for result {id}"
                ));
                return;
            }
            let code = x.error().to_string();
            self.r.log.warn(format!(
                "{key}: the landing record {wire} for result {id} was not accepted: {}",
                explain(&x)
            ));
            match code.as_str() {
                "landing_rule" if wire == "landed" && tries == 1 => {
                    // The server's rule and this runner's disagree: held for a person. The
                    // branch just made goes and the held ref comes back at the same commit.
                    if let (Some(branch), Some(tip)) = (h.branch.clone(), h.commit.clone()) {
                        if let Err(e) = self.unland(&h, id, &branch, &tip).await {
                            self.r.log.error(format!(
                                "{key}: result {id}: the branch {branch} could not be turned back into a held ref ({e}); remove that branch by hand"
                            ));
                        }
                    }
                    if let Some(e) = self.state.handled.get_mut(id) {
                        e.state = Some(st::HELD.into());
                        e.held = e.commit.take().or(e.held.take());
                        e.branch = None;
                        e.landed = false;
                    }
                    self.save();
                    continue;
                }
                "landing_artifact" => {
                    let still = {
                        let p = format!("/v1/teams/{team}/tasks/{seq}");
                        match self.r.api.get_authed(&p, &self.r.token).await {
                            Ok(r) if r.status.is_success() => {
                                submitted_result(&r.body["task"]).as_deref() == Some(id)
                            }
                            Ok(r) if r.status == reqwest::StatusCode::NOT_FOUND => false,
                            _ => return,
                        }
                    };
                    if still {
                        return;
                    }
                    if matches!(mine.as_str(), st::HELD | st::CLEAN | st::CONFIRMED) {
                        self.drop_held(team, seq, id, "the task's review ended")
                            .await;
                    } else {
                        // Nothing to post against any more.
                        if let Some(e) = self.state.handled.get_mut(id) {
                            e.posted = Some(mine.clone());
                        }
                        self.save();
                    }
                    return;
                }
                "landing_held" | "landing_final" | "landing_changed" if follow => {
                    return Box::pin(self.follow(team, seq, id, false)).await;
                }
                _ => {
                    self.record_failed(team, seq, id).await;
                    return;
                }
            }
        }
    }

    /// Stage M4l C-R4: count one failed post of result `id`'s landing record. At
    /// [`RECORD_MAX`] the relay stops posting it in this process: status
    /// [`RECORD_FAILED_HERE`], one fixed note, an error line. True: given up.
    async fn record_failed(&mut self, team: &str, seq: i64, id: &str) -> bool {
        match self.record_tries.failed(id) {
            RecordTry::Again => return false,
            RecordTry::AlreadyGaveUp => return true,
            RecordTry::GiveUp => {}
        }
        self.set_status(team, seq, "record", RECORD_FAILED_HERE);
        self.r.log.error(format!(
            "{team}#{seq}: the landing record for result {id} was not accepted after {RECORD_MAX} tries; it is posted again after a restart"
        ));
        self.post_note(team, seq, &record_failed_note(id)).await;
        true
    }

    /// Stage M4l C-R4 (item 7): read the task again after its base was stored; if its base ref
    /// or repository changed since the export read it, say so once (the server keeps the base).
    async fn base_unchanged(&mut self, team: &str, seq: i64, t: &Value) {
        let key = Self::key(team, seq);
        let path = format!("/v1/teams/{team}/tasks/{seq}");
        let Ok(r) = self.r.api.get_authed(&path, &self.r.token).await else {
            return;
        };
        if !r.status.is_success() {
            return;
        }
        let now = &r.body["task"];
        let norm = |v: &Value| {
            v.as_str()
                .filter(|b| !b.is_empty())
                .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b).to_string())
        };
        let same = norm(&now["baseRef"]) == norm(&t["baseRef"])
            && now["repository"].as_str() == t["repository"].as_str();
        if same {
            return;
        }
        let from: String = crate::login::clean(
            t["baseRef"]
                .as_str()
                .filter(|b| !b.is_empty())
                .unwrap_or("HEAD"),
        )
        .chars()
        .take(200)
        .collect();
        self.r.log.warn(format!(
            "{key}: the task's base ref or repository changed while its base was exported from {from}"
        ));
        let e = self.state.exported.entry(key.clone()).or_default();
        if e.changed_noted {
            return;
        }
        e.changed_noted = true;
        self.save();
        self.post_note(team, seq, &base_changed_note(&from)).await;
    }

    /// At most [`STATE_MAX`] handled results (oldest dropped).
    fn prune(&mut self) {
        while self.state.handled.len() > STATE_MAX {
            let oldest = self
                .state
                .handled
                .iter()
                .min_by_key(|(_, h)| h.at)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    self.state.handled.remove(&k);
                }
                None => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_diffs_become_changes() {
        let raw = b":000000 100644 0000000000000000000000000000000000000000 1111111111111111111111111111111111111111 A\0new.txt\0:100644 100755 1111111111111111111111111111111111111111 1111111111111111111111111111111111111111 M\0run.sh\0:100644 000000 1111111111111111111111111111111111111111 0000000000000000000000000000000000000000 D\0gone\0";
        let c = parse_raw_diff(raw).unwrap();
        assert_eq!(
            c,
            vec![
                marks::Change {
                    path: "new.txt".into(),
                    old_mode: None,
                    new_mode: Some(0o100644)
                },
                marks::Change {
                    path: "run.sh".into(),
                    old_mode: Some(0o100644),
                    new_mode: Some(0o100755)
                },
                marks::Change {
                    path: "gone".into(),
                    old_mode: Some(0o100644),
                    new_mode: None
                },
            ]
        );
        assert!(parse_raw_diff(b"").unwrap().is_empty());
        assert!(parse_raw_diff(b"x\0y\0").is_err());
        assert!(parse_raw_diff(b":100644 100644 a b M\0").is_err());
    }

    fn add(p: &str) -> marks::Change {
        marks::Change {
            path: p.into(),
            old_mode: None,
            new_mode: Some(0o100644),
        }
    }

    #[test]
    fn allowed_paths_are_applied_when_the_task_carries_them() {
        let changes = vec![add("src/a.rs"), add("docs/x.md")];
        // Absent: no restriction.
        assert!(allowed_of(&json!({})).is_none());
        assert!(allowed_of(&json!({ "allowedPaths": null })).is_none());
        let v = verdict_of(&changes, None);
        assert!(v.outside_allowed.is_empty());
        assert!(v.lands_automatically());
        // An injected list: the path outside it fails.
        let a = allowed_of(&json!({ "allowedPaths": ["src/"] })).unwrap();
        let v = verdict_of(&changes, Some(&a));
        assert_eq!(v.outside_allowed, vec!["docs/x.md".to_string()]);
        assert!(!v.lands_automatically());
        let note = landed_note(
            "0123456789abcdef0123456789abcdef",
            "agent/core-1-aaaaaaaaaaaa",
            "0123456789abcdef0123456789abcdef01234567",
            &v,
            1,
        );
        assert!(note.starts_with("Mechanical check"), "{note}");
        assert!(note.contains("outside allowed: docs/x.md"), "{note}");
        // A list the rules refuse: every changed path is outside.
        let bad = vec!["/etc".to_string()];
        let v = verdict_of(&changes, Some(&bad));
        assert_eq!(v.outside_allowed.len(), 2);
    }

    #[test]
    fn notes_lead_with_marks_and_say_which_result_is_newest() {
        let marked = verdict_of(&[add(".github/workflows/x.yml"), add("Cargo.toml")], None);
        let n = landed_note(
            "0123456789abcdef0123456789abcdef",
            "agent/core-1-aaaaaaaaaaaa",
            "0123456789abcdef0123456789abcdef01234567",
            &marked,
            2,
        );
        assert!(
            n.starts_with("Mechanical check: held for a person.\nMarked: 2"),
            "{n}"
        );
        assert!(n.contains("Still landed locally"), "{n}");
        assert!(n.contains("mark ci: .github/workflows/x.yml"), "{n}");
        assert!(n.contains("mark dependencies: Cargo.toml"), "{n}");
        assert!(
            n.contains("result 2 landed for this task and the newest"),
            "{n}"
        );
        let clean = verdict_of(&[add("README.md")], None);
        let n = landed_note(
            "0123456789abcdef0123456789abcdef",
            "agent/core-1-bbbbbbbbbbbb",
            "0123456789abcdef0123456789abcdef01234567",
            &clean,
            1,
        );
        assert!(n.starts_with("Landed locally"), "{n}");
        assert!(n.contains("first result landed"), "{n}");
        assert_eq!(
            refused_note("0123456789abcdef0123456789abcdef", "result holds a merge commit"),
            "The issuer's runner did not land result artifact 0123456789abcdef0123456789abcdef: result holds a merge commit. Nothing from it entered the issuer's repository."
        );
    }

    #[test]
    fn only_the_result_named_by_a_submit_in_review_is_landed() {
        let id = "0123456789abcdef0123456789abcdef";
        let t = |state: &str, result: Value| json!({ "state": state, "result": result });
        let named = json!({ "summary": "Done.", "artifacts": { "result": id } });
        assert_eq!(
            submitted_result(&t("review", named.clone())).as_deref(),
            Some(id)
        );
        // Uploaded but not submitted (no result yet), or the task left review.
        assert_eq!(submitted_result(&t("claimed", Value::Null)), None);
        assert_eq!(submitted_result(&t("review", Value::Null)), None);
        for s in ["open", "cancelled", "done", "claimed"] {
            assert_eq!(submitted_result(&t(s, named.clone())), None, "{s}");
        }
        // A value that is not an artifact id is never used.
        let bad = json!({ "artifacts": { "result": "../x" } });
        assert_eq!(submitted_result(&t("review", bad)), None);
    }

    #[test]
    fn local_landing_failures_end_visibly_after_the_cap() {
        // Tries 1..9 go on; the 10th gives up (and so would any later count).
        for n in 1..LAND_LOCAL_MAX {
            assert!(!land_local_gives_up(n), "{n}");
        }
        assert!(land_local_gives_up(LAND_LOCAL_MAX));
        assert!(land_local_gives_up(LAND_LOCAL_MAX + 1));
        // Only this computer's faults count as local; a refusal of the result does not.
        assert_eq!(
            local_cause_of(&BundleRefusal::Io("/home/x/relay: No space left".into())),
            Some(LocalCause::DiskOrGit)
        );
        assert_eq!(
            local_cause_of(&BundleRefusal::NotPrivate),
            Some(LocalCause::NotPrivate)
        );
        assert_eq!(
            local_cause_of(&BundleRefusal::GitTooOld),
            Some(LocalCause::GitTooOld)
        );
        for r in [
            BundleRefusal::Merge,
            BundleRefusal::BaseMissing,
            BundleRefusal::Git("x".into()),
        ] {
            assert_eq!(local_cause_of(&r), None, "{r:?}");
        }
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            land_failed_note(id, LocalCause::DiskOrGit),
            "The issuer's runner could not land result artifact 0123456789abcdef0123456789abcdef after 10 tries: disk or git error on the issuer's computer. It tries again only after that runner restarts. Nothing from it entered the issuer's repository."
        );
        let old = land_failed_note(id, LocalCause::GitTooOld);
        assert!(old.contains("git 2.46 or newer is needed"), "{old}");
        // Fixed text only: no path or OS error text from the failure.
        for c in [
            LocalCause::DiskOrGit,
            LocalCause::NotPrivate,
            LocalCause::GitTooOld,
        ] {
            let n = land_failed_note(id, c);
            assert!(!n.contains('/') && !n.contains("No space"), "{n}");
        }
        assert_eq!(LANDING_FAILED_HERE, "landing failed on this computer");
    }

    /// Piece G: a held scan adds exactly one finding to the landing record (the fixed start,
    /// then the lines; capped), after the review's own; a scan that holds nothing adds none;
    /// `plain` keeps the fixed text only; the log summary has counts, no path or rule; a state
    /// entry saved before piece G (no `scans`) still loads.
    #[test]
    fn a_held_scan_adds_one_capped_finding_to_the_record_and_old_state_loads() {
        use crate::runner::scanners as sc;
        let mut rep = sc::ScanReport {
            ran: vec![sc::Tool::Cosmea, sc::Tool::Gitleaks],
            ..Default::default()
        };
        rep.findings.push(sc::Finding {
            tool: sc::Tool::Gitleaks,
            rule: "generic-api-key".into(),
            path: "src/a.rs".into(),
            line: Some(3),
        });
        rep.not_run.push(sc::NotRun {
            tool: sc::Tool::GuardDog,
            reason: sc::NOT_INSTALLED,
            holds: false,
        });
        let s = ScanRecord::of(&rep);
        assert!(s.held);
        assert_eq!(s.ran, ["cosmea", "gitleaks"]);
        assert_eq!(
            s.summary(),
            "1 finding(s), 2 tool(s) ran, 1 not run; held for a person"
        );
        let mut h = Handled {
            review: Some(super::super::review::Review {
                verdict: "pass".into(),
                findings: vec!["model finding".into()],
            }),
            scans: Some(s.clone()),
            ..Handled::default()
        };
        let sha = "a".repeat(64);
        let v = record_body("r1", &sha, "held", &h, false);
        let f = v["review"]["findings"].as_array().unwrap();
        assert_eq!(f.len(), 2, "{v}");
        assert_eq!(f[0], "model finding");
        let scan = f[1].as_str().unwrap();
        assert!(scan.starts_with(SCAN_FINDING_PREFIX), "{scan}");
        assert!(
            scan.contains("gitleaks: generic-api-key at src/a.rs:3"),
            "{scan}"
        );
        assert!(scan.contains("not run: guarddog: not installed"), "{scan}");
        // Plain: the fixed text only.
        let p = record_body("r1", &sha, "held", &h, true);
        assert_eq!(p["review"]["findings"].as_array().unwrap().len(), 1, "{p}");
        // Long reports are cut; the record's cap holds with 50 review findings.
        let mut long = s.clone();
        long.lines = (0..SCAN_MAX_LINES)
            .map(|i| format!("rules: r at {}{i}:1", "x".repeat(300)))
            .collect();
        h.scans = Some(long);
        h.review.as_mut().unwrap().findings = vec!["f".into(); RECORD_MAX_FINDINGS];
        let v = record_body("r1", &sha, "held", &h, false);
        let f = v["review"]["findings"].as_array().unwrap();
        assert_eq!(f.len(), RECORD_MAX_FINDINGS);
        let last = f[RECORD_MAX_FINDINGS - 1].as_str().unwrap();
        assert!(last.starts_with(SCAN_FINDING_PREFIX) && last.ends_with(" ..."));
        assert_eq!(last.chars().count(), SCAN_FINDING_MAX_CHARS);
        // Nothing held: nothing added.
        let mut quiet = s.clone();
        quiet.held = false;
        h.scans = Some(quiet);
        h.review.as_mut().unwrap().findings = vec!["model finding".into()];
        let v = record_body("r1", &sha, "landed", &h, false);
        assert_eq!(v["review"]["findings"], json!(["model finding"]));
        // A state entry from before piece G.
        let old: Handled = serde_json::from_str(
            r#"{"task":"core#1","landed":false,"branch":null,"commit":null,"reason":null,"at":1}"#,
        )
        .unwrap();
        assert_eq!(old.scans, None);
    }

    /// Stage M4l C-R4: a landing record the server keeps refusing is posted at most
    /// [`RECORD_MAX`] times per process; the give-up (status, one note) happens exactly once,
    /// and other results keep their own count.
    #[test]
    fn a_refused_landing_record_is_given_up_once_after_the_cap() {
        assert_eq!(RECORD_MAX, 10);
        let mut r = RecordTries::default();
        let (a, b) = ("aa", "bb");
        for n in 1..RECORD_MAX {
            assert_eq!(r.failed(a), RecordTry::Again, "{n}");
            assert!(!r.gave_up(a));
        }
        assert_eq!(r.failed(b), RecordTry::Again);
        assert_eq!(r.failed(a), RecordTry::GiveUp);
        assert!(r.gave_up(a) && !r.gave_up(b));
        for _ in 0..25 {
            assert_eq!(r.failed(a), RecordTry::AlreadyGaveUp);
        }
        let id = "0123456789abcdef0123456789abcdef";
        let note = record_failed_note(id);
        assert!(
            note.contains(id) && note.contains("after 10 tries"),
            "{note}"
        );
        assert!(!note.contains('/'), "{note}");
        assert_eq!(RECORD_FAILED_HERE, "landing record not accepted");
    }

    /// Stage M4l C-R4: the diff for the review is read up to its cap + 1 bytes only: over the
    /// cap it is None (not reviewed), at the cap it is whole, a failing git is an error.
    #[test]
    fn the_review_diff_is_read_up_to_its_cap_only() {
        let d = std::env::temp_dir().join(format!(
            "cosmea-capped-{}",
            super::super::worker::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let d = std::fs::canonicalize(&d).unwrap();
        tg(&d, &["init", "-q", "-b", "main"], None);
        std::fs::write(d.join("big.txt"), "a line of text\n".repeat(8 * 1024)).unwrap();
        tg(&d, &["add", "big.txt"], None);
        tg(&d, &["commit", "-q", "-m", "big"], None);
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        let show = ["show", "--format=", "HEAD"];
        let full = rgit_capped(&d, &show, deadline, 1 << 20).unwrap().unwrap();
        assert!(full.len() > 100 * 1024, "{}", full.len());
        let n = full.len() as u64;
        assert_eq!(rgit_capped(&d, &show, deadline, n).unwrap(), Some(full));
        assert_eq!(rgit_capped(&d, &show, deadline, n - 1).unwrap(), None);
        assert_eq!(rgit_capped(&d, &show, deadline, 1024).unwrap(), None);
        assert!(rgit_capped(&d, &["show", "no-such-ref"], deadline, 1024).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn grafted_messages_neutralise_trailers_and_closing_keywords() {
        let end = "\n\nWritten by another account through Cosmea (task core#7).\n";
        let table: &[(&[u8], &str)] = &[
            // Trailers: kept, prefixed with `> `, any case, leading spaces, any `<token>-by:`.
            (
                b"Edit\n\nSigned-off-by: A <a@x>\nco-authored-by: B <b@x>\n",
                "Edit\n\n> Signed-off-by: A <a@x>\n> co-authored-by: B <b@x>",
            ),
            (
                b"x\n  REVIEWED-BY: r\n\tAcked-by: a\nHelped-by: h\nTested-By: t",
                "x\n>   REVIEWED-BY: r\n> \tAcked-by: a\n> Helped-by: h\n> Tested-By: t",
            ),
            // Not trailers: no `-by:`, a space in the key, `-by` not followed by a colon.
            (
                b"Stand by: me\nfoo bar-by: x\nnear-by places\n-by: x",
                "Stand by: me\nfoo bar-by: x\nnear-by places\n-by: x",
            ),
            // Closing keywords: every form, any case, mid-line, colon, several spaces.
            (b"Fixes #12", "`Fixes` #12"),
            (b"fix #1 and closes #2", "`fix` #1 and `closes` #2"),
            (b"CLOSED: #3", "`CLOSED:` #3"),
            (b"  resolves  org/repo#4.", "  `resolves`  org/repo#4."),
            (b"Resolve:org/r.x#5", "`Resolve:`org/r.x#5"),
            (
                b"(fixed https://h.example/o/r/issues/6)",
                "(`fixed` https://h.example/o/r/issues/6)",
            ),
            (b"Closes\t#7, #8", "`Closes`\t#7, #8"),
            // Left alone: no reference, a word containing the keyword, no separator.
            (
                b"fix the bug\nprefixes #9\nfixes#9\nclosest #9\nfix_ #9\nfixes # 9\nfixes o/#9",
                "fix the bug\nprefixes #9\nfixes#9\nclosest #9\nfix_ #9\nfixes # 9\nfixes o/#9",
            ),
            // Non-UTF-8 bytes are read as Latin-1 (as git does) and do not hide a keyword or
            // a trailer.
            (b"caf\xe9 \xfffixes #1", "caf\u{e9} \u{ff}`fixes` #1"),
            (
                b"\xff-by: x\n\xe9 Fixes #2",
                "\u{ff}-by: x\n\u{e9} `Fixes` #2",
            ),
            (b"Signed-off-by: \xff", "> Signed-off-by: \u{ff}"),
        ];
        for (raw, want) in table {
            assert_eq!(
                graft_message(raw, "core", 7),
                format!("{want}{end}"),
                "{:?}",
                String::from_utf8_lossy(raw)
            );
        }
        // An empty message is the origin line alone.
        assert_eq!(
            graft_message(b"", "core", 7),
            "Written by another account through Cosmea (task core#7).\n"
        );
        assert_eq!(normalise_message(b"ok \xc3\xa9 \xc3"), "ok \u{e9} \u{c3}");
    }

    /// A git command in `dir` for the graft test (fixed identity, no user configuration).
    fn tg(dir: &Path, args: &[&str], input: Option<&[u8]>) -> String {
        use std::io::Write;
        use std::process::Stdio;
        let mut c = std::process::Command::new("git");
        c.arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut ch = c.spawn().unwrap();
        if let Some(i) = input {
            ch.stdin.take().unwrap().write_all(i).unwrap();
        }
        drop(ch.stdin.take());
        let out = ch.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn the_graft_rewrites_a_hostile_commit_safely() {
        let d = std::env::temp_dir().join(format!(
            "cosmea-graft-{}",
            super::super::worker::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let d = std::fs::canonicalize(&d).unwrap();
        tg(&d, &["init", "-q", "--bare", "-b", "main"], None);
        let blob = tg(&d, &["hash-object", "-w", "--stdin"], Some(b"base\n"));
        let tree = tg(
            &d,
            &["mktree"],
            Some(format!("100644 blob {blob}\tREADME.md\n").as_bytes()),
        );
        let base = tg(&d, &["commit-tree", &tree, "-m", "base"], None);
        let blob2 = tg(&d, &["hash-object", "-w", "--stdin"], Some(b"edited\n"));
        let tree2 = tg(
            &d,
            &["mktree"],
            Some(format!("100644 blob {blob2}\tREADME.md\n").as_bytes()),
        );
        // A hand-made commit: another identity, an `encoding` header, extreme dates, a
        // message with bytes that are not UTF-8, trailers and closing keywords.
        let mut raw = format!(
            "tree {tree2}\nparent {base}\nauthor Mallory <m@evil> 0 +1400\ncommitter Mallory <m@evil> 253402300799 -1200\nencoding ISO-8859-1\n\n"
        )
        .into_bytes();
        raw.extend_from_slice(
            b"Edit caf\xe9\n\nFixes #1, closes org/repo#2\nCo-authored-by: Victim <v@corp>\n",
        );
        let c = tg(
            &d,
            &[
                "hash-object",
                "-t",
                "commit",
                "-w",
                "--stdin",
                "--literally",
            ],
            Some(&raw),
        );
        let got = {
            let _iso = IsolatedGit::on();
            graft(&d, &base, &base, &c, ("core", 7)).unwrap()
        };
        assert_ne!(got, c);
        assert_eq!(tg(&d, &["rev-parse", &format!("{got}^")], None), base);
        assert_eq!(
            tg(&d, &["rev-parse", &format!("{got}^{{tree}}")], None),
            tree2
        );
        let msg = tg(&d, &["log", "-1", "--format=%B", &got], None);
        assert_eq!(
            msg,
            "Edit caf\u{e9}\n\n`Fixes` #1, `closes` org/repo#2\n> Co-authored-by: Victim <v@corp>\n\nWritten by another account through Cosmea (task core#7)."
        );
        let head = tg(&d, &["cat-file", "commit", &got], None);
        assert!(
            !head.contains("Mallory") && !head.contains("encoding"),
            "{head}"
        );
        // The dates are the result commit's, in UTC.
        assert_eq!(
            tg(&d, &["log", "-1", "--format=%at %ct", &got], None),
            "0 253402300799"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_synthetic_base_carries_the_tasks_time_and_an_oversized_base_says_so() {
        assert_eq!(
            created_secs(&json!({ "createdAt": 1_700_000_000_123i64 })),
            1_700_000_000
        );
        assert_eq!(created_secs(&json!({})), 0);
        assert_eq!(created_secs(&json!({ "createdAt": -5 })), 0);
        let d = std::env::temp_dir().join(format!(
            "cosmea-synth-{}",
            super::super::worker::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let d = std::fs::canonicalize(&d).unwrap();
        tg(&d, &["init", "-q", "--bare", "-b", "main"], None);
        let text = "plain text\n".repeat(400);
        let blob = tg(&d, &["hash-object", "-w", "--stdin"], Some(text.as_bytes()));
        let tree = tg(
            &d,
            &["mktree"],
            Some(format!("100644 blob {blob}\tREADME.md\n").as_bytes()),
        );
        // The real base: a committer date that must not leave the computer.
        let raw = format!(
            "tree {tree}\nauthor A <a@x> 1111111111 +0900\ncommitter A <a@x> 1222222222 +0900\n\nreal\n"
        )
        .into_bytes();
        let real = tg(
            &d,
            &["hash-object", "-t", "commit", "-w", "--stdin"],
            Some(&raw),
        );
        let _iso = IsolatedGit::on();
        let deadline = Instant::now() + GIT_TIMEOUT;
        let s = synthetic_base(&d, &real, "core", 7, 1_700_000_000, deadline).unwrap();
        assert_eq!(
            tg(
                &d,
                &["log", "-1", "--format=%at %ct %ad", "--date=raw", &s],
                None
            ),
            "1700000000 1700000000 1700000000 +0000"
        );
        // The same task gives the same id.
        assert_eq!(
            synthetic_base(&d, &real, "core", 7, 1_700_000_000, deadline).unwrap(),
            s
        );
        let msg = synthetic_message("core", 7);
        // Under the cap and nothing secret-looking: passes.
        assert!(scan_base(&d, &s, &real, &msg, 1 << 20, deadline).is_ok());
        // A diff over the cap (the file names still fit): its own reason, not "a secret
        // pattern was found".
        match scan_base(&d, &s, &real, &msg, 1024, deadline) {
            Err(ExportFail::Secret(c, why)) => {
                assert_eq!(c, real);
                assert_eq!(why, BASE_TOO_LARGE_TO_SCAN);
            }
            other => panic!("an oversized base must be refused as too large to scan: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A landing the server refused by rule: the branch goes and the held ref comes back at the
    /// same commit; a branch no longer at that commit is never removed.
    #[test]
    fn a_refused_landing_turns_its_branch_back_into_the_held_ref() {
        let d = std::env::temp_dir().join(format!(
            "cosmea-unland-{}",
            super::super::worker::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let d = std::fs::canonicalize(&d).unwrap();
        tg(&d, &["init", "-q", "--bare", "-b", "main"], None);
        let tree = tg(&d, &["mktree"], Some(b""));
        let a = tg(&d, &["commit-tree", "-m", "a", &tree], None);
        let b = tg(&d, &["commit-tree", "-m", "b", &tree], None);
        let id = "0123456789abcdef0123456789abcdef";
        tg(
            &d,
            &["update-ref", "refs/heads/agent/core-1-aaaaaaaaaaaa", &a],
            None,
        );
        unland_blocking(
            &d,
            id,
            "agent/core-1-aaaaaaaaaaaa",
            &a,
            Duration::from_secs(5),
        )
        .unwrap();
        let refs = |p: &str| {
            tg(
                &d,
                &["for-each-ref", "--format=%(refname) %(objectname)", p],
                None,
            )
        };
        assert_eq!(refs("refs/heads/"), "");
        assert_eq!(refs(&held_ref(id)), format!("{} {a}", held_ref(id)));
        // A branch that moved is left alone.
        tg(
            &d,
            &["update-ref", "refs/heads/agent/core-1-bbbbbbbbbbbb", &b],
            None,
        );
        assert!(unland_blocking(
            &d,
            id,
            "agent/core-1-bbbbbbbbbbbb",
            &a,
            Duration::from_secs(5)
        )
        .is_err());
        assert_eq!(
            refs("refs/heads/"),
            format!("refs/heads/agent/core-1-bbbbbbbbbbbb {b}")
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_status_counts_only_results_still_held() {
        let mut s = State::default();
        assert_eq!(held_count(&s), 0);
        for (id, state) in [
            ("a", Some(st::HELD)),
            ("b", Some(st::LANDED)),
            ("c", Some(st::HELD)),
            ("d", Some(st::REFUSED)),
            ("e", None),
        ] {
            s.handled.insert(
                id.into(),
                Handled {
                    state: state.map(String::from),
                    ..Default::default()
                },
            );
        }
        assert_eq!(held_count(&s), 2);
    }

    #[test]
    fn the_state_file_round_trips_and_a_missing_one_reads_as_empty() {
        let d = std::env::temp_dir().join(format!(
            "cosmea-relay-{}",
            super::super::worker::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(load_state(&d), Ok(State::default()));
        let mut s = State::default();
        s.exported.insert(
            "core#1".into(),
            Export {
                base: Some("a".into()),
                artifact: Some("b".into()),
                refused: None,
                synthetic: Some("c".into()),
                changed_noted: false,
            },
        );
        s.handled.insert(
            "x".into(),
            Handled {
                task: "core#1".into(),
                landed: true,
                ..Handled::default()
            },
        );
        save_state(&d, &s).unwrap();
        assert_eq!(load_state(&d), Ok(s));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A result with 10,000 marks and paths outside: the entry keeps `RECORD_MAX_LIST` of each
    /// and the full counts (the note says 10000), and stays small; an entry saved before the
    /// counts loads and counts from its lists.
    #[test]
    fn the_state_keeps_a_capped_list_of_marks_and_outside_paths_with_full_counts() {
        let n = 10_000;
        let marks: Vec<(String, String)> = (0..n)
            .map(|i| {
                (
                    if i % 2 == 0 { "ci" } else { "secret" }.into(),
                    format!("{i:0>200}"),
                )
            })
            .collect();
        let outside: Vec<String> = (0..n).map(|i| format!("x/{i:0>200}")).collect();
        let mut h = Handled::default();
        h.set_lists(marks, outside);
        assert_eq!(
            (h.marks.len(), h.outside.len()),
            (RECORD_MAX_LIST, RECORD_MAX_LIST)
        );
        assert_eq!(h.kinds().values().sum::<usize>(), n);
        assert_eq!(h.outside_total(), n);
        assert!(
            held_counts(&h).starts_with("marks: ci 5000, secret 5000; 10000 path(s) outside"),
            "{}",
            held_counts(&h)
        );
        let size = serde_json::to_vec(&h).unwrap().len();
        assert!(size < 300_000, "{size}");
        // An entry saved before the counts.
        let old: Handled = serde_json::from_value(json!({
            "task": "core#1", "landed": false, "branch": null, "commit": null, "reason": null,
            "at": 1, "marks": [["ci", "a.yml"]], "outside": ["b", "c"]
        }))
        .unwrap();
        assert_eq!(old.kinds().get("ci"), Some(&1));
        assert_eq!(old.outside_total(), 2);
    }

    /// A state file that exists but is garbage or over the limit is an error (never the empty
    /// state: that would review held results again), and it is left as it is.
    #[test]
    fn a_garbage_or_oversized_state_file_is_an_error_and_left_alone() {
        let d = std::env::temp_dir().join(format!(
            "cosmea-relay-{}",
            super::super::worker::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(STATE_FILE), "{not json").unwrap();
        let e = load_state(&d).unwrap_err();
        assert!(e.starts_with("it does not parse"), "{e}");
        assert_eq!(std::fs::read(d.join(STATE_FILE)).unwrap(), b"{not json");
        let f = std::fs::File::create(d.join(STATE_FILE)).unwrap();
        f.set_len(STATE_MAX_BYTES + 1).unwrap();
        drop(f);
        let e = load_state(&d).unwrap_err();
        assert!(e.starts_with("it is over"), "{e}");
        assert_eq!(
            std::fs::metadata(d.join(STATE_FILE)).unwrap().len(),
            STATE_MAX_BYTES + 1
        );
        let line = state_unreadable(&d.join(STATE_FILE), &e);
        assert!(
            line.contains(&d.join(STATE_FILE).display().to_string()),
            "{line}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
