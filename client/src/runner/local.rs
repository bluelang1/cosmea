//! What the runner keeps on this computer per task: the task directories under the
//! work directory, their state files, the hand-back after a restart and the cleanup of
//! finished work.
//!
//! - Each runner's files live in its own folder of the configured work directory,
//!   `<work_dir>/r-<16 hex>` ([`scope_name`]: a stable hash of the server origin and the
//!   account), so two runners of one computer (two servers or two accounts) never meet.
//!   Directories left at the top level by an earlier build are left alone (logged once).
//! - `<scope>/<team>-<n>-<short>/` (0700) holds `tree/` (the worktree), `task.json` (the
//!   [`Record`]: team, number, branch, repository checkout, and the server, account and runner
//!   that wrote it; kept until the cleanup), `lease.json` (the [`LeaseState`]: the same owner,
//!   lease epoch, the runner's commit once made; removed when the run ends) and, once the
//!   worktree is gone but the branch is kept, `kept.json` (when). All 0600, no secrets (the
//!   worker key is `hook.key`).
//! - Nothing written in a task directory is trusted beyond what it can name: the directory
//!   must be a real directory directly under the scope folder, its name must be
//!   `<team>-<n>-<8 hex>` matching the files, the files must name this runner ([`Owner`]),
//!   the branch is always `agent/<that name>`, and the repository must be one of the settings'
//!   checkouts. A directory whose record names another owner (or none) is never touched. A
//!   path from task or agent text is never used.
//! - Removing a worktree: the runner deletes its `tree/` (no git runs in it), then removes
//!   exactly its own administrative entry `<common dir>/worktrees/<id>` in the user's checkout
//!   ([`forget_worktree`]: the entry whose `gitdir` file names this tree). `git worktree prune`
//!   is never run (it prunes every dangling worktree of the checkout, the user's own too), and
//!   `git worktree remove` is not used (without `--force` it runs `git status` inside the
//!   worktree).
//! - A branch is deleted only when its head is reachable from another local branch that is not
//!   `agent/…` or from a remote-tracking branch (a remote `HEAD` alone does not count), for
//!   every final state. Otherwise it is the only copy of the work: the branch stays, the
//!   worktree goes, and the task is listed as a kept branch until a person deletes it (then
//!   its directory goes) or it becomes reachable (then the branch goes too).
//! - Tampered worktrees (`DO-NOT-OPEN.txt` beside them) are kept for inspection, at most
//!   `tampered_keep_max` of them for at most `tampered_keep`; the oldest go first.
//! - A `none` task's record names no repository (an empty path; its `tree/` is an
//!   empty private directory, never a worktree, and its branch name is never made). Its whole
//!   directory goes when its run ends (kept only while its lease file is needed for a
//!   hand-back), after the hand-back at a restart, and at the cleanup: [`remove_scratch`], no
//!   git at all.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::job::git;

pub const RECORD_FILE: &str = "task.json";
pub const LEASE_FILE: &str = "lease.json";
pub const KEPT_FILE: &str = "kept.json";
/// The marker the commit step writes beside a tampered worktree (`job.rs`).
pub const MARKER: &str = "DO-NOT-OPEN.txt";
/// The largest state file read (they are a few hundred bytes).
const MAX_STATE_BYTES: u64 = 16 * 1024;

/// Who a task directory belongs to: the server origin, the account and the runner.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    pub server: String,
    pub account: String,
    pub runner: String,
}

/// The runner's own folder name under the configured work directory: `r-` and a 64-bit
/// FNV-1a hash of the server origin and the account uid (stable across builds; not secret).
pub fn scope_name(server: &str, account: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in server.bytes().chain([0u8]).chain(account.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("r-{h:016x}")
}

/// A folder named as [`scope_name`] names them (another runner's folder of the work
/// directory) or a task directory at the top level from an earlier build.
pub fn scope_like(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        (n.len() == 18 && n.starts_with("r-") && n[2..].bytes().all(|b| b.is_ascii_hexdigit()))
            || parse_name(n).is_some()
    })
}

/// The cleanup's record of a task this runner worked on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub team: String,
    pub seq: i64,
    pub branch: String,
    pub repository: PathBuf,
    pub owner: Owner,
    /// The workspace kind and the push address of the claim (`git` and `fork` tasks); its work
    /// is pushed there or nowhere ([`super::remote::push_allowed`]). None: another workspace,
    /// or a `git` task claimed before this was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_target: Option<super::remote::PushTarget>,
}

impl Record {
    /// The record of a `none` workspace (no repository).
    pub fn is_scratch(&self) -> bool {
        self.repository.as_os_str().is_empty()
    }
}

/// What a restart needs to hand the task back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseState {
    pub team: String,
    pub seq: i64,
    pub epoch: i64,
    /// The runner's own commit on the branch (made through the hardened commit step).
    pub commit: Option<String>,
    pub owner: Owner,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Kept {
    /// Unix seconds when the worktree went and the branch was kept.
    at: u64,
}

