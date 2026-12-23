//! Piece H (write-only plan, Phase 3, step C-T1): the executor's safe tool list.
//!
//! A write-only job (another account's `code` task, the closed tool list) has no shell, so its
//! worker cannot run a formatter or a linter. `check_files {tool, paths[]}` runs one of a fixed
//! set of programs the runner's owner installed and named in `[accept.tools]` on files of the
//! worktree, and returns what the program printed:
//!
//! - each program is spawned by its absolute path (never through a shell, never looked up in
//!   `PATH`), with fixed options that ignore every configuration file (owner decision (c)7);
//! - the file's content is fed on stdin, so the program never opens a path of the worktree;
//! - the working directory is a fresh empty temporary folder, the environment is cleared but
//!   for `HOME` (another empty folder); `PATH` is not set;
//! - one program run lasts at most [`RUN_LIMIT`] (its process group is then killed), keeps at
//!   most [`OUTPUT_MAX`] bytes of output, and every output line goes through
//!   [`mask_secrets`];
//! - a path is checked with [`check_path`] against the job's profile, read only when it is a
//!   regular file (not a link) of at most [`FILE_MAX_BYTES`], and only when the tool fits its
//!   extension;
//! - a program inside the work folder, the job's worktree or any checkout is never run (the
//!   settings refuse such a path, and the run checks again: the default work folder is only
//!   known then).

// The settings part (names, paths, options) builds everywhere; running tools is unix only,
// like the workers that call it.
use std::ffi::OsString;
#[cfg(unix)]
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use super::profile::resolved;
#[cfg(unix)]
use super::profile::{check_path, mask_secrets, Profile};

/// The tools `check_files` knows, in the order the settings list them.
pub const NAMES: [&str; 4] = ["rustfmt", "gofmt", "ruff", "shellcheck"];

/// One program run at most this long; then its process group is killed.
pub const RUN_LIMIT: Duration = Duration::from_secs(30);

/// One `check_files` call at most this long, all its files together (below the 90 s the
/// worker's MCP program waits for the runner; files left when it is used up are not run).
pub const CALL_LIMIT: Duration = Duration::from_secs(75);

/// After a run ends, its output readers get at most this long to finish (a process that left
/// the tool's group may hold a pipe; the reader is then given up).
pub const READER_MARGIN: Duration = Duration::from_secs(5);

/// The longest the runner's socket and `cosmea worker-mcp` wait for a `check_files` answer
/// ([`super::worker_api::long_call_wait`]): the call's limit, one reader margin (only the run
/// in progress at the limit can add one: later files are not started) and 5 s for folders and
/// file reads. Below it, the connection would be cut while tools still run.
pub const CHECK_FILES_WAIT: Duration =
    Duration::from_secs(CALL_LIMIT.as_secs() + READER_MARGIN.as_secs() + 5);

/// The most tool processes the whole runner runs at once (all jobs together); a call waits
/// for a place until its own limit.
pub const MAX_RUNNING: usize = 4;

/// The most output kept of one program run (stdout, then stderr).
pub const OUTPUT_MAX: usize = 16 * 1024;

/// The largest file `check_files` reads.
pub const FILE_MAX_BYTES: u64 = 1024 * 1024;

/// The most paths in one call, and the longest path (characters).
pub const MAX_PATHS: usize = 20;
pub const MAX_PATH_CHARS: usize = 1024;

/// The Rust edition rustfmt parses with (the repository's `Cargo.toml` is not read; rustfmt's
/// own default for stdin, 2015, refuses `async fn`).
pub const RUST_EDITION: &str = "2021";

/// The fixed refusal of a tool name `check_files` does not know.
pub const UNKNOWN_TOOL: &str =
    "refused: unknown tool: check_files knows rustfmt, gofmt, ruff and shellcheck";

/// `check_files` outside a write-only job.
pub const NO_CHECK_FILES_HERE: &str = "check_files is not available for this task: it exists only for another account's task in write-only mode.";

/// The fixed refusal of a known tool this runner does not offer (not in `[accept.tools]`,
/// missing, not executable, or inside the work folder or a checkout).
pub fn not_on_list(tool: &str) -> String {
    format!("refused: {tool} is not on this runner's tool list")
}

/// The description of the worker tool.
pub const CHECK_FILES: &str = "Run a formatter or linter from this runner's fixed tool list on files in your worktree and return its output (nothing else can be run here). tool: rustfmt (.rs; prints the formatted file), gofmt (.go; prints a diff), ruff (.py, .pyi; lint findings) or shellcheck (.sh, .bash, .ksh, .bats; findings). The repository's own configuration files are ignored, so the result can differ from the project's configured style. Files are never changed: apply the fixes yourself. Tools not installed on this runner answer with a refusal.";

