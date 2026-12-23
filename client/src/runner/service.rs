//! `cosmea runner service` (stage M5e): one per-user unit per server that runs
//! `cosmea runner run`, as a launchd agent (macOS) or a systemd user unit (Linux). Unix only.
//!
//! - Nothing here but [`surroundings`] reads the environment or knows a real home: the
//!   surroundings are a [`Host`], the service manager is a [`Manager`]. Tests pass temporary
//!   folders and fakes; `main.rs` and `init` pass the real ones.
//! - The unit holds the absolute path of this binary, the server's origin, the log file and
//!   exactly two variables, `PATH` and `COSMEA_CONFIG_DIR`. No token, no key.
//! - A program that starts at every sign-in is persistence, so [`install`] refuses anything
//!   another user could change ([`safe_path`]) and refuses root.
//! - The text of a unit is made by pure functions ([`render`]) for both managers on both
//!   systems; [`parse`] reads back what they wrote (for [`inspect`]).

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::control;
use super::log::{old_file, printable};
use super::settings::{self, Settings};
use crate::credentials::{Store, ENV_DIR};

pub const NOT_SUPPORTED: &str =
    "`cosmea runner service` works on macOS (launchd) and Linux (systemd) only";
pub const NOT_AS_ROOT: &str =
    "`cosmea runner service` installs for one user, never as root or with sudo: run it as yourself";

/// The managers' own default folders, always last in the unit's `PATH` (the workers need a
/// shell and the core tools).
const FIXED_PATH: [&str; 2] = ["/usr/bin", "/bin"];

/// Which service manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Launchd,
    Systemd,
}

impl Kind {
    /// The one of this system; None: neither macOS nor Linux.
    pub fn host() -> Option<Kind> {
        if cfg!(target_os = "macos") {
            Some(Kind::Launchd)
        } else if cfg!(target_os = "linux") {
            Some(Kind::Systemd)
        } else {
            None
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Launchd => "launchd",
            Kind::Systemd => "systemd",
        }
    }
}

/// The surroundings of one service.
#[derive(Debug, Clone)]
pub struct Host {
    pub kind: Kind,
    pub home: PathBuf,
    /// Where the manager reads this user's units.
    pub unit_dir: PathBuf,
    /// `cosmea`'s state folder (the log goes under it).
    pub state_dir: PathBuf,
    /// The credentials folder in use.
    pub config_dir: PathBuf,
    pub uid: u32,
    /// This program, absolute and canonical.
    pub exe: PathBuf,
    /// `PATH` as it is now.
    pub path_var: Option<OsString>,
}

impl Host {
    /// From the environment `env`; `config_dir` is [`Store::from_env`]'s.
    pub fn new(
        kind: Kind,
        env: impl Fn(&str) -> Option<OsString>,
        config_dir: PathBuf,
        uid: u32,
        exe: PathBuf,
    ) -> Result<Host, String> {
        let dir = |k: &str| env(k).map(PathBuf::from).filter(|p| p.is_absolute());
        let home = dir("HOME").ok_or("HOME is not set to an absolute path")?;
        let unit_dir = match kind {
            Kind::Launchd => home.join("Library/LaunchAgents"),
            Kind::Systemd => dir("XDG_CONFIG_HOME")
                .unwrap_or_else(|| home.join(".config"))
                .join("systemd/user"),
        };
        let state_dir = dir("XDG_STATE_HOME")
            .unwrap_or_else(|| home.join(".local/state"))
            .join("cosmea");
        Ok(Host {
            kind,
            unit_dir,
            state_dir,
            config_dir,
            uid,
            exe,
            path_var: env("PATH"),
            home,
        })
    }

    fn state_dir_is_default(&self) -> bool {
        self.state_dir == self.home.join(".local/state/cosmea")
    }

    pub fn log_file(&self, server: &str) -> PathBuf {
        self.state_dir.join("log").join(log_name(server))
    }

    pub fn unit(&self, server: &str) -> Unit {
        let key = control::key(server);
        let (name, file) = match self.kind {
            Kind::Launchd => {
                let label = format!("com.cosmea.runner.{key}");
                (label.clone(), format!("{label}.plist"))
            }
            Kind::Systemd => {
                let unit = format!("cosmea-runner-{key}.service");
                (unit.clone(), unit)
            }
        };
        Unit {
            name,
            path: self.unit_dir.join(file),
            uid: self.uid,
        }
    }
}

fn log_name(server: &str) -> String {
    format!("runner-{}.log", control::key(server))
}

/// The user this process runs as: the owner of a file it makes (and removes). Not the owner of
/// the home folder, which under `sudo` is still the person's.
pub fn current_uid() -> Result<u32, String> {
    let p = std::env::temp_dir().join(format!(
        "cosmea-uid-{}-{}",
        std::process::id(),
        super::worker::random_hex(8)?
    ));
    let e = |e| format!("cannot find out which user this is ({}): {e}", p.display());
    let f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&p)
        .map_err(e)?;
    let uid = f.metadata().map(|m| m.uid()).map_err(e);
    let _ = fs::remove_file(&p);
    uid
}

/// One unit as its manager knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    /// launchd's label, or systemd's unit name.
    pub name: String,
    pub path: PathBuf,
    pub uid: u32,
}

