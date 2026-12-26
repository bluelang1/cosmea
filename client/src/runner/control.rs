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

/// FNV-1a, 64 bits (stable across versions, unlike the std hasher).
fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// `<key>`: 16 hex digits (also in the names of the service's unit and log, stage M5e).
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
        assert_eq!(
            plan_kind_shown(&json!({ "planKind": "api_key" })),
            "api_key"
        );
        for accepts in [json!({ "planKind": null, "takes": "none" }), Value::Null] {
            assert_eq!(plan_kind_shown(&accepts), PLAN_KIND_NOT_READ);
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

/// Stage M5b: the line of `cosmea runner status` while the server refuses the running runner
/// as too old (None: it does not). The version is the runner's, not this program's: they
/// differ when cosmea was updated and the runner not restarted yet. Pure.
pub fn too_old_line(v: &serde_json::Value) -> Option<String> {
    let c = &v["clientVersion"];
    let s = |k: &str| crate::login::clean(c[k].as_str().unwrap_or("?"));
    (c["state"] == "too_old").then(|| {
        format!(
            "refused:    since {}: {}; no work is taken",
            s("since"),
            crate::api::too_old_text(&s("version"), c["minimum"].as_str())
        )
    })
}

/// Stage M5d: the first line of `cosmea status`: this program's version and, while a runner
/// runs (`v` is its status answer), whether the server accepts the runner's version. Pure.
pub fn version_line(v: Option<&Value>) -> String {
    let ours = crate::api::VERSION;
    let line = format!("version:    {ours}");
    let Some(v) = v else {
        return line;
    };
    let c = &v["clientVersion"];
    let theirs = crate::login::clean(c["version"].as_str().unwrap_or("?"));
    let said = match c["state"].as_str() {
        Some("ok") => "accepted".to_string(),
        Some("too_old") => format!(
            "refused: {}",
            crate::api::too_old_text(&theirs, c["minimum"].as_str())
        ),
        _ => return format!("{line} (the running runner does not say if it is accepted)"),
    };
    if theirs == ours {
        format!("{line} ({said})")
    } else {
        format!("{line} (the running runner is still cosmea {theirs}, {said})")
    }
}

/// `cosmea runner status`, and with `with_version` `cosmea status` (its text begins with
/// [`version_line`]; the JSON is the same): what the runner for `server` says, on stdout.
pub async fn show_status(
    dir: &Path,
    server: &str,
    json: bool,
    with_version: bool,
) -> Result<(), String> {
    let v = ask(dir, server, "status").await?;
    if with_version && !json {
        println!("{}", version_line(v.as_ref()));
    }
    match v {
        None if json => println!("{}", json!({ "running": false, "server": server })),
        None => println!("no runner is running for {server} on this computer"),
        Some(v) if json => println!("{}", status_json(v)),
        Some(v) => print_status(&v),
    }
    Ok(())
}

/// Said for the sign-in kind when the runner has not read it: it reads it only to take other
/// accounts' tasks (`[accept]` asks for some and workers are on), and only after it starts.
pub const PLAN_KIND_NOT_READ: &str = "not read by this runner (it reads it only to take other accounts' tasks; `cosmea doctor` shows the sign-in)";

/// The sign-in kind in `accepts` of a running runner's answer, as the status shows it.
fn plan_kind_shown(accepts: &Value) -> String {
    use crate::login::clean;
    match accepts["planKind"].as_str() {
        Some(k) => clean(k),
        None => PLAN_KIND_NOT_READ.into(),
    }
}

/// The text of `cosmea runner status` for a running runner's answer `v`.
fn print_status(v: &Value) {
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
        "runner:     {} (pid {}, account {})",
        c("runner"),
        c("pid"),
        c("account")
    );
    println!("since:      {}", c("startedAt"));
    if let Some(l) = too_old_line(v) {
        println!("{l}");
    }
    println!("following:  {} (cursor {})", c("mode"), c("cursor"));
    println!("teams:      {}", c("teams"));
    println!("would take: {}", c("wouldTake"));
    // Stage M4j C-W1: other accounts' tasks, the plan kind and why not.
    let acc = &v["accepts"];
    let w = |k: &str| clean(acc[k].as_str().unwrap_or("not read"));
    println!(
        "accepts:    {} (model sign-in kind: {})",
        w("takes"),
        plan_kind_shown(acc)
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
        None => println!("workers:    off"),
        Some(p) => {
            let n = |k: &str| p.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
            println!(
                "pool:       {} busy, {} idle (pool_min {}, pool_max {}; suggested pool_max {})",
                n("busy"),
                n("idle"),
                n("min"),
                n("max"),
                n("suggestedMax")
            );
            for l in p
                .get("limited")
                .and_then(|x| x.as_array())
                .into_iter()
                .flatten()
            {
                println!(
                    "            {} is at its usage limit until {}",
                    clean(l["product"].as_str().unwrap_or("?")),
                    clean(l["until"].as_str().unwrap_or("?"))
                );
            }
        }
    }
    let workers = v["workers"].as_array().cloned().unwrap_or_default();
    for w in workers.iter().filter_map(|w| w.as_object()) {
        print_worker(w);
    }
    if workers.is_empty() && v["pool"].is_object() {
        println!("worker:     none open (no task waiting)");
    }
    if let Some(t) = v.get("totals").filter(|t| t.is_object()) {
        println!("since start: {}", totals_line(t));
    }
    // Stage M3h: the hand-back at start and the cleanup of finished work.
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
        "cleanup:    {} worktree(s) removed, {} branch(es) deleted, {} kept (not merged or pushed), {} tampered removed",
        n("worktreesRemoved"),
        n("branchesDeleted"),
        n("branchesKept"),
        n("tamperedRemoved")
    );
    for k in c["keptBranches"].as_array().cloned().unwrap_or_default() {
        println!(
            "kept:       branch {} of {} ({} h since its task ended; the only copy of its work: delete it with git when no longer wanted)",
            clean(k["branch"].as_str().unwrap_or("?")),
            clean(k["task"].as_str().unwrap_or("?")),
            k["ageSecs"].as_u64().unwrap_or(0) / 3600
        );
    }
    for t in c["tampered"].as_array().cloned().unwrap_or_default() {
        println!(
            "tampered:   {} kept for inspection ({} h old; do not open it with git)",
            clean(t["task"].as_str().unwrap_or("?")),
            t["ageSecs"].as_u64().unwrap_or(0) / 3600
        );
    }
    // Stage M4l C-R4: held results, the last review, capped landings.
    for l in relay_lines(v) {
        println!("{l}");
    }
}