/// `[accept.tools]`, checked: the absolute path of each program; None: not offered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SafeTools {
    pub rustfmt: Option<PathBuf>,
    pub gofmt: Option<PathBuf>,
    pub ruff: Option<PathBuf>,
    pub shellcheck: Option<PathBuf>,
}

impl SafeTools {
    /// The configured path of `tool` (None: unknown or not configured).
    pub fn get(&self, tool: &str) -> Option<&Path> {
        match tool {
            "rustfmt" => self.rustfmt.as_deref(),
            "gofmt" => self.gofmt.as_deref(),
            "ruff" => self.ruff.as_deref(),
            "shellcheck" => self.shellcheck.as_deref(),
            _ => None,
        }
    }

    /// Every configured tool with its key.
    pub fn configured(&self) -> Vec<(&'static str, &Path)> {
        NAMES
            .iter()
            .filter_map(|n| self.get(n).map(|p| (*n, p)))
            .collect()
    }
}

/// Whether `p` lies inside one of `dirs`, as written or with links resolved on either side.
pub fn inside(p: &Path, dirs: &[PathBuf]) -> bool {
    let rp = resolved(p);
    dirs.iter()
        .any(|d| p.starts_with(d) || rp.starts_with(d) || rp.starts_with(resolved(d)))
}

/// A tool path as the settings take it: absolute, without `.` or `..` parts, outside `dirs`
/// (the work folder and every checkout).
pub fn tool_path_ok(key: &str, p: &Path, dirs: &[PathBuf]) -> Result<(), String> {
    let shown = || crate::login::clean(&p.to_string_lossy());
    if !p.is_absolute()
        || p.components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(format!(
            "{key} {}: an absolute path to the program (no . or .. parts)",
            shown()
        ));
    }
    if inside(p, dirs) {
        return Err(format!(
            "{key} {}: inside the work folder or a repository checkout, where a task could change it: install the tool elsewhere",
            shown()
        ));
    }
    Ok(())
}

/// The file extensions each tool takes.
pub fn extensions(tool: &str) -> &'static [&'static str] {
    match tool {
        "rustfmt" => &["rs"],
        "gofmt" => &["go"],
        "ruff" => &["py", "pyi"],
        "shellcheck" => &["sh", "bash", "ksh", "bats"],
        _ => &[],
    }
}

/// Whether `tool` takes the file `p` (by its extension).
pub fn fits(tool: &str, p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| extensions(tool).contains(&e))
}

/// The fixed options of `tool`: `config` is an empty file outside the worktree, `name` the
/// file's base name (ruff picks its rules for `.pyi` by it).
pub fn args_for(tool: &str, config: &Path, name: &str) -> Vec<OsString> {
    let s = |x: &str| OsString::from(x);
    match tool {
        "rustfmt" => vec![
            s("--emit"),
            s("stdout"),
            s("--edition"),
            s(RUST_EDITION),
            s("--config-path"),
            config.as_os_str().to_owned(),
        ],
        "gofmt" => vec![s("-d")],
        "ruff" => vec![
            s("check"),
            s("--isolated"),
            s("--no-cache"),
            // One argument: a name beginning with `-` is never taken for an option.
            OsString::from(format!("--stdin-filename={name}")),
            s("-"),
        ],
        "shellcheck" => vec![s("--norc"), s("-")],
        _ => Vec::new(),
    }
}

/// The limits of one call (tests set them shorter).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub run: Duration,
    pub call: Duration,
    pub output: usize,
    pub file: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            run: RUN_LIMIT,
            call: CALL_LIMIT,
            output: OUTPUT_MAX,
            file: FILE_MAX_BYTES,
        }
    }
}

/// What a write-only job's run hands its grant: the tools, the folders no tool may be in (the
/// work folder and every checkout), and the limits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Runner {
    pub tools: SafeTools,
    pub forbidden: Vec<PathBuf>,
    pub limits: Limits,
}

/// How one program run ended.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Exit(i32),
    TimedOut,
    Failed,
}

/// A fresh private folder under the system's temporary folder, removed when dropped.
#[cfg(unix)]
struct TempDir(PathBuf);

#[cfg(unix)]
impl TempDir {
    fn new() -> Option<TempDir> {
        use std::os::unix::fs::DirBuilderExt;
        let hex = super::worker::random_hex(12).ok()?;
        let p = std::env::temp_dir().join(format!("cosmea-tool-{hex}"));
        std::fs::DirBuilder::new().mode(0o700).create(&p).ok()?;
        let t = TempDir(p);
        for d in ["home", "work", "cfg"] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(t.0.join(d))
                .ok()?;
        }
        std::fs::File::create(t.0.join("cfg").join("rustfmt.toml")).ok()?;
        Some(t)
    }
}

#[cfg(unix)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A file not run because the call's time is used up.
#[cfg(unix)]
const USED_UP: &str = "not run: this call's time is used up; call again with fewer files";

/// A file not run because the runner's places for tool runs stayed taken until the call's
/// limit.
#[cfg(unix)]
const BUSY: &str =
    "not run: the runner was busy with other tool runs until this call's time was used up";