/// What a unit starts: the arguments (the program first) and the whole environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contents {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl Contents {
    fn arg(&self, flag: &str) -> Option<&str> {
        let i = self.argv.iter().position(|a| a == flag)?;
        self.argv.get(i + 1).map(String::as_str)
    }

    fn var(&self, name: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

// ---- The text of a unit ----

pub fn render(kind: Kind, name: &str, c: &Contents) -> String {
    match kind {
        Kind::Launchd => plist(name, c),
        Kind::Systemd => systemd(c),
    }
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn unxml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn plist(label: &str, c: &Contents) -> String {
    let mut args = String::new();
    for a in &c.argv {
        args.push_str(&format!("        <string>{}</string>\n", xml(a)));
    }
    let mut env = String::new();
    for (k, v) in &c.env {
        env.push_str(&format!(
            "        <key>{}</key>\n        <string>{}</string>\n",
            xml(k),
            xml(v)
        ));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{}</string>
    <key>ProgramArguments</key>
    <array>
{args}    </array>
    <key>EnvironmentVariables</key>
    <dict>
{env}    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>30</integer>
</dict>
</plist>
"#,
        xml(label)
    )
}

/// `s` in double quotes for a unit file. `dollar`: also write `$` as `$$`. systemd expands `$`
/// only in the arguments after the program: in the program's path and in `Environment=` it
/// has no meaning, and `$$` would stay two characters (systemd.exec(5); `config_parse_exec`).
fn quoted(s: &str, dollar: bool) -> String {
    let mut out = String::from("\"");
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' if dollar => out.push_str("$$"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn systemd(c: &Contents) -> String {
    let exec: Vec<String> = c
        .argv
        .iter()
        .enumerate()
        .map(|(i, a)| quoted(a, i > 0))
        .collect();
    let env: String = c
        .env
        .iter()
        .map(|(k, v)| format!("Environment={}\n", quoted(&format!("{k}={v}"), false)))
        .collect();
    format!(
        "[Unit]\n\
         Description=Cosmea runner\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={}\n\
         {env}\
         Restart=on-failure\n\
         RestartSec=5\n\
         RestartSteps=6\n\
         RestartMaxDelaySec=300\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exec.join(" ")
    )
}

/// What a unit written by [`render`] starts. None: not in that form.
pub fn parse(kind: Kind, text: &str) -> Option<Contents> {
    let c = match kind {
        Kind::Launchd => {
            let after = |key: &str, open: &str, close: &str| -> Option<&str> {
                let (_, t) = text.split_once(&format!("<key>{key}</key>"))?;
                let (body, _) = t.trim_start().strip_prefix(open)?.split_once(close)?;
                Some(body)
            };
            let items = |body: &str, tag: &str| -> Vec<String> {
                body.split(&format!("<{tag}>"))
                    .skip(1)
                    .filter_map(|s| s.split_once(&format!("</{tag}>")))
                    .map(|(s, _)| unxml(s))
                    .collect()
            };
            let env = after("EnvironmentVariables", "<dict>", "</dict>")?;
            Contents {
                argv: items(after("ProgramArguments", "<array>", "</array>")?, "string"),
                env: items(env, "key")
                    .into_iter()
                    .zip(items(env, "string"))
                    .collect(),
            }
        }
        Kind::Systemd => {
            let mut c = Contents {
                argv: words(text.lines().find_map(|l| l.strip_prefix("ExecStart="))?, 1)?,
                env: Vec::new(),
            };
            for l in text.lines().filter_map(|l| l.strip_prefix("Environment=")) {
                for w in words(l, usize::MAX)? {
                    let (k, v) = w.split_once('=')?;
                    c.env.push((k.into(), v.into()));
                }
            }
            c
        }
    };
    (!c.argv.is_empty()).then_some(c)
}

/// The words of a line made by [`quoted`]; `$$` is one `$` from word number `dollar` on.
fn words(line: &str, dollar: usize) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut it = line.chars().peekable();
    while it.peek().is_some() {
        if it.next()? != '"' {
            return None;
        }
        let mut w = String::new();
        loop {
            match it.next()? {
                '"' => break,
                '\\' => w.push(it.next()?),
                '%' => w.push(it.next().filter(|c| *c == '%')?),
                '$' if out.len() >= dollar => w.push(it.next().filter(|c| *c == '$')?),
                c => w.push(c),
            }
        }
        out.push(w);
        if it.next_if_eq(&' ').is_none() && it.peek().is_some() {
            return None;
        }
    }
    Some(out)
}

// ---- What is refused ----

fn shown(p: &Path) -> String {
    printable(&p.to_string_lossy())
}

/// `p` as text a unit can hold: UTF-8, absolute, without control characters.
fn unit_text<'a>(what: &str, p: &'a Path) -> Result<&'a str, String> {
    let s = p
        .to_str()
        .ok_or_else(|| format!("{what} {}: not valid UTF-8", shown(p)))?;
    if s.chars()
        .any(|c| c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}'))
    {
        return Err(format!("{what} {}: holds a control character", shown(p)));
    }
    if !p.is_absolute() {
        return Err(format!(
            "{what} {}: not an absolute path; give it as an absolute one",
            shown(p)
        ));
    }
    Ok(s)
}