/// Write `value` as JSON to `path`, 0600, replacing an earlier file (never through a link).
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let text = serde_json::to_string(value).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    f.write_all(text.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// A small regular file's JSON (a link, a large file or bad JSON: None).
fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let m = std::fs::symlink_metadata(path).ok()?;
    if !m.file_type().is_file() || m.len() > MAX_STATE_BYTES {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The run ended: its lease file goes.
pub fn end_lease(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(LEASE_FILE));
}

/// One task directory of this runner under its scope folder.
#[derive(Debug, Clone)]
pub struct TaskDir {
    pub path: PathBuf,
    pub team: String,
    pub seq: i64,
    /// Always `agent/<directory name>`.
    pub branch: String,
    pub record: Record,
    pub lease: Option<LeaseState>,
    /// When the tamper marker was written (None: not tampered).
    pub tampered: Option<SystemTime>,
    /// The worktree (`tree/`) is still there.
    pub has_tree: bool,
    /// When the worktree went and the branch was kept (None: not so).
    pub kept_at: Option<SystemTime>,
}

impl TaskDir {
    pub fn key(&self) -> (String, i64) {
        (self.team.clone(), self.seq)
    }

    /// `team#n`.
    pub fn task(&self) -> String {
        format!("{}#{}", self.team, self.seq)
    }
}

/// `<team>-<n>-<8 hex>` → (team, n).
pub fn parse_name(name: &str) -> Option<(String, i64)> {
    let (rest, short) = name.rsplit_once('-')?;
    if short.len() != 8 || !short.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let (team, seq) = rest.rsplit_once('-')?;
    if team.is_empty() || seq.is_empty() || !seq.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: i64 = seq.parse().ok().filter(|n| *n > 0)?;
    (format!("{team}-{n}-{short}") == name).then(|| (team.to_string(), n))
}

/// Every task directory of `owner` under `work_dir` (real directories only, named as the
/// runner names them, with a record naming that owner; a lease file must agree too).
pub fn task_dirs(work_dir: &Path, owner: &Owner) -> Vec<TaskDir> {
    let Ok(rd) = std::fs::read_dir(work_dir) else {
        return Vec::new();
    };
    let mut out: Vec<TaskDir> = rd
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if !std::fs::symlink_metadata(&path).ok()?.file_type().is_dir() {
                return None;
            }
            let name = e.file_name().to_str()?.to_string();
            let (team, seq) = parse_name(&name)?;
            let branch = format!("agent/{name}");
            let record = read_json::<Record>(&path.join(RECORD_FILE)).filter(|r| {
                r.team == team && r.seq == seq && r.branch == branch && r.owner == *owner
            })?;
            let lease = read_json::<LeaseState>(&path.join(LEASE_FILE))
                .filter(|l| l.team == team && l.seq == seq && l.epoch > 0 && l.owner == *owner);
            let tampered = std::fs::symlink_metadata(path.join(MARKER))
                .ok()
                .filter(|m| m.file_type().is_file())
                .map(|m| m.modified().unwrap_or(SystemTime::UNIX_EPOCH));
            let has_tree = std::fs::symlink_metadata(path.join("tree")).is_ok();
            let kept_at = read_json::<Kept>(&path.join(KEPT_FILE))
                .map(|k| SystemTime::UNIX_EPOCH + Duration::from_secs(k.at));
            Some(TaskDir {
                path,
                team,
                seq,
                branch,
                record,
                lease,
                tampered,
                has_tree,
                kept_at,
            })
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Lease files under `work_dir` whose team is not among `teams` (status).
pub fn lease_files_of_other_teams(work_dir: &Path, owner: &Owner, teams: &[String]) -> Vec<String> {
    task_dirs(work_dir, owner)
        .iter()
        .filter(|d| d.lease.is_some() && !teams.contains(&d.team))
        .map(TaskDir::task)
        .collect()
}

/// `dir` checked: a real directory directly inside the (resolved) work directory, never a link.
fn checked_task_dir(work_dir: &Path, dir: &Path) -> Result<PathBuf, String> {
    let wd = std::fs::canonicalize(work_dir)
        .map_err(|e| format!("cannot resolve {}: {e}", work_dir.display()))?;
    let name = dir
        .file_name()
        .filter(|n| *n != "." && *n != "..")
        .ok_or_else(|| format!("{} has no name", dir.display()))?;
    if dir
        .parent()
        .map(std::fs::canonicalize)
        .transpose()
        .ok()
        .flatten()
        != Some(wd.clone())
    {
        return Err(format!(
            "{} is not directly inside the work directory; refused",
            dir.display()
        ));
    }
    let m = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if m.file_type().is_symlink() {
        return Err(format!(
            "{} is a symbolic link; refused (not followed)",
            dir.display()
        ));
    }
    if !m.file_type().is_dir() {
        return Err(format!("{} is not a directory; refused", dir.display()));
    }
    let real = std::fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if real != wd.join(name) {
        return Err(format!(
            "{} resolves outside the work directory; refused",
            dir.display()
        ));
    }
    Ok(real)
}

/// Delete a task directory: only a real directory directly inside the (resolved) work
/// directory; a link is refused, never followed (`remove_dir_all` does not follow links inside
/// it either). Nothing in it runs.
pub fn remove_task_dir(work_dir: &Path, dir: &Path) -> Result<(), String> {
    let real = checked_task_dir(work_dir, dir)?;
    std::fs::remove_dir_all(&real).map_err(|e| format!("cannot remove {}: {e}", dir.display()))
}

/// Delete a `none` task's directory (checked as [`remove_task_dir`]; every
/// directory in it made removable first, links never followed). No git runs.
pub fn remove_scratch(work_dir: &Path, dir: &Path) -> Result<(), String> {
    let real = checked_task_dir(work_dir, dir)?;
    let _ = make_removable(&real);
    std::fs::remove_dir_all(&real).map_err(|e| format!("cannot remove {}: {e}", dir.display()))
}

/// Delete only the worktree (`tree/`) of a checked task directory (a link there is removed
/// itself, not followed).
fn remove_tree(work_dir: &Path, dir: &Path) -> Result<(), String> {
    let real = checked_task_dir(work_dir, dir)?;
    let t = real.join("tree");
    match std::fs::symlink_metadata(&t) {
        Err(_) => Ok(()),
        Ok(m) if m.file_type().is_dir() => {
            let _ = make_removable(&t);
            std::fs::remove_dir_all(&t)
        }
        Ok(_) => std::fs::remove_file(&t),
    }
    .map_err(|e| format!("cannot remove {}: {e}", t.display()))
}

/// Give every directory under `dir` (itself included) owner rwx, so a `chmod 000` or
/// read-only directory an agent left does not stop the removal. Links are never followed or
/// changed (only real directories found with `symlink_metadata` are touched).
pub(crate) fn make_removable(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let m = std::fs::symlink_metadata(dir)?;
    if !m.file_type().is_dir() {
        return Ok(());
    }
    let mode = m.permissions().mode();
    if mode & 0o700 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700))?;
    }
    for e in std::fs::read_dir(dir)?.flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = make_removable(&e.path());
        }
    }
    Ok(())
}

