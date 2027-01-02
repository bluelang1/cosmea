//! One runner per credentials directory and server, and how `status` / `stop` reach it
//! (Unix only).
//!
//! - Lock: `runner-<key>.lock` in the credentials directory, held (an OS file lock) for the
//!   runner's life; a second `cosmea runner run` for the same server is refused. `<key>` is a
//!   hash of the server's origin, so file names stay short and hold no host name.
//! - Socket: `runner-<key>.sock` beside it, mode 0600 inside the 0700 credentials directory,
//!   so only this user can connect. A client writes one line (`status` or `stop`) and reads
//!   one JSON line back. The socket carries no token.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;

use super::SharedStatus;
use crate::help_i18n::Lang;
use crate::msg_i18n as msg;

/// FNV-1a, 64 bits (stable across versions, unlike the std hasher).
fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// `<key>`: 16 hex digits (also in the names of the service's unit and log).
pub(crate) fn key(server: &str) -> String {
    format!("{:016x}", fnv(server))
}

pub fn paths(dir: &Path, server: &str) -> (PathBuf, PathBuf) {
    let key = key(server);
    (
        dir.join(format!("runner-{key}.lock")),
        dir.join(format!("runner-{key}.sock")),
    )
}

/// What a running runner holds: the lock and its socket.
pub struct Held {
    _lock: fs::File,
    pub listener: UnixListener,
    sock: PathBuf,
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.sock);
    }
}

fn refuse_link(p: &Path) -> Result<(), String> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => {
            Err(format!("{} is a symbolic link; refusing it", p.display()))
        }
        _ => Ok(()),
    }
}

/// Take the lock and open the socket, or say that a runner already runs.
pub fn hold(dir: &Path, server: &str) -> Result<Held, String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    refuse_link(dir)?;
    if !dir.is_dir() {
        return Err(format!(
            "{} does not exist: sign in first (`cosmea login`)",
            dir.display()
        ));
    }
    let mode = fs::metadata(dir)
        .map_err(|e| format!("cannot inspect {}: {e}", dir.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(format!(
            "{} can be used by other users (mode {:o}); run `chmod 700 {}`",
            dir.display(),
            mode & 0o777,
            dir.display()
        ));
    }
    let (lock_path, sock) = paths(dir, server);
    refuse_link(&lock_path)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|e| format!("cannot open {}: {e}", lock_path.display()))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            return Err(format!(
                "a runner for {server} is already running on this computer (`cosmea runner status`)"
            ))
        }
        Err(fs::TryLockError::Error(e)) => {
            return Err(format!("cannot lock {}: {e}", lock_path.display()))
        }
    }
    // We hold the lock: a socket file left by a runner that died is ours to replace.
    refuse_link(&sock)?;
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock)
        .map_err(|e| {
            format!(
                "cannot open the control socket {}: {e} (a socket path is limited to about 100 bytes: use a shorter COSMEA_CONFIG_DIR)",
                sock.display()
            )
        })?;
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot set permissions of {}: {e}", sock.display()))?;
    Ok(Held {
        _lock: lock,
        listener,
        sock,
    })
}

/// Answer `status` and `stop` until shutdown; `stop` turns `stop` true.
pub async fn serve(
    listener: &UnixListener,
    status: SharedStatus,
    stop: watch::Sender<bool>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        let conn = tokio::select! {
            c = listener.accept() => c,
            _ = super::wait_true(&mut shutdown) => return,
        };
        let Ok((stream, _)) = conn else { continue };
        let status = status.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let (r, mut w) = stream.into_split();
            let mut line = String::new();
            let mut r = BufReader::new(r).take(64);
            let read =
                tokio::time::timeout(std::time::Duration::from_secs(5), r.read_line(&mut line))
                    .await;
            let answer = match (read, line.trim()) {
                (Ok(Ok(_)), "status") => {
                    let s = status.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    serde_json::to_value(s).unwrap_or(Value::Null)
                }
                (Ok(Ok(_)), "stop") => {
                    let _ = stop.send(true);
                    json!({ "stopping": true })
                }
                _ => json!({ "error": "unknown request" }),
            };
            let _ = w.write_all(format!("{answer}\n").as_bytes()).await;
        });
    }
}