/// Whether nobody but this user and root can change `path` or what it leads to: every folder
/// on the way, through every link, up to the target itself belongs to one of the two and is
/// not writable by group or others. A folder on the way with the sticky bit (like `/tmp`)
/// passes for its own bits: others cannot replace what this user owns in it.
/// Also refuses what a unit cannot hold ([`unit_text`]). `what` names it in the error.
pub fn safe_path(what: &str, path: &Path, uid: u32) -> Result<(), String> {
    unit_text(what, path)?;
    let bad = |why: String| format!("{what} {}: {why}", shown(path));
    let owner = |p: &Path, m: &fs::Metadata| {
        if m.uid() == uid || m.uid() == 0 {
            Ok(())
        } else {
            Err(bad(format!("{} belongs to another user", shown(p))))
        }
    };
    let look = |p: &Path| {
        fs::symlink_metadata(p).map_err(|e| bad(format!("cannot inspect {}: {e}", shown(p))))
    };
    let mode = |p: &Path, m: &fs::Metadata, last: bool| {
        if m.mode() & 0o022 == 0 || (!last && m.mode() & 0o1000 != 0) {
            return Ok(());
        }
        Err(bad(format!(
            "{} can be written by other users (mode {:o}); run `chmod go-w` on it and try again",
            shown(p),
            m.mode() & 0o7777
        )))
    };
    // The names still to walk, the next one last.
    let names = |p: &Path| -> Vec<OsString> {
        p.components()
            .rev()
            .filter(|c| matches!(c, Component::Normal(_) | Component::ParentDir))
            .map(|c| c.as_os_str().to_os_string())
            .collect()
    };
    let mut at = PathBuf::from("/");
    let mut todo = names(path);
    let mut links = 0;
    while let Some(name) = todo.pop() {
        if name == ".." {
            at.pop();
            continue;
        }
        let next = at.join(&name);
        let m = look(&next)?;
        owner(&next, &m)?;
        if m.file_type().is_symlink() {
            links += 1;
            if links > 40 {
                return Err(bad("too many symbolic links".into()));
            }
            let target = fs::read_link(&next)
                .map_err(|e| bad(format!("cannot read the link {}: {e}", shown(&next))))?;
            if target.is_absolute() {
                at = PathBuf::from("/");
            }
            todo.extend(names(&target));
            continue;
        }
        mode(&next, &m, false)?;
        at = next;
    }
    let m = look(&at)?;
    owner(&at, &m)?;
    mode(&at, &m, true)
}

