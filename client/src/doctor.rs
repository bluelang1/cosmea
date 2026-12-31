//! `cosmea doctor`, a read-only look at this computer's setup (Unix only).
//!
//! - It creates, changes and deletes nothing: no folder, no lock file, no temporary file. The
//!   container check therefore points the docker CLI at a configuration folder that does not
//!   exist instead of making the runner's clean one.
//! - Its only requests go to the configured server: `GET /version`, and the `GET /v1/me` that
//!   `cosmea whoami` sends.
//! - It never shows a token, a token prefix, a key, an e-mail address, or what a program says:
//!   of an answer only a version number is shown ([`version_token`]), of a refused settings file
//!   only the place of the mistake, of a server's error only its HTTP status. What is left
//!   passes [`Text`], which replaces words that look secret.
//! - A product on `PATH`, or the settings' `docker`, is started only by its absolute path, and
//!   only when nobody but root and this user can change the program, its folder or the folder it
//!   was found in ([`trust`]). Folders further up are not looked at.
//! - The user service is read with `service::inspect`, as `cosmea runner service
//!   status` reads it: the service manager (at its fixed place) is asked only when this
//!   server's unit file is there, and nothing is installed, removed, started or stopped.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::api::{self, VERSION};
use crate::credentials::{Place, Store};
use crate::help_i18n::Lang;
use crate::login;
use crate::msg_i18n::{self as msg, Said};
use crate::runner::isolation::{self, Mode};
use crate::runner::job::GitError;
use crate::runner::plan::{self, Probe, SignIn};
use crate::runner::service::{
    inspect, Host, Kind, Manager, ProgramManager, ServiceInfo, Surroundings,
};
use crate::runner::settings::{self, Settings};
use crate::runner::worker::claude::child_env;
use crate::runner::{control, matching, pool, presence, remote, AcceptStatus};

/// The longest text or fix of one check (characters).
const TEXT_MAX: usize = 1000;
/// The longest version shown of a product or the server (bytes); a longer one is not shown.
const VERSION_MAX: usize = 32;
/// How long `GET /version` may take, and the most read of its answer.
const SERVER_TIMEOUT: Duration = Duration::from_secs(10);
const SERVER_BODY_MAX: usize = 64 * 1024;
/// How long the running runner may take to answer.
const RUNNER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one product's two calls may take together: past their own limits only when a
/// process that left the group keeps the output open.
const PRODUCT_TIMEOUT: Duration = Duration::from_secs(25);
/// The same for the container runtime's two calls.
const CONTAINER_TIMEOUT: Duration = Duration::from_secs(2 * isolation::CALL_SECS + 5);
/// How long the user service may take: its manager's program has no limit of its own.
const SERVICE_TIMEOUT: Duration = Duration::from_secs(10);
/// `DOCKER_CONFIG` for the container check: no such folder, so no configuration of the user is
/// read and nothing is written.
const NO_DOCKER_CONFIG: &str = "/nonexistent/cosmea-doctor";

/// Every check, in the order shown.
const IDS: [&str; 15] = [
    "config_folder",
    "signed_in",
    "token_place",
    "server",
    "version",
    "account",
    "settings",
    "runner",
    "product_claude",
    "product_codex",
    "product_gemini",
    "accept",
    "memory",
    "container",
    "service",
];

/// What to look at.
pub struct Options {
    pub store: Store,
    /// `--server`, as given.
    pub server: Option<String>,
    /// `--config`; None: `runner.toml` beside the credentials.
    pub config: Option<PathBuf>,
    /// The `PATH` products are looked up in; None: this process's.
    pub path: Option<OsString>,
    /// The home folder the user service is looked for in; None: `HOME` (and `XDG_*`) of this
    /// process. When given, no `XDG_*` variable is read.
    pub home: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Ok,
    Failed,
    /// Worth knowing; never a failure.
    Note,
    /// Not looked at, because something it needs is missing.
    Skipped,
}

impl State {
    /// The JSON word.
    pub fn name(self) -> &'static str {
        match self {
            State::Ok => "ok",
            State::Failed => "failed",
            State::Note => "note",
            State::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub id: &'static str,
    pub state: State,
    pub required: bool,
    /// In English, as the JSON has it.
    pub text: String,
    /// What to do about it, in English; every failed check has one.
    pub fix: Option<String>,
    /// `text` and `fix` in every language.
    said: Text,
    advice: Option<Text>,
}

impl Check {
    fn new(id: &'static str, state: State, required: bool, text: impl Into<Text>) -> Check {
        let said = text.into();
        Check {
            id,
            state,
            required,
            text: said.line(),
            fix: None,
            said,
            advice: None,
        }
    }

    /// A failed check is always required, and always says what to do.
    fn failed(id: &'static str, text: impl Into<Text>, fix: impl Into<Text>) -> Check {
        let advice = fix.into();
        Check {
            fix: Some(advice.line()),
            advice: Some(advice),
            ..Check::new(id, State::Failed, true, text)
        }
    }

    fn note(id: &'static str, text: impl Into<Text>) -> Check {
        Check::new(id, State::Note, false, text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub server: Option<String>,
    pub checks: Vec<Check>,
}

impl Report {
    /// How many required checks failed.
    pub fn failures(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.required && c.state == State::Failed)
            .count()
    }

    pub fn failed(&self) -> bool {
        self.failures() > 0
    }

    /// The report for people in English.
    pub fn text(&self) -> String {
        self.text_in(Lang::En)
    }

    /// The report for people, one line per check and one per fix. The state words, the check
    /// ids and `fix:` are the same in every language.
    pub fn text_in(&self, lang: Lang) -> String {
        let server = match &self.server {
            Some(s) => s.clone(),
            None => msg::report_server_unknown(lang),
        };
        let mut out = format!("cosmea {VERSION}, server: {server}\n");
        for c in &self.checks {
            let state = match c.state {
                State::Failed => "FAILED",
                s => s.name(),
            };
            let _ = writeln!(out, "{state:<8} {:<15} {}", c.id, c.said.line_in(lang));
            if let Some(fix) = &c.advice {
                let _ = writeln!(out, "{:<8} {:<15} fix: {}", "", "", fix.line_in(lang));
            }
        }
        out.push_str(&match self.failures() {
            0 => msg::report_none_failed(lang),
            n => msg::report_failed(lang, n),
        });
        out.push('\n');
        out
    }

    pub fn json(&self) -> Value {
        json!({
            "ok": !self.failed(),
            "server": self.server,
            "version": VERSION,
            "checks": self.checks.iter().map(|c| json!({
                "id": c.id,
                "state": c.state.name(),
                "required": c.required,
                "text": c.text,
                "fix": c.fix,
            })).collect::<Vec<_>>(),
        })
    }
}

/// `cosmea doctor`: the report on stdout, then an error when a required check failed. `store`
/// is an error when no config folder can be found: that is a report too. `lang`: of the text;
/// the JSON and the error are English.
pub async fn command(
    store: Result<Store, String>,
    server: Option<String>,
    config: Option<PathBuf>,
    json: bool,
    lang: Lang,
) -> Result<(), String> {
    let report = match store {
        Ok(store) => {
            run(Options {
                store,
                server,
                config,
                path: None,
                home: None,
            })
            .await
        }
        Err(_) => no_config_folder(),
    };
    if json {
        println!("{}", report.json());
    } else {
        print!("{}", report.text_in(lang));
    }
    match report.failures() {
        0 => Ok(()),
        n => Err(format!("doctor: {n} required check(s) failed")),
    }
}

/// The report when the environment names no config folder: nothing else is looked at.
fn no_config_folder() -> Report {
    let checks = IDS.map(|id| match id {
        "config_folder" => Check::failed(id, msg::no_config_folder, msg::no_config_folder_fix),
        _ => {
            let required = ["signed_in", "server", "version", "account", "settings"].contains(&id);
            Check::new(id, State::Skipped, required, msg::no_config_folder_skipped)
        }
    });
    Report {
        server: None,
        checks: checks.into(),
    }
}

/// Every check, in the order of [`IDS`].
pub async fn run(o: Options) -> Report {
    let service = |w: &Where| service_check(w, ProgramManager::system);
    run_with(o, service, SERVICE_TIMEOUT).await
}

/// [`run`] for `init`, which looks at the service it has just offered: its host and manager
/// instead of this process's.
pub(crate) async fn run_for_init(o: Options, s: Surroundings) -> Report {
    let service = move |w: &Where| match w.server {
        Some(server) => installed_check(&s.host, server, w.config, || s.manager),
        None => Check::new("service", State::Skipped, false, msg::no_server),
    };
    run_with(o, service, SERVICE_TIMEOUT).await
}

/// [`run`], with the look at the service and how long it may take.
async fn run_with(
    o: Options,
    look: impl FnOnce(&Where) -> Check + Send + 'static,
    service_timeout: Duration,
) -> Report {
    let me = current_uid();
    let dir = o.store.dir.clone();
    let path = o
        .path
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let named = o.config.is_some();
    let given_config = o.config.clone();
    let settings_path = o.config.unwrap_or_else(|| dir.join(settings::FILE));
    let settings = load_settings(&settings_path);
    let loaded = settings.as_ref().ok().and_then(Option::as_ref);

    // Started first: they run while the server is asked.
    let started = Instant::now();
    let products = [Product::Claude, Product::Codex, Product::Gemini].map(|p| {
        let path = path.clone();
        (
            p,
            tokio::task::spawn_blocking(move || product_check_read(p, &path, me)),
        )
    });
    let docker = loaded
        .map(|s| &s.workers.isolation)
        .filter(|i| i.mode == Mode::Container)
        .map(|i| {
            let (docker, path) = (i.docker.clone(), path.clone());
            tokio::task::spawn_blocking(move || container_check(&docker, &path, me))
        });
    let memory = tokio::task::spawn_blocking(free_memory);

    let mut checks = vec![config_folder(&dir, me)];
    let wanted = match &o.server {
        Some(raw) => crate::server::origin(raw).map(Some),
        None => Ok(loaded.and_then(|s| s.server.clone())),
    };
    let found = match &wanted {
        // The message quotes the address, which can hold a password.
        Err(_) => Err(Check::failed(
            "signed_in",
            msg::server_option_bad,
            msg::server_option_fix,
        )),
        Ok(w) => find_sign_in(&o.store, w.as_deref()),
    };
    let server = match &found {
        Ok((server, _)) => Some(server.clone()),
        Err(_) => wanted.ok().flatten(),
    };
    let signed_in = found.is_ok();
    match found {
        Ok((server, place)) => {
            let text = |l| msg::signed_in_to(l, &server);
            checks.push(Check::new("signed_in", State::Ok, true, text));
            checks.push(Check::note("token_place", place));
        }
        Err(c) => {
            checks.push(c);
            let text = msg::not_signed_in;
            checks.push(Check::new("token_place", State::Skipped, false, text));
        }
    }
    checks.extend(server_checks(&o.store, server.as_deref(), signed_in).await);
    checks.push(settings_check(&settings_path, named, &settings));
    checks.push(match &server {
        None => Check::new("runner", State::Skipped, false, msg::no_server),
        Some(s) => runner_check(&dir, s).await,
    });
    let mut sign_in_kind = None;
    for (p, task) in products {
        let left = PRODUCT_TIMEOUT.saturating_sub(started.elapsed());
        checks.push(match tokio::time::timeout(left, task).await {
            Ok(Ok((c, kind))) => {
                if p == Product::Claude {
                    sign_in_kind = kind;
                }
                c
            }
            _ => Check::note(p.id(), msg::timed_out),
        });
    }
    checks.push(accept_check(&settings, sign_in_kind, cfg!(windows)));
    let free = match tokio::time::timeout(PRODUCT_TIMEOUT, memory).await {
        Ok(Ok(free)) => free,
        _ => None,
    };
    let cores = std::thread::available_parallelism().ok().map(|n| n.get());
    checks.push(memory_check(cores, free));
    checks.push(match (docker, loaded) {
        (Some(task), _) => match tokio::time::timeout(CONTAINER_TIMEOUT, task).await {
            Ok(Ok(c)) => c,
            _ => Check::failed("container", msg::container_timed_out, msg::container_fix),
        },
        (None, Some(_)) => Check::new("container", State::Skipped, false, msg::container_host_mode),
        (None, None) => Check::new(
            "container",
            State::Skipped,
            false,
            msg::container_no_settings,
        ),
    });
    let (asked, home) = (server.clone(), o.home);
    let service = tokio::task::spawn_blocking(move || {
        let w = Where {
            server: asked.as_deref(),
            config: given_config.as_deref(),
            home: home.as_deref(),
            config_dir: &dir,
            path: &path,
            me,
        };
        look(&w)
    });
    checks.push(match tokio::time::timeout(service_timeout, service).await {
        Ok(Ok(c)) => c,
        _ => Check::note("service", msg::timed_out),
    });
    Report {
        server: server.map(|s| Text::from(Said::same(s)).line()),
        checks,
    }
}

/// A message without values.
type Say = fn(Lang) -> String;

fn login_fix(lang: Lang, server: Option<&str>) -> String {
    msg::run_login(lang, server.unwrap_or("<address>"))
}

// ---- What is shown -------------------------------------------------------------------------

/// What a check may say, in every language: its words are judged ([`redacted`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Text(Said);

impl Text {
    /// `s`, where the absolute ones of `paths` are shown as they are (without control and
    /// invisible characters): a home folder may look like an address. Only paths this command
    /// itself looked at belong here.
    fn around(s: impl Into<Said>, paths: &[&Path]) -> Text {
        // A path starts with `/`, which no word holds: cutting there hides no word from
        // `redacted`.
        let paths: Vec<String> = paths
            .iter()
            .filter(|p| p.is_absolute())
            .map(|p| p.display().to_string())
            .collect();
        Text(s.into().map(|s| {
            let mut out = String::new();
            let mut rest = s;
            while let Some((i, p)) = paths
                .iter()
                .filter_map(|p| rest.find(p.as_str()).map(|i| (i, p)))
                .min_by_key(|(i, p)| (*i, std::cmp::Reverse(p.len())))
            {
                out.push_str(&redacted(&rest[..i]));
                out.push_str(&visible(p));
                rest = &rest[i + p.len()..];
            }
            out.push_str(&redacted(rest));
            out
        }))
    }