/// Ask the running runner (`status` or `stop`). `Ok(None)`: none is running.
pub async fn ask(dir: &Path, server: &str, what: &str) -> Result<Option<Value>, String> {
    let (_, sock) = paths(dir, server);
    refuse_link(&sock)?;
    let mut s = match UnixStream::connect(&sock).await {
        Ok(s) => s,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(format!("cannot reach the runner: {e}")),
    };
    s.write_all(format!("{what}\n").as_bytes())
        .await
        .map_err(|e| format!("cannot reach the runner: {e}"))?;
    let mut buf = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        s.take(1024 * 1024).read_to_end(&mut buf),
    )
    .await
    .map_err(|_| "the runner did not answer".to_string())?
    .map_err(|e| format!("cannot read the runner's answer: {e}"))?;
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|_| "the runner's answer is not JSON".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    /// A runner that did not read the sign-in kind says why, and points at `cosmea doctor`.
    #[test]
    fn a_sign_in_kind_not_read_says_why() {
        const PLAN_KIND_NOT_READ: &str = "not read by this runner (it reads it only to take other accounts' tasks; `cosmea doctor` shows the sign-in)";
        assert_eq!(
            plan_kind_shown(Lang::En, &json!({ "planKind": "api_key" })),
            "api_key"
        );
        for accepts in [json!({ "planKind": null, "takes": "none" }), Value::Null] {
            assert_eq!(plan_kind_shown(Lang::En, &accepts), PLAN_KIND_NOT_READ);
        }
        assert!(PLAN_KIND_NOT_READ.contains("cosmea doctor"));
    }

    fn dir() -> PathBuf {
        // Short: a socket path has a length limit (104 bytes on macOS).
        let d = PathBuf::from("/tmp").join(format!(
            "cr-{}-{}",
            std::process::id(),
            fnv(&format!("{:?}", std::time::Instant::now())) % 100_000
        ));
        fs::create_dir_all(&d).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        d
    }

    #[tokio::test]
    async fn one_runner_per_server_and_status_and_stop_through_the_socket() {
        let d = dir();
        let server = "https://board.example.com";
        let held = hold(&d, server).unwrap();
        let e = hold(&d, server).err().unwrap();
        assert!(e.contains("already running"), "{e}");
        // Another server is another runner.
        let other = hold(&d, "https://other.example.com").unwrap();
        drop(other);
        let (_, sock) = paths(&d, server);
        assert_eq!(
            fs::metadata(&sock).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let status = Arc::new(Mutex::new(super::super::Status {
            runner: "laptop".into(),
            ..Default::default()
        }));
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let (_sd_tx, sd_rx) = watch::channel(false);
        let srv = tokio::spawn(async move {
            serve(&held.listener, status, stop_tx, sd_rx).await;
        });
        let s = ask(&d, server, "status").await.unwrap().unwrap();
        assert_eq!(s["runner"], "laptop");
        let s = ask(&d, server, "stop").await.unwrap().unwrap();
        assert_eq!(s["stopping"], true);
        super::super::wait_true(&mut stop_rx).await;
        srv.abort();
        let _ = srv.await;
        // Gone: no runner.
        assert!(ask(&d, server, "status").await.unwrap().is_none());
        // The lock is free again. Another test forking a child at that moment can hold a copy
        // of the lock's descriptor until its exec, so allow it a moment.
        let mut again = hold(&d, server);
        for _ in 0..100 {
            if again.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            again = hold(&d, server);
        }
        drop(again.unwrap());
        // A directory others can use is refused.
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(hold(&d, server).err().unwrap().contains("other users"));
        fs::remove_dir_all(&d).unwrap();
    }
}

/// `cosmea runner status --json`: the status answer as one JSON object with `running: true`
/// added and every text cleaned of control characters (an app reads it; keys are camelCase,
/// listed in the README).
pub fn status_json(mut v: serde_json::Value) -> String {
    fn clean(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::String(s) => *s = crate::login::clean(s),
            serde_json::Value::Array(a) => a.iter_mut().for_each(clean),
            serde_json::Value::Object(o) => o.values_mut().for_each(clean),
            _ => {}
        }
    }
    clean(&mut v);
    if let Some(o) = v.as_object_mut() {
        o.insert("running".into(), serde_json::Value::Bool(true));
    }
    v.to_string()
}

/// The line of `cosmea runner status` while the server refuses the running runner
/// as too old (None: it does not). The version is the runner's, not this program's: they
/// differ when cosmea was updated and the runner not restarted yet. Pure.
pub fn too_old_line(lang: Lang, v: &serde_json::Value) -> Option<String> {
    let c = &v["clientVersion"];
    let s = |k: &str| crate::login::clean(c[k].as_str().unwrap_or("?"));
    (c["state"] == "too_old").then(|| {
        let why = msg::too_old(lang, &s("version"), c["minimum"].as_str());
        format!(
            "refused:    {}",
            msg::status_refused_since(lang, s("since"), why)
        )
    })
}

/// The first line of `cosmea status`: this program's version and, while a runner
/// runs (`v` is its status answer), whether the server accepts the runner's version. Pure.
pub fn version_line(lang: Lang, v: Option<&Value>) -> String {
    let ours = crate::api::VERSION;
    let line = format!("version:    {ours}");
    let Some(v) = v else {
        return line;
    };
    let c = &v["clientVersion"];
    let theirs = crate::login::clean(c["version"].as_str().unwrap_or("?"));
    let said = match c["state"].as_str() {
        Some("ok") => msg::status_accepted(lang),
        Some("too_old") => {
            msg::status_refused(lang, msg::too_old(lang, &theirs, c["minimum"].as_str()))
        }
        _ => return format!("{line} ({})", msg::status_unsaid(lang)),
    };
    if theirs == ours {
        format!("{line} ({said})")
    } else {
        format!("{line} ({})", msg::status_other_version(lang, theirs, said))
    }
}

/// `cosmea runner status`, and with `with_version` `cosmea status` (its text begins with
/// [`version_line`]; the JSON is the same): what the runner for `server` says, on stdout.
/// `lang`: of the text's explanations; the labels, the runner's own words and the JSON are
/// English.
pub async fn show_status(
    dir: &Path,
    server: &str,
    json: bool,
    with_version: bool,
    lang: Lang,
) -> Result<(), String> {
    let v = ask(dir, server, "status").await?;
    if with_version && !json {
        println!("{}", version_line(lang, v.as_ref()));
    }
    match v {
        None if json => println!("{}", json!({ "running": false, "server": server })),
        None => println!("{}", msg::status_no_runner(lang, server)),
        Some(v) if json => println!("{}", status_json(v)),
        Some(v) => print_status(lang, &v),
    }
    Ok(())
}