/// One worker's lines of [`print_status`].
fn print_worker(w: &serde_json::Map<String, Value>) {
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
        println!("worker {id}:   {} idle since {}", f("product"), f("since"));
        if let Some(t) = slot_totals {
            println!("            so far: {}", totals_line(t));
        }
        return;
    }
    println!(
        "worker {id}:   {} {} on {} since {}",
        f("product"),
        f("state"),
        f("task"),
        f("since")
    );
    // Stage M3k: a `none` workspace has no branch and no shell.
    if w.get("workspace").and_then(|x| x.as_str()) == Some("none") {
        println!(
            "            workspace none: empty private directory {} (no repository, no shell)",
            f("worktree")
        );
    } else if w.get("workspace").and_then(|x| x.as_str()) == Some("bundle") {
        // Stage M4k C-W4: another account's code task.
        println!("            workspace: bundle (write-only)");
        println!(
            "            branch {}, worktree {} (removed when the run ends)",
            f("branch"),
            f("worktree")
        );
    } else {
        println!(
            "            branch {}, worktree {}",
            f("branch"),
            f("worktree")
        );
    }
    match w.get("profile").and_then(|p| p.as_object()) {
        None => println!("            permissions: not set yet"),
        Some(p) => {
            let n = |k: &str| p.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
            println!(
                "            permissions: shell {}, {} allowed command(s), {} network domain(s)",
                if p.get("shell").and_then(|x| x.as_bool()) == Some(true) {
                    "on (sandboxed)"
                } else {
                    "off"
                },
                n("commands"),
                n("domains")
            );
        }
    }
    let n = |k: &str| w.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
    println!(
        "            refused so far: {} (let through by the hook: {})",
        n("refused"),
        n("allowed")
    );
    if let Some(u) = w.get("usage").filter(|u| u.is_object()) {
        println!("            used so far: {}", usage_line(u));
    }
    // Stage M3j: checkpoints and continuation.
    if let Some(n) = w.get("continuedFrom").and_then(|x| x.as_i64()) {
        println!("            continued from attempt {n}'s checkpoint");
    }
    if let Some(cp) = w.get("checkpoints").filter(|c| c.is_object()) {
        println!(
            "            checkpoints: {}, last {} ({})",
            cp["count"].as_u64().unwrap_or(0),
            clean(cp["lastAt"].as_str().unwrap_or("?")),
            if cp["lastPushed"].as_bool() == Some(true) {
                "pushed"
            } else {
                "on this computer only"
            }
        );
    }
    // Stage M3m: a worker waiting for an approval.
    if let Some(a) = w.get("approval").filter(|a| a.is_object()) {
        println!(
            "            waiting for approval request {} ({} risk, {}) since {} (at most {} s; the worker stays started)",
            a["id"].as_i64().unwrap_or(0),
            clean(a["risk"].as_str().unwrap_or("?")),
            clean(a["rule"].as_str().unwrap_or("?")),
            clean(a["waitingSince"].as_str().unwrap_or("?")),
            a["waitSecs"].as_u64().unwrap_or(0)
        );
    }
    // Stage M3l: a worker waiting for an answer.
    if let Some(q) = w.get("question").filter(|q| q.is_object()) {
        println!(
            "            waiting for the answer to question {} since {} (at most {} s; the worker stays started)",
            q["id"].as_i64().unwrap_or(0),
            clean(q["waitingSince"].as_str().unwrap_or("?")),
            q["waitSecs"].as_u64().unwrap_or(0)
        );
    }
}