/// [`safe_path`] for a folder that may not be there yet: then the nearest one above it that is.
fn safe_folder(what: &str, dir: &Path, uid: u32) -> Result<(), String> {
    unit_text(what, dir)?;
    let there = dir
        .ancestors()
        .find(|p| {
            !matches!(fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        })
        .unwrap_or(dir);
    safe_path(what, there, uid)
}

// ---- The unit's PATH ----

fn is_fixed(d: &Path) -> bool {
    FIXED_PATH.iter().any(|f| Path::new(f) == d)
}

/// The folders of the unit's `PATH`: the programs', then the given ones, then the fixed ones
/// (always last, wherever else they were named); each once.
fn path_folders(programs: &[(String, PathBuf)], path_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for d in programs.iter().map(|(_, d)| d).chain(path_dirs) {
        let d = tidy(d);
        if !is_fixed(&d) && !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs.extend(FIXED_PATH.iter().map(PathBuf::from));
    dirs
}

/// The way back: which folders of an installed `path` can only have come from `--path-dir`,
/// with the programs where they are now.
fn given_folders(path: &str, programs: &[(String, PathBuf)]) -> Vec<PathBuf> {
    std::env::split_paths(path)
        .filter(|d| !is_fixed(d) && !programs.iter().any(|(_, p)| tidy(p) == *d))
        .collect()
}

fn executable(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

/// The first folder of `path` holding a program `name` (an empty entry is the current folder).
fn folder_of(name: &OsStr, path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .find(|d| executable(&d.join(name)))
        .map(|d| {
            if d.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                d
            }
        })
}

/// The programs the runner starts by name, each with the folder it is in now.
fn programs(host: &Host, settings: &Settings) -> Result<Vec<(String, PathBuf)>, String> {
    let path = host.path_var.clone().unwrap_or_default();
    let mut out = Vec::new();
    let claude = settings
        .workers
        .claude_command
        .clone()
        .unwrap_or_else(|| "claude".into());
    let name = shown(&claude);
    let dir = if claude.components().count() > 1 {
        unit_text("[claude] command", &claude)?;
        executable(&claude)
            .then(|| claude.parent().map(Path::to_path_buf))
            .flatten()
    } else {
        folder_of(claude.as_os_str(), &path)
    };
    match dir {
        Some(d) => out.push((name, d)),
        None if settings.products.contains("claude") => {
            return Err(format!(
                "the product claude was not found: no program {name} (looked up in PATH unless `[claude] command` is an absolute path)"
            ))
        }
        None => {}
    }
    let git = folder_of(OsStr::new("git"), &path)
        .ok_or("git was not found in PATH: the runner needs it")?;
    out.push(("git".into(), git));
    // The docker CLI of `[isolation]`: an absolute path is not looked up in PATH.
    let docker = &settings.workers.isolation.docker;
    for p in [docker.as_path(), Path::new("ssh")] {
        if p.components().count() == 1 {
            if let Some(d) = folder_of(p.as_os_str(), &path) {
                out.push((shown(p), d));
            }
        }
    }
    Ok(out)
}

/// `d` without a trailing slash or `.`.
fn tidy(d: &Path) -> PathBuf {
    d.components().collect()
}

// ---- Planning, installing ----

/// What `service install` was asked for.
#[derive(Debug, Clone, Default)]
pub struct Request {
    /// The server's origin.
    pub server: String,
    /// `--config`, as given.
    pub config: Option<PathBuf>,
    /// `--path-dir`, in order.
    pub path_dirs: Vec<PathBuf>,
}

/// A checked unit, not written yet.
#[derive(Debug, Clone)]
pub struct Plan {
    pub unit: Unit,
    pub contents: Contents,
    pub text: String,
    /// Each program the runner starts by name and the folder it was found in.
    pub programs: Vec<(String, PathBuf)>,
    pub log_file: PathBuf,
    pub warnings: Vec<String>,
}

impl Plan {
    /// What `install` prints.
    pub fn lines(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .programs
            .iter()
            .map(|(n, d)| format!("{n}: found in {}", shown(d)))
            .collect();
        v.push(format!(
            "PATH: {}",
            printable(self.contents.var("PATH").unwrap_or(""))
        ));
        if let Some(d) = self.contents.var(ENV_DIR) {
            v.push(format!("{ENV_DIR}: {}", printable(d)));
        }
        v.extend(self.warnings.iter().map(|w| format!("warning: {w}")));
        v.push(format!("installed: {}", shown(&self.unit.path)));
        v.push(format!("log: {}", shown(&self.log_file)));
        v
    }
}

/// The unit `install` would write now, or why it would refuse. Writes nothing.
pub fn plan(host: &Host, req: &Request) -> Result<Plan, String> {
    if host.uid == 0 {
        return Err(NOT_AS_ROOT.into());
    }
    let uid = host.uid;
    safe_path("the program", &host.exe, uid)?;
    let exe = unit_text("the program", &host.exe)?;
    // systemd refuses such a name (`string_is_safe`), however it is escaped.
    if host.kind == Kind::Systemd && exe.contains(['"', '\'', '\\']) {
        return Err(format!(
            "the program {}: systemd cannot start a program whose path holds a quote or a backslash",
            shown(&host.exe)
        ));
    }
    safe_path("the config folder", &host.config_dir, uid)?;
    if let Some(c) = &req.config {
        safe_path("the settings file", c, uid)?;
    }
    let settings = Settings::load(
        &req.config
            .clone()
            .unwrap_or_else(|| host.config_dir.join(settings::FILE)),
    )?;

    let log_file = host.log_file(&req.server);
    safe_folder("the unit folder", &host.unit_dir, uid)?;
    safe_folder(
        "the log folder",
        log_file.parent().unwrap_or(&log_file),
        uid,
    )?;

    let programs = programs(host, &settings)?;
    let named = programs
        .iter()
        .map(|(n, d)| (format!("the folder of {n}"), d.clone()));
    let extra = req
        .path_dirs
        .iter()
        .map(|d| ("--path-dir".to_string(), d.clone()));
    let fixed = FIXED_PATH
        .iter()
        .map(|d| ("the folder".to_string(), PathBuf::from(d)));
    for (what, d) in named.chain(extra).chain(fixed) {
        safe_path(&what, &d, uid)?;
        if !d.is_dir() {
            return Err(format!("{what} {}: not a folder", shown(&d)));
        }
        if unit_text(&what, &d)?.contains(':') {
            return Err(format!("{what} {}: PATH cannot hold a `:`", shown(&d)));
        }
    }
    let path = path_folders(&programs, &req.path_dirs)
        .iter()
        .map(|d| unit_text("the folder", d))
        .collect::<Result<Vec<_>, _>>()?
        .join(":");

    let mut warnings = Vec::new();
    for (n, d) in programs.iter().filter(|(n, _)| !n.contains('/')) {
        match folder_of(OsStr::new(n), OsStr::new(&path)) {
            Some(f) if tidy(&f) != tidy(d) => warnings.push(format!(
                "the service finds {n} in {} first, not in {}",
                shown(&f),
                shown(d)
            )),
            _ => {}
        }
    }
    if !host.state_dir_is_default() && settings.workers.work_dir.is_none() {
        warnings.push(
            "XDG_STATE_HOME is set but the service does not get it: its workers use ~/.local/state/cosmea/work (set work_dir in the settings to choose another folder)"
                .into(),
        );
    }

    let mut argv: Vec<String> = [exe, "runner", "run", "--server", &req.server, "--log-file"]
        .map(String::from)
        .into();
    argv.push(unit_text("the log file", &log_file)?.into());
    if let Some(c) = &req.config {
        argv.push("--config".into());
        argv.push(unit_text("the settings file", c)?.into());
    }
    // Always the folder in use now: the service's HOME is the account's, which may be another
    // than the one `install` ran with.
    let config_dir = unit_text("the config folder", &host.config_dir)?;
    let env = vec![
        ("PATH".to_string(), path),
        (ENV_DIR.to_string(), config_dir.to_string()),
    ];
    let contents = Contents { argv, env };
    let unit = host.unit(&req.server);
    unit_text("the unit file", &unit.path)?;
    Ok(Plan {
        text: render(host.kind, &unit.name, &contents),
        unit,
        contents,
        programs,
        log_file,
        warnings,
    })
}

/// Write the unit and start it. A second time replaces the unit and restarts it. When the
/// manager refuses, the unit file is removed again and nothing is installed.
pub fn install(host: &Host, manager: &dyn Manager, req: &Request) -> Result<Plan, String> {
    let plan = plan(host, req)?;
    // As the file holds it: installing never asks the secure store for the token (M5c).
    Store::new(host.config_dir.clone()).find(Some(&req.server))?;

    let unit = &plan.unit;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&host.unit_dir)
        .map_err(|e| format!("cannot create {}: {e}", shown(&host.unit_dir)))?;
    // Not a name either manager reads.
    let tmp = host.unit_dir.join(format!(
        ".{}.{}.tmp",
        unit.name,
        super::worker::random_hex(8)?
    ));
    let written = write_new(&tmp, &plan.text)
        .map_err(|e| format!("cannot write {}: {e}", shown(&tmp)))
        .and_then(|()| {
            // Also without a unit file: one removed by hand may have left its service running.
            manager.unload(unit)?;
            fs::rename(&tmp, &unit.path)
                .map_err(|e| format!("cannot write {}: {e}", shown(&unit.path)))
        });
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = manager.load(unit) {
        // systemd may have enabled it before the start failed.
        let _ = manager.unload(unit);
        let gone = match fs::remove_file(&unit.path) {
            Ok(()) => "the service is not installed".to_string(),
            Err(e) => format!("cannot remove {}: {e}", shown(&unit.path)),
        };
        let _ = manager.forget(unit);
        return Err(format!("the service could not be started: {e}; {gone}"));
    }
    Ok(plan)
}

fn write_new(p: &Path, text: &str) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(p)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

/// The settings that choose the server for `uninstall` and `status` when `--server` does not
/// (`named`). A file that is there but does not load is then an error: without it another
/// server's service could be meant. A missing file is None.
pub fn settings_for_server(path: &Path, named: bool) -> Result<Option<Settings>, String> {
    match Settings::load(path) {
        Ok(s) => Ok(Some(s)),
        Err(_) if named => Ok(None),
        Err(e) => match fs::symlink_metadata(path) {
            Err(m) if m.kind() == std::io::ErrorKind::NotFound => Ok(None),
            _ => Err(e),
        },
    }
}

/// Stop the service and remove its unit and its logs. Returns what was removed (nothing: it
/// was not installed). The manager is asked in every case: a unit file removed by hand leaves
/// its service running. When it cannot be stopped nothing is removed.
pub fn uninstall(host: &Host, manager: &dyn Manager, server: &str) -> Result<Vec<PathBuf>, String> {
    if host.uid == 0 {
        return Err(NOT_AS_ROOT.into());
    }
    let unit = host.unit(server);
    let installed = fs::symlink_metadata(&unit.path).is_ok();
    let mut logs = vec![host.log_file(server)];
    if installed {
        // The log the unit names (XDG_STATE_HOME may have been another then), only when it is
        // one `install` made up.
        let named = fs::read_to_string(&unit.path)
            .ok()
            .and_then(|t| parse(host.kind, &t))
            .and_then(|c| c.arg("--log-file").map(PathBuf::from))
            .filter(|p| p.is_absolute() && p.ends_with(Path::new("log").join(log_name(server))));
        logs.extend(named.filter(|p| *p != logs[0]));
    }
    manager.unload(&unit).map_err(|e| {
        format!(
            "the service may still run: {e}; {} {}, nothing was removed",
            shown(&unit.path),
            if installed {
                "is still there"
            } else {
                "does not exist"
            }
        )
    })?;
    let mut removed = Vec::new();
    let mut remove = |p: PathBuf| match fs::remove_file(&p) {
        Ok(()) => {
            removed.push(p);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove {}: {e}", shown(&p))),
    };
    remove(unit.path.clone())?;
    let forgotten = manager.forget(&unit);
    for l in logs {
        remove(old_file(&l))?;
        remove(l.clone())?;
        if let Some(d) = l.parent() {
            // Only when empty.
            let _ = fs::remove_dir(d);
        }
    }
    forgotten.map_err(|e| format!("the service is stopped and its files are removed, but {e}"))?;
    Ok(removed)
}

// ---- Status ----

/// What the unit on disk starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub binary: String,
    pub binary_exists: bool,
    pub server: Option<String>,
    pub config_dir: Option<String>,
    /// `--config`, when the service was installed with one.
    pub config: Option<String>,
    pub log_file: Option<String>,
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceInfo {
    pub installed: bool,
    pub kind: Kind,
    pub server: String,
    /// Where the unit is (or would be).
    pub unit: String,
    /// None: not installed, or the unit cannot be read.
    pub target: Option<Target>,
    /// The unit on disk is what `install` would write now.
    pub up_to_date: bool,
    /// Why it is not, in one line.
    pub problem: Option<String>,
    pub manager: ManagerState,
}

impl ServiceInfo {
    pub fn lines(&self) -> Vec<String> {
        let mut v = vec![format!("server:     {}", printable(&self.server))];
        if !self.installed {
            v.push("service:    not installed".into());
        } else {
            v.push(format!("service:    installed ({})", self.kind.name()));
            v.push(format!("unit:       {}", printable(&self.unit)));
        }
        if let Some(t) = &self.target {
            let o = |s: &Option<String>| printable(s.as_deref().unwrap_or("-"));
            v.push(format!(
                "program:    {}{}",
                printable(&t.binary),
                if t.binary_exists { "" } else { " (missing)" }
            ));
            v.push(format!("runs for:   {}", o(&t.server)));
            v.push(format!("config dir: {}", o(&t.config_dir)));
            if t.config.is_some() {
                v.push(format!("settings:   {}", o(&t.config)));
            }
            v.push(format!("log:        {}", o(&t.log_file)));
            v.push(format!("PATH:       {}", o(&t.path)));
        }
        if self.installed || self.manager != ManagerState::NotLoaded {
            v.push(format!("manager:    {}", self.manager.name()));
        }
        if let Some(p) = &self.problem {
            v.push(format!("problem:    {}", printable(p)));
        }
        v
    }
}

/// The text of a unit file; only of a plain file (or a link to one), because reading a named
/// pipe nobody writes would never end.
fn read_unit(path: &Path) -> std::io::Result<String> {
    if !fs::metadata(path)?.is_file() {
        return Err(std::io::Error::other("not a plain file"));
    }
    fs::read_to_string(path)
}

/// The state of the service for `server`. Reads only. `config`: the settings file to compare
/// with (None: the one the unit names).
pub fn inspect(
    host: &Host,
    manager: &dyn Manager,
    server: &str,
    config: Option<&Path>,
) -> ServiceInfo {
    let unit = host.unit(server);
    let mut info = ServiceInfo {
        installed: fs::symlink_metadata(&unit.path).is_ok(),
        kind: host.kind,
        server: server.into(),
        unit: unit.path.to_string_lossy().into_owned(),
        target: None,
        up_to_date: false,
        problem: None,
        manager: manager.state(&unit),
    };
    if !info.installed {
        return info;
    }
    let text = read_unit(&unit.path).unwrap_or_default();
    let Some(c) = parse(host.kind, &text) else {
        info.problem = Some("the unit is not one cosmea wrote: run install again".into());
        return info;
    };
    let owned = |s: Option<&str>| s.map(String::from);
    let target = Target {
        binary_exists: executable(Path::new(&c.argv[0])),
        binary: c.argv[0].clone(),
        server: owned(c.arg("--server")),
        config_dir: owned(c.var(ENV_DIR)),
        config: owned(c.arg("--config")),
        log_file: owned(c.arg("--log-file")),
        path: owned(c.var("PATH")),
    };
    let mut req = Request {
        server: server.into(),
        config: config
            .map(Path::to_path_buf)
            .or_else(|| target.config.as_ref().map(PathBuf::from)),
        path_dirs: Vec::new(),
    };
    // The unit does not say which of its folders came from `--path-dir`: every one that is
    // neither a program's folder now nor a fixed one counts as such.
    let now = plan(host, &req).and_then(|p| {
        req.path_dirs = given_folders(target.path.as_deref().unwrap_or(""), &p.programs);
        plan(host, &req)
    });
    info.problem = if !target.binary_exists {
        Some("the program the unit starts is missing: run install again".into())
    } else {
        match now {
            Ok(p) if p.text == text => None,
            Ok(_) => {
                Some("the unit differs from what install would write now: run install again".into())
            }
            Err(e) => Some(format!("install would refuse now: {e}")),
        }
    };
    info.up_to_date = info.problem.is_none();
    info.target = Some(target);
    info
}

// ---- The service manager ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ManagerState {
    Running,
    /// Known to the manager, not running now (stopped, or waiting to start again).
    Loaded,
    NotLoaded,
    /// The manager could not be asked.
    Unknown,
}

impl ManagerState {
    pub fn name(self) -> &'static str {
        match self {
            ManagerState::Running => "running",
            ManagerState::Loaded => "loaded, not running",
            ManagerState::NotLoaded => "not loaded",
            ManagerState::Unknown => "unknown",
        }
    }
}