/// The sign-in kind in `accepts` of a running runner's answer, as the status shows it.
fn plan_kind_shown(lang: Lang, accepts: &Value) -> String {
    use crate::login::clean;
    match accepts["planKind"].as_str() {
        Some(k) => clean(k),
        None => msg::status_kind_not_read(lang),
    }
}

/// The most tasks under `not taking:`.
const NOT_TAKING_LINES: usize = 20;

/// The `not taking:` lines of the status answer `v`: the first [`NOT_TAKING_LINES`] skipped
/// open tasks with their reasons, then how many more there are. None when the runner skips
/// nothing, or is an older one that does not say. Pure.
fn not_taking_lines(lang: Lang, v: &Value) -> Vec<String> {
    let skipped = v["notTaking"].as_array().map_or(&[][..], Vec::as_slice);
    let count = v["notTakingCount"].as_u64().unwrap_or(0) as usize;
    let mut said: Vec<String> = skipped
        .iter()
        .take(NOT_TAKING_LINES)
        .map(|t| {
            let task = crate::login::clean(t["task"].as_str().unwrap_or("?"));
            format!("{task}: {}", not_taking_reason(lang, t))
        })
        .collect();
    let more = count.max(skipped.len()) - said.len();
    if !said.is_empty() && more > 0 {
        said.push(msg::status_and_more(lang, more));
    }
    said.iter()
        .enumerate()
        .map(|(i, l)| match i {
            0 => format!("not taking: {l}"),
            _ => format!("            {l}"),
        })
        .collect()
}

/// Why the task of an entry `t` of `notTaking` is not taken. Its value comes from the board: one
/// with anything but plain ASCII characters in it is quoted and escaped.
fn not_taking_reason(lang: Lang, t: &Value) -> String {
    use super::matching::{shown, SkipCode as C};
    let plain = |s: &str| {
        let ok = !s.is_empty() && s.len() <= 80 && s.bytes().all(|b| b.is_ascii_graphic());
        if ok {
            s.to_string()
        } else {
            shown(&crate::login::clean(s))
        }
    };
    let code = t["reason"].as_str().unwrap_or("?");
    let Some(code) = C::from_name(code) else {
        return msg::skip_unknown(lang, plain(code));
    };
    let value = || t["value"].as_str().map_or_else(|| "?".into(), plain);
    match code {
        C::NotOpen => msg::skip_not_open(lang, value()),
        C::WaitingOn => {
            let on: Vec<String> = t["waitingOn"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_i64)
                .map(|n| format!("#{n}"))
                .collect();
            if on.is_empty() {
                msg::skip_waiting(lang)
            } else {
                msg::skip_waiting_on(lang, on.join(", "))
            }
        }
        C::NotOwnTask => msg::skip_not_own_task(lang),
        C::TypeNotServed => msg::skip_type_not_served(lang, value()),
        C::ProductNotServed => msg::skip_product_not_served(lang, value()),
        C::ProductLimited => msg::skip_product_limited(lang, value()),
        C::NoProductAvailable => msg::skip_no_product_available(lang),
        C::NoRepositoryNamed => msg::skip_no_repository_named(lang),
        C::RepositoryNotHere => msg::skip_repository_not_here(lang, value()),
        C::RemoteRefused => msg::skip_remote_refused(lang),
        C::RemoteNotAllowed => msg::skip_remote_not_allowed(lang, value()),
        C::ForkNotAllowed => msg::skip_fork_not_allowed(lang, value()),
        C::RemoteIsFork => msg::skip_remote_is_fork(lang, value()),
        C::RemoteNotFork => msg::skip_remote_not_fork(lang, value()),
        C::ProductNotForRemote => msg::skip_product_not_for_remote(lang, value()),
        C::BadBaseRef => msg::skip_bad_base_ref(lang),
        C::GitTooOld => msg::skip_git_too_old(lang, value()),
        C::WorkspaceNotServed => msg::skip_workspace_not_served(lang, value()),
        C::NoneTurnedOff => msg::skip_none_turned_off(lang),
        C::NoneWithRepository => msg::skip_none_with_repository(lang),
        C::ForeignRefused => msg::skip_foreign_refused(lang),
        C::ForeignScope => msg::skip_foreign_scope(lang, value()),
        C::ForeignOtherCompany => msg::skip_foreign_other_company(lang),
        C::ForeignCompanyNotSaid => msg::skip_foreign_company_not_said(lang),
        C::ForeignSecrets => msg::skip_foreign_secrets(lang),
        C::ForeignReadNotAccepted => msg::skip_foreign_read_not_accepted(lang),
        C::ForeignReadWorkspace => msg::skip_foreign_read_workspace(lang, value()),
        C::ForeignCodeNotBuilt => msg::skip_foreign_code_not_built(lang),
        C::ForeignCodeNotAccepted => msg::skip_foreign_code_not_accepted(lang),
        C::ForeignCodeWorkspace => msg::skip_foreign_code_workspace(lang, value()),
        C::ForeignBaseNotReady => msg::skip_foreign_base_not_ready(lang),
        C::ForeignNoReview => msg::skip_foreign_no_review(lang),
        C::ForeignClassUnknown => msg::skip_foreign_class_unknown(lang, value()),
    }
}