/// `p` without `.` and `..` (lexically; the target may be gone).
fn normalized(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Remove exactly the administrative entry of the worktree `<work_dir>/<name>/tree` from
/// `repo`: the directory `<common dir>/worktrees/<id>` (a real directory directly there, not a
/// link) whose `gitdir` file names `<that tree>/.git` (a relative value, written with
/// `worktree.useRelativePaths`, is resolved against that directory). Every such entry goes (a
/// stale duplicate too). Nothing else in the checkout is touched and no git runs in the
/// worktree. Returns how many entries were removed.
pub fn forget_worktree(repo: &Path, work_dir: &Path, name: &str) -> Result<usize, String> {
    let common = git(repo, &["rev-parse", "--git-common-dir"])?;
    let common = if Path::new(&common).is_absolute() {
        PathBuf::from(common)
    } else {
        repo.join(common)
    };
    let common =
        std::fs::canonicalize(&common).map_err(|e| format!("{}: {e}", common.display()))?;
    let admin = common.join("worktrees");
    let Ok(m) = std::fs::symlink_metadata(&admin) else {
        return Ok(0);
    };
    if !m.file_type().is_dir() {
        return Err(format!("{} is not a directory", admin.display()));
    }
    let wd = std::fs::canonicalize(work_dir)
        .map_err(|e| format!("cannot resolve {}: {e}", work_dir.display()))?;
    let want: Vec<PathBuf> = [wd, work_dir.to_path_buf()]
        .iter()
        .map(|w| w.join(name).join("tree").join(".git"))
        .collect();
    let rd = std::fs::read_dir(&admin).map_err(|e| format!("{}: {e}", admin.display()))?;
    let mut removed = 0;
    for e in rd.flatten() {
        let p = e.path();
        if !std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_dir()) {
            continue;
        }
        let g = p.join("gitdir");
        let Ok(gm) = std::fs::symlink_metadata(&g) else {
            continue;
        };
        if !gm.file_type().is_file() || gm.len() > MAX_STATE_BYTES {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&g) else {
            continue;
        };
        let named = PathBuf::from(text.trim_end_matches(['\n', '\r']));
        let named = if named.is_absolute() {
            named
        } else {
            normalized(&p.join(named))
        };
        if want.contains(&named) {
            if p.parent() != Some(admin.as_path()) {
                return Err(format!("{} is not inside {}", p.display(), admin.display()));
            }
            std::fs::remove_dir_all(&p)
                .map_err(|e| format!("cannot remove {}: {e}", p.display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// The tampered directories to remove now: older than `keep`, then the oldest beyond `max`.
pub fn tampered_over_cap(
    dirs: &[TaskDir],
    max: usize,
    keep: Duration,
    now: SystemTime,
) -> Vec<PathBuf> {
    let mut t: Vec<(&TaskDir, SystemTime)> = dirs
        .iter()
        .filter_map(|d| d.tampered.map(|at| (d, at)))
        .collect();
    t.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.path.cmp(&b.0.path)));
    let mut out: Vec<PathBuf> = Vec::new();
    let mut left = t.len();
    for (d, at) in &t {
        let old = now.duration_since(*at).unwrap_or_default() > keep;
        if old || left > max {
            out.push(d.path.clone());
            left -= 1;
        }
    }
    out
}

/// The checkout `record` names, when it is one of the settings' repositories.
pub fn known_repo<'a>(record: &Record, repos: &'a [PathBuf]) -> Option<&'a PathBuf> {
    repos.iter().find(|p| **p == record.repository)
}

/// The branch's head commit in `repo` (None: no such branch).
pub fn branch_head(repo: &Path, branch: &str) -> Option<String> {
    git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}^{{commit}}"),
        ],
    )
    .ok()
    .filter(|h| !h.is_empty())
}