/// Tool processes running now, runner-wide ([`MAX_RUNNING`]).
#[cfg(unix)]
static RUNNING: (std::sync::Mutex<usize>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());

/// One of the [`MAX_RUNNING`] places, given back when dropped.
#[cfg(unix)]
struct Slot;

#[cfg(unix)]
impl Slot {
    /// A place, waiting at most `wait` for one.
    fn take(wait: Duration) -> Option<Slot> {
        let (m, cv) = &RUNNING;
        let end = Instant::now() + wait;
        let mut n = m.lock().unwrap_or_else(|e| e.into_inner());
        while *n >= MAX_RUNNING {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            n = cv
                .wait_timeout(n, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *n += 1;
        Some(Slot)
    }
}

#[cfg(unix)]
impl Drop for Slot {
    fn drop(&mut self) {
        let (m, cv) = &RUNNING;
        let mut n = m.lock().unwrap_or_else(|e| e.into_inner());
        *n = n.saturating_sub(1);
        cv.notify_one();
    }
}

#[cfg(unix)]
impl Runner {
    /// The program to run for `tool`: configured, absolute, outside the forbidden folders and
    /// the job's worktree (links resolved), a regular executable file. None: refused.
    pub fn program(&self, tool: &str, profile: &Profile) -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let p = self.tools.get(tool)?;
        let mut dirs = self.forbidden.clone();
        dirs.push(profile.worktree.clone());
        tool_path_ok(tool, p, &dirs).ok()?;
        let real = std::fs::canonicalize(p).ok()?;
        if inside(&real, &dirs) {
            return None;
        }
        let m = std::fs::metadata(&real).ok()?;
        (m.is_file() && m.permissions().mode() & 0o111 != 0).then_some(real)
    }

    /// [`Runner::check_files_until`] with a call that is never given up (tests).
    #[cfg(test)]
    pub fn check_files(&self, profile: &Profile, tool: &str, paths: &[String]) -> String {
        self.check_files_until(profile, tool, paths, &AtomicBool::new(false))
    }

    /// One `check_files` call: the answer text (refusals are answers too). `stop`: the call
    /// was given up (its connection is gone); no further file is started.
    pub fn check_files_until(
        &self,
        profile: &Profile,
        tool: &str,
        paths: &[String],
        stop: &AtomicBool,
    ) -> String {
        if !NAMES.contains(&tool) {
            return UNKNOWN_TOOL.into();
        }
        let Some(program) = self.program(tool, profile) else {
            return not_on_list(tool);
        };
        let start = Instant::now();
        let left = || self.limits.call.saturating_sub(start.elapsed());
        let mut out = String::new();
        for raw in paths {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let body = if left().is_zero() {
                USED_UP.to_string()
            } else {
                match Slot::take(left()) {
                    None => BUSY.to_string(),
                    Some(_slot) if !left().is_zero() && !stop.load(Ordering::SeqCst) => {
                        self.one(profile, &program, tool, raw, left().min(self.limits.run))
                    }
                    Some(_) => USED_UP.to_string(),
                }
            };
            out.push_str(&format!("== {} ==\n{body}\n", crate::login::clean(raw)));
        }
        out
    }

    /// One file: refused, or the program's end and output.
    fn one(
        &self,
        profile: &Profile,
        program: &Path,
        tool: &str,
        raw: &str,
        limit: Duration,
    ) -> String {
        let path = match check_path(profile, raw) {
            Ok(p) => p,
            Err(r) => return r.reason().to_string(),
        };
        if !fits(tool, &path) {
            return format!(
                "refused: {tool} takes only {} files",
                extensions(tool)
                    .iter()
                    .map(|e| format!(".{e}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let content = match read_plain(profile, raw, &path, self.limits.file) {
            Ok(c) => c,
            Err(e) => return e,
        };
        let Some(tmp) = TempDir::new() else {
            return "not run: the runner could not prepare a folder for the tool".into();
        };
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        let args = args_for(tool, &tmp.0.join("cfg").join("rustfmt.toml"), &name);
        let (end, stdout, stderr, over) = run(
            program,
            tool,
            &args,
            content,
            &tmp.0,
            limit,
            self.limits.output,
        );
        drop(tmp);
        let head = match end {
            End::Exit(0) => "exit 0".to_string(),
            End::Exit(c) => format!("exit {c}"),
            End::TimedOut => format!("stopped: it ran past {} s", limit.as_secs_f32()),
            End::Failed => "not run: the tool could not be started or ended abnormally".into(),
        };
        let mut all = stdout;
        all.extend_from_slice(&stderr);
        let mut text = String::from_utf8_lossy(&all)
            .lines()
            .map(mask_secrets)
            .collect::<Vec<_>>()
            .join("\n");
        if over {
            text.push_str(&format!(
                "\n[output cut at {} KiB]",
                self.limits.output / 1024
            ));
        }
        if text.is_empty() {
            head
        } else {
            format!("{head}\n{text}")
        }
    }
}

/// The file at `path` (checked), read when it is a regular file, not a link as typed or
/// resolved, of at most `max` bytes.
#[cfg(unix)]
fn read_plain(profile: &Profile, raw: &str, path: &Path, max: u64) -> Result<Vec<u8>, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let typed = profile.worktree.join(raw);
    let not_plain =
        || "refused: not a regular file (a folder, a link or something else)".to_string();
    match std::fs::symlink_metadata(&typed) {
        Ok(m) if !m.is_file() => return Err(not_plain()),
        Ok(_) => {}
        Err(_) => return Err("refused: no such file".into()),
    }
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| not_plain())?;
    let m = f.metadata().map_err(|_| not_plain())?;
    if !m.is_file() {
        return Err(not_plain());
    }
    if m.len() > max {
        return Err(format!(
            "refused: the file is larger than {} KiB",
            max / 1024
        ));
    }
    let mut b = Vec::new();
    f.take(max + 1)
        .read_to_end(&mut b)
        .map_err(|_| not_plain())?;
    if b.len() as u64 > max {
        return Err(format!(
            "refused: the file is larger than {} KiB",
            max / 1024
        ));
    }
    Ok(b)
}

/// Read `r` to its end, keeping at most `cap` bytes (the bool: there was more).
#[cfg(unix)]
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

/// Run `program args` (never a shell; `argv[0]` is `name`, not the path, which may hold the
/// user's name) in `dir/work` with only `HOME=dir/home` in its environment and `input` on
/// stdin, for at most `limit`. stdout and stderr are kept, together at most `cap` bytes (the
/// bool: there was more). At the limit the process group is killed.
#[cfg(unix)]
fn run(
    program: &Path,
    name: &str,
    args: &[OsString],
    input: Vec<u8>,
    dir: &Path,
    limit: Duration,
    cap: usize,
) -> (End, Vec<u8>, Vec<u8>, bool) {
    use std::os::unix::process::CommandExt;
    let mut c = Command::new(program);
    c.arg0(name)
        .args(args)
        .env_clear()
        .env("HOME", dir.join("home"))
        .current_dir(dir.join("work"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let Ok(mut child) = c.spawn() else {
        return (End::Failed, Vec::new(), Vec::new(), false);
    };
    let pid = child.id();
    if let Some(mut w) = child.stdin.take() {
        // A tool that stops reading early closes the pipe; the write then just fails.
        std::thread::spawn(move || {
            let _ = w.write_all(&input);
        });
    }
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let reader = |r: Option<Box<dyn Read + Send>>| {
        r.map(|r| {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let got = read_capped(r, cap);
                let _ = tx.send(());
                got
            })
        })
    };
    let out = reader(
        child
            .stdout
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
    );
    let err = reader(
        child
            .stderr
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
    );
    let readers = usize::from(out.is_some()) + usize::from(err.is_some());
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
        std::thread::sleep(Duration::from_millis(10));
    };
    // Review: the group is signalled only while its leader is not yet reaped (above, before
    // `wait`); once reaped, its id may belong to another process, so nothing is signalled
    // after. A process the tool left behind that holds a pipe only costs the reader margin:
    // its reader is then given up.
    let mut done = 0;
    let wait_end = Instant::now() + READER_MARGIN;
    while done < readers {
        let left = wait_end.saturating_duration_since(Instant::now());
        if rx.recv_timeout(left).is_err() {
            break;
        }
        done += 1;
    }
    let take = |h: Option<std::thread::JoinHandle<(Vec<u8>, bool)>>| match h {
        Some(h) if h.is_finished() => h.join().unwrap_or_default(),
        _ => (Vec::new(), false),
    };
    let (o, o_over) = take(out);
    let (mut e, e_over) = take(err);
    // Together at most `cap`: stdout first.
    let room = cap.saturating_sub(o.len());
    let e_cut = e.len() > room;
    e.truncate(room);
    (end, o, e, o_over || e_over || e_cut)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runner::profile::{profile_write_only, Fixed};

    /// A fresh folder for one test (resolved, so it matches the profile's worktree).
    struct Base(PathBuf);
    impl Base {
        fn new(tag: &str) -> Base {
            let p = std::env::temp_dir().join(format!(
                "cosmea-st-{tag}-{}",
                crate::runner::worker::random_hex(6).unwrap()
            ));
            std::fs::create_dir_all(p.join("work/t-1-0a1b2c3d/tree")).unwrap();
            std::fs::create_dir_all(p.join("bin")).unwrap();
            std::fs::create_dir_all(p.join("home")).unwrap();
            Base(std::fs::canonicalize(p).unwrap())
        }
        fn tree(&self) -> PathBuf {
            self.0.join("work/t-1-0a1b2c3d/tree")
        }
        fn profile(&self) -> Profile {
            profile_write_only(&Fixed {
                worktree: self.tree(),
                checkout: self.0.join("work/t-1-0a1b2c3d/repo"),
                home: Some(self.0.join("home")),
                deny_dirs: vec![],
                other_tasks: vec![],
                other_checkouts: vec![],
            })
        }
        fn write(&self, rel: &str, text: &str) {
            let p = self.tree().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        /// An executable script at `<base>/<rel>`.
        fn script(&self, rel: &str, body: &str) -> PathBuf {
            use std::os::unix::fs::PermissionsExt;
            let p = self.0.join(rel);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
        fn runner(&self, tools: SafeTools) -> Runner {
            Runner {
                tools,
                forbidden: vec![self.0.join("work")],
                limits: Limits::default(),
            }
        }
    }
    impl Drop for Base {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn executable(p: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }

    /// The real rustfmt of the active toolchain (`<sysroot>/bin/rustfmt`; the rustup proxy in
    /// `~/.cargo/bin` does not run with an empty HOME).
    fn real_rustfmt() -> Option<PathBuf> {
        let out = Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()
            .ok()?;
        let root = String::from_utf8(out.stdout).ok()?;
        let p = PathBuf::from(root.trim()).join("bin").join("rustfmt");
        executable(&p).then_some(p)
    }

    /// `name` in this test process's PATH (absolute entries only).
    fn in_path(name: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .filter(|d| d.is_absolute())
            .map(|d| d.join(name))
            .find(|p| executable(p))
    }

    fn skip(tool: &str) {
        eprintln!("note: {tool} is not installed here; this real-tool test is skipped");
    }

    fn paths(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn unknown_and_unconfigured_tools_get_fixed_refusals() {
        let b = Base::new("refuse");
        b.write("a.rs", "fn main(){}\n");
        let r = b.runner(SafeTools::default());
        let p = b.profile();
        assert_eq!(r.check_files(&p, "bash", &paths(&["a.rs"])), UNKNOWN_TOOL);
        for t in NAMES {
            assert_eq!(
                r.check_files(&p, t, &paths(&["a.rs"])),
                format!("refused: {t} is not on this runner's tool list")
            );
        }
        // Configured but missing, or not executable: the same refusal.
        let missing = b.0.join("bin/ruff");
        let plain = b.0.join("bin/shellcheck");
        std::fs::write(&plain, "#!/bin/sh\n").unwrap();
        let r = b.runner(SafeTools {
            ruff: Some(missing),
            shellcheck: Some(plain),
            ..Default::default()
        });
        assert_eq!(
            r.check_files(&p, "ruff", &paths(&["a.py"])),
            not_on_list("ruff")
        );
        assert_eq!(
            r.check_files(&p, "shellcheck", &paths(&["a.sh"])),
            not_on_list("shellcheck")
        );
    }

    /// A `rustfmt` placed in the repository never runs: not by a relative name (PATH is never
    /// consulted: `.` in it would not matter), not by its absolute path, not through a link
    /// outside that points into the worktree.
    #[test]
    fn a_tool_inside_the_worktree_or_work_folder_never_runs() {
        let b = Base::new("inside");
        let marker = b.0.join("marker");
        let body = format!("/usr/bin/touch {}", marker.display());
        b.write("rustfmt", &format!("#!/bin/sh\n{body}\n"));
        let in_tree = b.tree().join("rustfmt");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&in_tree, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        b.write("a.rs", "fn main(){}\n");
        let link = b.0.join("bin/rustfmt-link");
        std::os::unix::fs::symlink(&in_tree, &link).unwrap();
        let in_work = b.script("work/rustfmt", &body);
        let p = b.profile();
        for tool in [
            PathBuf::from("rustfmt"),
            PathBuf::from("./rustfmt"),
            in_tree.clone(),
            link,
            in_work,
            b.tree().join("../tree/rustfmt"),
        ] {
            let r = b.runner(SafeTools {
                rustfmt: Some(tool.clone()),
                ..Default::default()
            });
            assert_eq!(
                r.check_files(&p, "rustfmt", &paths(&["a.rs"])),
                not_on_list("rustfmt"),
                "{tool:?}"
            );
        }
        // Even with no forbidden folders listed, the job's worktree is one.
        let r = Runner {
            tools: SafeTools {
                rustfmt: Some(in_tree),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            r.check_files(&p, "rustfmt", &paths(&["a.rs"])),
            not_on_list("rustfmt")
        );
        assert!(!marker.exists(), "a tool inside the repository ran");
    }

    #[test]
    fn paths_are_checked_typed_and_read_safely() {
        let b = Base::new("paths");
        let tool = b.script("bin/fake", "/bin/cat");
        b.write("a.rs", "fn main() {}\n");
        b.write("a.py", "x = 1\n");
        b.write("big.rs", &"a".repeat(2048));
        std::fs::create_dir_all(b.tree().join("dir.rs")).unwrap();
        std::os::unix::fs::symlink(b.tree().join("a.rs"), b.tree().join("l.rs")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", b.tree().join("h.rs")).unwrap();
        b.write(".git/config.rs", "x");
        let mut r = b.runner(SafeTools {
            rustfmt: Some(tool),
            ..Default::default()
        });
        r.limits.file = 1024;
        let a = r.check_files(
            &b.profile(),
            "rustfmt",
            &paths(&[
                "a.rs",
                "a.py",
                "/etc/passwd",
                "../../x.rs",
                "dir.rs",
                "l.rs",
                "h.rs",
                ".git/config.rs",
                "big.rs",
                "none.rs",
            ]),
        );
        let parts: Vec<&str> = a.split("== ").skip(1).collect();
        assert_eq!(parts.len(), 10, "{a}");
        assert!(parts[0].starts_with("a.rs ==\nexit 0\nfn main() {}"), "{a}");
        assert!(
            parts[1].contains("refused: rustfmt takes only .rs files"),
            "{a}"
        );
        assert!(
            parts[2].contains("refused: only paths inside your worktree"),
            "{a}"
        );
        assert!(
            parts[3].contains("refused: only paths inside your worktree"),
            "{a}"
        );
        assert!(parts[4].contains("not a regular file"), "{a}");
        assert!(parts[5].contains("not a regular file"), "{a}");
        assert!(parts[6].contains("refused"), "{a}");
        assert!(parts[7].contains("refused: the worktree's .git"), "{a}");
        assert!(parts[8].contains("larger than 1 KiB"), "{a}");
        assert!(parts[9].contains("refused: no such file"), "{a}");
        assert!(!a.contains("root:"), "{a}");
    }

    /// The tool sees an empty working folder, only HOME (an empty folder) in its environment,
    /// and the content on stdin.
    #[test]
    fn the_tool_runs_in_an_empty_folder_with_a_cleared_environment() {
        let b = Base::new("env");
        let seen = b.0.join("cwd.txt");
        let tool = b.script(
            "bin/fake",
            &format!(
                "/bin/pwd > {seen}\n\
                 [ -z \"$(/bin/ls -A)\" ] && echo EMPTY-CWD\n\
                 [ -n \"$HOME\" ] && [ -d \"$HOME\" ] && [ -z \"$(/bin/ls -A \"$HOME\")\" ] && echo EMPTY-HOME\n\
                 echo \"KEYS: $(/usr/bin/env | /usr/bin/cut -d= -f1 | /usr/bin/sort | /usr/bin/tr '\\n' ' ')\"\n\
                 /bin/cat",
                seen = seen.display()
            ),
        );
        b.write("a.sh", "echo hi\n");
        let r = b.runner(SafeTools {
            shellcheck: Some(tool),
            ..Default::default()
        });
        let a = r.check_files(&b.profile(), "shellcheck", &paths(&["a.sh"]));
        assert!(a.starts_with("== a.sh ==\nexit 0\n"), "{a}");
        assert!(
            a.contains("\nEMPTY-CWD\n") && a.contains("\nEMPTY-HOME\n"),
            "{a}"
        );
        // /bin/sh may add PWD, SHLVL and `_` itself; nothing from the runner's environment
        // (no PATH, no TMPDIR, no USER).
        let keys = a
            .lines()
            .find_map(|l| l.strip_prefix("KEYS: "))
            .unwrap_or_else(|| panic!("{a}"));
        assert!(keys.split(' ').any(|k| k == "HOME"), "{a}");
        for k in keys.split(' ').filter(|k| !k.is_empty()) {
            assert!(
                matches!(k, "HOME" | "PWD" | "SHLVL" | "_" | "OLDPWD"),
                "{k} in {a}"
            );
        }
        assert!(a.ends_with("\necho hi\n"), "{a}");
        // It ran in a temporary folder outside the worktree, which is gone now.
        let cwd = std::fs::read_to_string(&seen).unwrap();
        let cwd = Path::new(cwd.trim());
        assert!(
            cwd.ends_with("work") && !cwd.starts_with(b.tree()),
            "{cwd:?}"
        );
        assert!(!cwd.exists() && !cwd.parent().unwrap().exists(), "{cwd:?}");
    }

    #[test]
    fn a_slow_tool_is_stopped_and_output_is_capped_and_masked() {
        let b = Base::new("limits");
        let slow = b.script("bin/slow", "/bin/sleep 30");
        let loud = b.script("bin/loud", "/usr/bin/yes abcdefgh | /usr/bin/head -n 20000");
        let secret = b.script(
            "bin/secret",
            // Split so secret scanners do not flag this fake value (repository convention).
            concat!(
                "echo 'to",
                "ken=abcdef0123456789abcdef'; echo 'Authorization: Bearer sk-abc123def456ghi789'"
            ),
        );
        b.write("a.rs", "fn main(){}\n");
        let p = b.profile();
        let mut r = b.runner(SafeTools {
            rustfmt: Some(slow),
            ..Default::default()
        });
        r.limits.run = Duration::from_millis(300);
        let t = Instant::now();
        let a = r.check_files(&p, "rustfmt", &paths(&["a.rs", "a.rs"]));
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
        assert_eq!(a.matches("stopped: it ran past 0.3 s").count(), 2, "{a}");
        // The call's own limit: files after it are not run.
        r.limits.call = Duration::from_millis(200);
        let a = r.check_files(&p, "rustfmt", &paths(&["a.rs", "a.rs"]));
        assert!(a.contains("not run: this call's time is used up"), "{a}");

        // Piece H review: a call given up starts no file.
        let marker = b.0.join("ran");
        let touch = b.script("bin/touch", &format!("/usr/bin/touch {}", marker.display()));
        let r = b.runner(SafeTools {
            rustfmt: Some(touch),
            ..Default::default()
        });
        let a = r.check_files_until(&p, "rustfmt", &paths(&["a.rs"]), &AtomicBool::new(true));
        assert!(a.is_empty() && !marker.exists(), "{a}");
        // The runner-wide places: all taken, a call waits, then gets none.
        let held: Vec<Slot> = (0..MAX_RUNNING)
            .map(|_| Slot::take(Duration::from_secs(30)).unwrap())
            .collect();
        assert!(Slot::take(Duration::from_millis(20)).is_none());
        drop(held);
        assert!(Slot::take(Duration::from_secs(30)).is_some());

        let r = b.runner(SafeTools {
            rustfmt: Some(loud),
            ..Default::default()
        });
        let a = r.check_files(&p, "rustfmt", &paths(&["a.rs"]));
        assert!(a.contains("[output cut at 16 KiB]"), "{}", a.len());
        assert!(a.len() < OUTPUT_MAX + 200, "{}", a.len());

        let r = b.runner(SafeTools {
            rustfmt: Some(secret),
            ..Default::default()
        });
        let a = r.check_files(&p, "rustfmt", &paths(&["a.rs"]));
        assert!(!a.contains("abcdef0123456789abcdef"), "{a}");
        assert!(!a.contains("sk-abc123def456ghi789"), "{a}");
    }

    #[test]
    fn tool_paths_in_settings_are_absolute_and_outside_work_and_checkouts() {
        let dirs = vec![PathBuf::from("/srv/work"), PathBuf::from("/home/u/repo")];
        assert!(tool_path_ok("accept.tools.ruff", Path::new("/usr/bin/ruff"), &dirs).is_ok());
        for bad in [
            "ruff",
            "./ruff",
            "bin/ruff",
            "/usr/../srv/work/ruff",
            "/usr/bin/../ruff",
        ] {
            let e = tool_path_ok("accept.tools.ruff", Path::new(bad), &dirs).unwrap_err();
            assert!(e.contains("an absolute path"), "{bad}: {e}");
        }
        for bad in ["/srv/work/bin/ruff", "/home/u/repo/ruff"] {
            let e = tool_path_ok("accept.tools.ruff", Path::new(bad), &dirs).unwrap_err();
            assert!(e.contains("inside the work folder"), "{bad}: {e}");
        }
        assert!(fits("rustfmt", Path::new("a/b.rs")));
        assert!(!fits("rustfmt", Path::new("a/b.rs.txt")));
        assert!(fits("ruff", Path::new("x.pyi")) && fits("shellcheck", Path::new("x.bash")));
        assert!(!fits("shellcheck", Path::new("Makefile")) && !fits("gofmt", Path::new("x.rs")));
        assert_eq!(
            args_for("ruff", Path::new("/c"), "x.py"),
            [
                "check",
                "--isolated",
                "--no-cache",
                "--stdin-filename=x.py",
                "-"
            ]
            .map(OsString::from)
        );
        assert_eq!(
            args_for("gofmt", Path::new("/c"), "x.go"),
            [OsString::from("-d")]
        );
        assert_eq!(
            args_for("shellcheck", Path::new("/c"), "x.sh"),
            ["--norc", "-"].map(OsString::from)
        );
        assert_eq!(
            args_for("rustfmt", Path::new("/c/rustfmt.toml"), "x.rs"),
            [
                "--emit",
                "stdout",
                "--edition",
                "2021",
                "--config-path",
                "/c/rustfmt.toml"
            ]
            .map(OsString::from)
        );
    }

    /// Hostile config: a repository `rustfmt.toml` is ignored, and `#[path]` is never followed.
    #[test]
    fn real_rustfmt_ignores_the_repository_config_and_never_follows_mod() {
        let Some(tool) = real_rustfmt() else {
            return skip("rustfmt");
        };
        let b = Base::new("rustfmt");
        b.write("rustfmt.toml", "hard_tabs = true\nmax_width = 20\n");
        b.write(".rustfmt.toml", "hard_tabs = true\nmax_width = 20\n");
        b.write(
            "src/a.rs",
            "#[path=\"/etc/passwd\"] mod x;\nmod y;\nfn main(){if true {let long_name_here = 1; let _ = long_name_here;}}\n",
        );
        b.write("src/y.rs", "fn   unformatted( ){}\n");
        let r = b.runner(SafeTools {
            rustfmt: Some(tool),
            ..Default::default()
        });
        let a = r.check_files(&b.profile(), "rustfmt", &paths(&["src/a.rs"]));
        assert!(a.contains("exit 0"), "{a}");
        assert!(
            a.contains("\n    if true {\n        let long_name_here = 1;"),
            "{a}"
        );
        assert!(!a.contains('\t'), "{a}");
        assert!(
            !a.contains("root:") && !a.contains("/bin/") && !a.contains("unformatted"),
            "{a}"
        );
        // A syntax error is reported, as a normal answer.
        b.write("src/bad.rs", "fn main({\n");
        let a = r.check_files(&b.profile(), "rustfmt", &paths(&["src/bad.rs"]));
        assert!(
            a.contains("exit 1") && a.contains("unclosed delimiter"),
            "{a}"
        );
    }

    /// Hostile config: `ruff.toml`, `pyproject.toml` and `.ruff.toml` that turn every rule off
    /// are ignored.
    #[test]
    fn real_ruff_ignores_the_repository_config() {
        let Some(tool) = in_path("ruff") else {
            return skip("ruff");
        };
        let b = Base::new("ruff");
        for f in ["ruff.toml", ".ruff.toml"] {
            b.write(f, "[lint]\nselect = []\nignore = [\"ALL\"]\n");
        }
        b.write("pyproject.toml", "[tool.ruff.lint]\nselect = []\n");
        b.write("pkg/a.py", "import os\nx = 1\n");
        let r = b.runner(SafeTools {
            ruff: Some(tool),
            ..Default::default()
        });
        let a = r.check_files(&b.profile(), "ruff", &paths(&["pkg/a.py"]));
        assert!(a.contains("exit 1") && a.contains("F401"), "{a}");
        assert!(
            !b.tree().join(".ruff_cache").exists() && !b.tree().join("pkg/.ruff_cache").exists()
        );
        // The file is not changed.
        assert_eq!(
            std::fs::read_to_string(b.tree().join("pkg/a.py")).unwrap(),
            "import os\nx = 1\n"
        );
    }

    /// Hostile config: `.shellcheckrc` with `disable=all` is ignored; `source` is not followed.
    #[test]
    fn real_shellcheck_ignores_the_repository_rc_and_follows_no_source() {
        let Some(tool) = in_path("shellcheck") else {
            return skip("shellcheck");
        };
        let b = Base::new("shellcheck");
        b.write(".shellcheckrc", "disable=all\nexternal-sources=true\n");
        // The sourced file has its own findings and an unclosed `if` (a parse error), which
        // would show if shellcheck read it.
        b.write("lib.sh", "echo $UNQUOTED_FROM_LIB\nif [ 1 = 1 ]; then\n");
        let lib = b.tree().join("lib.sh");
        b.write(
            "run.sh",
            &format!(
                "#!/bin/sh\n# shellcheck external-sources=true\n# shellcheck source={lib}\n. {lib}\n. ./lib.sh\necho $1\n",
                lib = lib.display()
            ),
        );
        let r = b.runner(SafeTools {
            shellcheck: Some(tool),
            ..Default::default()
        });
        let a = r.check_files(&b.profile(), "shellcheck", &paths(&["run.sh"]));
        assert!(a.contains("exit 1") && a.contains("SC2086"), "{a}");
        // Both sources, the directive's absolute path and the relative one: not followed.
        assert!(
            a.matches("SC1091 (info): Not following").count() == 2,
            "{a}"
        );
        assert!(!a.contains("UNQUOTED_FROM_LIB"), "{a}");
        for parse_error in ["SC1046", "SC1047", "SC1073", "lib.sh line"] {
            assert!(!a.contains(parse_error), "{parse_error}: {a}");
        }
    }

    #[test]
    fn real_gofmt_when_installed() {
        let Some(tool) = in_path("gofmt") else {
            return skip("gofmt");
        };
        let b = Base::new("gofmt");
        b.write("a.go", "package main\nfunc main(){}\n");
        let r = b.runner(SafeTools {
            gofmt: Some(tool),
            ..Default::default()
        });
        let a = r.check_files(&b.profile(), "gofmt", &paths(&["a.go"]));
        // `gofmt -d` exits 1 when it prints a diff (seen on CI's Linux runner).
        assert!(
            (a.contains("exit 0") || a.contains("exit 1")) && a.contains("+func main() {}"),
            "{a}"
        );
    }
}