/// The text of `cosmea runner status` for a running runner's answer `v`.
fn print_status(lang: Lang, v: &Value) {
    use crate::login::clean;
    let c = |k: &str| {
        clean(&match &v[k] {
            Value::String(s) => s.clone(),
            Value::Null => "-".into(),
            other => other.to_string(),
        })
    };
    println!("server:     {}", c("server"));
    println!(
        "runner:     {}",
        msg::status_runner(lang, c("runner"), c("pid"), c("account"))
    );
    println!("since:      {}", c("startedAt"));
    if let Some(l) = too_old_line(lang, v) {
        println!("{l}");
    }
    println!("following:  {} (cursor {})", c("mode"), c("cursor"));
    println!("teams:      {}", c("teams"));
    println!("would take: {}", c("wouldTake"));
    for l in not_taking_lines(lang, v) {
        println!("{l}");
    }
    // Other accounts' tasks, the plan kind and why not.
    let acc = &v["accepts"];
    let takes = acc["takes"]
        .as_str()
        .map_or_else(|| msg::status_not_read(lang), clean);
    println!(
        "accepts:    {}",
        msg::status_accepts(lang, takes, plan_kind_shown(lang, acc))
    );
    for n in acc["notTaken"].as_array().into_iter().flatten() {
        println!("            not taken: {}", clean(n.as_str().unwrap_or("")));
    }
    println!(
        "last change seen: {}; presence reported: {}",
        c("lastChangeAt"),
        c("presenceAt")
    );
    match v["pool"].as_object() {
        None => println!("workers:    {}", msg::status_workers_off(lang)),
        Some(p) => {
            let n = |k: &str| p.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
            println!(
                "pool:       {}",
                msg::status_pool(
                    lang,
                    n("busy"),
                    n("idle"),
                    n("min"),
                    n("max"),
                    n("suggestedMax")
                )
            );
            for l in p
                .get("limited")
                .and_then(|x| x.as_array())
                .into_iter()
                .flatten()
            {
                println!(
                    "            {}",
                    msg::status_limited(
                        lang,
                        clean(l["product"].as_str().unwrap_or("?")),
                        clean(l["until"].as_str().unwrap_or("?"))
                    )
                );
            }
        }
    }
    let workers = v["workers"].as_array().cloned().unwrap_or_default();
    for w in workers.iter().filter_map(|w| w.as_object()) {
        print_worker(lang, w);
    }
    if workers.is_empty() && v["pool"].is_object() {
        println!("worker:     {}", msg::status_no_worker(lang));
    }
    if let Some(t) = v.get("totals").filter(|t| t.is_object()) {
        println!("since start: {}", totals_line(lang, t));
    }
    // The hand-back at start and the cleanup of finished work.
    let list = |k: &str| -> String {
        let v: Vec<String> = v[k]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str()).map(clean).collect())
            .unwrap_or_default();
        if v.is_empty() {
            "-".into()
        } else {
            v.join(", ")
        }
    };
    println!(
        "handed back at start: {}; dropped at start: {}",
        list("handedBack"),
        list("droppedAtStart")
    );
    let c = &v["cleanup"];
    let n = |k: &str| c[k].as_u64().unwrap_or(0);
    println!(
        "cleanup:    {}",
        msg::status_cleanup(
            lang,
            n("worktreesRemoved"),
            n("branchesDeleted"),
            n("branchesKept"),
            n("tamperedRemoved")
        )
    );
    for k in c["keptBranches"].as_array().cloned().unwrap_or_default() {
        println!(
            "kept:       {}",
            msg::status_kept(
                lang,
                clean(k["branch"].as_str().unwrap_or("?")),
                clean(k["task"].as_str().unwrap_or("?")),
                k["ageSecs"].as_u64().unwrap_or(0) / 3600
            )
        );
    }
    for t in c["tampered"].as_array().cloned().unwrap_or_default() {
        println!(
            "tampered:   {}",
            msg::status_tampered(
                lang,
                clean(t["task"].as_str().unwrap_or("?")),
                t["ageSecs"].as_u64().unwrap_or(0) / 3600
            )
        );
    }
    // Held results, the last review, capped landings.
    for l in relay_lines(lang, v) {
        println!("{l}");
    }
}