/// Whether `commit` is on a local branch that is not `agent/…` or on a remote-tracking branch
/// (merged into the base or another branch, or pushed). Symbolic refs (a remote's `HEAD`) do
/// not count by themselves.
pub fn reachable_elsewhere(repo: &Path, commit: &str) -> Result<bool, String> {
    let refs = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(symref)",
            "--contains",
            commit,
            "refs/heads/",
            "refs/remotes/",
        ],
    )?;
    Ok(refs.lines().any(|l| {
        let mut it = l.split(' ');
        let (r, sym) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
        sym.is_empty()
            && ((r.starts_with("refs/heads/") && !r.starts_with("refs/heads/agent/"))
                || (r.starts_with("refs/remotes/") && !r.ends_with("/HEAD")))
    }))
}

/// Whether `repo` is one of the runner's mirrors: `<…>/cache/<16 hex>.git` holding
/// the runner's URL file.
pub fn is_mirror(repo: &Path) -> bool {
    repo.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(super::remote::mirror_like)
        && repo.parent().and_then(|p| p.file_name()) == Some(std::ffi::OsStr::new("cache"))
        && repo.join(super::remote::URL_FILE).is_file()
}

/// Whether a task in `state` is finished for the cleanup (done, cancelled, discarded; `failed`
/// is not: a retry opens it again).
pub fn is_final(state: &str) -> bool {
    matches!(state, "done" | "cancelled" | "discarded")
}

/// What a cleanup did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cleaned {
    pub worktree_removed: bool,
    pub branch_deleted: bool,
    /// The branch stays: its head is reachable from nowhere else.
    pub branch_kept: bool,
}

/// Clean a finished task's directory. The branch is decided first; then the worktree goes
/// (its `tree/`, then its own administrative entry). The branch is deleted only when its head
/// is reachable from elsewhere; then (or when a person already deleted it) the whole task
/// directory goes. Otherwise the directory stays with `kept.json`. A tampered directory is
/// left to the cap; a repository not in the settings is not touched.
pub fn clean_final(work_dir: &Path, d: &TaskDir, repos: &[PathBuf]) -> Result<Cleaned, String> {
    if d.tampered.is_some() {
        return Ok(Cleaned::default());
    }
    // A `none` task: no repository, no branch; the directory goes.
    if d.record.is_scratch() {
        remove_scratch(work_dir, &d.path)?;
        return Ok(Cleaned {
            worktree_removed: d.has_tree,
            ..Cleaned::default()
        });
    }
    let repo = known_repo(&d.record, repos)
        .cloned()
        .ok_or("its repository is no longer in the settings; left as it is")?;
    let name = d
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("no directory name")?
        .to_string();
    // The task's base ref in the runner's mirror is no longer needed.
    if is_mirror(&repo) {
        if let Ok(r) = super::remote::task_ref(&name) {
            let _ = git(&repo, &["update-ref", "-d", &r]);
        }
    }
    let head = branch_head(&repo, &d.branch);
    let delete = match &head {
        Some(h) => reachable_elsewhere(&repo, h)?,
        None => false,
    };
    let mut out = Cleaned {
        worktree_removed: d.has_tree,
        ..Cleaned::default()
    };
    if head.is_some() && !delete {
        remove_tree(work_dir, &d.path)?;
        forget_worktree(&repo, work_dir, &name)?;
        if d.kept_at.is_none() {
            let at = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            write_json(&d.path.join(KEPT_FILE), &Kept { at })?;
        }
        out.branch_kept = true;
        return Ok(out);
    }
    // The worktree, its admin entries, then the branch; the record goes last, so a step that
    // fails leaves the task listed and tried again.
    remove_tree(work_dir, &d.path)?;
    forget_worktree(&repo, work_dir, &name)?;
    if head.is_some() {
        if let Err(e) = git(&repo, &["branch", "-D", "--", &d.branch]) {
            // Checked out in another worktree of the user, or the like: kept and listed.
            if d.kept_at.is_none() {
                let at = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                write_json(&d.path.join(KEPT_FILE), &Kept { at })?;
            }
            return Err(format!("branch {} could not be deleted: {e}", d.branch));
        }
        out.branch_deleted = true;
        // In the runner's own mirror, the note that the branch was pushed goes too
        // (never in a user's checkout, where `refs/remotes/…` is the user's).
        if is_mirror(&repo) {
            let _ = git(
                &repo,
                &["update-ref", "-d", &super::remote::pushed_ref(&d.branch)],
            );
        }
    }
    remove_task_dir(work_dir, &d.path)?;
    Ok(out)
}

/// Remove the tampered directories over the cap (plain removal; then their own worktree
/// entries in their checkouts). Returns the tasks removed and the errors.
pub fn cap_tampered(
    work_dir: &Path,
    owner: &Owner,
    max: usize,
    keep: Duration,
    repos: &[PathBuf],
) -> (Vec<String>, Vec<String>) {
    let dirs = task_dirs(work_dir, owner);
    let gone = tampered_over_cap(&dirs, max, keep, SystemTime::now());
    let mut removed = Vec::new();
    let mut errors = Vec::new();
    for p in &gone {
        let Some(d) = dirs.iter().find(|d| &d.path == p) else {
            continue;
        };
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        match remove_task_dir(work_dir, p) {
            Ok(()) => {
                removed.push(d.task());
                if let Some(r) = known_repo(&d.record, repos) {
                    if let Err(e) = forget_worktree(r, work_dir, &name) {
                        errors.push(e);
                    }
                }
            }
            Err(e) => errors.push(e),
        }
    }
    (removed, errors)
}