pub trait Manager {
    /// Start the unit now and at every sign-in.
    fn load(&self, unit: &Unit) -> Result<(), String>;
    /// Stop it, and no longer start it at sign-in. A unit that is not loaded, or whose file is
    /// gone, is fine.
    fn unload(&self, unit: &Unit) -> Result<(), String>;
    /// After the unit file was removed: drop what the manager still remembers of it.
    fn forget(&self, unit: &Unit) -> Result<(), String>;
    fn state(&self, unit: &Unit) -> ManagerState;
}

/// What a service command works with: this user's host and its manager.
pub struct Surroundings {
    pub host: Host,
    pub manager: Box<dyn Manager + Send>,
}

/// The real ones of this process; `config_dir` is [`Store::from_env`]'s, `uid` says who this
/// is. Err: why there is no user service here. No variable or option chooses the manager.
pub fn surroundings(
    config_dir: PathBuf,
    uid: impl FnOnce() -> Result<u32, String>,
) -> Result<Surroundings, String> {
    let kind = Kind::host().ok_or(NOT_SUPPORTED)?;
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| format!("cannot find this program's path: {e}"))?;
    let host = Host::new(kind, |k| std::env::var_os(k), config_dir, uid()?, exe)?;
    // Before anything of root's own folders is read.
    if host.uid == 0 {
        return Err(NOT_AS_ROOT.into());
    }
    Ok(Surroundings {
        host,
        manager: Box::new(ProgramManager::system(kind)),
    })
}