/// One worker's lines of [`print_status`].
fn print_worker(lang: Lang, w: &serde_json::Map<String, Value>) {
    use crate::login::clean;
    let f = |k: &str| clean(w.get(k).and_then(|x| x.as_str()).unwrap_or("-"));
    let id = w.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
    let slot_totals = w.get("totals").filter(|t| {
        t["tasksDone"].as_u64().unwrap_or(0)
            + t["tasksReleased"].as_u64().unwrap_or(0)
            + t["tasksOther"].as_u64().unwrap_or(0)
            > 0
    });
    if f("state") == "idle" {
        println!(
            "worker {id}:   {}",
            msg::status_worker_idle(lang, f("product"), f("since"))
        );
        if let Some(t) = slot_totals {
            println!("            so far: {}", totals_line(lang, t));
        }
        return;
    }
    println!(
        "worker {id}:   {}",
        msg::status_worker_busy(lang, f("product"), f("state"), f("task"), f("since"))
    );
    // A `none` workspace has no branch and no shell.
    if w.get("workspace").and_then(|x| x.as_str()) == Some("none") {
        println!(
            "            workspace none: {}",
            msg::status_no_workspace(lang, f("worktree"))
        );
    } else if w.get("workspace").and_then(|x| x.as_str()) == Some("bundle") {
        // Another account's code task.
        println!("            workspace: {}", msg::status_bundle(lang));
        println!(
            "            {}",
            msg::status_branch_removed(lang, f("branch"), f("worktree"))
        );
    } else {
        println!(
            "            {}",
            msg::status_branch(lang, f("branch"), f("worktree"))
        );
    }
    let permissions = match w.get("profile").and_then(|p| p.as_object()) {
        None => msg::status_permissions_unset(lang),
        Some(p) => {
            let n = |k: &str| p.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
            let shell = if p.get("shell").and_then(|x| x.as_bool()) == Some(true) {
                msg::status_shell_on(lang)
            } else {
                msg::status_shell_off(lang)
            };
            msg::status_permissions(lang, shell, n("commands"), n("domains"))
        }
    };
    println!("            permissions: {permissions}");
    let n = |k: &str| w.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
    println!(
        "            refused so far: {}",
        msg::status_refused_calls(lang, n("refused"), n("allowed"))
    );
    if let Some(u) = w.get("usage").filter(|u| u.is_object()) {
        println!("            used so far: {}", usage_line(lang, u));
    }
    // Checkpoints and continuation.
    if let Some(n) = w.get("continuedFrom").and_then(|x| x.as_i64()) {
        println!("            {}", msg::status_continued(lang, n));
    }
    if let Some(cp) = w.get("checkpoints").filter(|c| c.is_object()) {
        let place = if cp["lastPushed"].as_bool() == Some(true) {
            msg::status_pushed(lang)
        } else {
            msg::status_only_here(lang)
        };
        println!(
            "            checkpoints: {}",
            msg::status_checkpoints(
                lang,
                cp["count"].as_u64().unwrap_or(0),
                clean(cp["lastAt"].as_str().unwrap_or("?")),
                place
            )
        );
    }
    // A worker waiting for an approval.
    if let Some(a) = w.get("approval").filter(|a| a.is_object()) {
        println!(
            "            {}",
            msg::status_waiting_approval(
                lang,
                a["id"].as_i64().unwrap_or(0),
                clean(a["risk"].as_str().unwrap_or("?")),
                clean(a["rule"].as_str().unwrap_or("?")),
                clean(a["waitingSince"].as_str().unwrap_or("?")),
                a["waitSecs"].as_u64().unwrap_or(0)
            )
        );
    }
    // A worker waiting for an answer.
    if let Some(q) = w.get("question").filter(|q| q.is_object()) {
        println!(
            "            {}",
            msg::status_waiting_answer(
                lang,
                q["id"].as_i64().unwrap_or(0),
                clean(q["waitingSince"].as_str().unwrap_or("?")),
                q["waitSecs"].as_u64().unwrap_or(0)
            )
        );
    }
}

/// The tokens by kind of a `tokens` object.
fn tokens_text(lang: Lang, k: &Value) -> String {
    let n = |key: &str| k[key].as_u64().unwrap_or(0);
    msg::status_tokens(
        lang,
        n("total"),
        n("input"),
        n("output"),
        n("cacheRead"),
        n("cacheWrite"),
    )
}

/// Tokens by kind, cost and tasks of a `totals` object.
fn totals_line(lang: Lang, t: &Value) -> String {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let cost = format!("${:.4}", t["costUsd"].as_f64().unwrap_or(0.0));
    let cost = match n(&t["costUnknownTasks"]) {
        0 => cost,
        u => msg::status_cost_and_unknown(lang, cost, u),
    };
    msg::status_totals(
        lang,
        tokens_text(lang, &t["tokens"]),
        cost,
        n(&t["tasksDone"]),
        n(&t["tasksReleased"]),
        n(&t["tasksOther"]),
    )
}