    /// [`Text::line_in`] English.
    pub(crate) fn line(&self) -> String {
        self.line_in(Lang::En)
    }

    /// At most [`TEXT_MAX`] characters of it.
    fn line_in(&self, lang: Lang) -> String {
        let s = self.0.get(lang).trim();
        match s.char_indices().nth(TEXT_MAX) {
            Some((i, _)) => format!("{}…", &s[..i]),
            None => s.to_string(),
        }
    }
}

impl From<Said> for Text {
    fn from(s: Said) -> Text {
        Text(s.map(redacted))
    }
}

/// A message, as [`Said`] takes it.
impl<F: Fn(Lang) -> String> From<F> for Text {
    fn from(say: F) -> Text {
        Said::from(say).into()
    }
}

#[cfg(test)]
impl From<&str> for Text {
    fn from(s: &str) -> Text {
        Said::same(s).into()
    }
}

#[cfg(test)]
impl From<String> for Text {
    fn from(s: String) -> Text {
        Said::same(s).into()
    }
}

/// `run …` with `command` and the path quoted for a shell. A path a quote cannot hold is only
/// named, so that no line to copy means something else.
pub(crate) fn run_on(lang: Lang, command: &str, p: &Path) -> String {
    match p.to_str() {
        Some(s) if !s.contains('\'') && visible(s) == s => msg::run_quoted(lang, command, s),
        _ => msg::run_with_path(lang, command, p.display()),
    }
}

/// Characters that show nothing but hide or reorder what is around them.
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{61c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
    )
}

/// `s` without control and invisible characters.
pub(crate) fn visible(s: &str) -> String {
    login::clean(s).chars().filter(|c| !invisible(*c)).collect()
}

/// `s` on one line without control and invisible characters, with token-like and e-mail-like
/// words replaced.
pub(crate) fn redacted(s: &str) -> String {
    let mut line = String::new();
    for c in s.chars() {
        if c.is_whitespace() {
            if !line.ends_with(' ') {
                line.push(' ');
            }
        } else if !c.is_control() && !invisible(c) {
            line.push(c);
        }
    }
    let mut out = String::new();
    let mut word = String::new();
    let end_word = |word: &mut String, out: &mut String| {
        out.push_str(if secret_like(word) {
            "<redacted>"
        } else {
            word
        });
        word.clear();
    };
    for c in line.chars() {
        if c.is_alphanumeric() || "._%+-@".contains(c) {
            word.push(c);
        } else {
            end_word(&mut word, &mut out);
            out.push(c);
        }
    }
    end_word(&mut word, &mut out);
    out
}

/// It holds a Cosmea token or a token's prefix, an `sk-…` key, or an e-mail address.
fn secret_like(word: &str) -> bool {
    let token = word.match_indices("cosmea_").any(|(i, found)| {
        let mut prefix = word[i + found.len()..].chars();
        (0..8).all(|_| prefix.next().is_some_and(|c| c.is_ascii_alphanumeric()))
    });
    let key = word.match_indices("sk-").any(|(i, _)| {
        word.len() - i >= 16 && !word[..i].ends_with(|c: char| c.is_ascii_alphanumeric())
    });
    // A dot after the address ends the sentence.
    let address = word.trim_end_matches('.').rsplit_once('@');
    let mail = address.is_some_and(|(name, host)| {
        !name.is_empty()
            && host.rsplit_once('.').is_some_and(|(h, tld)| {
                !h.is_empty() && tld.len() >= 2 && tld.chars().all(char::is_alphabetic)
            })
    });
    token || key || mail
}

// ---- The files -----------------------------------------------------------------------------

/// This process's user: the owner of a socket pair it makes (no unsafe code for getuid in this
/// crate, and no file is made here).
pub(crate) fn current_uid() -> Option<u32> {
    let (a, _b) = std::os::unix::net::UnixStream::pair().ok()?;
    let f = std::fs::File::from(std::os::fd::OwnedFd::from(a));
    f.metadata().ok().map(|m| m.uid())
}

/// The folder and file rules of `credentials.rs` and `settings.rs`, looked at without reading
/// a file.
fn config_folder(dir: &Path, me: Option<u32>) -> Check {
    const ID: &str = "config_folder";
    fn failed(p: &Path, text: impl Into<Said>, fix: impl Into<Said>) -> Check {
        Check::failed(ID, Text::around(text, &[p]), Text::around(fix, &[p]))
    }
    let look = |p: &Path| match std::fs::symlink_metadata(p) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(
            p,
            |l| msg::cannot_inspect(l, p.display(), &e),
            |l| msg::make_readable(l, p.display()),
        )),
    };
    // The first thing wrong with `path` (None: nothing).
    let wrong = |path: &Path, m: &std::fs::Metadata, folder: bool| -> Option<Check> {
        let p = path.display();
        if folder && !m.is_dir() {
            return Some(failed(
                path,
                |l| msg::not_a_folder(l, &p),
                |l| msg::replace_with_folder(l, &p),
            ));
        }
        if !folder && !m.is_file() {
            return Some(failed(
                path,
                |l| msg::not_a_file(l, &p),
                |l| msg::replace_with_file(l, &p),
            ));
        }
        if me.is_some_and(|me| me != m.uid()) {
            return Some(failed(
                path,
                |l| msg::another_users(l, &p),
                |l| msg::make_it_yours(l, &p),
            ));
        }
        let chmod = if folder { "chmod 700" } else { "chmod 600" };
        (m.mode() & 0o077 != 0).then(|| {
            let mode = format!("{:o}", m.mode() & 0o777);
            failed(
                path,
                |l| msg::open_to_others(l, &p, &mode),
                |l| run_on(l, chmod, path),
            )
        })
    };
    let check = || -> Result<Check, Check> {
        let Some(m) = look(dir)? else {
            let text = Text::around(|l| msg::not_signed_in_yet(l, dir.display()), &[dir]);
            return Ok(Check::new(ID, State::Note, true, text));
        };
        if let Some(c) = wrong(dir, &m, true) {
            return Err(c);
        }
        let file = dir.join(crate::credentials::FILE);
        if let Some(c) = look(&file)?.and_then(|m| wrong(&file, &m, false)) {
            return Err(c);
        }
        // A symbolic link here is refused by the `settings` check.
        let runner = dir.join(settings::FILE);
        if look(&runner)?.is_some_and(|m| m.is_file() && m.mode() & 0o022 != 0) {
            return Err(failed(
                &runner,
                |l| msg::written_by_others(l, runner.display()),
                |l| run_on(l, "chmod go-w", &runner),
            ));
        }
        let text = Text::around(|l| msg::folder_closed(l, dir.display()), &[dir]);
        Ok(Check::new(ID, State::Ok, true, text))
    };
    check().unwrap_or_else(|c| c)
}

/// Whether reading `p` ends: a pipe or a device could wait forever. Links and missing files
/// are left to the reader, which refuses or allows them itself.
fn plain(p: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if !m.is_file() && !m.file_type().is_symlink() => {
            Err(format!("{} is not a plain file", p.display()))
        }
        _ => Ok(()),
    }
}

/// The sign-in `--server` or the settings name, else the only one: its server and the text on
/// where its token is. The secure store is not asked.
fn find_sign_in(store: &Store, wanted: Option<&str>) -> Result<(String, Text), Check> {
    const ID: &str = "signed_in";
    let path = store.path();
    let creds = plain(&path).and_then(|()| store.load()).map_err(|e| {
        Check::failed(
            ID,
            // The file's folder and fixed words: `load` does not quote the file.
            Text::around(Said::same(e), &[&path, &store.dir]),
            |l| msg::credentials_fix(l, login_fix(l, wanted)),
        )
    })?;
    match store.find(wanted) {
        Ok((server, saved)) => {
            let place = match saved.place {
                Place::File(_) => Text::around(|l| msg::token_in_file(l, path.display()), &[&path]),
                Place::Keychain => Text::from(|l| msg::token_in_store(l, store.store_name())),
            };
            Ok((server, place))
        }
        Err(e) => {
            let servers: Vec<&str> = creds.servers.keys().map(String::as_str).collect();
            let text = not_found_text(wanted, &servers, &e);
            Err(if wanted.is_none() && servers.len() > 1 {
                Check::failed(ID, text, msg::several_servers_fix)
            } else {
                Check::failed(ID, text, |l| login_fix(l, wanted))
            })
        }
    }
}

/// The error `e` of [`Store::find`] for `wanted`, with `servers` signed in to, without its
/// advice, which is the fix. `find` reads the file again: when that went wrong, `e` is another
/// error and is shown as it is.
fn not_found_text(wanted: Option<&str>, servers: &[&str], e: &str) -> Said {
    let several = wanted.is_none() && servers.len() > 1;
    let said = Said::from(|l| match wanted {
        Some(s) => msg::not_signed_in_to(l, s),
        None if several => msg::several_servers(l, servers.join(", ")),
        None => msg::not_signed_in_anywhere(l),
    });
    let e = match e.split_once(": run `") {
        Some((what, _)) if !several => what,
        _ => e,
    };
    if said.get(Lang::En) == e {
        said
    } else {
        Said::same(e)
    }
}