/// The tampered directories kept now: task and age in seconds, oldest first.
pub fn tampered_list(work_dir: &Path, owner: &Owner) -> Vec<(String, u64)> {
    let now = SystemTime::now();
    let mut v: Vec<(String, u64)> = task_dirs(work_dir, owner)
        .iter()
        .filter_map(|d| {
            d.tampered.map(|at| {
                (
                    d.task(),
                    now.duration_since(at).unwrap_or_default().as_secs(),
                )
            })
        })
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v
}

/// Branches kept because they are the only copy of finished work: task, branch, seconds
/// since kept; oldest first.
pub fn kept_list(work_dir: &Path, owner: &Owner) -> Vec<(String, String, u64)> {
    let now = SystemTime::now();
    let mut v: Vec<(String, String, u64)> = task_dirs(work_dir, owner)
        .iter()
        .filter(|d| !d.has_tree && d.tampered.is_none())
        .filter_map(|d| {
            d.kept_at.map(|at| {
                (
                    d.task(),
                    d.branch.clone(),
                    now.duration_since(at).unwrap_or_default().as_secs(),
                )
            })
        })
        .collect();
    v.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::remote::RemoteEntry;
    use serde_json::json;

    /// A scratch folder in the temporary directory (resolved, so it holds no link), removed
    /// when dropped: also when the test fails.
    struct Scratch(PathBuf);

    impl std::ops::Deref for Scratch {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for Scratch {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if std::fs::remove_dir_all(&self.0).is_err() {
                // A test that failed while a folder was locked (mode 0o000 or 0o500).
                unlock(&self.0);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    /// Gives the owner every right on each directory under `p` again; links are not followed.
    fn unlock(p: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let Ok(m) = std::fs::symlink_metadata(p) else {
            return;
        };
        if !m.is_dir() {
            return;
        }
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                unlock(&e.path());
            }
        }
    }

    fn scratch() -> Scratch {
        let d = std::env::temp_dir().join(format!(
            "cosmea-local-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        ));
        std::fs::create_dir_all(&d).unwrap();
        Scratch(std::fs::canonicalize(&d).unwrap())
    }

    fn owner(n: &str) -> Owner {
        Owner {
            server: format!("http://127.0.0.1:{n}"),
            account: "00000000-0000-4000-8000-000000000001".into(),
            runner: "00000000-0000-4000-8000-000000000002".into(),
        }
    }

    fn record(team: &str, seq: i64, name: &str, repo: &Path, o: &Owner) -> Record {
        Record {
            team: team.into(),
            seq,
            branch: format!("agent/{name}"),
            repository: repo.to_path_buf(),
            owner: o.clone(),
            push_target: None,
        }
    }

    /// A folder written before the push target was recorded still loads (and says none); the
    /// target is kept, and only `git` and `fork` tasks write the field at all.
    #[test]
    fn a_record_keeps_its_push_target_and_an_older_one_loads_without() {
        let w = scratch();
        let me = owner("1");
        let name = "core-4-0a1b2c3d";
        let d = w.join(name);
        std::fs::create_dir(&d).unwrap();
        let old = json!({
            "team": "core", "seq": 4, "branch": format!("agent/{name}"),
            "repository": "/r", "owner": me,
        });
        std::fs::write(d.join(RECORD_FILE), old.to_string()).unwrap();
        let v = task_dirs(&w, &me);
        assert_eq!(v[0].record.push_target, None);
        write_json(&d.join(RECORD_FILE), &v[0].record).unwrap();
        let text = std::fs::read_to_string(d.join(RECORD_FILE)).unwrap();
        assert!(!text.contains("push_target"), "{text}");
        for e in [
            RemoteEntry::for_tests("https://git.example.com/o/r.git", Path::new("/up")),
            RemoteEntry::fork_for_tests(
                "https://git.example.com/o/r.git",
                Path::new("/up"),
                "https://git.example.com/me/r.git",
                Path::new("/fork"),
            ),
        ] {
            let mut r = record("core", 4, name, Path::new("/r"), &me);
            r.push_target = Some(e.push_target());
            write_json(&d.join(RECORD_FILE), &r).unwrap();
            assert_eq!(task_dirs(&w, &me)[0].record, r);
        }
        std::fs::remove_dir_all(&w).unwrap();
    }

    /// git with a fixed identity and no user or system configuration.
    fn g(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A checkout and a task directory of `o` with a worktree on its agent branch (one commit
    /// on it when `commit`).
    fn task_with_tree(w: &Path, o: &Owner, seq: i64, commit: bool) -> (PathBuf, TaskDir) {
        let repo = w.parent().unwrap().join("repo");
        if !repo.exists() {
            std::fs::create_dir_all(&repo).unwrap();
            g(&repo, &["init", "-q", "-b", "main"]);
            g(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        }
        let name = format!("core-{seq}-0a1b2c3d");
        let d = w.join(&name);
        std::fs::create_dir_all(&d).unwrap();
        let tree = d.join("tree");
        g(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("agent/{name}"),
                tree.to_str().unwrap(),
            ],
        );
        if commit {
            std::fs::write(tree.join("work.txt"), "work\n").unwrap();
            g(&tree, &["add", "work.txt"]);
            g(&tree, &["commit", "-q", "-m", "work"]);
        }
        write_json(&d.join(RECORD_FILE), &record("core", seq, &name, &repo, o)).unwrap();
        let td = task_dirs(w, o).into_iter().find(|t| t.seq == seq).unwrap();
        (repo, td)
    }

    fn branches(repo: &Path) -> String {
        g(repo, &["branch", "--list", "--format=%(refname:short)"])
    }

    #[test]
    fn names_are_parsed_strictly() {
        assert_eq!(parse_name("core-12-0a1b2c3d"), Some(("core".into(), 12)));
        assert_eq!(
            parse_name("my-team-3-0a1b2c3d"),
            Some(("my-team".into(), 3))
        );
        for bad in [
            "core-12-0a1b2c3",
            "core-12-0a1b2c3g",
            "core--0a1b2c3d",
            "-12-0a1b2c3d",
            "core-012-0a1b2c3d",
            "core-0-0a1b2c3d",
            "core-x-0a1b2c3d",
            "..",
        ] {
            assert_eq!(parse_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_scope_folder_is_per_server_and_account_and_stable() {
        let a = scope_name("https://a.example.com", "acct-1");
        assert_eq!(a, scope_name("https://a.example.com", "acct-1"));
        assert_eq!(a.len(), 18);
        assert!(a.starts_with("r-"));
        assert_ne!(a, scope_name("https://b.example.com", "acct-1"));
        assert_ne!(a, scope_name("https://a.example.com", "acct-2"));
        assert_ne!(scope_name("ab", "c"), scope_name("a", "bc"));
    }

    #[test]
    fn state_files_that_disagree_with_the_name_or_owner_are_ignored() {
        let w = scratch();
        let me = owner("1");
        let d = w.join("core-4-0a1b2c3d");
        std::fs::create_dir(&d).unwrap();
        let mut r = record("core", 4, "elsewhere", Path::new("/r"), &me);
        write_json(&d.join(RECORD_FILE), &r).unwrap();
        assert!(
            task_dirs(&w, &me).is_empty(),
            "a branch other than its own name"
        );
        r.branch = "agent/core-4-0a1b2c3d".into();
        write_json(&d.join(RECORD_FILE), &r).unwrap();
        let lease = LeaseState {
            team: "core".into(),
            seq: 4,
            epoch: 2,
            commit: None,
            owner: me.clone(),
        };
        write_json(&d.join(LEASE_FILE), &lease).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(d.join(LEASE_FILE)).unwrap();
            assert_eq!(m.permissions().mode() & 0o777, 0o600);
        }
        std::fs::create_dir(w.join("not-a-task")).unwrap();
        let v = task_dirs(&w, &me);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].lease.as_ref().map(|l| l.epoch), Some(2));
        // Another runner (another server, same account and names): none of it is ours.
        assert!(task_dirs(&w, &owner("2")).is_empty());
        // A lease file of another owner in our directory is not ours either.
        write_json(
            &d.join(LEASE_FILE),
            &LeaseState {
                owner: owner("2"),
                ..lease
            },
        )
        .unwrap();
        assert!(task_dirs(&w, &me)[0].lease.is_none());
        assert_eq!(
            lease_files_of_other_teams(&w, &me, &["other".into()]),
            Vec::<String>::new()
        );
        std::fs::remove_dir_all(&w).unwrap();
    }

    /// A `none` task's directory (record without a repository) is removed whole by
    /// the cleanup, its locked subdirectories too, without git; a link in it is not followed.
    #[test]
    fn a_none_tasks_directory_is_removed_without_git() {
        use std::os::unix::fs::PermissionsExt;
        let w = scratch();
        let o = owner("1");
        let name = "core-7-0a1b2c3d";
        let d = w.join(name);
        crate::runner::job::scratch_dir(&d.join("tree")).unwrap_err();
        std::fs::create_dir_all(&d).unwrap();
        let tree = d.join("tree");
        crate::runner::job::scratch_dir(&tree).unwrap();
        assert_eq!(
            std::fs::metadata(&tree).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // Not empty, or already there: refused.
        assert!(crate::runner::job::scratch_dir(&tree).is_err());
        write_json(
            &d.join(RECORD_FILE),
            &record("core", 7, name, Path::new(""), &o),
        )
        .unwrap();
        // Its own scratch folder (a fixed name beside `w` was never removed).
        let outside = scratch();
        std::fs::write(outside.join("keep"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, tree.join("link")).unwrap();
        std::fs::create_dir_all(tree.join("locked/inner")).unwrap();
        std::fs::set_permissions(tree.join("locked"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let dirs = task_dirs(&w, &o);
        assert_eq!(dirs.len(), 1);
        assert!(dirs[0].record.is_scratch() && dirs[0].has_tree);
        let c = clean_final(&w, &dirs[0], &[]).unwrap();
        assert!(c.worktree_removed && !c.branch_deleted && !c.branch_kept);
        assert!(!d.exists());
        assert!(outside.join("keep").exists(), "a link is never followed");
        assert!(task_dirs(&w, &o).is_empty());
        // A record with a repository is not a scratch one.
        assert!(!record("core", 8, name, Path::new("/src/repo"), &o).is_scratch());
    }

    /// `remove_scratch` refuses a link to a directory and a directory that is not
    /// directly inside the work folder; nothing there is removed.
    #[test]
    fn remove_scratch_refuses_a_link_and_a_directory_outside_the_work_folder() {
        let w = scratch();
        // Beside the work folder, so it is removed by its own guard (it once was never removed).
        let outside = Scratch(w.parent().unwrap().join(format!(
            "{}-elsewhere",
            w.file_name().unwrap().to_str().unwrap()
        )));
        std::fs::create_dir_all(outside.join("core-1-0a1b2c3d/tree")).unwrap();
        std::fs::write(outside.join("core-1-0a1b2c3d/tree/keep"), "x").unwrap();
        // A link in the work folder named like a task directory, pointing outside.
        let link = w.join("core-1-0a1b2c3d");
        std::os::unix::fs::symlink(outside.join("core-1-0a1b2c3d"), &link).unwrap();
        assert!(remove_scratch(&w, &link).is_err());
        assert!(outside.join("core-1-0a1b2c3d/tree/keep").exists());
        assert!(
            std::fs::symlink_metadata(&link).is_ok(),
            "the link itself stays"
        );
        // A directory outside the work folder, and one nested deeper inside it.
        assert!(remove_scratch(&w, &outside.join("core-1-0a1b2c3d")).is_err());
        assert!(outside.join("core-1-0a1b2c3d/tree/keep").exists());
        let deep = w.join("core-2-0a1b2c3d/tree/core-3-0a1b2c3d");
        std::fs::create_dir_all(&deep).unwrap();
        assert!(remove_scratch(&w, &deep).is_err());
        assert!(deep.exists());
        // `..` spelled inside the path is not directly inside either.
        let dotted = w.join("core-2-0a1b2c3d/../core-2-0a1b2c3d/tree");
        assert!(remove_scratch(&w, &dotted).is_err());
        assert!(deep.exists());
    }

    #[test]
    fn a_linked_or_outside_directory_is_never_removed() {
        let w = scratch();
        let outside = scratch();
        std::fs::write(outside.join("keep.txt"), "x").unwrap();
        let link = w.join("core-5-0a1b2c3d");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let e = remove_task_dir(&w, &link).unwrap_err();
        assert!(e.contains("symbolic link"), "{e}");
        assert!(outside.join("keep.txt").exists());
        assert!(
            task_dirs(&w, &owner("1")).is_empty(),
            "a link is no task directory"
        );
        let e = remove_task_dir(&w, &outside).unwrap_err();
        assert!(e.contains("not directly inside"), "{e}");
        let e = remove_task_dir(&w, &w.join("..")).unwrap_err();
        assert!(e.contains("no name"), "{e}");
        // A real one, with a link inside it pointing out: the link goes, not its target.
        let d = w.join("core-6-0a1b2c3d");
        std::fs::create_dir(&d).unwrap();
        std::os::unix::fs::symlink(&outside, d.join("tree")).unwrap();
        remove_tree(&w, &d).unwrap();
        assert!(outside.join("keep.txt").exists() && d.exists());
        std::os::unix::fs::symlink(&outside, d.join("tree")).unwrap();
        remove_task_dir(&w, &d).unwrap();
        assert!(!d.exists());
        assert!(outside.join("keep.txt").exists());
        std::fs::remove_dir_all(&w).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn the_cleanup_never_prunes_a_users_missing_worktree() {
        let base = scratch();
        let w = base.join("work");
        std::fs::create_dir_all(&w).unwrap();
        let me = owner("1");
        let (repo, d) = task_with_tree(&w, &me, 7, false);
        // The user's own worktree, moved away for now (an unplugged drive): its admin data
        // (index, staged changes) must survive.
        let user = base.join("userwt");
        g(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "mine",
                user.to_str().unwrap(),
            ],
        );
        std::fs::write(user.join("staged.txt"), "staged\n").unwrap();
        g(&user, &["add", "staged.txt"]);
        std::fs::rename(&user, base.join("moved-away")).unwrap();
        let admin_before = g(&repo, &["worktree", "list", "--porcelain"]);
        assert!(admin_before.contains("userwt"));
        let c = clean_final(&w, &d, std::slice::from_ref(&repo)).unwrap();
        assert!(c.worktree_removed && c.branch_deleted, "{c:?}");
        let after = g(&repo, &["worktree", "list", "--porcelain"]);
        assert!(
            after.contains("userwt"),
            "the user's worktree entry was pruned: {after}"
        );
        assert!(!after.contains("core-7-0a1b2c3d"), "{after}");
        // Moved back, the user's staged change is still there.
        std::fs::rename(base.join("moved-away"), &user).unwrap();
        assert!(g(&user, &["diff", "--cached", "--name-only"]).contains("staged.txt"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn an_unmerged_commit_keeps_its_branch_whatever_the_final_state() {
        let base = scratch();
        let w = base.join("work");
        std::fs::create_dir_all(&w).unwrap();
        let me = owner("1");
        let (repo, d) = task_with_tree(&w, &me, 8, true);
        // Cancelled or discarded: the same rule as done.
        let c = clean_final(&w, &d, std::slice::from_ref(&repo)).unwrap();
        assert!(c.branch_kept && !c.branch_deleted, "{c:?}");
        assert!(branches(&repo).contains("agent/core-8-0a1b2c3d"));
        assert!(!d.path.join("tree").exists() && d.path.join(KEPT_FILE).is_file());
        assert!(!g(&repo, &["worktree", "list"]).contains("core-8"));
        let kept = kept_list(&w, &me);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0, "core#8");
        // A remote HEAD that points at the branch alone is not "pushed".
        g(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        g(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/heads/agent/core-8-0a1b2c3d",
            ],
        );
        let head = branch_head(&repo, "agent/core-8-0a1b2c3d").unwrap();
        assert!(!reachable_elsewhere(&repo, &head).unwrap());
        // Another agent branch does not count either.
        g(&repo, &["branch", "agent/other-1-0a1b2c3d", &head]);
        assert!(!reachable_elsewhere(&repo, &head).unwrap());
        // Pushed: now the branch and the directory go.
        g(
            &repo,
            &["update-ref", "refs/remotes/origin/agent-core-8", &head],
        );
        assert!(reachable_elsewhere(&repo, &head).unwrap());
        let d = task_dirs(&w, &me).into_iter().next().unwrap();
        let c = clean_final(&w, &d, std::slice::from_ref(&repo)).unwrap();
        assert!(c.branch_deleted, "{c:?}");
        assert!(!d.path.exists());
        assert!(!branches(&repo).contains("agent/core-8-0a1b2c3d"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_repository_not_in_the_settings_is_not_touched() {
        let base = scratch();
        let w = base.join("work");
        std::fs::create_dir_all(&w).unwrap();
        let (repo, d) = task_with_tree(&w, &owner("1"), 9, false);
        assert!(clean_final(&w, &d, &[]).is_err());
        assert!(d.path.join("tree").is_dir());
        assert!(branches(&repo).contains("agent/core-9-0a1b2c3d"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    fn tampered_at(path: &str, secs_ago: u64) -> TaskDir {
        let (team, seq) = parse_name(path).unwrap();
        TaskDir {
            path: PathBuf::from(path),
            record: record(&team, seq, path, Path::new("/r"), &owner("1")),
            team,
            seq,
            branch: format!("agent/{path}"),
            lease: None,
            tampered: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(10_000_000 - secs_ago)),
            has_tree: true,
            kept_at: None,
        }
    }

    #[test]
    fn tampered_directories_are_capped_by_count_and_by_age_oldest_first() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000_000);
        let day = 86_400;
        let dirs = vec![
            tampered_at("core-1-0a1b2c3d", 2 * day),
            tampered_at("core-2-0a1b2c3d", 8 * day),
            tampered_at("core-3-0a1b2c3d", day),
            tampered_at("core-4-0a1b2c3d", 3 * day),
        ];
        let week = Duration::from_secs(7 * day);
        assert_eq!(
            tampered_over_cap(&dirs, 20, week, now),
            [PathBuf::from("core-2-0a1b2c3d")]
        );
        assert_eq!(
            tampered_over_cap(&dirs, 2, week, now),
            [
                PathBuf::from("core-2-0a1b2c3d"),
                PathBuf::from("core-4-0a1b2c3d")
            ]
        );
        assert!(tampered_over_cap(&dirs, 0, week, now).len() == 4);
        let mut plain = tampered_at("core-9-0a1b2c3d", 30 * day);
        plain.tampered = None;
        assert!(tampered_over_cap(&[plain], 0, Duration::ZERO, now).is_empty());
    }

    #[test]
    fn final_states() {
        for s in ["done", "cancelled", "discarded"] {
            assert!(is_final(s), "{s}");
        }
        for s in ["open", "claimed", "blocked", "review", "failed", ""] {
            assert!(!is_final(s), "{s}");
        }
    }

    #[test]
    fn relative_admin_paths_and_locked_directories_are_cleaned() {
        use std::os::unix::fs::PermissionsExt;
        let base = scratch();
        let w = base.join("work");
        std::fs::create_dir_all(&w).unwrap();
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        g(&repo, &["init", "-q", "-b", "main"]);
        g(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        g(&repo, &["config", "worktree.useRelativePaths", "true"]);
        let (_, d) = task_with_tree(&w, &owner("1"), 10, false);
        let admin = std::fs::read_to_string(repo.join(".git/worktrees/tree/gitdir")).unwrap();
        assert!(
            !admin.starts_with('/'),
            "the test needs a relative gitdir: {admin}"
        );
        // A directory the agent locked, and a link to an outside directory whose mode stays.
        let tree = d.path.join("tree");
        let outside = base.join("outside");
        std::fs::create_dir_all(outside.join("inner")).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o500)).unwrap();
        std::fs::create_dir_all(tree.join("locked/deep")).unwrap();
        std::fs::write(tree.join("locked/deep/f.txt"), "x").unwrap();
        std::fs::set_permissions(
            tree.join("locked/deep"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        std::fs::set_permissions(tree.join("locked"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        std::os::unix::fs::symlink(&outside, tree.join("out")).unwrap();
        let c = clean_final(&w, &d, std::slice::from_ref(&repo)).unwrap();
        assert!(c.branch_deleted, "{c:?}");
        assert!(!d.path.exists());
        assert!(!g(&repo, &["worktree", "list", "--porcelain"]).contains("core-10"));
        let m = std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777;
        assert_eq!(m, 0o500, "the link's target was changed");
        assert!(outside.join("inner").is_dir());
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_branch_that_cannot_be_deleted_keeps_its_record_and_is_listed() {
        let base = scratch();
        let w = base.join("work");
        std::fs::create_dir_all(&w).unwrap();
        let me = owner("1");
        let (repo, d) = task_with_tree(&w, &me, 12, false);
        // The user checked the branch out in a worktree of their own: git refuses `branch -D`.
        g(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-f",
                base.join("userwt").to_str().unwrap(),
                &d.branch,
            ],
        );
        assert!(clean_final(&w, &d, std::slice::from_ref(&repo)).is_err());
        assert!(d.path.join(RECORD_FILE).is_file(), "the task was forgotten");
        assert!(!d.path.join("tree").exists());
        assert_eq!(kept_list(&w, &me).len(), 1);
        assert!(branches(&repo).contains(&d.branch));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