/// A task's usage so far.
fn usage_line(lang: Lang, u: &Value) -> String {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let models: Vec<String> = u["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["model"].as_str().map(crate::login::clean))
        .collect();
    let limit = match (u["maxTokens"].as_u64(), u["maxCostUsd"].as_f64()) {
        (None, None) => msg::status_no_limit(lang),
        (t, c) => {
            let mut v = Vec::new();
            if let Some(t) = t {
                v.push(msg::status_token_limit(lang, t));
            }
            if let Some(c) = c {
                v.push(msg::status_cost_limit(lang, format!("${c:.4}")));
            }
            v.join(", ")
        }
    };
    msg::status_usage(
        lang,
        tokens_text(lang, &u["tokens"]),
        match u["costUsd"].as_f64() {
            Some(c) => format!("${c:.4}"),
            None => msg::status_cost_unknown(lang),
        },
        n(&u["requests"]),
        n(&u["durationSecs"]),
        if models.is_empty() {
            "-".into()
        } else {
            models.join(", ")
        },
        limit,
    )
}

#[cfg(test)]
mod version_line_tests {
    use super::*;
    use crate::api::VERSION;

    #[test]
    fn the_version_line_says_what_the_running_runner_was_told() {
        assert_eq!(
            version_line(Lang::En, None),
            format!("version:    {VERSION}")
        );
        let of = |c: Value| version_line(Lang::En, Some(&json!({ "clientVersion": c })));
        assert_eq!(
            of(json!({ "state": "ok", "version": VERSION })),
            format!("version:    {VERSION} (accepted)")
        );
        assert_eq!(
            of(json!({ "state": "too_old", "version": VERSION, "minimum": "9.1" })),
            format!(
                "version:    {VERSION} (refused: this server needs cosmea 9.1 or newer (this is cosmea {VERSION}): update cosmea, then run the command again)"
            )
        );
        // The runner started before cosmea was updated: the answer is about its version.
        assert_eq!(
            of(json!({ "state": "ok", "version": "0.0.1" })),
            format!("version:    {VERSION} (the running runner is still cosmea 0.0.1, accepted)")
        );
        assert!(of(json!(null)).ends_with("(the running runner does not say if it is accepted)"));
    }
}

/// The bundle relay's lines of `cosmea runner status` from the status answer
/// `v`: results held for a person, the last review's verdict and tokens (the issuer's own
/// model; shown here, never charged to the task's budget), and every task whose landing or
/// landing record this process gave up on. No lines while the relay has done nothing. Text
/// cleaned of control characters. Pure.
pub fn relay_lines(lang: Lang, v: &serde_json::Value) -> Vec<String> {
    use crate::runner::relay::{LANDING_FAILED_HERE, RECORD_FAILED_HERE};
    let s = |x: &serde_json::Value| crate::login::clean(x.as_str().unwrap_or("?"));
    if let Some(off) = v["relayOff"].as_str() {
        return vec![format!("relay:      {}", crate::login::clean(off))];
    }
    let held = v["relayHeld"].as_u64().unwrap_or(0);
    let steps = v["relay"].as_array().cloned().unwrap_or_default();
    if held == 0 && steps.is_empty() {
        return Vec::new();
    }
    let held = match held {
        1 => msg::relay_held_one(lang, held),
        n => msg::relay_held(lang, n),
    };
    let mut out = vec![format!("relay:      {held}")];
    if let Some(r) = steps.iter().rev().find(|e| e["step"] == "review") {
        let tokens = match r["tokens"].as_i64() {
            Some(n) => msg::relay_tokens(lang, n),
            None => msg::relay_tokens_unknown(lang),
        };
        out.push(format!(
            "review:     {}",
            msg::relay_review(lang, s(&r["task"]), s(&r["result"]), s(&r["at"]), tokens)
        ));
    }
    for e in &steps {
        let (label, what) = match (e["step"].as_str(), e["result"].as_str()) {
            (Some("record"), Some(RECORD_FAILED_HERE)) => ("record:     ", RECORD_FAILED_HERE),
            (Some("landing"), Some(LANDING_FAILED_HERE)) => ("landing:    ", LANDING_FAILED_HERE),
            _ => continue,
        };
        out.push(format!(
            "{label}{}",
            msg::relay_gave_up(lang, s(&e["task"]), what, s(&e["at"]))
        ));
    }
    out
}

#[cfg(test)]
mod relay_lines_tests {
    use super::*;
    use crate::runner::{RelayStatus, Status};

    fn step(task: &str, step: &str, result: &str, tokens: Option<i64>) -> RelayStatus {
        RelayStatus {
            task: task.into(),
            step: step.into(),
            result: result.into(),
            at: "2026-12-07T10:00:00.000Z".into(),
            tokens,
        }
    }

    #[test]
    fn the_status_shows_held_results_the_last_review_and_a_capped_record() {
        let st = Status {
            relay_held: 2,
            relay: vec![
                step("core#7", "review", "pass", Some(900)),
                step("core#7", "landing", "landed", None),
                step("core#8", "review", "doubt\u{1b}[2J", Some(1234)),
                step("core#8", "landing", "held", None),
                step(
                    "core#9",
                    "record",
                    crate::runner::relay::RECORD_FAILED_HERE,
                    None,
                ),
                step(
                    "core#4",
                    "landing",
                    crate::runner::relay::LANDING_FAILED_HERE,
                    None,
                ),
            ],
            ..Status::default()
        };
        let lines = relay_lines(Lang::En, &serde_json::to_value(&st).unwrap());
        assert_eq!(
            lines,
            [
                "relay:      2 results held for a person of this account (confirm or reject on the task page)",
                "review:     last core#8 doubt[2J at 2026-12-07T10:00:00.000Z (1234 tokens; the issuer's own use, not charged to the task budget)",
                "record:     core#9 landing record not accepted at 2026-12-07T10:00:00.000Z (gave up for this run; a restart tries again)",
                "landing:    core#4 landing failed on this computer at 2026-12-07T10:00:00.000Z (gave up for this run; a restart tries again)",
            ]
        );
    }

    #[test]
    fn the_status_has_no_relay_lines_before_the_relay_did_anything() {
        assert!(
            relay_lines(Lang::En, &serde_json::to_value(Status::default()).unwrap()).is_empty()
        );
        let st = Status {
            relay_held: 1,
            ..Status::default()
        };
        assert_eq!(
            relay_lines(Lang::En, &serde_json::to_value(&st).unwrap()),
            ["relay:      1 result held for a person of this account (confirm or reject on the task page)"]
        );
        let st = Status {
            relay: vec![step("core#2", "review", "fail", None)],
            ..Status::default()
        };
        assert_eq!(
            relay_lines(Lang::En, &serde_json::to_value(&st).unwrap())[1],
            "review:     last core#2 fail at 2026-12-07T10:00:00.000Z (tokens not reported; the issuer's own use, not charged to the task budget)"
        );
    }

    #[test]
    fn a_relay_stopped_by_its_state_file_shows_why() {
        let st = Status {
            relay_off: Some("bundle relay off: its state file /w/relay/state.json is unreadable: it does not parse".into()),
            ..Status::default()
        };
        assert_eq!(
            relay_lines(Lang::En, &serde_json::to_value(&st).unwrap()),
            ["relay:      bundle relay off: its state file /w/relay/state.json is unreadable: it does not parse"]
        );
    }
}

#[cfg(test)]
mod not_taking_tests {
    use super::*;
    use crate::runner::matching::{one_of_each, Decision, Skip};
    use crate::runner::{not_taking, Status, MAX_NOT_TAKING};

    /// The status answer of a runner with these decisions, as `status` reads it.
    fn answer(decisions: Vec<(&str, i64, Skip)>) -> Value {
        let decisions = decisions
            .into_iter()
            .map(|(t, n, why)| ((t.to_string(), n), Decision::Err(why)))
            .collect();
        let (not_taking, not_taking_count) = not_taking(&decisions);
        let st = Status {
            not_taking,
            not_taking_count,
            ..Status::default()
        };
        let text = serde_json::to_string(&st).unwrap();
        assert!(text.len() < 512 * 1024, "{}", text.len());
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn the_skipped_tasks_are_in_order_and_at_most_twenty_are_shown() {
        let n = |n: i64| ("core", n, Skip::NoProductAvailable);
        let v = answer(vec![n(10), ("app", 30, Skip::NotOwnTask), n(9)]);
        let lines = not_taking_lines(Lang::En, &v);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].starts_with("not taking: app#30: own-tasks-only: "));
        assert_eq!(
            lines[1..],
            [
                "            core#9: no product is available here",
                "            core#10: no product is available here"
            ]
        );
        assert_eq!(
            v["notTaking"][1],
            json!({ "task": "core#9", "reason": "no_product_available" })
        );
        let of = |count: i64| not_taking_lines(Lang::En, &answer((1..=count).map(n).collect()));
        assert_eq!(of(20).len(), 20);
        assert!(of(20)[19].contains("core#20: "));
        assert_eq!(of(21).len(), 21);
        assert_eq!(of(21)[20], "            and 1 more");
        // More than the answer lists: still counted.
        let v = answer((1..=700).map(n).collect());
        assert_eq!(v["notTaking"].as_array().unwrap().len(), MAX_NOT_TAKING);
        assert_eq!(v["notTakingCount"], 700);
        assert_eq!(
            not_taking_lines(Lang::En, &v)[20],
            "            and 680 more"
        );
    }

    #[test]
    fn nothing_is_shown_without_skipped_tasks_or_from_an_older_runner() {
        for v in [
            answer(vec![]),
            json!({ "wouldTake": [] }),
            json!({ "notTaking": null }),
        ] {
            assert!(not_taking_lines(Lang::En, &v).is_empty(), "{v}");
        }
    }

    #[test]
    fn every_reason_is_said_in_every_language() {
        for (skip, log) in one_of_each() {
            let v = answer(vec![("core", 1, skip.clone())]);
            let say = |l: Lang| not_taking_reason(l, &v["notTaking"][0]);
            let (en, ko, ja) = (say(Lang::En), say(Lang::Ko), say(Lang::Ja));
            assert!(en != ko && en != ja && ko != ja, "{en} / {ko} / {ja}");
            for t in [&en, &ko, &ja] {
                // A `?` stands for a value that is missing.
                assert!(!t.contains('?'), "{skip:?}: {t}");
                if let Some(value) = skip.value() {
                    assert!(t.contains(&value), "{skip:?}: {t}");
                }
            }
            // The log's words, but for those that are prose of the runner and the quotes.
            if !matches!(
                skip,
                Skip::RemoteRefused(_) | Skip::BadBaseRef(_) | Skip::ForeignRefused(_)
            ) {
                assert_eq!(en.replace('"', ""), log.replace('"', ""));
            }
        }
    }

    #[test]
    fn a_value_from_the_board_cannot_change_the_report() {
        // As another program on the socket could send it: not cleaned by the runner.
        let hostile = format!("x\u{1b}[2J\n served \u{202e}{}", "y".repeat(5000));
        let t = json!({ "task": "core#1\n", "reason": "type_not_served", "value": hostile });
        let lines = not_taking_lines(Lang::En, &json!({ "notTaking": [t] }));
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].chars().any(char::is_control));
        assert!(lines[0].starts_with("not taking: core#1: type \"x[2J served yyy"));
        assert!(lines[0].chars().count() < 150, "{}", lines[0]);
        // A reason of a newer runner, a value and the numbers that are not there.
        let say = |t: Value| not_taking_reason(Lang::En, &t);
        assert!(say(json!({ "reason": "on_strike" })).starts_with("on_strike (this cosmea"));
        assert!(say(json!({})).starts_with("? (this cosmea"));
        assert_eq!(
            say(json!({ "reason": "type_not_served" })),
            "type ? is not served here"
        );
        assert_eq!(
            say(json!({ "reason": "waiting_on" })),
            "it waits on other tasks"
        );
    }
}