/// Why a settings file cannot be used and what to do, in this module's own words: the
/// messages of the settings code quote values of the file, which may be secret.
#[derive(Debug, PartialEq, Eq)]
struct BadSettings {
    why: Said,
    fix: Said,
}

/// `Ok(None)`: there is no settings file.
fn load_settings(path: &Path) -> Result<Option<Settings>, BadSettings> {
    fn bad(why: impl Into<Said>, fix: impl Into<Said>) -> BadSettings {
        BadSettings {
            why: why.into(),
            fix: fix.into(),
        }
    }
    let replace = |l| msg::replace_with_file(l, path.display());
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(m) if m.file_type().is_symlink() => return Err(bad(msg::is_a_link, replace)),
        _ => plain(path).map_err(|_| bad(msg::is_not_a_file, replace))?,
    }
    Settings::load(path).map(Some).map_err(|e| {
        let open = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.mode() & 0o022 != 0);
        if open(path) {
            return bad(msg::is_written_by_others, |l| run_on(l, "chmod go-w", path));
        }
        if path.parent().is_some_and(open) {
            return bad(msg::folder_written_by_others, |l| {
                msg::close_the_folder(l, path.display())
            });
        }
        let mistake = mistake_at(path, &e);
        bad(
            |l| match mistake {
                Some((line, column)) => msg::not_valid_at(l, line, column),
                None => msg::not_valid_or_readable(l),
            },
            |l| msg::see_the_message(l, run_on(l, "cosmea runner run --config", path)),
        )
    })
}

/// Where the TOML parser stopped, from the start of the message `e` of [`Settings::load`] for
/// `path`: two numbers and nothing else of it.
fn mistake_at(path: &Path, e: &str) -> Option<(u32, u32)> {
    let start = format!(
        "{}: not valid settings: TOML parse error at line ",
        path.display()
    );
    let (line, column) = e
        .strip_prefix(&start)?
        .lines()
        .next()?
        .split_once(", column ")?;
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse().ok())
            .flatten()
    };
    Some((number(line)?, number(column)?))
}

/// `named`: the user gave the path with `--config`. Only the default file may be absent.
fn settings_check(
    path: &Path,
    named: bool,
    settings: &Result<Option<Settings>, BadSettings>,
) -> Check {
    const ID: &str = "settings";
    let p = path.display();
    match settings {
        Ok(Some(_)) => {
            let text = Text::around(|l| msg::settings_valid(l, &p), &[path]);
            Check::new(ID, State::Ok, true, text)
        }
        Ok(None) if named => Check::failed(
            ID,
            Text::around(|l| msg::settings_missing(l, &p), &[path]),
            Text::around(|l| msg::settings_missing_fix(l, &p), &[path]),
        ),
        Ok(None) => {
            let text = Text::around(|l| msg::settings_default(l, &p), &[path]);
            Check::new(ID, State::Ok, true, text)
        }
        Err(bad) => Check::failed(
            ID,
            Text::around(|l| msg::settings_unusable(l, &p, bad.why.get(l)), &[path]),
            Text::around(bad.fix.clone(), &[path]),
        ),
    }
}

// ---- The server ----------------------------------------------------------------------------

/// Why `GET /version` gave nothing.
struct NoVersion {
    why: Said,
    /// The server did answer something.
    answered: bool,
}

/// `GET /version`, without the token.
async fn get_version(server: &str) -> Result<Value, NoVersion> {
    let unanswered = |why: Say| NoVersion {
        why: why.into(),
        answered: false,
    };
    // As `Api::new`: no proxy to this computer, no redirect.
    let mut b = reqwest::Client::builder();
    if crate::server::is_loopback_origin(server) {
        b = b.no_proxy();
    }
    let http = b
        .user_agent(format!("{}/{VERSION}", api::CLIENT_NAME))
        .timeout(SERVER_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| unanswered(msg::no_https))?;
    let r = http
        .get(format!("{server}/version"))
        .send()
        .await
        .map_err(|e| {
            unanswered(if e.is_timeout() {
                msg::no_answer_in_time
            } else if e.is_connect() {
                msg::cannot_connect
            } else {
                msg::request_failed
            })
        })?;
    let odd = |why: Said| NoVersion {
        why,
        answered: true,
    };
    let status = r.status();
    if !status.is_success() {
        return Err(odd(Said::from(|l| msg::version_status(l, status))));
    }
    let body = api::read_capped(r, SERVER_BODY_MAX)
        .await
        .map_err(|e| odd(Said::same(e)))?;
    serde_json::from_slice::<Value>(&body)
        .ok()
        .filter(|v| v["version"].is_string())
        .ok_or_else(|| odd(msg::version_not_a_boards.into()))
}

/// The checks `server`, `version` and `account`.
async fn server_checks(store: &Store, server: Option<&str>, signed_in: bool) -> [Check; 3] {
    let skipped = |id, text: Say| Check::new(id, State::Skipped, true, text);
    let Some(server) = server else {
        return ["server", "version", "account"].map(|id| skipped(id, msg::no_server));
    };
    let got = get_version(server).await;
    let server_check = match &got {
        Ok(v) => {
            let text = |l| msg::server_answers(l, server, version_or_not_read(l, &v["version"]));
            Check::new("server", State::Ok, true, text)
        }
        Err(n) => Check::failed(
            "server",
            |l| format!("{server}: {}", n.why.get(l)),
            msg::server_fix,
        ),
    };
    let minimum = got.as_ref().ok().map(|v| &v["minClientVersion"]);
    let mut version = match minimum {
        None => skipped("version", msg::minimum_unknown),
        Some(m) => version_check(VERSION, m),
    };
    let account = if !signed_in {
        skipped("account", msg::not_signed_in)
    } else if got.as_ref().is_err_and(|n| !n.answered) {
        skipped("account", msg::server_silent)
    } else {
        match ask_account(store, server).await {
            Ok(r) if api::is_too_old(&r) => {
                let m = minimum.and_then(Value::as_str);
                version = Check::failed(
                    "version",
                    |l| msg::refused_as_old(l, VERSION),
                    |l| msg::too_old(l, VERSION, m),
                );
                skipped("account", msg::refused_version)
            }
            Ok(r) if r.status.is_success() => account_check(&r.body, server),
            Ok(r) => {
                let status = r.status.as_u16();
                let text = |l| match r.status {
                    reqwest::StatusCode::UNAUTHORIZED => msg::token_refused(l, server, status),
                    _ => msg::no_account(l, server, status),
                };
                Check::failed("account", text, |l| login_fix(l, Some(server)))
            }
            Err(why) => Check::failed("account", why, |l| login_fix(l, Some(server))),
        }
    };
    [server_check, version, account]
}

/// The `GET /v1/me` of [`login::whoami`], with the server's answer as it came: whoami's message
/// quotes the server's error. Err: why there is none, in words of this program.
async fn ask_account(store: &Store, server: &str) -> Result<api::Reply, Text> {
    let (server, entry) = store
        .pick(Some(server))
        .map_err(|e| Text::around(Said::same(e), &[&store.path(), &store.dir]))?;
    let api = api::Api::new(&server).map_err(|_| Text::from(msg::no_https))?;
    api.get_authed("/v1/me", &entry.token)
        .await
        .map_err(|_| Text::from(|l| msg::no_answer_to_me(l, &server)))
}

/// `me`: the answer of `GET /v1/me`. Its e-mail address and token prefix are not shown.
fn account_check(me: &Value, server: &str) -> Check {
    let (Some(name), Some(role)) = (
        me["account"]["nickname"].as_str(),
        me["account"]["role"].as_str(),
    ) else {
        return Check::failed(
            "account",
            |l| msg::not_an_account(l, server),
            |l| login_fix(l, Some(server)),
        );
    };
    let text = |l| match me["runner"]["name"].as_str() {
        Some(c) => msg::account_on(l, name, role, c),
        None => format!("{name} ({role})"),
    };
    Check::new("account", State::Ok, true, text)
}

/// `ours` against the `minClientVersion` of `/version` (null or absent: none).
fn version_check(ours: &str, minimum: &Value) -> Check {
    const ID: &str = "version";
    if minimum.is_null() {
        let text = |l| msg::version_no_minimum(l, ours);
        return Check::new(ID, State::Ok, true, text);
    }
    match minimum.as_str().and_then(api::valid_minimum) {
        None => Check::new(ID, State::Note, true, |l| msg::version_odd_minimum(l, ours)),
        Some(m) if older(ours, m) => Check::failed(
            ID,
            |l| msg::version_too_old(l, ours, m),
            |l| msg::too_old(l, ours, Some(m)),
        ),
        Some(m) => Check::new(ID, State::Ok, true, |l| msg::version_new_enough(l, ours, m)),
    }
}

/// The first word of the first line of `text` that is a version: 2-4 numbers with dots, maybe a
/// `-` or `+` and a suffix, at most [`VERSION_MAX`] bytes. All that is shown of what a program
/// or a server says about itself.
fn version_token(text: &str) -> Option<&str> {
    let is_version = |w: &&str| {
        let (numbers, suffix) = match w.split_once(['-', '+']) {
            Some((n, s)) => (n, Some(s)),
            None => (*w, None),
        };
        let suffix_ok = suffix.iter().all(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        });
        w.len() <= VERSION_MAX
            && numbers.contains('.')
            && api::valid_minimum(numbers).is_some()
            && suffix_ok
            && !secret_like(w)
    };
    text.lines().next()?.split_whitespace().find(is_version)
}

fn version_or_not_read(lang: Lang, v: &Value) -> String {
    match v.as_str().and_then(version_token) {
        Some(v) => msg::version_is(lang, v),
        None => msg::version_not_read(lang),
    }
}

/// Whether the server counts `ours` as older than `minimum`, compared as
/// `server/src/client_version.rs` does: 1-4 numbers, missing ones 0, and a version that is not
/// one (a pre-release suffix) is too old.
fn older(ours: &str, minimum: &str) -> bool {
    let parts = |v: &str| -> Option<[u32; 4]> {
        let mut out = [0; 4];
        for (slot, g) in out.iter_mut().zip(api::valid_minimum(v)?.split('.')) {
            *slot = g.parse().ok()?;
        }
        Some(out)
    };
    match (parts(ours), parts(minimum)) {
        (_, None) => false,
        (None, _) => true,
        (Some(o), Some(m)) => o < m,
    }
}

async fn runner_check(dir: &Path, server: &str) -> Check {
    const ID: &str = "runner";
    let asked = tokio::time::timeout(RUNNER_TIMEOUT, control::ask(dir, server, "status")).await;
    let v = match asked {
        Err(_) => return Check::note(ID, msg::runner_silent),
        // Fixed words and paths in `dir`, nothing the runner said.
        Ok(Err(e)) => return Check::note(ID, Text::around(Said::same(e), &[dir])),
        Ok(Ok(None)) => return Check::note(ID, msg::runner_none),
        Ok(Ok(Some(v))) => v,
    };
    let c = &v["clientVersion"];
    let version = c["version"].as_str().and_then(version_token);
    let said: Say = match c["state"].as_str() {
        Some("ok") => msg::runner_accepted,
        Some("too_old") => msg::runner_too_old,
        _ => msg::runner_unsaid,
    };
    Check::note(ID, |l| {
        let version = version.map_or_else(|| msg::version_not_read(l), str::to_string);
        msg::runner_running(l, version, said(l))
    })
}

// ---- Programs on PATH ----------------------------------------------------------------------

/// The products looked for, by fixed names. `cosmea init` finds and starts them by the rules of
/// this section too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Product {
    Claude,
    Codex,
    Gemini,
}