/// Tokens by kind, cost and tasks of a `totals` object (stage M2e).
fn totals_line(t: &Value) -> String {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let k = &t["tokens"];
    format!(
        "{} tokens ({} input, {} output, {} cache read, {} cache write), ${:.4}{}; {} done, {} released, {} other",
        n(&k["total"]),
        n(&k["input"]),
        n(&k["output"]),
        n(&k["cacheRead"]),
        n(&k["cacheWrite"]),
        t["costUsd"].as_f64().unwrap_or(0.0),
        match n(&t["costUnknownTasks"]) {
            0 => String::new(),
            u => format!(" (+{u} task(s) of unknown cost)"),
        },
        n(&t["tasksDone"]),
        n(&t["tasksReleased"]),
        n(&t["tasksOther"])
    )
}

/// A task's usage so far (stage M2e).
fn usage_line(u: &Value) -> String {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let k = &u["tokens"];
    let models: Vec<String> = u["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["model"].as_str().map(crate::login::clean))
        .collect();
    let limit = match (u["maxTokens"].as_u64(), u["maxCostUsd"].as_f64()) {
        (None, None) => "no limit".to_string(),
        (t, c) => {
            let mut v = Vec::new();
            if let Some(t) = t {
                v.push(format!("at most {t} tokens"));
            }
            if let Some(c) = c {
                v.push(format!("at most ${c:.4}"));
            }
            v.join(", ")
        }
    };
    format!(
        "{} tokens ({} input, {} output, {} cache read, {} cache write), cost {}, {} model call(s), {} s, model(s) {}; {}",
        n(&k["total"]),
        n(&k["input"]),
        n(&k["output"]),
        n(&k["cacheRead"]),
        n(&k["cacheWrite"]),
        match u["costUsd"].as_f64() {
            Some(c) => format!("${c:.4}"),
            None => "unknown (a model has no price; add [prices.\"<model>\"] to the runner settings)"
                .into(),
        },
        n(&u["requests"]),
        n(&u["durationSecs"]),
        if models.is_empty() {
            "-".into()
        } else {
            models.join(", ")
        },
        limit
    )
}

#[cfg(test)]
mod version_line_tests {
    use super::*;
    use crate::api::VERSION;

    #[test]
    fn the_version_line_says_what_the_running_runner_was_told() {
        assert_eq!(version_line(None), format!("version:    {VERSION}"));
        let of = |c: Value| version_line(Some(&json!({ "clientVersion": c })));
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

/// Stage M4l C-R4: the bundle relay's lines of `cosmea runner status` from the status answer
/// `v`: results held for a person, the last review's verdict and tokens (the issuer's own
/// model; shown here, never charged to the task's budget), and every task whose landing or
/// landing record this process gave up on. No lines while the relay has done nothing. Text
/// cleaned of control characters. Pure.
pub fn relay_lines(v: &serde_json::Value) -> Vec<String> {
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
    let mut out = vec![format!(
        "relay:      {held} result{} held for a person of this account (confirm or reject on the task page)",
        if held == 1 { "" } else { "s" }
    )];
    if let Some(r) = steps.iter().rev().find(|e| e["step"] == "review") {
        let tokens = match r["tokens"].as_i64() {
            Some(n) => format!("{n} tokens"),
            None => "tokens not reported".into(),
        };
        out.push(format!(
            "review:     last {} {} at {} ({tokens}; the issuer's own use, not charged to the task budget)",
            s(&r["task"]),
            s(&r["result"]),
            s(&r["at"])
        ));
    }
    for e in &steps {
        let (label, what) = match (e["step"].as_str(), e["result"].as_str()) {
            (Some("record"), Some(RECORD_FAILED_HERE)) => ("record:     ", RECORD_FAILED_HERE),
            (Some("landing"), Some(LANDING_FAILED_HERE)) => ("landing:    ", LANDING_FAILED_HERE),
            _ => continue,
        };
        out.push(format!(
            "{label}{} {what} at {} (gave up for this run; a restart tries again)",
            s(&e["task"]),
            s(&e["at"])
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
        let lines = relay_lines(&serde_json::to_value(&st).unwrap());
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
        assert!(relay_lines(&serde_json::to_value(Status::default()).unwrap()).is_empty());
        let st = Status {
            relay_held: 1,
            ..Status::default()
        };
        assert_eq!(
            relay_lines(&serde_json::to_value(&st).unwrap()),
            ["relay:      1 result held for a person of this account (confirm or reject on the task page)"]
        );
        let st = Status {
            relay: vec![step("core#2", "review", "fail", None)],
            ..Status::default()
        };
        assert_eq!(
            relay_lines(&serde_json::to_value(&st).unwrap())[1],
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
            relay_lines(&serde_json::to_value(&st).unwrap()),
            ["relay:      bundle relay off: its state file /w/relay/state.json is unreadable: it does not parse"]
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
        // Stage M5b added a key only: `clientVersion`; no line for it while it is `ok`.
        assert_eq!(
            v["clientVersion"],
            json!({ "state": "ok", "version": crate::api::VERSION, "minimum": null, "since": null })
        );
        assert_eq!(too_old_line(&v), None);
        // The version said is the runner's own; a minimum that is no version is not shown.
        let old = |minimum: &str| {
            too_old_line(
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
        // Stage M3h added keys only: `handedBack`, `droppedAtStart`, `cleanup`.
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
        // Stage M2e added keys only: `totals` here and on every worker, `usage` on a worker.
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