#[cfg(test)]
mod status_json_tests {
    use super::*;
    use crate::runner::{LimitedStatus, PoolStatus, Status, WorkerStatus};

    #[test]
    fn the_json_status_has_stable_camel_case_keys_and_clean_text() {
        let st = Status {
            pid: 7,
            server: "https://board.example.com".into(),
            runner: "desk\u{1b}[2J".into(),
            pool: Some(PoolStatus {
                min: 0,
                max: 2,
                idle: 1,
                busy: 1,
                suggested_max: 4,
                suggestion: "why".into(),
                limited: vec![LimitedStatus {
                    product: "claude".into(),
                    until: "2026-11-25T10:00:00.000Z".into(),
                    until_unix: 1,
                }],
            }),
            workers: vec![
                WorkerStatus::idle(1, "claude"),
                WorkerStatus {
                    id: 2,
                    state: "working".into(),
                    task: Some("core#3".into()),
                    usage: Some(crate::runner::usage::TaskUsage::default()),
                    ..WorkerStatus::default()
                },
            ],
            ..Status::default()
        };
        let v: serde_json::Value =
            serde_json::from_str(&status_json(serde_json::to_value(&st).unwrap())).unwrap();
        let keys = |v: &serde_json::Value| {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        assert_eq!(
            keys(&v),
            [
                "accepts",
                "account",
                "cleanup",
                "clientVersion",
                "cursor",
                "droppedAtStart",
                "handedBack",
                "lastChangeAt",
                "leaseFilesOtherTeams",
                "mirrorsRemoved",
                "mode",
                "notTaking",
                "notTakingCount",
                "pid",
                "pool",
                "presenceAt",
                "relay",
                "relayHeld",
                "remotes",
                "runner",
                "running",
                "server",
                "startedAt",
                "teams",
                "totals",
                "workers",
                "wouldTake"
            ]
        );
        // `clientVersion` is a key only; no line for it while it is `ok`.
        assert_eq!(
            v["clientVersion"],
            json!({ "state": "ok", "version": crate::api::VERSION, "minimum": null, "since": null })
        );
        assert_eq!(too_old_line(Lang::En, &v), None);
        // The version said is the runner's own; a minimum that is no version is not shown.
        let old = |minimum: &str| {
            too_old_line(
                Lang::En,
                &json!({ "clientVersion": { "state": "too_old", "version": "0.0.9",
                "minimum": minimum, "since": "2026-11-25T10:00:00.000Z" } }),
            )
            .unwrap()
        };
        assert_eq!(
            old("9.1.0"),
            "refused:    since 2026-11-25T10:00:00.000Z: this server needs cosmea 9.1.0 or newer (this is cosmea 0.0.9): update cosmea, then run the command again; no work is taken"
        );
        assert!(!old("https://evil.invalid/x").contains("evil"));
        // The hand-back and cleanup keys: `handedBack`, `droppedAtStart`, `cleanup`.
        assert_eq!(
            keys(&v["cleanup"]),
            [
                "branchesDeleted",
                "branchesKept",
                "keptBranches",
                "tampered",
                "tamperedRemoved",
                "worktreesRemoved"
            ]
        );
        // The usage keys: `totals` here and on every worker, `usage` on a worker.
        assert_eq!(
            keys(&v["totals"]),
            [
                "costUnknownTasks",
                "costUsd",
                "tasksDone",
                "tasksOther",
                "tasksReleased",
                "tokens"
            ]
        );
        assert_eq!(
            keys(&v["totals"]["tokens"]),
            ["cacheRead", "cacheWrite", "input", "output", "total"]
        );
        assert_eq!(
            keys(&v["workers"][1]["usage"]),
            [
                "costUsd",
                "durationSecs",
                "maxCostUsd",
                "maxTokens",
                "models",
                "requests",
                "tokens"
            ]
        );
        assert!(v["workers"][0]["usage"].is_null());
        assert!(
            v["workers"][1]["usage"]["costUsd"].is_null(),
            "unknown cost is null"
        );
        assert_eq!(v["workers"][0]["totals"]["tasksDone"], 0);
        assert_eq!(
            keys(&v["pool"]),
            [
                "busy",
                "idle",
                "limited",
                "max",
                "min",
                "suggestedMax",
                "suggestion"
            ]
        );
        assert_eq!(
            keys(&v["pool"]["limited"][0]),
            ["product", "until", "untilUnix"]
        );
        assert_eq!(
            keys(&v["workers"][1]),
            [
                "allowed",
                "approval",
                "branch",
                "checkpoints",
                "continuedFrom",
                "id",
                "product",
                "profile",
                "question",
                "refused",
                "since",
                "state",
                "task",
                "totals",
                "usage",
                "worktree"
            ]
        );
        assert_eq!(v["running"], true);
        assert_eq!(v["workers"][0]["state"], "idle");
        assert!(v["workers"][0]["task"].is_null());
        assert_eq!(v["workers"][1]["task"], "core#3");
        // Control characters are gone from text.
        assert!(!v["runner"].as_str().unwrap().contains('\u{1b}'));
        assert!(!v.to_string().contains('\n'));
    }
}