impl Product {
    fn id(self) -> &'static str {
        match self {
            Product::Claude => "product_claude",
            Product::Codex => "product_codex",
            Product::Gemini => "product_gemini",
        }
    }

    pub(crate) fn command(self) -> &'static str {
        match self {
            Product::Claude => "claude",
            Product::Codex => "codex",
            Product::Gemini => "gemini",
        }
    }
}

/// Who can change a file or folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trust {
    /// Root and this user only.
    Own,
    /// Also its group: normal for user-private groups and Homebrew's admin group.
    Group,
    /// It belongs to a user that is neither root nor this one.
    Foreign,
    /// Everybody.
    Everybody,
}

/// `owner` and `mode` as `stat` gives them; `me`: this user (None: only root is trusted). Pure.
fn trust(owner: u32, mode: u32, me: Option<u32>) -> Trust {
    if owner != 0 && Some(owner) != me {
        Trust::Foreign
    } else if mode & 0o002 != 0 {
        Trust::Everybody
    } else if mode & 0o020 != 0 {
        Trust::Group
    } else {
        Trust::Own
    }
}

/// A program that may be started.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Program {
    /// The absolute path it was found at.
    pub(crate) found: PathBuf,
    /// The file itself, links followed: this is what is started.
    pub(crate) file: PathBuf,
    /// Something its group can write.
    pub(crate) group: Option<PathBuf>,
}

/// Why a program is not started.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotStarted {
    Missing,
    /// What is wrong and what to do.
    Unsafe(Text, Text),
}

/// Whether `f` is a file that can be started.
fn executable(f: &Path) -> bool {
    std::fs::metadata(f).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

/// The first executable file called `name` in `path`, judged before anything is started.
pub(crate) fn locate(name: &str, path: &OsStr, me: Option<u32>) -> Result<Program, NotStarted> {
    let (entry, found) = std::env::split_paths(path)
        .map(|d| (d.join(name), d))
        .find(|(f, _)| executable(f))
        .map(|(f, d)| (d, f))
        .ok_or(NotStarted::Missing)?;
    if !entry.is_absolute() {
        let what = |l| {
            if entry.as_os_str().is_empty() {
                msg::an_empty_entry(l)
            } else {
                msg::a_relative_entry(l, entry.display())
            }
        };
        return Err(NotStarted::Unsafe(
            Text::from(|l| msg::found_through(l, name, what(l))),
            Text::from(|l| msg::remove_from_path(l, what(l))),
        ));
    }
    let avoid = |l| msg::remove_or_move(l, entry.display());
    judge(name, &entry, found, me, avoid)
}

/// Whether the program `name`, found at the absolute path `found` in the folder `entry`, may be
/// started: nobody but root and this user can change `entry`, the file behind the links, or its
/// folder. `avoid`: what to do when closing the file or folder is not this user's to do.
fn judge(
    name: &str,
    entry: &Path,
    found: PathBuf,
    me: Option<u32>,
    avoid: impl Into<Said>,
) -> Result<Program, NotStarted> {
    let avoid = avoid.into();
    let not_started = |p: &Path, text: Said, fix: Said| {
        let paths = [found.as_path(), entry, p];
        NotStarted::Unsafe(Text::around(text, &paths), Text::around(fix, &paths))
    };
    let unreadable = |p: &Path| {
        not_started(
            p,
            Said::from(|l| msg::not_inspected(l, p.display())),
            Said::from(|l| msg::make_readable_or(l, p.display(), avoid.get(l))),
        )
    };
    let file = std::fs::canonicalize(&found).map_err(|_| unreadable(&found))?;
    let folder = file.parent().unwrap_or(Path::new("/")).to_path_buf();
    let mut group = None;
    for p in [entry, &file, &folder] {
        let m = std::fs::metadata(p).map_err(|_| unreadable(p))?;
        match trust(m.uid(), m.mode(), me) {
            Trust::Own => {}
            Trust::Group => group = group.or_else(|| Some(p.to_path_buf())),
            Trust::Foreign => {
                return Err(not_started(
                    p,
                    Said::from(|l| msg::another_user_can_change(l, found.display(), p.display())),
                    Said::from(|l| msg::install_as_yourself(l, name, avoid.get(l))),
                ))
            }
            Trust::Everybody => {
                // A shared folder like /tmp is meant to be open, and only an owner can close.
                let shared = m.is_dir() && m.mode() & 0o1000 != 0;
                let fix = if Some(m.uid()) == me && !shared {
                    Said::from(|l| run_on(l, "chmod o-w", p))
                } else {
                    avoid.clone()
                };
                return Err(not_started(
                    p,
                    Said::from(|l| msg::everybody_can_change(l, found.display(), p.display())),
                    fix,
                ));
            }
        }
    }
    Ok(Program { found, file, group })
}

/// This process's variables that are text (`std::env::vars` panics on another one).
fn env_text() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
}

/// The entries of `path` a started program may use to find others (a script's `env node`):
/// absolute folders nobody else can change.
pub(crate) fn safe_path(path: &OsStr, me: Option<u32>) -> String {
    std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .filter(|d| {
            std::fs::metadata(d)
                .is_ok_and(|m| matches!(trust(m.uid(), m.mode(), me), Trust::Own | Trust::Group))
        })
        .filter_map(|d| d.into_os_string().into_string().ok())
        .collect::<Vec<_>>()
        .join(":")
}

/// A product with fixed arguments, ready to start: the plan probe's environment, `/` as its
/// folder. `home`: another home folder than this process's; the variables that name a product's
/// own folder inside this process's are then left out.
pub(crate) fn product_command(
    p: &Program,
    safe_path: &str,
    args: &[&str],
    home: Option<&str>,
) -> Command {
    let mut extra = vec![("PATH".to_string(), safe_path.to_string())];
    extra.extend(home.map(|h| ("HOME".to_string(), h.to_string())));
    let parent = env_text()
        .filter(|(k, _)| home.is_none() || !(k == "CLAUDE_CONFIG_DIR" || k.starts_with("XDG_")));
    let mut c = Command::new(&p.file);
    // The name it was found by: some version managers choose the program by it.
    c.arg0(&p.found)
        .args(args)
        .env_clear()
        .envs(child_env(parent, &extra))
        .current_dir("/");
    c
}

/// Run a product with fixed arguments: the plan probe's limits, no input.
fn ask_product(p: &Program, safe_path: &str, args: &[&str]) -> Probe {
    plan::probe(product_command(p, safe_path, args, None))
}

/// One of the fixed reasons of `plan.rs` why a product's answer was not read. The runner logs
/// and sends them in English, so they are translated here; any other text stays as it is.
fn reason(why: &str) -> Said {
    match why {
        "it timed out" => msg::it_timed_out.into(),
        "it could not be run" => msg::could_not_be_run.into(),
        "its output was over 16 KiB" => msg::output_too_long.into(),
        "it exited with an error" => msg::ended_with_an_error.into(),
        "its answer does not say it" => msg::answer_unclear.into(),
        _ => Said::same(why),
    }
}

/// The version a `--version` printed ([`version_token`]); Err: fixed words on why there is none.
fn version_of(run: Probe) -> Result<String, Said> {
    match run.map_err(reason)? {
        None => Err(msg::output_too_long.into()),
        Some((false, _)) => Err(msg::ended_with_an_error.into()),
        Some((true, out)) => version_token(&String::from_utf8_lossy(&out))
            .map(str::to_string)
            .ok_or_else(|| msg::no_version_in_line.into()),
    }
}

/// One product: found, safe to start, its version and whether it is signed in. Blocking.
#[cfg(test)]
fn product_check(product: Product, path: &OsStr, me: Option<u32>) -> Check {
    product_check_read(product, path, me).0
}

/// [`product_check`], and for Claude Code the sign-in kind read from the same
/// `claude auth status` run ([`plan::kind_of_run`], as the runner reads it; None: not run).
fn product_check_read(
    product: Product,
    path: &OsStr,
    me: Option<u32>,
) -> (Check, Option<plan::PlanRead>) {
    let id = product.id();
    let p = match locate(product.command(), path, me) {
        Ok(p) => p,
        Err(NotStarted::Missing) => return (Check::note(id, msg::not_found), None),
        Err(NotStarted::Unsafe(text, fix)) => return (Check::failed(id, text, fix), None),
    };
    let mut kind = None;
    let safe = safe_path(path, me);
    let mut state = State::Ok;
    let mut program = p.found.display().to_string();
    if p.file != p.found {
        let _ = write!(program, " (-> {})", p.file.display());
    }
    let version = match version_of(ask_product(&p, &safe, &["--version"])) {
        Ok(v) => Said::from(|l| msg::version_is(l, &v)),
        Err(why) => {
            state = State::Note;
            Said::from(|l| msg::version_not_read_why(l, why.get(l)))
        }
    };
    let sign_in: Said = match product {
        Product::Claude => {
            let run = ask_product(&p, &safe, &plan::AUTH_STATUS);
            kind = Some(plan::kind_of_run(run.clone()));
            match plan::signed_in_of_run(run) {
                SignIn::In => msg::product_signed_in.into(),
                SignIn::Out => {
                    state = State::Note;
                    msg::product_signed_out.into()
                }
                SignIn::Unknown(why) => {
                    state = State::Note;
                    let why = reason(why);
                    Said::from(|l| msg::product_sign_in_unknown(l, why.get(l)))
                }
            }
        }
        // Its exit code is the documented answer; its output is not looked at.
        Product::Codex => match ask_product(&p, &safe, &["login", "status"]) {
            Ok(Some((true, _))) => msg::product_signed_in.into(),
            _ => {
                state = State::Note;
                msg::product_maybe_signed_out.into()
            }
        },
        Product::Gemini => msg::gemini_sign_in_unknown.into(),
    };
    let mut paths = vec![p.found.as_path(), &p.file];
    paths.extend(p.group.as_deref());
    let text = |l| {
        let line = msg::product_line(l, &program, version.get(l), sign_in.get(l));
        match &p.group {
            Some(g) => msg::group_can_change(l, line, g.display()),
            None => line,
        }
    };
    (
        Check::new(id, state, false, Text::around(text, &paths)),
        kind,
    )
}

// ---- Other accounts' tasks -----------------------------------------------------------------

/// What this computer would take from other accounts with these settings: the runner's own
/// judgement ([`matching::foreign_policy`], [`AcceptStatus::of`]) on the sign-in kind read
/// here (`read`; None: `claude` was not started, which the runner counts as a personal
/// subscription too). Information only: a settings file the runner would not start with is
/// the `settings` check's failure.
fn accept_check(
    settings: &Result<Option<Settings>, BadSettings>,
    read: Option<plan::PlanRead>,
    windows: bool,
) -> Check {
    const ID: &str = "accept";
    let s = match settings {
        Err(_) => {
            let text = msg::accept_not_read;
            return Check::new(ID, State::Skipped, false, text);
        }
        Ok(None) => return Check::note(ID, msg::accept_no_settings),
        Ok(Some(s)) => s,
    };
    if !s.accept.any {
        return Check::note(ID, msg::accept_own);
    }
    let f = matching::foreign_policy(
        &s.accept,
        read.map(|r| r.kind),
        presence::SERVER_HAS_COMPANY_FIELDS,
        matching::BUNDLE_JOBS_BUILT,
        windows,
    );
    let a = AcceptStatus::of(&s.accept, &f, read);
    // `takes`, `not_taken` and the kind are the runner's words.
    Check::note(ID, |l| {
        let needs = msg::accept_needs(l);
        let kind = match read {
            Some(r) => msg::accept_kind(l, r.kind.name(), reason(r.how).get(l)),
            None => msg::accept_kind_not_read(l),
        };
        let line = if f.any() {
            msg::accept_meets(l, needs, kind, &a.takes)
        } else {
            msg::accept_does_not_meet(l, needs, kind, &a.takes)
        };
        if a.not_taken.is_empty() {
            line
        } else {
            msg::accept_not_taken(l, line, a.not_taken.join("; "))
        }
    })
}