/// The manager's own command line program, with fixed arguments.
#[derive(Debug, Clone)]
pub struct ProgramManager {
    pub kind: Kind,
    pub program: PathBuf,
    /// How long launchd may take to let go of a stopped runner before it takes the new one.
    pub wait: Duration,
}

/// launchctl's "already in progress" and its general I/O error: what `bootstrap` answers while
/// the stopped service of the same label is still ending.
const BUSY: [i32; 2] = [37, 5];
/// launchctl's "no such process" and "could not find service".
const NO_SERVICE: [i32; 2] = [3, 113];

impl ProgramManager {
    pub fn new(kind: Kind, program: PathBuf) -> ProgramManager {
        ProgramManager {
            kind,
            program,
            // Over launchd's own limit for a stopping service (20 s).
            wait: Duration::from_secs(25),
        }
    }

    /// This system's manager at its fixed place: neither PATH nor a variable chooses it.
    pub fn system(kind: Kind) -> ProgramManager {
        let program = match kind {
            Kind::Launchd => "/bin/launchctl",
            Kind::Systemd if Path::new("/usr/bin/systemctl").exists() => "/usr/bin/systemctl",
            Kind::Systemd => "/bin/systemctl",
        };
        ProgramManager::new(kind, program.into())
    }

    fn run(&self, args: &[&OsStr]) -> Result<Output, String> {
        Command::new(&self.program)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run {}: {e}", shown(&self.program)))
    }

    fn failed(&self, args: &[&OsStr], o: &Output) -> String {
        let name = self.program.file_name().unwrap_or_default();
        let mut text = name.to_string_lossy().into_owned();
        for a in args {
            text.push(' ');
            text.push_str(&a.to_string_lossy());
        }
        let said = String::from_utf8_lossy(&o.stderr);
        printable(&format!(
            "`{text}` failed ({}): {}",
            o.status,
            said.split_whitespace().collect::<Vec<_>>().join(" ")
        ))
    }