// ---- Memory --------------------------------------------------------------------------------

/// The memory free for new programs in bytes; None: not readable. Blocking.
fn free_memory() -> Option<i64> {
    #[cfg(target_os = "linux")]
    {
        meminfo_free(&std::fs::read_to_string("/proc/meminfo").ok()?)
    }
    #[cfg(target_os = "macos")]
    {
        let mut c = Command::new("/usr/bin/vm_stat");
        c.env_clear().current_dir("/");
        match plan::probe(c) {
            Ok(Some((true, out))) => vm_stat_free(&String::from_utf8_lossy(&out)),
            _ => None,
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// `MemAvailable` of `/proc/meminfo`.
#[cfg(any(test, target_os = "linux"))]
fn meminfo_free(text: &str) -> Option<i64> {
    let line = text.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?;
    let kb: i64 = line.split_whitespace().next()?.parse().ok()?;
    kb.checked_mul(1024)
}

/// The free, inactive and speculative pages of `vm_stat`.
#[cfg(any(test, target_os = "macos"))]
fn vm_stat_free(text: &str) -> Option<i64> {
    let page: i64 = text
        .lines()
        .next()?
        .split("page size of ")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let pages = |key: &str| -> Option<i64> {
        let rest = text.lines().find_map(|l| l.strip_prefix(key))?;
        rest.trim().trim_end_matches('.').parse().ok()
    };
    let free = pages("Pages free:")?;
    let more = pages("Pages inactive:").unwrap_or(0) + pages("Pages speculative:").unwrap_or(0);
    free.checked_add(more)?.checked_mul(page)
}

/// The free memory and the pool size the runner would suggest from it
/// ([`pool::suggested_max`], whose reasoning ends with the usage limit reminder).
fn memory_check(cores: Option<usize>, free: Option<i64>) -> Check {
    if free.is_none() {
        return Check::note("memory", msg::memory_unknown);
    }
    Check::note("memory", |l| {
        let (n, why) = pool::suggested_max_in(l, cores, free, pool::PER_WORKER_BYTES);
        msg::memory_pool(l, n, why)
    })
}

// ---- Container and service -----------------------------------------------------------------

/// The container runtime of the settings: a name is looked up in `PATH`, else it is absolute
/// (the settings accept nothing else). Judged by the same rules either way.
fn find_docker(docker: &Path, path: &OsStr, me: Option<u32>) -> Result<Program, NotStarted> {
    if !docker.is_absolute() {
        return locate(&docker.to_string_lossy(), path, me);
    }
    if !executable(docker) {
        return Err(NotStarted::Missing);
    }
    let name = docker.file_name().unwrap_or_default().to_string_lossy();
    let entry = docker.parent().unwrap_or(Path::new("/"));
    judge(
        &name,
        entry,
        docker.to_path_buf(),
        me,
        msg::docker_elsewhere,
    )
}

/// What one call of the docker CLI printed. Err: `failed` when it ended with an error or
/// printed nothing, else a fixed text; never what the program said. Blocking.
fn ask_docker(c: Command, failed: Say) -> Result<String, Say> {
    let deadline = Instant::now() + Duration::from_secs(isolation::CALL_SECS);
    match remote::run_capped(c, plan::OUTPUT_CAP, deadline) {
        Ok(Some(o)) => {
            let out = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if o.status.success() && !out.is_empty() {
                Ok(out)
            } else {
                Err(failed)
            }
        }
        Ok(None) => Err(msg::docker_too_long),
        Err(GitError::TimedOut) => Err(msg::docker_timed_out),
        Err(_) => Err(msg::docker_not_run),
    }
}

/// Whether the container runtime of the settings answers (`docker version`), called as the
/// runner calls it: a local daemon only and none of the user's CLI configuration. Blocking.
fn container_check(docker: &Path, path: &OsStr, me: Option<u32>) -> Check {
    const ID: &str = "container";
    let p = match find_docker(docker, path, me) {
        Ok(p) => p,
        Err(NotStarted::Missing) => {
            return Check::failed(ID, msg::docker_missing, msg::container_fix)
        }
        Err(NotStarted::Unsafe(text, fix)) => return Check::failed(ID, text, fix),
    };
    let mut env = isolation::docker_cli_env(env_text());
    env.retain(|(k, _)| k != "PATH");
    env.push(("PATH".into(), safe_path(path, me)));
    let command = |args: &[&str]| {
        let mut c = Command::new(&p.file);
        c.arg0(&p.found)
            .args(args)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .current_dir("/");
        c
    };
    // As `isolation::daemon_host`, whose messages quote the address and the program.
    let set = env
        .iter()
        .find(|(k, v)| k == "DOCKER_HOST" && !v.is_empty())
        .map(|(_, v)| v.clone());
    let named = match set {
        Some(h) => Ok(h),
        None => ask_docker(
            command(&[
                "context",
                "inspect",
                "--format",
                "{{.Endpoints.docker.Host}}",
            ]),
            msg::docker_context_failed,
        ),
    };
    let answer = named
        .and_then(|h| isolation::daemon_host_ok(&h).map_err(|_| msg::docker_not_local as Say))
        .and_then(|host| {
            let mut c = command(&["version", "--format", "{{.Server.Version}}"]);
            c.env_remove("DOCKER_CONTEXT")
                .env("DOCKER_CONFIG", NO_DOCKER_CONFIG)
                .env("DOCKER_HOST", host);
            ask_docker(c, msg::docker_silent)
        });
    let found = p.found.display();
    match answer {
        Ok(out) => {
            // The runner starts with any answer, so one without a version is no failure.
            let version = |l| match version_token(&out) {
                Some(v) => msg::container_version(l, v),
                None => msg::container_version_not_read(l),
            };
            let text = |l| msg::container_answers(l, &found, version(l));
            Check::new(ID, State::Ok, true, Text::around(text, &[&p.found]))
        }
        Err(why) => {
            let text = |l| format!("{found}: {}", why(l));
            Check::failed(ID, Text::around(text, &[&p.found]), msg::container_fix)
        }
    }
}

/// What the service check looks at.
struct Where<'a> {
    server: Option<&'a str>,
    /// `--config`, as given.
    config: Option<&'a Path>,
    home: Option<&'a Path>,
    config_dir: &'a Path,
    path: &'a OsStr,
    me: Option<u32>,
}

/// The user service for the server, as `cosmea runner service status` reads it.
/// Optional: only an installed unit that would not start this runner as `install` writes it
/// now is a failure. The service manager is asked only when the unit file is there. Blocking.
fn service_check<M: Manager + Send + 'static>(w: &Where, manager: impl FnOnce(Kind) -> M) -> Check {
    let Some(server) = w.server else {
        return Check::new("service", State::Skipped, false, msg::no_server);
    };
    let Some(kind) = Kind::host() else {
        return Check::note("service", msg::service_none);
    };
    let exe = std::env::current_exe().and_then(|p| p.canonicalize());
    let (Some(uid), Ok(exe)) = (w.me, exe) else {
        return Check::note("service", msg::service_unknown_user);
    };
    if uid == 0 {
        return Check::note("service", msg::service_root);
    }
    let env = |k: &str| match (k, w.home) {
        ("PATH", _) => Some(w.path.to_os_string()),
        ("HOME", Some(h)) => Some(h.as_os_str().to_os_string()),
        (_, Some(_)) => None,
        (_, None) => std::env::var_os(k),
    };
    let host = match Host::new(kind, env, w.config_dir.to_path_buf(), uid, exe) {
        Ok(h) => h,
        Err(e) => return Check::note("service", |l| msg::service_not_looked_at(l, &e)),
    };
    installed_check(&host, server, w.config, || Box::new(manager(kind)))
}

/// The unit for `server` on `host`; the manager is made only when there is one.
fn installed_check(
    host: &Host,
    server: &str,
    config: Option<&Path>,
    manager: impl FnOnce() -> Box<dyn Manager + Send>,
) -> Check {
    if std::fs::symlink_metadata(host.unit(server).path).is_err() {
        return Check::note("service", msg::service_not_installed);
    }
    service_line(&inspect(host, &*manager(), server, config))
}

/// The check of an installed unit.
fn service_line(info: &ServiceInfo) -> Check {
    if !info.installed {
        return Check::note("service", msg::service_not_installed);
    }
    let unit = Path::new(&info.unit);
    let text = |l| msg::service_installed(l, info.kind.name(), info.manager.name(), &info.unit);
    match &info.problem {
        None => Check::new("service", State::Ok, false, Text::around(text, &[unit])),
        Some(p) => Check::failed(
            "service",
            Text::around(|l| msg::service_problem(l, text(l), p.get(l)), &[unit]),
            |l| msg::service_fix(l, &info.server),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// The English of these messages, fixed here.
    const NO_SERVER: &str = "no server is known";
    const SERVICE_NOT_INSTALLED: &str =
        "not installed (optional: `cosmea runner service install` starts the runner at sign-in)";
    const ACCEPT_NEEDS: &str = "[accept] scope = \"any\" takes other accounts' tasks only with a model sign-in kind that is read and is not a personal subscription (an API key, cloud credentials or a Team/Enterprise plan), and never on Windows";

    /// Every id, in the order of the report.
    const IDS: [&str; 15] = [
        "config_folder",
        "signed_in",
        "token_place",
        "server",
        "version",
        "account",
        "settings",
        "runner",
        "product_claude",
        "product_codex",
        "product_gemini",
        "accept",
        "memory",
        "container",
        "service",
    ];

    /// A fresh 0700 folder under the system's temporary one, removed on drop.
    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Dir {
            let hex = crate::runner::worker::random_hex(6).unwrap();
            let d = fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("cosmea-doctor-{hex}"));
            fs::create_dir(&d).unwrap();
            chmod(&d, 0o700);
            Dir(d)
        }

        fn program(&self, name: &str, body: &str) -> PathBuf {
            let p = self.0.join(name);
            fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            chmod(&p, 0o755);
            p
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn chmod(p: &Path, mode: u32) {
        fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn options(store: &Path, path: &Path) -> Options {
        Options {
            store: Store::new(store),
            server: None,
            config: None,
            path: Some(path.into()),
            home: store.parent().map(Path::to_path_buf),
        }
    }

    fn check<'a>(r: &'a Report, id: &str) -> &'a Check {
        r.checks.iter().find(|c| c.id == id).unwrap()
    }

    #[test]
    fn versions_compare_as_the_server_compares_them() {
        for (ours, minimum, want) in [
            ("0.1.0", "0.1.0", false),
            ("0.1.0", "0.1", false),
            ("0.1", "0.1.0.0", false),
            ("0.9.0", "0.10.0", true),
            ("0.10.0", "0.9", false),
            ("1", "0.99.99", false),
            ("0.1.0", "0.1.0.1", true),
            ("0.2.0-rc.1", "0.1.0", true),
            ("", "0.1.0", true),
        ] {
            assert_eq!(older(ours, minimum), want, "{ours} < {minimum}");
        }
    }

    #[test]
    fn the_version_check_reads_the_minimum() {
        let state = |m: Value| version_check("0.5.0", &m).state;
        assert_eq!(state(Value::Null), State::Ok);
        assert_eq!(state(json!("0.5")), State::Ok);
        assert_eq!(state(json!("soon")), State::Note);
        assert_eq!(state(json!(3)), State::Note);
        let c = version_check("0.5.0", &json!("0.6"));
        assert!(c.required && c.state == State::Failed);
        assert_eq!(c.fix, Some(api::too_old_text("0.5.0", Some("0.6"))));
    }

    #[test]
    fn the_pool_suggestion_follows_cores_and_memory() {
        let g = 1i64 << 30;
        for (cores, free, want) in [
            (16, 32 * g, 6),
            (2, 32 * g, 2),
            (16, 4 * g + g / 2, 1),
            (16, 3 * g, 1),
            (16, 7 * g, 3),
        ] {
            let c = memory_check(Some(cores), Some(free));
            assert!(
                c.text.starts_with(&format!("suggested pool_max: {want} (")),
                "{}",
                c.text
            );
            assert!(c
                .text
                .contains("the provider's usage limit, not memory, is usually the real ceiling"));
        }
        let c = memory_check(Some(4), None);
        assert_eq!(c.state, State::Note);
        assert!(c.text.contains("could not be read"), "{}", c.text);
    }

    #[test]
    fn the_accept_check_says_what_other_accounts_tasks_this_computer_would_take() {
        use plan::{PlanKind, PlanRead};
        const B: &str = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";
        let with = |t: &str| Ok(Some(Settings::parse(&format!("{B}{t}")).unwrap()));
        let read = |kind| Some(PlanRead { kind, how: "read" });
        let own = "no other account's tasks, only this account's own (the default, [accept] scope = \"own\")";
        // The default: nothing, whatever the sign-in kind.
        for s in [with(""), with("[accept]\nscope = \"own\"\n")] {
            let c = accept_check(&s, read(PlanKind::Company), false);
            assert_eq!((c.state, c.text.as_str()), (State::Note, own));
        }
        let c = accept_check(&Ok(None), None, false);
        assert_eq!(c.state, State::Note);
        assert!(
            c.text.contains("no settings file: the default"),
            "{}",
            c.text
        );
        // A file the runner would not start with: the settings check fails, this one says so.
        let bad = Err(BadSettings {
            why: "x".into(),
            fix: "y".into(),
        });
        let c = accept_check(&bad, None, false);
        assert_eq!(c.state, State::Skipped);
        assert!(c.text.contains("the runner would not start"), "{}", c.text);
        // A wider scope: what it needs, the kind read here and the runner's own verdict.
        let company =
            with("[accept]\nscope = \"any\"\nclasses = [\"read\"]\nsame_company = true\n");
        let c = accept_check(&company, read(PlanKind::Company), false);
        assert_eq!(c.state, State::Note);
        assert_eq!(
            c.text,
            format!("{ACCEPT_NEEDS}; model sign-in kind here: company (read); this computer meets it: takes other accounts' read (workspace none), same company only")
        );
        let c = accept_check(&company, read(PlanKind::Consumer), false);
        assert_eq!(c.state, State::Note);
        assert_eq!(
            c.text,
            format!("{ACCEPT_NEEDS}; model sign-in kind here: consumer (read); this computer does not meet it: takes own account's tasks only; not taken: {}", matching::SAME_COMPANY_PERSONAL)
        );
        // Not read (claude not started) counts as a personal subscription, as in the runner.
        let c = accept_check(&company, None, false);
        assert!(
            c.text.contains("model sign-in kind here: not read (claude was not started); this computer does not meet it"),
            "{}",
            c.text
        );
        // Never on Windows, whatever the kind.
        let c = accept_check(&company, read(PlanKind::ApiKey), true);
        assert_eq!(c.state, State::Note);
        assert!(
            c.text.contains("does not meet it") && c.text.contains("not taken on Windows"),
            "{}",
            c.text
        );
        // The same verdict as the runner's status for the same inputs.
        let s = company.as_ref().unwrap().as_ref().unwrap();
        let f = matching::foreign_policy(
            &s.accept,
            Some(PlanKind::ApiKey),
            presence::SERVER_HAS_COMPANY_FIELDS,
            matching::BUNDLE_JOBS_BUILT,
            false,
        );
        let a = AcceptStatus::of(&s.accept, &f, read(PlanKind::ApiKey));
        let c = accept_check(&company, read(PlanKind::ApiKey), false);
        assert!(c.text.contains(&format!("takes {}", a.takes)), "{}", c.text);
    }

    #[test]
    fn free_memory_is_read_from_both_systems_texts() {
        let text = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\nPages free:                                   10.\nPages active:                                500.\nPages inactive:                               20.\nPages speculative:                             3.\n";
        assert_eq!(vm_stat_free(text), Some(33 * 16384));
        assert_eq!(vm_stat_free("Pages free: 10."), None);
        assert_eq!(vm_stat_free(""), None);
        let text = "MemTotal:       100 kB\nMemFree:         1 kB\nMemAvailable:     40 kB\n";
        assert_eq!(meminfo_free(text), Some(40 * 1024));
        assert_eq!(meminfo_free("MemTotal: 100 kB"), None);
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            assert!(free_memory().is_some_and(|f| f > 0));
        }
    }

    #[test]
    fn only_root_and_this_user_are_trusted() {
        let me = Some(501);
        for (owner, mode, want) in [
            (501, 0o755, Trust::Own),
            (0, 0o755, Trust::Own),
            (501, 0o775, Trust::Group),
            (0, 0o775, Trust::Group),
            (501, 0o757, Trust::Everybody),
            (0, 0o1777, Trust::Everybody),
            (502, 0o755, Trust::Foreign),
            (502, 0o700, Trust::Foreign),
        ] {
            assert_eq!(trust(owner, mode, me), want, "{owner} {mode:o}");
        }
        // Not knowing who this is trusts root only.
        assert_eq!(trust(501, 0o755, None), Trust::Foreign);
        assert_eq!(trust(0, 0o755, None), Trust::Own);
    }

    #[test]
    fn this_user_is_the_owner_of_what_it_makes() {
        let d = Dir::new();
        assert_eq!(current_uid(), Some(fs::metadata(&d.0).unwrap().uid()));
    }

    #[test]
    fn the_first_executable_file_on_path_is_found() {
        let (a, b, c) = (Dir::new(), Dir::new(), Dir::new());
        // Not executable, and a folder of that name: passed over.
        fs::write(a.0.join("claude"), "x").unwrap();
        fs::create_dir(b.0.join("claude")).unwrap();
        let real = c.program("claude", "exit 0");
        let path = std::env::join_paths([&a.0, &b.0, &c.0]).unwrap();
        let p = locate("claude", &path, current_uid()).unwrap();
        assert_eq!((&p.found, &p.file, &p.group), (&real, &real, &None));
        assert_eq!(
            locate("codex", &path, current_uid()),
            Err(NotStarted::Missing)
        );
        // Through a link both paths are kept; a group that can write is only named.
        std::os::unix::fs::symlink(&real, c.0.join("codex")).unwrap();
        chmod(&c.0, 0o770);
        let p = locate("codex", &path, current_uid()).unwrap();
        assert_eq!((p.found, p.file), (c.0.join("codex"), real));
        assert_eq!(p.group, Some(c.0.clone()));
    }

    #[test]
    fn a_program_found_through_a_relative_entry_is_not_started() {
        let d = Dir::new();
        let ran = d.0.join("ran");
        d.program("claude", &format!("echo x > '{}'", ran.display()));
        // The folder, written relative to this process's.
        let cwd = fs::canonicalize(".").unwrap();
        let mut rel: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
        rel.push(d.0.strip_prefix("/").unwrap());
        // A safe folder with the same program later on PATH does not help.
        let path = std::env::join_paths([&rel, &d.0]).unwrap();
        let c = product_check(Product::Claude, &path, current_uid());
        assert_eq!((c.state, c.required), (State::Failed, true));
        assert!(c.text.contains("relative entry"), "{}", c.text);
        assert!(c.fix.unwrap().contains("from PATH"));
        assert!(!ran.exists());
        // A relative entry that does not hold it is no problem.
        let path = std::env::join_paths([Path::new("no/such"), &d.0]).unwrap();
        assert!(locate("claude", &path, current_uid()).is_ok());
    }

    #[test]
    fn a_program_everybody_can_change_is_not_started() {
        let (d, bin) = (Dir::new(), Dir::new());
        let ran = d.0.join("ran");
        let p = d.program("claude", &format!("echo x > '{}'", ran.display()));
        std::os::unix::fs::symlink(&p, bin.0.join("claude")).unwrap();
        // The PATH folder, the program behind the link, the folder behind the link.
        for (open, back) in [(&bin.0, 0o700), (&p, 0o755), (&d.0, 0o700)] {
            chmod(open, 0o777);
            let c = product_check(Product::Claude, bin.0.as_os_str(), current_uid());
            assert_eq!((c.state, c.required), (State::Failed, true), "{open:?}");
            let fix = c.fix.unwrap();
            assert_eq!(fix, format!("run `chmod o-w '{}'`", open.display()));
            chmod(open, back);
        }
        // Nothing of another user is started either.
        let c = product_check(Product::Claude, bin.0.as_os_str(), Some(u32::MAX - 7));
        if current_uid() != Some(0) {
            assert_eq!(c.state, State::Failed);
            assert!(c.text.contains("another user"), "{}", c.text);
        }
        assert!(!ran.exists());
    }

    #[test]
    fn closing_a_shared_or_foreign_folder_is_never_advised() {
        let me = current_uid();
        let d = Dir::new();
        d.program("claude", "exit 0");
        chmod(&d.0, 0o1777);
        let fix = product_check(Product::Claude, d.0.as_os_str(), me)
            .fix
            .unwrap();
        assert!(!fix.contains("chmod"), "{fix}");
        let want = format!("remove {} from PATH (or move the program", d.0.display());
        assert!(fix.starts_with(&want), "{fix}");
        // The system's own: root's, and open to everybody.
        let r = judge("sh", Path::new("/tmp"), "/bin/sh".into(), me, "leave it");
        let Err(NotStarted::Unsafe(_, fix)) = r else {
            panic!("{r:?}");
        };
        assert_eq!(fix.line(), "leave it");
    }

    #[test]
    fn a_path_is_shown_as_it_is_and_quoted_in_a_command() {
        let p = Path::new("/home/ada@corp.example/two  words/cosmea");
        let text = format!("{} of ada@corp.example", p.display());
        assert_eq!(
            Text::around(&text, &[p]).line(),
            format!("{} of <redacted>", p.display())
        );
        assert!(config_folder(p, None)
            .text
            .contains(&p.display().to_string()));
        // A relative path could cut a secret in two: it is judged like any text.
        let t = Text::around("cosmea_abcd1234_FAKE", &[Path::new("cosmea")]);
        assert_eq!(t.line(), "<redacted>");
        assert_eq!(
            run_on(Lang::En, "chmod 700", p),
            format!("run `chmod 700 '{}'`", p.display())
        );
        for odd in ["/a'; b", "/a\nb", "/a\u{202e}b"] {
            let fix = run_on(Lang::En, "chmod 700", Path::new(odd));
            assert_eq!(fix, format!("run `chmod 700` with the path {odd}"));
        }
    }

    #[test]
    fn without_a_config_folder_there_is_still_a_whole_report() {
        let r = no_config_folder();
        assert_eq!(r.checks.iter().map(|c| c.id).collect::<Vec<_>>(), IDS);
        assert_eq!(r.failures(), 1);
        assert_eq!(r.checks[0].state, State::Failed);
        assert!(r.checks[1..].iter().all(|c| c.state == State::Skipped));
    }

    #[test]
    fn unsafe_folders_are_not_handed_to_a_started_program() {
        let (a, b) = (Dir::new(), Dir::new());
        chmod(&b.0, 0o777);
        let path = std::env::join_paths([Path::new("bin"), Path::new(""), &a.0, &b.0]).unwrap();
        assert_eq!(safe_path(&path, current_uid()), a.0.display().to_string());
    }

    #[test]
    fn a_products_answers_are_judged_and_never_shown() {
        let d = Dir::new();
        let me = current_uid();
        let look = |p| product_check(p, d.0.as_os_str(), me);
        d.program(
            "claude",
            r#"[ "$PWD" = / ] || exit 7
case "$*" in
--version) echo '2.1.325 (Claude Code)'; echo second ;;
'auth status') echo '{"loggedIn": true, "email": "a@example.com"}' ;;
*) exit 9 ;;
esac"#,
        );
        let c = look(Product::Claude);
        assert_eq!((c.state, c.required), (State::Ok, false), "{}", c.text);
        assert_eq!(
            c.text,
            format!(
                "{}, version 2.1.325, signed in",
                d.0.join("claude").display()
            )
        );
        d.program(
            "claude",
            r#"[ "$1" = --version ] && exit 3; echo '{"loggedIn": false}'; exit 1"#,
        );
        let c = look(Product::Claude);
        assert_eq!(c.state, State::Note);
        assert!(
            c.text
                .ends_with("version not read (it exited with an error), not signed in"),
            "{}",
            c.text
        );
        // Codex: the exit code only.
        d.program(
            "codex",
            r#"[ "$1" = --version ] && echo 'codex 1' || { [ "$*" = 'login status' ] && echo a@example.com; }"#,
        );
        assert!(look(Product::Codex)
            .text
            .ends_with("version not read (its first line holds none), signed in"));
        d.program("codex", r#"[ "$1" = --version ] && echo 'codex 1'"#);
        let c = look(Product::Codex);
        assert_eq!(c.state, State::Note);
        assert!(c.text.ends_with("not signed in (or not readable)"));
        // Gemini: only its version is asked.
        d.program("gemini", r#"[ "$*" = --version ] && echo 0.9"#);
        assert!(look(Product::Gemini)
            .text
            .ends_with("version 0.9, sign-in state not read (Gemini CLI has no command for it)"));
    }

    #[test]
    fn only_a_version_is_taken_from_an_answer() {
        let ok = |s: &str| version_of(Ok(Some((true, s.as_bytes().to_vec()))));
        for (text, want) in [
            ("2.1.325 (Claude Code)\nmore 9.9", "2.1.325"),
            ("codex-cli 0.77.0", "0.77.0"),
            ("0.9", "0.9"),
            ("me@example.com 27.0.1-rc.1 x", "27.0.1-rc.1"),
            ("4.9.3+build.7", "4.9.3+build.7"),
        ] {
            assert_eq!(ok(text).as_deref(), Ok(want));
        }
        let long = format!("1.0-{}", "a".repeat(29));
        for text in [
            "",
            "\n1.0",
            "7",
            "v",
            "1.2.3.4.5",
            "1.0\u{1b}[2J",
            "1.0-",
            "1.0-a_b",
            "1.0+a@example.com",
            "1.0-sk-abcdefghijklmnop",
            &long,
            &"9".repeat(500),
        ] {
            let why = ok(text).unwrap_err();
            assert_eq!(why.get(Lang::En), "its first line holds none", "{text}");
        }
        assert!(version_of(Ok(Some((false, b"1.0".to_vec())))).is_err());
        assert!(version_of(Ok(None)).is_err());
        assert_eq!(
            version_of(Err("it timed out")),
            Err(msg::it_timed_out.into())
        );
    }

    #[test]
    fn secrets_and_addresses_are_not_shown() {
        for (text, want) in [
            (
                "bad \"cosmea_abcd1234_SECRETSECRET\" here",
                "bad \"<redacted>\" here",
            ),
            ("key sk-ant-api03-abcdefghijk", "key <redacted>"),
            ("me: a.b+c@example.com, ok", "me: <redacted>, ok"),
            (
                "/opt/homebrew/opt/node@22/bin and x@sha256:ab",
                "/opt/homebrew/opt/node@22/bin and x@sha256:ab",
            ),
            ("one\ntwo\u{1b}[2J", "one two[2J"),
            // A prefix alone, and not only the first one of a word.
            ("prefix cosmea_abcd1234!", "prefix <redacted>!"),
            ("cosmea_x.cosmea_abcd1234", "<redacted>"),
            ("cosmea_config is kept", "cosmea_config is kept"),
            ("a.sk-abcdefghijklmnop", "<redacted>"),
            ("task-abcdefghijklmnop", "task-abcdefghijklmnop"),
            // Invisible characters do not hide a secret and are not shown.
            (
                "cos\u{200b}mea_abcd\u{2060}1234_FA\u{feff}KE a\u{200d}@example.com",
                "<redacted> <redacted>",
            ),
            ("a\u{202e}b\u{2066}c \u{200f} d", "abc d"),
            // The end of a sentence, or a word of another language, right after it.
            ("from a@example.com. Then", "from <redacted> Then"),
            ("a@example.com... cosmea_abcd1234.", "<redacted> <redacted>"),
            (
                "a@example.com에서, cosmea_abcd1234를",
                "<redacted>, <redacted>",
            ),
            (
                "a@example.com。sk-abcdefghijklmnopから",
                "<redacted>。<redacted>",
            ),
        ] {
            assert_eq!(Text::from(text).line(), want);
        }
        let long = Text::from("x".repeat(TEXT_MAX + 1)).line();
        assert_eq!(long, format!("{}…", "x".repeat(TEXT_MAX)));
    }

    /// Whatever a message puts before and after a value, a secret in it is not shown.
    #[test]
    fn no_message_hides_a_secret_from_the_redaction() {
        for e in msg::ALL {
            for secret in ["ada@example.com", "cosmea_abcd1234_SECRET"] {
                let args = vec![secret; e.args.len()];
                let text = Text::from(|l| (e.say)(l, &args));
                for l in [Lang::En, Lang::Ko, Lang::Ja] {
                    let line = text.line_in(l);
                    assert!(!line.contains(secret), "{}: {line}", e.name);
                }
            }
        }
    }

    /// The reasons as the runner's code gives them, so that a changed one is seen here.
    #[test]
    fn the_reasons_of_a_products_silence_are_translated() {
        let mut whys = vec!["it timed out"];
        whys.push(plan::probe(Command::new("/nonexistent/claude")).unwrap_err());
        for run in [
            Ok(None),
            Ok(Some((false, vec![]))),
            Ok(Some((true, vec![]))),
        ] {
            match plan::signed_in_of_run(run) {
                SignIn::Unknown(why) => whys.push(why),
                s => panic!("{s:?}"),
            }
        }
        for why in whys {
            let said = reason(why);
            assert_eq!(said.get(Lang::En), why);
            assert_ne!(said.get(Lang::Ko), why);
            assert_ne!(said.get(Lang::Ja), why);
        }
        assert_eq!(reason("read"), Said::same("read"));
    }

    #[test]
    fn a_sign_in_not_found_is_said_and_another_error_is_shown_as_it_is() {
        const A: &str = "https://a.example.com";
        let ko = |wanted, servers: &[&str], e: &str| {
            let said = not_found_text(wanted, servers, e);
            (
                said.get(Lang::En).to_string(),
                said.get(Lang::Ko) != said.get(Lang::En),
            )
        };
        let e = format!("not signed in to {A}: run `cosmea login --server {A}`");
        assert_eq!(
            ko(Some(A), &[], &e),
            (format!("not signed in to {A}"), true)
        );
        let e = "not signed in to any server: run `cosmea login --server <url>`";
        assert_eq!(
            ko(None, &[], e),
            ("not signed in to any server".into(), true)
        );
        let e = "signed in to several servers (a, b): choose one with --server";
        assert_eq!(ko(None, &["a", "b"], e), (e.into(), true));
        // The second read of the file failed, whatever the first one had found.
        let e = "cannot read /x/credentials.toml: denied";
        for (wanted, servers) in [
            (None, &[][..]),
            (None, &[A]),
            (None, &[A, "b"]),
            (Some(A), &[A]),
        ] {
            assert_eq!(ko(wanted, servers, e), (e.into(), false));
        }
    }

    #[test]
    fn a_settings_error_does_not_quote_the_file() {
        let d = Dir::new();
        let f = d.0.join("runner.toml");
        // Put together here, so that no scanner takes it for a real key.
        let key = format!("{}_{}", "ghp", "FAKEMARKER".repeat(4));
        let base = "teams = [\"core\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";
        let remote = "[[remote]]\npush = false\nurl = ";
        for (text, line) in [
            (format!("[a]\nb = \"x\"\nrunner = {key}\n"), Some(3)),
            (
                format!("{base}{remote}\"https://{key}:x-oauth-basic@github.com/o/r\"\n"),
                None,
            ),
            (
                format!("{base}{remote}\"https://github.com/o/r?access_token={key}\"\n"),
                None,
            ),
            (
                format!("{base}{remote}\"https://github.com/o/r\"\ncommands = \"curl -H 'Authorization: Bearer {key}'\"\n"),
                Some(7),
            ),
            (
                format!("{base}[egress]\ncredential = \"api_key\"\nupstream = \"https://u:{key}@h.example\"\n"),
                None,
            ),
            (format!("server = \"http://u:{key}@h.example\"\n{base}"), None),
            (format!("{base}pool_min = \"{key}\"\n"), Some(4)),
        ] {
            fs::write(&f, &text).unwrap();
            chmod(&f, 0o600);
            // The parser's message does not quote it; that of a refused value can.
            let raw = Settings::load(&f).unwrap_err();
            assert_eq!(raw.contains("FAKEMARKER"), line.is_none(), "{text}: {raw}");
            let c = settings_check(&f, true, &load_settings(&f));
            assert_eq!(c.state, State::Failed);
            let all = format!("{c:?}");
            assert!(!all.contains("FAKE") && !all.contains("ghp_"), "{all}");
            assert!(c.text.contains("not valid"), "{all}");
            let place = line.map_or("cannot be read".into(), |n| format!("(line {n}, column "));
            assert!(c.text.contains(&place), "{text}: {all}");
            let run = format!("run `cosmea runner run --config '{}'`", f.display());
            assert!(c.fix.unwrap().starts_with(&run), "{all}");
        }
        chmod(&f, 0o620);
        let why = |p: &Path| load_settings(p).unwrap_err().why.get(Lang::En).to_string();
        let bad = load_settings(&f).unwrap_err();
        assert!(why(&f).contains("other users") && bad.fix.get(Lang::En).contains("chmod go-w"));
        assert!(why(&d.0).contains("plain file"));
        let link = d.0.join("link.toml");
        std::os::unix::fs::symlink(&f, &link).unwrap();
        assert!(why(&link).contains("symbolic"));
    }

    #[test]
    fn only_two_numbers_are_read_from_a_parsers_message() {
        let p = Path::new("/x/runner.toml");
        let at = |s: &str| mistake_at(p, &format!("/x/runner.toml: not valid settings: {s}"));
        let start = "TOML parse error at line";
        assert_eq!(at(&format!("{start} 3, column 14\n | FAKE")), Some((3, 14)));
        for odd in [
            format!("{start} 3, column 14 FAKE"),
            format!("{start} , column "),
            format!("{start} +3, column 1"),
            format!("FAKE {start} 3, column 1"),
            "FAKE".into(),
        ] {
            assert_eq!(at(&odd), None, "{odd}");
        }
    }

    #[test]
    fn only_the_default_settings_file_may_be_absent() {
        let d = Dir::new();
        let f = d.0.join("none.toml");
        let c = settings_check(&f, false, &load_settings(&f));
        assert_eq!(c.state, State::Ok);
        assert!(c.text.contains("no settings file (defaults)"), "{c:?}");
        let c = settings_check(&f, true, &load_settings(&f));
        assert_eq!(c.state, State::Failed);
        assert!(c.fix.unwrap().contains(&f.display().to_string()));
        assert!(!f.exists());
    }

    #[test]
    fn the_config_folder_rules() {
        let d = Dir::new();
        let me = current_uid();
        let dir = d.0.join("cosmea");
        let c = config_folder(&dir, me);
        assert_eq!(c.state, State::Note);
        assert!(c.text.contains("not signed in yet"), "{}", c.text);
        assert!(!dir.exists());
        fs::create_dir(&dir).unwrap();
        chmod(&dir, 0o700);
        assert_eq!(config_folder(&dir, me).state, State::Ok);
        let (creds, runner) = (dir.join("credentials.toml"), dir.join("runner.toml"));
        fs::write(&creds, "").unwrap();
        fs::write(&runner, "").unwrap();
        chmod(&creds, 0o600);
        chmod(&runner, 0o644);
        assert_eq!(config_folder(&dir, me).state, State::Ok);
        let failed = |fix: &str| {
            let c = config_folder(&dir, me);
            assert_eq!(c.state, State::Failed, "{fix}");
            assert!(c.fix.as_ref().unwrap().contains(fix), "{c:?}");
        };
        chmod(&runner, 0o664);
        failed("chmod go-w");
        chmod(&creds, 0o640);
        failed("chmod 600");
        chmod(&dir, 0o750);
        failed("chmod 700");
        chmod(&dir, 0o700);
        fs::remove_file(&creds).unwrap();
        std::os::unix::fs::symlink(&runner, &creds).unwrap();
        failed("plain file");
        let c = config_folder(&dir, Some(u32::MAX - 7));
        assert!(c.text.contains("another user"), "{}", c.text);
    }

    #[test]
    fn an_account_is_shown_without_its_address_and_token_prefix() {
        let me = json!({
            "account": { "nickname": "kim", "role": "member", "email": "kim@example.com" },
            "runner": { "name": "laptop", "tokenPrefix": "abcd1234" },
        });
        let c = account_check(&me, "https://b.example.com");
        assert_eq!(c.text, "kim (member), this computer is \"laptop\"");
        let c = account_check(&Value::Null, "https://b.example.com");
        assert_eq!(c.state, State::Failed);
        assert!(c.fix.unwrap().contains("cosmea login --server https://b"));
    }

    /// A whole run without a sign-in: every check in its place, nothing made on disk.
    #[tokio::test]
    async fn a_computer_not_signed_in_yet() {
        let d = Dir::new();
        let store = d.0.join("cosmea");
        let bin = d.0.join("bin");
        fs::create_dir(&bin).unwrap();
        chmod(&bin, 0o755);
        let r = run(options(&store, &bin)).await;
        assert_eq!(r.checks.iter().map(|c| c.id).collect::<Vec<_>>(), IDS);
        assert_eq!(r.server, None);
        assert_eq!(r.failures(), 1, "{}", r.text());
        let c = check(&r, "signed_in");
        assert_eq!(c.state, State::Failed);
        assert_eq!(
            c.fix.as_deref(),
            Some("run `cosmea login --server <address>`")
        );
        for id in ["server", "version", "account", "runner", "container"] {
            assert_eq!(check(&r, id).state, State::Skipped, "{id}");
        }
        assert_eq!(check(&r, "product_claude").text, "not found");
        let c = check(&r, "service");
        assert_eq!((c.state, c.text.as_str()), (State::Skipped, NO_SERVER));
        for c in &r.checks {
            assert_eq!(c.state == State::Failed, c.fix.is_some(), "{c:?}");
        }
        assert!(!store.exists());
        assert_eq!(fs::read_dir(&d.0).unwrap().count(), 1);
        // A wrong address is said, not asked.
        let mut o = options(&store, &bin);
        o.server = Some("http://board.example.com".into());
        let r = run(o).await;
        assert_eq!(r.server, None);
        assert!(check(&r, "signed_in").text.contains("https"));
    }

    /// A manager that must not be asked.
    struct Untouchable;

    impl crate::runner::service::Manager for Untouchable {
        fn load(&self, _: &crate::runner::service::Unit) -> Result<(), String> {
            panic!("doctor installs nothing")
        }
        fn unload(&self, _: &crate::runner::service::Unit) -> Result<(), String> {
            panic!("doctor removes nothing")
        }
        fn forget(&self, _: &crate::runner::service::Unit) -> Result<(), String> {
            panic!("doctor removes nothing")
        }
        fn state(&self, _: &crate::runner::service::Unit) -> crate::runner::service::ManagerState {
            crate::runner::service::ManagerState::Loaded
        }
    }

    /// The service line: read with `inspect`, no manager asked without a unit file, a unit
    /// file left as it is.
    #[test]
    fn the_service_line_reads_the_unit_and_changes_nothing() {
        use crate::runner::service::ManagerState;
        let d = Dir::new();
        let path = OsString::from("/usr/bin:/bin");
        let server = "https://board.example.com";
        let w = Where {
            server: Some(server),
            config: None,
            home: Some(&d.0),
            config_dir: &d.0.join("cosmea"),
            path: &path,
            me: current_uid(),
        };
        // No unit file: a note, and the real manager is not started.
        let system = ProgramManager::system;
        let c = service_check(&w, system);
        assert_eq!(
            (c.state, c.text.as_str()),
            (State::Note, SERVICE_NOT_INSTALLED)
        );
        assert_eq!(fs::read_dir(&d.0).unwrap().count(), 0);
        let c = service_check(&Where { server: None, ..w }, system);
        assert_eq!(c.state, State::Skipped);
        let c = service_check(&Where { me: Some(0), ..w }, system);
        assert!(c.text.contains("root"), "{}", c.text);

        // A unit file cosmea did not write: failed, with the fix; the file stays.
        let host = Host::new(
            Kind::Launchd,
            |k| (k == "HOME").then(|| d.0.clone().into()),
            d.0.join("cosmea"),
            current_uid().unwrap(),
            PathBuf::from("/bin/sh"),
        )
        .unwrap();
        let unit = host.unit(server).path;
        fs::create_dir_all(unit.parent().unwrap()).unwrap();
        fs::write(&unit, "not a unit\n").unwrap();
        let c = service_line(&inspect(&host, &Untouchable, server, None));
        assert_eq!(c.state, State::Failed, "{c:?}");
        assert!(
            c.text
                .starts_with("installed (launchd, loaded, not running): /"),
            "{}",
            c.text
        );
        assert!(c.text.contains(&unit.display().to_string()), "{}", c.text);
        assert!(
            c.text.ends_with("not one cosmea wrote: run install again"),
            "{}",
            c.text
        );
        assert_eq!(
            c.fix.as_deref(),
            Some("run `cosmea runner service install --server https://board.example.com` again (or `cosmea runner service uninstall --server https://board.example.com`)")
        );
        assert_eq!(fs::read_to_string(&unit).unwrap(), "not a unit\n");

        // Up to date: fine, and not required.
        let ok = ServiceInfo {
            installed: true,
            kind: Kind::Systemd,
            server: server.into(),
            unit: "/home/kim/.config/systemd/user/cosmea-runner-x.service".into(),
            target: None,
            up_to_date: true,
            problem: None,
            manager: ManagerState::Running,
        };
        let c = service_line(&ok);
        assert_eq!((c.state, c.required, c.fix), (State::Ok, false, None));
        assert_eq!(
            c.text,
            "installed (systemd, running): /home/kim/.config/systemd/user/cosmea-runner-x.service"
        );
        let c = service_line(&ServiceInfo {
            installed: false,
            ..ok
        });
        assert_eq!(c.text, SERVICE_NOT_INSTALLED);
    }

    /// A manager that says it was asked, then does not answer until the test lets it go (or a
    /// minute has passed, so that the test program always ends).
    struct Hanging {
        asked: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl Manager for Hanging {
        fn load(&self, _: &crate::runner::service::Unit) -> Result<(), String> {
            panic!("doctor installs nothing")
        }
        fn unload(&self, _: &crate::runner::service::Unit) -> Result<(), String> {
            panic!("doctor removes nothing")
        }
        fn forget(&self, _: &crate::runner::service::Unit) -> Result<(), String> {
            panic!("doctor removes nothing")
        }
        fn state(&self, _: &crate::runner::service::Unit) -> crate::runner::service::ManagerState {
            let _ = self.asked.send(());
            let _ = self.release.recv_timeout(Duration::from_secs(60));
            crate::runner::service::ManagerState::Running
        }
    }

    /// The service manager's program has no time limit: doctor gives it up and still reports.
    #[tokio::test]
    async fn a_service_manager_that_never_answers_is_given_up() {
        use std::sync::mpsc::channel;
        let d = Dir::new();
        let bin = d.0.join("bin");
        fs::create_dir(&bin).unwrap();
        // Nothing listens there.
        let server = "http://127.0.0.1:1";
        let mut o = options(&d.0.join("cosmea"), &bin);
        o.server = Some(server.into());
        let host = Host::new(
            Kind::host().unwrap(),
            |k| (k == "HOME").then(|| d.0.clone().into()),
            d.0.join("cosmea"),
            current_uid().unwrap(),
            PathBuf::from("/bin/sh"),
        )
        .unwrap();
        let unit = host.unit(server).path;
        fs::create_dir_all(unit.parent().unwrap()).unwrap();
        fs::write(&unit, "not a unit\n").unwrap();

        let (asked, was_asked) = channel();
        // Dropped at the end of the test, also of a failed one: that lets the manager go.
        let (_hold, release) = channel();
        let manager = move |_| Hanging { asked, release };
        let look = |w: &Where| service_check(w, manager);
        let run = run_with(o, look, Duration::from_millis(200));
        let r = tokio::time::timeout(Duration::from_secs(30), run)
            .await
            .expect("doctor waits for the service manager");
        // It is the manager that was waited for.
        was_asked.recv_timeout(Duration::from_secs(30)).unwrap();
        let c = check(&r, "service");
        assert_eq!(
            (c.state, c.required, c.text.as_str()),
            (State::Note, false, "not read (it timed out)")
        );
        assert_eq!(r.checks.iter().map(|c| c.id).collect::<Vec<_>>(), IDS);
    }

    #[test]
    fn the_report_as_text_and_json() {
        let r = Report {
            server: Some("https://b.example.com".into()),
            checks: vec![
                Check::new("server", State::Ok, true, "fine"),
                Check::failed("account", "refused", "do this"),
                Check::note("memory", "much"),
            ],
        };
        assert!(r.failed());
        assert_eq!(
            r.text(),
            format!(
                "cosmea {VERSION}, server: https://b.example.com\n\
                 ok       server          fine\n\
                 FAILED   account         refused\n\
                 {:24} fix: do this\n\
                 note     memory          much\n\
                 1 required check(s) failed\n",
                ""
            )
        );
        assert_eq!(
            r.json(),
            json!({
                "ok": false,
                "server": "https://b.example.com",
                "version": VERSION,
                "checks": [
                    { "id": "server", "state": "ok", "required": true, "text": "fine", "fix": null },
                    { "id": "account", "state": "failed", "required": true, "text": "refused", "fix": "do this" },
                    { "id": "memory", "state": "note", "required": false, "text": "much", "fix": null },
                ],
            })
        );
        let r = Report {
            server: None,
            checks: vec![Check::note("memory", "much")],
        };
        assert!(!r.failed());
        assert_eq!(r.json()["ok"], true);
        assert!(r.text().ends_with("no required check failed\n"));
    }
}