    fn ok(&self, args: &[&OsStr]) -> Result<(), String> {
        let o = self.run(args)?;
        if o.status.success() {
            Ok(())
        } else {
            Err(self.failed(args, &o))
        }
    }

    /// One call that stops or disables `unit`; one the manager does not have is fine.
    fn ok_or_absent(&self, args: &[&OsStr], unit: &Unit) -> Result<(), String> {
        let o = self.run(args)?;
        let said = String::from_utf8_lossy(&o.stderr);
        let absent = match self.kind {
            Kind::Launchd => {
                // 36: accepted, the service is still ending.
                o.status
                    .code()
                    .is_some_and(|c| c == 36 || NO_SERVICE.contains(&c))
                    || said.contains("No such process")
                    || said.contains("Could not find")
            }
            Kind::Systemd => {
                said.contains("does not exist")
                    || said.contains("not loaded")
                    || said.contains(&format!("{} not found", unit.name))
            }
        };
        if o.status.success() || absent {
            Ok(())
        } else {
            Err(self.failed(args, &o))
        }
    }
}

fn target_of(unit: &Unit) -> (OsString, OsString) {
    let domain = format!("gui/{}", unit.uid);
    let service = format!("{domain}/{}", unit.name);
    (domain.into(), service.into())
}

impl Manager for ProgramManager {
    fn load(&self, unit: &Unit) -> Result<(), String> {
        let a = OsStr::new;
        match self.kind {
            Kind::Launchd => {
                self.unload(unit)?;
                let (domain, _) = target_of(unit);
                let args = [a("bootstrap"), &domain, unit.path.as_os_str()];
                let end = Instant::now() + self.wait;
                loop {
                    let o = self.run(&args)?;
                    if o.status.success() {
                        return Ok(());
                    }
                    let busy = o.status.code().is_some_and(|c| BUSY.contains(&c));
                    if !busy || Instant::now() >= end {
                        return Err(self.failed(&args, &o));
                    }
                    std::thread::sleep(Duration::from_millis(250).min(self.wait));
                }
            }
            Kind::Systemd => {
                self.ok(&[a("--user"), a("daemon-reload")])?;
                self.ok(&[a("--user"), a("enable"), a("--now"), a(&unit.name)])
            }
        }
    }

    fn unload(&self, unit: &Unit) -> Result<(), String> {
        let a = OsStr::new;
        match self.kind {
            Kind::Launchd => {
                let (_, service) = target_of(unit);
                self.ok_or_absent(&[a("bootout"), &service], unit)
            }
            Kind::Systemd => {
                // Two calls: `disable --now` stops nothing when the unit file is gone.
                let name = a(&unit.name);
                let stopped = self.ok_or_absent(&[a("--user"), a("stop"), name], unit);
                let disabled = self.ok_or_absent(&[a("--user"), a("disable"), name], unit);
                stopped.and(disabled)
            }
        }
    }

    fn forget(&self, unit: &Unit) -> Result<(), String> {
        let a = OsStr::new;
        if self.kind == Kind::Launchd {
            // `bootout` left nothing.
            return Ok(());
        }
        let reloaded = self.ok(&[a("--user"), a("daemon-reload")]);
        // Fails when there is no failed state to forget.
        let _ = self.run(&[a("--user"), a("reset-failed"), a(&unit.name)]);
        reloaded
    }

    fn state(&self, unit: &Unit) -> ManagerState {
        let a = OsStr::new;
        let (_, service) = target_of(unit);
        let args = match self.kind {
            Kind::Launchd => vec![a("print"), &service],
            Kind::Systemd => vec![a("--user"), a("is-active"), a(&unit.name)],
        };
        let Ok(o) = self.run(&args) else {
            return ManagerState::Unknown;
        };
        let out = String::from_utf8_lossy(&o.stdout);
        match self.kind {
            Kind::Launchd if o.status.success() => {
                if out.lines().any(|l| l.trim() == "state = running") {
                    ManagerState::Running
                } else {
                    ManagerState::Loaded
                }
            }
            Kind::Launchd => match o.status.code() {
                Some(c) if NO_SERVICE.contains(&c) => ManagerState::NotLoaded,
                _ => ManagerState::Unknown,
            },
            Kind::Systemd => match out.trim() {
                "active" | "reloading" | "deactivating" => ManagerState::Running,
                "activating" | "failed" => ManagerState::Loaded,
                "inactive" => ManagerState::NotLoaded,
                _ => ManagerState::Unknown,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    struct Dir(PathBuf);
    impl Dir {
        /// `/tmp/…` on purpose: a folder under one with the sticky bit.
        fn new() -> Dir {
            let d = PathBuf::from(format!("/tmp/cosmea-svc-{}", uuid::Uuid::new_v4().simple()));
            let d = Dir(d);
            d.dir("", 0o755);
            d
        }
        fn dir(&self, name: &str, mode: u32) -> PathBuf {
            let p = self.0.join(name);
            fs::create_dir_all(&p).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
            p
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_path_others_can_change_anywhere_on_the_way_is_refused() {
        let d = Dir::new();
        let uid = current_uid().unwrap();
        let check = |p: &Path| safe_path("the folder", p, uid);
        let good = d.dir("good", 0o755);
        d.dir("open", 0o775);
        let below = d.dir("open/below", 0o755);
        d.dir("world", 0o757);
        check(&good).unwrap();
        for p in ["open", "world"] {
            let e = check(&d.0.join(p)).unwrap_err();
            assert!(e.contains("can be written by other users"), "{e}");
        }
        assert!(check(&below).unwrap_err().contains("/open can be written"));
        // The sticky bit helps a folder on the way, not the path itself.
        let sticky = d.dir("sticky", 0o1777);
        check(&d.dir("sticky/mine", 0o755)).unwrap();
        assert!(check(&sticky).is_err());
        assert!(check(&sticky.join("mine/..")).is_err());
        // Through links: the target, and the folders a link in the middle passes.
        symlink(&good, d.0.join("to-good")).unwrap();
        check(&d.0.join("to-good")).unwrap();
        symlink("open", d.0.join("to-open")).unwrap();
        assert!(check(&d.0.join("to-open")).is_err());
        symlink(&good, d.0.join("open/hop")).unwrap();
        symlink("open/hop", d.0.join("two-hops")).unwrap();
        assert!(check(&d.0.join("two-hops")).is_err());
        symlink("loop", d.0.join("loop")).unwrap();
        assert!(check(&d.0.join("loop")).unwrap_err().contains("too many"));
        // Somebody else's: this user's folder seen as user uid + 1.
        let e = safe_path("the folder", &good, uid + 1).unwrap_err();
        assert!(e.contains("belongs to another user"), "{e}");
        assert!(check(&d.0.join("absent")).is_err());
    }

    #[test]
    fn a_path_a_unit_cannot_hold_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let e = |p: &OsStr| safe_path("the folder", Path::new(p), 1).unwrap_err();
        assert!(e(OsStr::new("bin")).contains("not an absolute path"));
        assert!(e(OsStr::new("")).contains("not an absolute path"));
        for bad in ["/a\nExecStart=/x", "/a\u{7}", "/a\0b", "/a\u{85}b"] {
            let e = e(OsStr::new(bad));
            assert!(e.contains("control character"), "{e}");
            assert!(!e.contains('\n'));
        }
        assert!(e(OsStr::from_bytes(b"/a\xff")).contains("not valid UTF-8"));
    }

    #[test]
    fn the_surroundings_come_from_the_environment() {
        let host = |kind, vars: &[(&str, &str)]| {
            let vars: Vec<(String, OsString)> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), OsString::from(v)))
                .collect();
            Host::new(
                kind,
                |k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()),
                "/home/a/.config/cosmea".into(),
                7,
                "/x/cosmea".into(),
            )
        };
        let h = host(Kind::Launchd, &[("HOME", "/home/a"), ("PATH", "/p")]).unwrap();
        assert_eq!(h.unit_dir, Path::new("/home/a/Library/LaunchAgents"));
        assert_eq!(h.state_dir, Path::new("/home/a/.local/state/cosmea"));
        assert_eq!(h.path_var.as_deref(), Some(OsStr::new("/p")));
        assert!(h.state_dir_is_default());
        let h = host(Kind::Systemd, &[("HOME", "/home/a")]).unwrap();
        assert_eq!(h.unit_dir, Path::new("/home/a/.config/systemd/user"));
        let h = host(
            Kind::Systemd,
            &[
                ("HOME", "/home/b"),
                ("XDG_CONFIG_HOME", "/c"),
                ("XDG_STATE_HOME", "/s"),
            ],
        )
        .unwrap();
        assert_eq!(h.unit_dir, Path::new("/c/systemd/user"));
        assert_eq!(h.state_dir, Path::new("/s/cosmea"));
        assert!(!h.state_dir_is_default());
        assert!(host(Kind::Launchd, &[("HOME", "a")]).is_err());
    }

    #[test]
    fn the_names_hold_the_key_of_the_lock_file() {
        let server = "https://board.example.com";
        let (lock, _) = control::paths(Path::new("/c"), server);
        let key = lock.file_stem().unwrap().to_str().unwrap()["runner-".len()..].to_string();
        assert_eq!(key.len(), 16);
        let mut h = Host::new(
            Kind::Launchd,
            |k| (k == "HOME").then(|| "/h".into()),
            "/c".into(),
            7,
            "/x".into(),
        )
        .unwrap();
        let u = h.unit(server);
        assert_eq!(u.name, format!("com.cosmea.runner.{key}"));
        assert_eq!(
            u.path,
            Path::new(&format!(
                "/h/Library/LaunchAgents/com.cosmea.runner.{key}.plist"
            ))
        );
        h.kind = Kind::Systemd;
        assert_eq!(h.unit(server).name, format!("cosmea-runner-{key}.service"));
        assert_eq!(
            h.log_file(server),
            Path::new(&format!("/h/.local/state/cosmea/log/runner-{key}.log"))
        );
    }

    /// A device stands for everything that is no plain file, named pipes too.
    #[test]
    fn a_unit_is_read_only_from_a_plain_file() {
        let d = Dir::new();
        let unit = d.0.join("unit");
        fs::write(&unit, "text\n").unwrap();
        symlink(&unit, d.0.join("link")).unwrap();
        for p in [&unit, &d.0.join("link")] {
            assert_eq!(read_unit(p).unwrap(), "text\n");
        }
        assert!(read_unit(Path::new("/dev/null")).is_err());
        assert!(read_unit(&d.0.join("absent")).is_err());
    }

    #[test]
    fn what_is_rendered_is_read_back() {
        let c = Contents {
            argv: vec!["/a b/\"c'&<%$\\".into(), "$HOME %h".into(), "".into()],
            env: vec![("PATH".into(), "/x&lt;$y%z\"\\:/bin".into())],
        };
        for k in [Kind::Launchd, Kind::Systemd] {
            assert_eq!(parse(k, &render(k, "n", &c)), Some(c.clone()), "{k:?}");
            assert_eq!(parse(k, ""), None);
        }
        assert_eq!(parse(Kind::Systemd, "ExecStart=/bin/x y\n"), None);
        assert_eq!(parse(Kind::Systemd, "ExecStart=\"a\n"), None);
    }
}
