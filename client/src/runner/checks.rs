//! Stage M4l C-R2 step 2: the issuer's runner runs a check of an executor's checkpoint in a
//! container ([`super::isolation::check_args`]) and posts its result.
//!
//! The relay claims a `requested` check, verifies the checkpoint bundle like a result
//! ([`super::relay::checkpoint_tree_blocking`]), makes a throwaway folder of its plain files and
//! hands the rest to [`drive`] on a task of its own (one check container at a time per runner).
//! The folder is never mounted (piece D): its files go as a tar archive ([`write_tree_tar`])
//! on the container's stdin into its `/work`, a tmpfs of exactly `[checks] work_mb`
//! ([`isolation::CHECK_PRELUDE`]), so no path of this computer is visible inside. A checkpoint
//! over `[checks] work_mb` is not run ([`WORK_FULL`]); a write past it while the check runs
//! fails inside the check (no space left), which ends as the check itself ends. The container
//! runs with a time limit while the check's state is read every [`POLL`]; a check that becomes
//! `closed` or `expired` (or the runner stopping) stops and removes the container and posts
//! nothing. Otherwise the output is cleaned ([`clean_output`]: board text rules, masked, the
//! last [`OUTPUT_MAX_CHARS`] characters) and posted. The folder is removed only once the
//! container is confirmed gone ([`drive`]).
//!
//! Docker's own failures and every local failure have fixed texts, and runner log lines name
//! the task and check id, never the output. What the check itself prints is posted: see
//! stage M4l C-R2 design notes, "Left open" (not in this repository).

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{watch, Notify};

use super::bundle::BundleRefusal;
use super::isolation::{self, CheckSpec, ContainerSpec};
use super::log::Log;
use crate::api::{explain, Api, Reply};
use crate::Token;

/// Stage M4l C-R5: how many times a check claim is sent in all when it got no answer, a 5xx
/// or 409 `in_progress` (same key, same bytes). A claim left unanswered is sent again by the
/// relay's next pass anyway.
pub const KEYED_TRIES: u32 = 3;
/// Stage M4l C-R5: the pause before the second send of a check claim (doubled for each one
/// after): 0.5 s, 1 s.
pub const KEYED_PAUSE: Duration = Duration::from_millis(500);
/// Stage M4l C-R5: how many times a check result is sent in all (same rule as the claim). A
/// result not posted is the check's whole run lost (nothing sends it again), so it is sent for
/// longer: pauses 1, 2, 4, 8, 16 s (31 s in all).
pub const RESULT_TRIES: u32 = 6;
/// Stage M4l C-R5: the pause before the second send of a check result (doubled after).
pub const RESULT_PAUSE: Duration = Duration::from_secs(1);

/// Stage M4l C-R5: the pauses of a keyed write sent at most `tries` times: one before each send
/// after the first, `first` doubled each time.
pub fn resend_pauses(tries: u32, first: Duration) -> Vec<Duration> {
    (0..tries.saturating_sub(1))
        .map(|i| first.saturating_mul(1u32 << i.min(16)))
        .collect()
}

/// Test seam: (server origin, poll): a running check of that server reads its state this
/// often instead of [`POLL`] (a test shows a `check.done` row stops it without the poll).
/// Empty by default.
#[doc(hidden)]
pub static TEST_POLL: Mutex<Vec<(String, Duration)>> = Mutex::new(Vec::new());

/// Stage M4l C-R5: how a keyed write is sent again ([`post_keyed`]): at most `tries` sends,
/// the first pause `pause` (doubled after); once `stop` turns true no further send is made
/// (the runner is stopping: the shutdown wait is left for the container and folder removal).
#[derive(Clone)]
pub struct Resend {
    pub tries: u32,
    pub pause: Duration,
    pub stop: Option<watch::Receiver<bool>>,
}

impl Resend {
    /// The short resend of a claim, and of a result posted inside the relay's loop ("refused",
    /// "not run"): [`KEYED_TRIES`] sends, so the relay is not held up.
    pub fn short() -> Resend {
        Resend {
            tries: KEYED_TRIES,
            pause: KEYED_PAUSE,
            stop: None,
        }
    }

    /// The long resend of a check job's result ([`RESULT_TRIES`] sends, 31 s), cut to the
    /// sends already made once `stop` turns true.
    pub fn long(stop: watch::Receiver<bool>) -> Resend {
        Resend {
            tries: RESULT_TRIES,
            pause: RESULT_PAUSE,
            stop: Some(stop),
        }
    }
}

/// Stage M4l C-R5: a value chosen once per relay process, part of the claim key only
/// ([`claim_key`]): two processes sharing one token claim one `requested` check under
/// different keys, so the server does not replay the first one's 2xx to the second (only one
/// of them gets the check). 32 hex characters; from the system's random source, else from the
/// process id and the clock.
pub fn process_salt() -> String {
    super::worker::random_hex(16).unwrap_or_else(|_| {
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{:08x}{ns:024x}", std::process::id())
    })
}

/// Stage M4l C-R5: the `Idempotency-Key` of the claim of check `id` of `team`/`seq` by the
/// runner `runner` in the relay process `salt` ([`process_salt`]). The same for every send
/// of the claim in this process; different in another process (a restart does not take over
/// a claim, so it need not survive one). Visible ASCII, 51 characters.
pub fn claim_key(runner: &str, salt: &str, at: (&str, i64, i64)) -> String {
    check_key("claim", &format!("{runner}\0{salt}"), at)
}

/// Stage M4l C-R5: the `Idempotency-Key` of `op` (`claim`, `result`) on check `id` of
/// `team`/`seq` by the runner `runner` (its uid). The same for every send of one logical write,
/// in this process and after a restart (the runner keeps its uid); different between two
/// runners of one account (the server keys per account and fingerprints the runner, so a
/// shared key would be refused as reused). Visible ASCII, 52 characters. The claim adds a
/// per-process value ([`claim_key`]); the result does not.
pub fn check_key(op: &str, runner: &str, (team, seq, id): (&str, i64, i64)) -> String {
    let mut h = Sha256::new();
    for part in [runner, team, &seq.to_string(), &id.to_string()] {
        h.update(part.as_bytes());
        h.update([0]);
    }
    let d = h.finalize();
    let hex: String = d[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("cosmea-check-{op}-{hex}")
}

/// Stage M4l C-R5: whether a keyed write is sent again: no answer, a 5xx, or 409
/// `in_progress` (the same key still running). Nothing of these was kept by the server, or
/// what was kept is answered again.
pub fn send_again(r: &Result<Reply, String>) -> bool {
    match r {
        Err(_) => true,
        Ok(r) => {
            r.status.is_server_error()
                || (r.status == reqwest::StatusCode::CONFLICT && r.error() == "in_progress")
        }
    }
}

/// Stage M4l C-R5: POST `body` to `path` with `key`, sent again (same key, same bytes) while
/// [`send_again`], as [`Resend`] says ([`resend_pauses`]; [`Resend::short`] for a claim and a
/// result posted inside the relay's loop, [`Resend::long`] for a check job's result). Once
/// its `stop` is true (before a pause or during one) nothing more is sent. The last answer.
pub async fn post_keyed(
    api: &Api,
    token: &Token,
    path: &str,
    body: &Value,
    key: &str,
    resend: Resend,
) -> Result<Reply, String> {
    let mut stop = resend.stop;
    let stopping = |s: &Option<watch::Receiver<bool>>| s.as_ref().is_some_and(|s| *s.borrow());
    let mut r = api.post_json_authed_keyed(path, token, body, key).await;
    for pause in resend_pauses(resend.tries, resend.pause) {
        if !send_again(&r) || stopping(&stop) {
            break;
        }
        match stop.as_mut() {
            Some(s) => tokio::select! {
                _ = tokio::time::sleep(pause) => {}
                _ = super::wait_true(s) => break,
            },
            None => tokio::time::sleep(pause).await,
        }
        r = api.post_json_authed_keyed(path, token, body, key).await;
    }
    r
}

/// The board's cap on a check's output (characters).
pub const OUTPUT_MAX_CHARS: usize = 16_000;
/// The most output bytes held while a check runs (the last ones; the rest is drained).
pub const TAIL_BYTES: usize = 256 * 1024;
/// How often the check's state is read while it runs (never faster: the board has a request
/// limit).
pub const POLL: Duration = Duration::from_secs(5);
/// The throwaway folders of checks in the relay's folder (`run-<hex>`; removed at relay start).
pub const RUN_PREFIX: &str = "run-";

/// Refused: the task's `[[remote]]` names no `check`.
pub const NO_CHECK: &str = "no check is configured for this repository";
/// Refused: the checkpoint changes execution-granting files (marks).
pub const MARKED: &str = "this checkpoint changes files that grant execution (build, CI, dependency or tool settings); it is not run automatically";
/// Refused: the checkpoint changes files outside the task's allowed paths.
pub const OUTSIDE: &str =
    "this checkpoint changes files outside the task's allowed paths; it is not run automatically";
/// Refused: the checkpoint is not listed as a stored checkpoint of the task.
pub const NOT_LISTED: &str = "the checkpoint is not listed as a stored checkpoint of this task";
/// Error: the time limit (`[checks] run_secs`) ended the check (the output follows).
pub const TIME_LIMIT: &str = "the check ran past its time limit";
/// Error: the checkpoint alone is over `[checks] work_mb`; it is not run.
pub const WORK_FULL: &str = "the check wrote more files than allowed";
/// Error: the command was not found or not executable in the image (exit 126 or 127).
pub const NOT_STARTED: &str = "the check command could not be started in the image";
/// Error: docker itself failed (exit 125, no CLI, the image absent: `--pull never`, ...).
pub const DOCKER_FAILED: &str = "the check container could not be started on the issuer's computer (docker failed, or the image is not present there)";
/// Error: the checkpoint could not be prepared here (files, git, the mirror).
pub const LOCAL_FAILED: &str = "the checkpoint could not be prepared on the issuer's computer";

/// How the docker CLI ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Its exit code (the command's, or docker's own 125/126/127).
    Exit(i32),
    /// Killed by a signal (not by this runner).
    Signal,
    /// Stopped at the time limit.
    TimedOut,
    /// Not run: the checkpoint alone is over `[checks] work_mb`.
    WorkFull,
    /// The checkpoint's files could not be read here while they were sent ([`LOCAL_FAILED`]).
    Local,
    /// Stopped because the check ended on the board or the runner stops: nothing is posted.
    Stopped,
    /// The docker CLI could not be started.
    NoStart,
}

/// What is posted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub state: &'static str,
    pub exit_code: Option<i32>,
    pub output: String,
    pub truncated: bool,
}

/// The posted outcome of a check that ended as `end` with the raw output tail `raw` (`cut`:
/// bytes before the tail were dropped). None for [`End::Stopped`]. Pure.
pub fn outcome_of(end: End, raw: &[u8], cut: bool) -> Option<Outcome> {
    let raw = if cut { raw } else { skip_docker_warnings(raw) };
    let fixed = |state, exit_code, text: &str| Outcome {
        state,
        exit_code,
        output: text.to_string(),
        truncated: false,
    };
    Some(match end {
        End::Stopped => return None,
        End::Exit(0) => {
            let (output, truncated) = clean_output(raw, cut, OUTPUT_MAX_CHARS);
            Outcome {
                state: "passed",
                exit_code: Some(0),
                output,
                truncated,
            }
        }
        End::Exit(125) | End::NoStart | End::Signal => fixed("error", None, DOCKER_FAILED),
        End::Local => fixed("error", None, LOCAL_FAILED),
        End::Exit(c @ (126 | 127)) => fixed("error", Some(c), NOT_STARTED),
        End::Exit(c) => {
            let (output, truncated) = clean_output(raw, cut, OUTPUT_MAX_CHARS);
            Outcome {
                state: "failed",
                exit_code: Some(c),
                output,
                truncated,
            }
        }
        End::TimedOut | End::WorkFull => {
            let first = if end == End::TimedOut {
                TIME_LIMIT
            } else {
                WORK_FULL
            };
            let head = format!("{first}\n");
            let room = OUTPUT_MAX_CHARS - head.chars().count();
            let (tail, truncated) = clean_output(raw, cut, room);
            Outcome {
                state: "error",
                exit_code: None,
                output: format!("{head}{tail}"),
                truncated,
            }
        }
    })
}

/// `raw` without its leading lines that begin with `WARNING: ` (the docker CLI's own warnings,
/// e.g. about the image's platform, which share the output; they come before the container's
/// output). Only leading ones: a later line is the check's. Pure.
pub fn skip_docker_warnings(raw: &[u8]) -> &[u8] {
    let mut rest = raw;
    while rest.starts_with(b"WARNING: ") {
        match rest.iter().position(|b| *b == b'\n') {
            Some(i) => rest = &rest[i + 1..],
            None => return &[],
        }
    }
    rest
}

/// How the relay treats a `requested` check: [`NO_CHECK`] when the task's remote names no
/// `check`; left unclaimed when it names one but checks are off on this runner (another
/// runner of the account, or this one once its settings work, can still run it); else run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    Refuse,
    Leave,
    Run,
}

/// See [`Way`]. Pure.
pub fn way_of(configured: bool, checks_on: bool) -> Way {
    match (configured, checks_on) {
        (false, _) => Way::Refuse,
        (true, false) => Way::Leave,
        (true, true) => Way::Run,
    }
}

/// The result body (`POST …/checks/{id}/result`). Pure.
pub fn result_body(o: &Outcome, duration_ms: u64) -> Value {
    let mut b = json!({
        "state": o.state,
        "output": o.output,
        "truncated": o.truncated,
        "durationMs": duration_ms,
    });
    if let Some(c) = o.exit_code {
        b["exitCode"] = json!(c);
    }
    b
}

/// A refusal of the checkpoint bundle: (state, fixed text). The computer's own faults are
/// `error` with the landing's fixed local cause; the bundle's are `refused`. Pure.
pub fn bundle_refusal(r: &BundleRefusal) -> (&'static str, String) {
    match super::relay::local_cause_of(r) {
        Some(c) => ("error", c.text().to_string()),
        None => (
            "refused",
            format!("the checkpoint bundle was refused: {}", r.reason()),
        ),
    }
}

/// Whether `c` is refused by the board's text rules (`board_text.rs`): C0 and C1 controls
/// except newline and tab (DEL too), Unicode tag characters, bidirectional controls. Pure.
pub fn board_refuses(c: char) -> bool {
    matches!(c as u32,
        0x00..=0x08 | 0x0B..=0x1F | 0x7F..=0x9F
        | 0xE0000..=0xE007F
        | 0x202A..=0x202E | 0x2066..=0x2069 | 0x200E | 0x200F | 0x061C)
}

/// ANSI escape sequences removed: CSI (`ESC [` or U+009B, up to a final byte `@`..`~`), OSC,
/// DCS, SOS, PM and APC strings (up to BEL or `ESC \`), and any other two-character `ESC x`.
/// Pure.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        let csi = match c {
            '\u{1B}' => match it.peek() {
                Some('[') => {
                    it.next();
                    true
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    it.next();
                    // A string: up to BEL or ST (`ESC \`).
                    while let Some(x) = it.next() {
                        if x == '\u{7}' || x == '\u{9C}' {
                            break;
                        }
                        if x == '\u{1B}' {
                            if it.peek() == Some(&'\\') {
                                it.next();
                            }
                            break;
                        }
                    }
                    continue;
                }
                Some(_) => {
                    it.next();
                    continue;
                }
                None => continue,
            },
            '\u{9B}' => true,
            _ => {
                out.push(c);
                continue;
            }
        };
        if csi {
            for x in it.by_ref() {
                if ('\u{40}'..='\u{7E}').contains(&x) {
                    break;
                }
            }
        }
    }
    out
}

/// The output as posted (the pipeline, in order): lossy UTF-8, ANSI escapes removed, `\r` and
/// every character the board refuses removed, secrets masked line by line
/// ([`super::profile::mask_secrets`]), then the last `room` characters. The bool: something
/// was cut (here, or already before the tail: `cut`). Pure.
pub fn clean_output(raw: &[u8], cut: bool, room: usize) -> (String, bool) {
    let text = String::from_utf8_lossy(raw);
    let plain: String = strip_ansi(&text)
        .chars()
        .filter(|c| *c != '\r' && !board_refuses(*c))
        .collect();
    let masked: Vec<String> = plain
        .split('\n')
        .map(super::profile::mask_secrets)
        .collect();
    let masked = masked.join("\n");
    let n = masked.chars().count();
    if n <= room {
        return (masked, cut);
    }
    (masked.chars().skip(n - room).collect(), true)
}

/// The last [`TAIL_BYTES`] (or `cap`) bytes of a stream; whether earlier ones were dropped.
#[derive(Debug, Default)]
pub struct TailBuf {
    buf: VecDeque<u8>,
    cap: usize,
    cut: bool,
}

impl TailBuf {
    pub fn new(cap: usize) -> TailBuf {
        TailBuf {
            buf: VecDeque::new(),
            cap,
            cut: false,
        }
    }

    pub fn push(&mut self, b: &[u8]) {
        let b = if b.len() > self.cap {
            self.cut = true;
            &b[b.len() - self.cap..]
        } else {
            b
        };
        self.buf.extend(b);
        let over = self.buf.len().saturating_sub(self.cap);
        if over > 0 {
            self.cut = true;
            self.buf.drain(..over);
        }
    }

    pub fn take(&mut self) -> (Vec<u8>, bool) {
        (std::mem::take(&mut self.buf).into(), self.cut)
    }
}

/// The docker settings of [`CheckSpec`] as a [`ContainerSpec`] (for [`isolation::docker_command`],
/// [`isolation::ensure_removed`] and the reaper).
pub fn container_spec(s: &CheckSpec) -> ContainerSpec {
    ContainerSpec {
        docker: s.docker.clone(),
        docker_launcher_args: s.docker_launcher_args.clone(),
        image: String::new(),
        runner_id: s.runner_id.clone(),
        uid: s.uid,
        gid: s.gid,
        cpus: s.limits.cpus,
        memory_mb: s.limits.memory_mb,
        pids: s.limits.pids,
        tmp_mb: s.limits.tmpfs_mb,
        home_mb: s.limits.tmpfs_mb,
        // A check container has no cache volume (its `/work` is a tmpfs); unused here.
        cache_mb: s.limits.tmpfs_mb,
        call_secs: isolation::CALL_SECS,
        allow_unreleased_image: false,
        transport: isolation::TransportKind::default_here(),
        gate_image: String::new(),
        clean_cli: None,
        egress: None,
    }
}

/// The child's stdin, remembering whether a write to it failed (the container ended or never
/// read): only a failure to read the checkpoint here is [`End::Local`].
struct PipeIn {
    pipe: std::process::ChildStdin,
    failed: bool,
}

impl Write for PipeIn {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.pipe.write(b).inspect_err(|_| self.failed = true)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.pipe.flush().inspect_err(|_| self.failed = true)
    }
}

/// Run `docker <args>` (the container `name`) until it ends, `limit` passes or `stop` is set;
/// stdout and stderr go into one bounded tail. `input`: the checkpoint's plain files and the
/// check's ids, written as [`write_tree_tar`]'s archive into the container's stdin on a thread
/// of its own, which is then closed. The container is stopped and removed at the limit or the
/// stop, and confirmed gone in every case. Blocking. The last bool: the container is confirmed
/// gone ([`isolation::ensure_removed`]).
pub fn run_blocking(
    spec: &ContainerSpec,
    args: &[String],
    name: &str,
    limit: Duration,
    stop: &AtomicBool,
    input: (&Path, (u32, u32)),
) -> (End, Vec<u8>, bool, bool) {
    use std::os::unix::process::CommandExt;
    let mut c = isolation::docker_command(spec);
    c.args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0);
    let Ok(mut child) = c.spawn() else {
        let gone = isolation::ensure_removed(spec, name, false);
        return (End::NoStart, Vec::new(), false, gone);
    };
    let pid = child.id();
    // The archive goes in on its own thread, so that the time limit and the stop hold while
    // docker reads it; a pipe that closes early (the container ended) ends the writing.
    let (sent_tx, sent_rx) = std::sync::mpsc::channel::<bool>();
    if let Some(pipe) = child.stdin.take() {
        let (tree, ids) = (input.0.to_path_buf(), input.1);
        std::thread::spawn(move || {
            let mut w = std::io::BufWriter::new(PipeIn {
                pipe,
                failed: false,
            });
            let r = write_tree_tar(&tree, ids, &mut w);
            let local = r.is_err() && !w.get_ref().failed;
            drop(w);
            let _ = sent_tx.send(local);
        });
    }
    let tail = Arc::new(Mutex::new(TailBuf::new(TAIL_BYTES)));
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let mut readers = 0;
    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
        child
            .stdout
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
    ];
    for mut r in pipes.into_iter().flatten() {
        readers += 1;
        let (tail, tx) = (tail.clone(), done_tx.clone());
        std::thread::spawn(move || {
            let mut b = [0u8; 8192];
            loop {
                match r.read(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => tail.lock().unwrap_or_else(|e| e.into_inner()).push(&b[..n]),
                }
            }
            let _ = tx.send(());
        });
    }
    drop(done_tx);
    let deadline = Instant::now() + limit;
    let end = loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                break match st.code() {
                    Some(code) => End::Exit(code),
                    None => End::Signal,
                }
            }
            Ok(None) => {}
            Err(_) => break End::Signal,
        }
        let why = if stop.load(Ordering::SeqCst) {
            Some(End::Stopped)
        } else if Instant::now() >= deadline {
            Some(End::TimedOut)
        } else {
            None
        };
        if let Some(why) = why {
            // Killing the docker CLI does not stop a container: stop and remove it first.
            isolation::ensure_removed(spec, name, true);
            super::worker::claude::kill_group(pid);
            let _ = child.wait();
            break why;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // The readers end when the pipes close (bounded: a leftover holder of a pipe is not
    // waited for).
    let wait_end = Instant::now() + Duration::from_secs(5);
    for _ in 0..readers {
        let left = wait_end.saturating_duration_since(Instant::now());
        if done_rx.recv_timeout(left).is_err() {
            break;
        }
    }
    // The writer ends once docker ended (its stdin closed); bounded all the same. The
    // checkpoint unreadable here while it was sent: the check ran on part of it.
    let local = sent_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or(false);
    let end = match end {
        End::Exit(_) | End::Signal if local => End::Local,
        e => e,
    };
    let gone = isolation::ensure_removed(spec, name, false);
    let (raw, cut) = tail.lock().unwrap_or_else(|e| e.into_inner()).take();
    (end, raw, cut, gone)
}

/// The deepest folder level [`remove_tree`] opens up and [`write_tree_tar`] archives.
pub const DEPTH_MAX: usize = 64;

/// Folder `p` as a handle: never through a link at `p` itself (`O_NOFOLLOW | O_DIRECTORY`;
/// the flags only, no unsafe code). The folders above `p` are resolved by path.
fn open_dir(p: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(p)
}

/// Folders below `p` made writable and readable (owner only) so that they can be removed: a
/// link is never followed (each entry's type is read without following it, and the mode is
/// changed through a handle opened `O_NOFOLLOW`). A folder without read permission is changed
/// by path after its own entry was seen as a folder. Called only when no container can write
/// into `p` any more ([`drive`], the relay's leftover pass): the folders above each entry are
/// resolved by path, so a link swapped in meanwhile by a running check could redirect them.
fn open_up(p: &Path, depth: usize) {
    use std::os::unix::fs::PermissionsExt;
    let mode = || std::fs::Permissions::from_mode(0o700);
    let h = match open_dir(p) {
        Ok(h) => h,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            if !std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()) {
                return;
            }
            let _ = std::fs::set_permissions(p, mode());
            let Ok(h) = open_dir(p) else {
                return;
            };
            h
        }
        Err(_) => return,
    };
    let _ = h.set_permissions(mode());
    drop(h);
    if depth >= DEPTH_MAX {
        return;
    }
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                open_up(&e.path(), depth + 1);
            }
        }
    }
}

/// Remove a throwaway folder: links are removed, never followed. `std::fs::remove_dir_all`
/// walks through folder handles (`openat` with `O_NOFOLLOW`, `unlinkat`), so even a link
/// swapped in meanwhile is not followed; only when it fails (folders the check made
/// unwritable) are the folders opened up ([`open_up`], owner only) and removal tried again.
/// True: it is gone. Blocking.
pub fn remove_tree(p: &Path) -> bool {
    let gone = || std::fs::symlink_metadata(p).is_err();
    match std::fs::symlink_metadata(p) {
        Err(_) => return true,
        Ok(m) if !m.is_dir() => {
            let _ = std::fs::remove_file(p);
            return gone();
        }
        Ok(_) => {}
    }
    if std::fs::remove_dir_all(p).is_ok() || gone() {
        return true;
    }
    open_up(p, 0);
    let _ = std::fs::remove_dir_all(p);
    gone()
}

/// Piece D: the checkpoint's plain files `tree` as a tar archive (ustar, PAX records only for
/// a long name or a large size or id) under `.` (unpacked into the check's `/work`): folders
/// and regular files only (a link or a special file is left out, never followed), names
/// relative and from `read_dir` (no absolute name, no `..`), sorted; every entry owned by
/// `ids` (the check's user), folders mode 0700, files 0700 when executable else 0600, no user
/// or group name, no extended attribute. A folder deeper than [`DEPTH_MAX`] fails. Blocking.
pub fn write_tree_tar(tree: &Path, ids: (u32, u32), out: &mut impl Write) -> std::io::Result<()> {
    let top = b".".to_vec();
    tar_entry(out, &top, b'5', 0, 0o700, ids, 0)?;
    tar_dir(out, tree, &top, ids, 1)?;
    out.write_all(&[0u8; 1024])?;
    out.flush()
}

fn tar_dir(
    out: &mut impl Write,
    dir: &Path,
    name: &[u8],
    ids: (u32, u32),
    depth: usize,
) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    if depth > DEPTH_MAX {
        return Err(std::io::Error::other(
            "the checkpoint's folders are too deep",
        ));
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let m = std::fs::symlink_metadata(e.path())?;
        let mut n = name.to_vec();
        n.push(b'/');
        n.extend_from_slice(e.file_name().as_bytes());
        let mtime = u64::try_from(m.mtime()).unwrap_or(0);
        if m.is_dir() {
            tar_entry(out, &n, b'5', 0, 0o700, ids, mtime)?;
            tar_dir(out, &e.path(), &n, ids, depth + 1)?;
        } else if m.is_file() {
            let mode = if m.mode() & 0o111 != 0 { 0o700 } else { 0o600 };
            tar_entry(out, &n, b'0', m.len(), mode, ids, mtime)?;
            let mut f = std::fs::File::open(e.path())?.take(m.len());
            let copied = std::io::copy(&mut f, out)?;
            if copied != m.len() {
                return Err(std::io::Error::other(
                    "a checkpoint file changed while read",
                ));
            }
            let pad = (512 - (m.len() % 512) as usize) % 512;
            out.write_all(&vec![0u8; pad])?;
        }
    }
    Ok(())
}

/// One tar header (with a PAX header before it when a value does not fit ustar's fields).
fn tar_entry(
    out: &mut impl Write,
    name: &[u8],
    kind: u8,
    size: u64,
    mode: u32,
    (uid, gid): (u32, u32),
    mtime: u64,
) -> std::io::Result<()> {
    const OCT7: u64 = 0o7_777_777;
    const OCT11: u64 = 0o77_777_777_777;
    let mut name = name.to_vec();
    if kind == b'5' {
        name.push(b'/');
    }
    let mut pax: Vec<u8> = Vec::new();
    let mut record = |k: &str, v: &[u8]| {
        let body = 1 + k.len() + 1 + v.len() + 1;
        let mut len = body + 1;
        while len != body + len.to_string().len() {
            len = body + len.to_string().len();
        }
        pax.extend_from_slice(format!("{len} {k}=").as_bytes());
        pax.extend_from_slice(v);
        pax.push(b'\n');
    };
    if name.len() > 100 {
        record("path", &name);
    }
    if size > OCT11 {
        record("size", size.to_string().as_bytes());
    }
    if u64::from(uid) > OCT7 {
        record("uid", uid.to_string().as_bytes());
    }
    if u64::from(gid) > OCT7 {
        record("gid", gid.to_string().as_bytes());
    }
    if !pax.is_empty() {
        let h = tar_header(b"PaxHeader", b'x', pax.len() as u64, 0o600, (0, 0), 0);
        out.write_all(&h)?;
        out.write_all(&pax)?;
        out.write_all(&vec![0u8; (512 - pax.len() % 512) % 512])?;
    }
    // The ustar fields keep what fits (a reader takes the PAX values first).
    let short = &name[..name.len().min(100)];
    let h = tar_header(
        short,
        kind,
        size.min(OCT11),
        mode,
        (
            u64::from(uid).min(OCT7) as u32,
            u64::from(gid).min(OCT7) as u32,
        ),
        mtime.min(OCT11),
    );
    out.write_all(&h)
}

fn tar_header(
    name: &[u8],
    kind: u8,
    size: u64,
    mode: u32,
    (uid, gid): (u32, u32),
    mtime: u64,
) -> [u8; 512] {
    let mut h = [0u8; 512];
    let mut put = |at: usize, v: &[u8]| h[at..at + v.len()].copy_from_slice(v);
    put(0, name);
    put(100, format!("{mode:07o}\0").as_bytes());
    put(108, format!("{uid:07o}\0").as_bytes());
    put(116, format!("{gid:07o}\0").as_bytes());
    put(124, format!("{size:011o}\0").as_bytes());
    put(136, format!("{mtime:011o}\0").as_bytes());
    put(148, b"        ");
    put(156, &[kind]);
    put(257, b"ustar\0");
    put(263, b"00");
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    h
}

/// A writer that only counts, and fails once more than `max` bytes came.
struct Meter {
    bytes: u64,
    max: u64,
    over: bool,
}

impl Write for Meter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.saturating_add(b.len() as u64);
        if self.bytes > self.max {
            self.over = true;
            return Err(std::io::Error::other("over the limit"));
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The length of [`write_tree_tar`]'s archive of `tree`; `Ok(None)`: more than `max` bytes.
/// Blocking.
pub fn tree_tar_size(tree: &Path, ids: (u32, u32), max: u64) -> std::io::Result<Option<u64>> {
    let mut m = Meter {
        bytes: 0,
        max,
        over: false,
    };
    match write_tree_tar(tree, ids, &mut m) {
        Ok(()) => Ok(Some(m.bytes)),
        Err(_) if m.over => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether the relay's folder `dir` holds throwaway folders (`run-*`). Blocking.
pub fn has_leftovers(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|rd| {
        rd.flatten().any(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|s| s.starts_with(RUN_PREFIX))
        })
    })
}

/// Leftover throwaway folders (`run-*`) in the relay's folder `dir` (a crash, or a container
/// not confirmed gone). Only after the check containers were reaped. Blocking.
pub fn remove_leftovers(dir: &Path) -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name();
            let is_run = name.to_str().is_some_and(|s| s.starts_with(RUN_PREFIX));
            if is_run && remove_tree(&e.path()) {
                n += 1;
            }
        }
    }
    n
}

/// One claimed, prepared check to run.
pub struct Job {
    pub api: Api,
    pub token: Token,
    pub log: Log,
    pub team: String,
    pub seq: i64,
    pub id: i64,
    pub spec: ContainerSpec,
    pub args: Vec<String>,
    pub name: String,
    pub limit: Duration,
    /// The throwaway folder (its plain files in `tree`; never mounted; removed at the end once
    /// the container is confirmed gone; else kept for the leftover pass).
    pub folder: PathBuf,
    /// The most bytes the checkpoint's archive may hold (`[checks] work_mb`; `/work` itself is
    /// a tmpfs of that size while it runs).
    pub work_max: u64,
    /// The check's user and group (the archive's owner ids).
    pub ids: (u32, u32),
    pub shutdown: watch::Receiver<bool>,
    /// Stage M4l C-R5: this runner's uid (the result's [`check_key`]).
    pub runner: String,
    /// Stage M4l C-R5: woken by the relay when a `check.done` row names this check's task:
    /// the check's state is read at once instead of at the next [`POLL`].
    pub wake: Arc<Notify>,
}

impl Job {
    fn path(&self) -> String {
        format!(
            "/v1/teams/{}/tasks/{}/checks/{}",
            self.team, self.seq, self.id
        )
    }

    /// Whether the check ended on the board (`closed`, `expired`, gone). A failed read: no.
    async fn ended(&self) -> bool {
        match self.api.get_authed(&self.path(), &self.token).await {
            Ok(r) if r.status == reqwest::StatusCode::NOT_FOUND => true,
            Ok(r) if r.status.is_success() => {
                matches!(
                    r.body["check"]["state"].as_str(),
                    Some("closed" | "expired")
                )
            }
            _ => false,
        }
    }

    /// The container removed again after it was not confirmed gone: at once, then every
    /// [`isolation::RETRY_PAUSE`], at most [`isolation::RETRY_ATTEMPTS`] times, until it is
    /// confirmed gone (true) or the runner stops.
    async fn removed_later(&self) -> bool {
        let mut shutdown = self.shutdown.clone();
        for i in 0..isolation::RETRY_ATTEMPTS {
            if i > 0 {
                tokio::select! {
                    _ = tokio::time::sleep(isolation::RETRY_PAUSE) => {}
                    _ = super::wait_true(&mut shutdown) => return false,
                }
            }
            let (spec, name) = (self.spec.clone(), self.name.clone());
            let gone =
                tokio::task::spawn_blocking(move || isolation::ensure_removed(&spec, &name, true))
                    .await
                    .unwrap_or(false);
            if gone {
                return true;
            }
        }
        false
    }
}

/// Post a result for check `id` of `team`/`seq` (one log line when it is not taken). Stage
/// M4l C-R5: keyed ([`check_key`] of `runner`) and sent again on no answer ([`post_keyed`]),
/// so a lost answer neither loses the result nor turns its retry into a refusal; `resend`:
/// [`Resend::long`] in a check job, [`Resend::short`] inside the relay's loop.
pub async fn post_result(
    api: &Api,
    token: &Token,
    log: &Log,
    runner: &str,
    (team, seq, id): (&str, i64, i64),
    body: &Value,
    resend: Resend,
) {
    let path = format!("/v1/teams/{team}/tasks/{seq}/checks/{id}/result");
    let key = check_key("result", runner, (team, seq, id));
    let r = post_keyed(api, token, &path, body, &key, resend);
    match r.await {
        Ok(r) if r.status.is_success() => log.info(format!(
            "{team}#{seq}: check {id} {}",
            body["state"].as_str().unwrap_or("")
        )),
        Ok(r) if r.status == reqwest::StatusCode::CONFLICT => log.info(format!(
            "{team}#{seq}: check {id} ended on the board meanwhile; its result is not posted"
        )),
        Ok(r) => log.warn(format!(
            "{team}#{seq}: check {id}: its result was not posted: {}",
            explain(&r)
        )),
        Err(e) => log.warn(format!(
            "{team}#{seq}: check {id}: its result was not posted: {e}"
        )),
    }
}

/// What is posted instead of running the check of `tree` (the checkpoint's plain files): its
/// archive over `max` bytes (`[checks] work_mb`): `error` [`WORK_FULL`]; unreadable here:
/// `error` [`LOCAL_FAILED`]. None: it fits and runs. Blocking.
pub fn refused_before_run(tree: &Path, ids: (u32, u32), max: u64) -> Option<Outcome> {
    match tree_tar_size(tree, ids, max) {
        Ok(Some(_)) => None,
        Ok(None) => outcome_of(End::WorkFull, b"", false),
        Err(_) => outcome_of(End::Local, b"", false),
    }
}

/// Run one check to its end (see the module comment): the checkpoint's archive measured first
/// (over [`Job::work_max`]: not run, [`WORK_FULL`]), then the container on a blocking thread,
/// its state read every [`POLL`] meanwhile. Then, in this order: (1) the container is removed
/// (in [`run_blocking`]); (2) the result is posted, once, unless the check ended on the board
/// or the runner stops; (3) the folder is removed only once the container is confirmed gone:
/// when (1) did not confirm it, removal is tried again ([`Job::removed_later`]) while the job
/// stays busy (no next check starts). True: the folder was kept (the container was never
/// confirmed gone); the relay's leftover pass takes it after reaping.
pub async fn drive(j: Job) -> bool {
    let started = Instant::now();
    let tree = j.folder.join("tree");
    let refused = {
        let (tree, ids, max) = (tree.clone(), j.ids, j.work_max);
        tokio::task::spawn_blocking(move || refused_before_run(&tree, ids, max))
            .await
            .unwrap_or_else(|_| outcome_of(End::Local, b"", false))
    };
    if refused.is_some() {
        if let Some(o) = refused {
            let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            post_result(
                &j.api,
                &j.token,
                &j.log,
                &j.runner,
                (&j.team, j.seq, j.id),
                &result_body(&o, ms),
                Resend::long(j.shutdown.clone()),
            )
            .await;
        }
        return j.clean_up(true).await;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let mut run = {
        let (spec, args, name, limit, stop, ids) = (
            j.spec.clone(),
            j.args.clone(),
            j.name.clone(),
            j.limit,
            stop.clone(),
            j.ids,
        );
        tokio::task::spawn_blocking(move || {
            run_blocking(&spec, &args, &name, limit, &stop, (&tree, ids))
        })
    };
    let mut stopped = false;
    let mut shutdown = j.shutdown.clone();
    let poll = TEST_POLL
        .lock()
        .ok()
        .and_then(|v| v.iter().find(|(s, _)| *s == j.api.server).map(|(_, d)| *d))
        .unwrap_or(POLL);
    let ended = loop {
        let look = tokio::select! {
            r = &mut run => break r.unwrap_or((End::Signal, Vec::new(), false, false)),
            _ = tokio::time::sleep(poll), if !stopped => true,
            _ = j.wake.notified(), if !stopped => true,
            _ = super::wait_true(&mut shutdown), if !stopped => {
                stop.store(true, Ordering::SeqCst);
                stopped = true;
                false
            }
        };
        if !look {
            continue;
        }
        if j.ended().await {
            j.log.info(format!(
                "{}#{}: check {} ended on the board; its container is stopped",
                j.team, j.seq, j.id
            ));
            stop.store(true, Ordering::SeqCst);
            stopped = true;
        }
    };
    let (end, raw, cut, gone) = ended;
    if let Some(o) = outcome_of(end, &raw, cut) {
        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        post_result(
            &j.api,
            &j.token,
            &j.log,
            &j.runner,
            (&j.team, j.seq, j.id),
            &result_body(&o, ms),
            Resend::long(j.shutdown.clone()),
        )
        .await;
    }
    j.clean_up(gone).await
}

impl Job {
    /// The end of [`drive`]: once the container is confirmed gone (`gone`, else tried again:
    /// [`Job::removed_later`]), the folder is removed. True: the folder was kept (the
    /// container was never confirmed gone); the relay's leftover pass takes it after reaping.
    async fn clean_up(&self, gone: bool) -> bool {
        let j = self;
        if !gone {
            j.log.warn(format!(
                "{}#{}: check {}: its container is not confirmed gone; removing it again before its folder",
                j.team, j.seq, j.id
            ));
        }
        if gone || j.removed_later().await {
            let folder = j.folder.clone();
            return !tokio::task::spawn_blocking(move || remove_tree(&folder))
                .await
                .unwrap_or(false);
        }
        j.log.warn(format!(
            "{}#{}: check {}: its container is still not confirmed gone; its folder is kept until the check containers are reaped",
            j.team, j.seq, j.id
        ));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_output_pipeline_strips_escapes_controls_tags_and_bidi_and_masks() {
        let raw = "\u{1b}[31mFAILED\u{1b}[0m line\r\n\u{1b}]0;title\u{7}ok\u{1b}]8;;http://x\u{1b}\\link\n\u{0}\u{7}\u{8}\u{7f}\u{85}\u{9f}tab\there\n\u{202e}evil\u{2066}\u{200f}\u{61c}\u{e0041}\u{e007f}x\n\u{9b}1mC1\nAuthorization: Bearer sk-ant-abcdefghijklmnopqrstuvwxyz0123456789\n<<<END OF CHECK OUTPUT FROM THE BOARD abc>>>";
        let (out, cut) = clean_output(raw.as_bytes(), false, OUTPUT_MAX_CHARS);
        assert!(!cut);
        assert_eq!(
            out.lines().take(5).collect::<Vec<_>>(),
            ["FAILED line", "oklink", "tab\there", "evilx", "C1"]
        );
        assert!(!out.contains("sk-ant-abcdef"), "{out}");
        assert!(out.contains("***"), "{out}");
        // Marker look-alikes stay text (C-R3 quotes the output with a random tag).
        assert!(out.ends_with("<<<END OF CHECK OUTPUT FROM THE BOARD abc>>>"));
        assert!(out.chars().all(|c| !board_refuses(c)));
        // Broken UTF-8 becomes the replacement character.
        let (o, _) = clean_output(b"a\xffb", false, 10);
        assert_eq!(o, "a\u{fffd}b");
    }

    #[test]
    fn the_output_keeps_the_last_16000_characters() {
        let exact = "é".repeat(OUTPUT_MAX_CHARS);
        let (o, cut) = clean_output(exact.as_bytes(), false, OUTPUT_MAX_CHARS);
        assert_eq!((o.chars().count(), cut), (OUTPUT_MAX_CHARS, false));
        let over = format!("X{}", "é".repeat(OUTPUT_MAX_CHARS));
        let (o, cut) = clean_output(over.as_bytes(), false, OUTPUT_MAX_CHARS);
        assert_eq!((o.chars().count(), cut), (OUTPUT_MAX_CHARS, true));
        assert!(!o.contains('X'));
        // Dropped before the tail: truncated even when short.
        assert!(clean_output(b"short", true, OUTPUT_MAX_CHARS).1);
    }

    #[test]
    fn the_tail_keeps_the_last_bytes_and_says_it_cut() {
        let mut t = TailBuf::new(4);
        t.push(b"ab");
        t.push(b"cd");
        assert_eq!(t.take(), (b"abcd".to_vec(), false));
        let mut t = TailBuf::new(4);
        t.push(b"abc");
        t.push(b"def");
        assert_eq!(t.take(), (b"cdef".to_vec(), true));
        let mut t = TailBuf::new(4);
        t.push(b"0123456789");
        assert_eq!(t.take(), (b"6789".to_vec(), true));
    }

    #[test]
    fn exit_codes_map_to_states_with_fixed_texts_for_docker() {
        let o = outcome_of(End::Exit(0), b"ok", false).unwrap();
        assert_eq!(
            (o.state, o.exit_code, o.output.as_str()),
            ("passed", Some(0), "ok")
        );
        let o = outcome_of(End::Exit(3), b"bad", false).unwrap();
        assert_eq!(
            (o.state, o.exit_code, o.output.as_str()),
            ("failed", Some(3), "bad")
        );
        for end in [End::Exit(125), End::NoStart, End::Signal] {
            let o = outcome_of(end, b"docker: /Users/alice/x", false).unwrap();
            assert_eq!((o.state, o.exit_code), ("error", None));
            assert_eq!(o.output, DOCKER_FAILED);
        }
        for c in [126, 127] {
            let o = outcome_of(End::Exit(c), b"exec /x: not found", false).unwrap();
            assert_eq!((o.state, o.exit_code), ("error", Some(c)));
            assert_eq!(o.output, NOT_STARTED);
        }
        let o = outcome_of(End::TimedOut, b"still going", false).unwrap();
        assert_eq!(o.state, "error");
        assert_eq!(o.output, format!("{TIME_LIMIT}\nstill going"));
        let long = "y".repeat(OUTPUT_MAX_CHARS);
        let o = outcome_of(End::TimedOut, long.as_bytes(), false).unwrap();
        assert!(o.truncated);
        assert_eq!(o.output.chars().count(), OUTPUT_MAX_CHARS);
        assert!(o.output.starts_with(TIME_LIMIT));
        assert_eq!(outcome_of(End::Stopped, b"x", false), None);
        let b = result_body(&outcome_of(End::Exit(125), b"", false).unwrap(), 7);
        assert!(b.get("exitCode").is_none());
        assert_eq!(b["durationMs"], 7);
        let b = result_body(&outcome_of(End::Exit(2), b"", false).unwrap(), 7);
        assert_eq!(b["exitCode"], 2);
    }

    #[test]
    fn refusal_texts_are_fixed() {
        assert_eq!(
            bundle_refusal(&BundleRefusal::Fsck("/home/alice/x: bad".into())),
            (
                "refused",
                "the checkpoint bundle was refused: bundle objects fail git fsck".to_string()
            )
        );
        let (s, t) = bundle_refusal(&BundleRefusal::Io("/home/alice/disk full".into()));
        assert_eq!(s, "error");
        assert!(!t.contains("alice"));
        for t in [
            NO_CHECK,
            MARKED,
            OUTSIDE,
            NOT_LISTED,
            DOCKER_FAILED,
            LOCAL_FAILED,
        ] {
            assert!(t.chars().all(|c| !board_refuses(c)) && !t.contains('/'));
        }
    }

    #[test]
    fn a_throwaway_folder_is_removed_without_following_links() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("ck-{}", uuid::Uuid::new_v4().simple()));
        let keep = d.join("keep");
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::write(keep.join("f"), "x").unwrap();
        let run = d.join(format!("{RUN_PREFIX}ab"));
        std::fs::create_dir_all(run.join("tree/locked")).unwrap();
        std::fs::write(run.join("tree/locked/f"), "x").unwrap();
        std::os::unix::fs::symlink(&keep, run.join("tree/link")).unwrap();
        std::fs::set_permissions(
            run.join("tree/locked"),
            std::fs::Permissions::from_mode(0o500),
        )
        .unwrap();
        assert_eq!(remove_leftovers(&d), 1);
        assert!(!run.exists());
        assert!(keep.join("f").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn removing_a_tree_never_changes_the_target_of_a_link_in_it() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("ck-{}", uuid::Uuid::new_v4().simple()));
        // A sibling folder of the issuer's, read-only, that the check links to.
        let theirs = d.join("theirs");
        std::fs::create_dir_all(theirs.join("inner")).unwrap();
        std::fs::write(theirs.join("inner/f"), "keep").unwrap();
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        for p in [theirs.join("inner"), theirs.clone()] {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o500)).unwrap();
        }
        let run = d.join(format!("{RUN_PREFIX}cd"));
        let tree = run.join("tree");
        // Locked folders make the first removal fail, so the folders are opened up.
        std::fs::create_dir_all(tree.join("a/locked")).unwrap();
        std::fs::write(tree.join("a/locked/f"), "x").unwrap();
        std::os::unix::fs::symlink(&theirs, tree.join("a/locked/up")).unwrap();
        std::os::unix::fs::symlink("../../../../theirs", tree.join("a/rel")).unwrap();
        std::fs::set_permissions(
            tree.join("a/locked"),
            std::fs::Permissions::from_mode(0o500),
        )
        .unwrap();
        std::fs::create_dir_all(tree.join("b/hidden")).unwrap();
        std::fs::set_permissions(
            tree.join("b/hidden"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        assert!(remove_tree(&run));
        assert!(!run.exists());
        assert_eq!(mode(&theirs), 0o500);
        assert_eq!(mode(&theirs.join("inner")), 0o500);
        assert_eq!(
            std::fs::read_to_string(theirs.join("inner/f")).unwrap(),
            "keep"
        );
        // A link given as the folder itself is removed, not followed.
        let link = d.join(format!("{RUN_PREFIX}ef"));
        std::os::unix::fs::symlink(&theirs, &link).unwrap();
        assert!(remove_tree(&link));
        assert!(theirs.join("inner/f").exists());
        for p in [theirs.clone(), theirs.join("inner")] {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Piece D step 2: the archive of a checkpoint has plain files and folders only, under
    /// `work/`, owned by the check's ids, owner-only modes, no link followed; `tar` reads it.
    #[test]
    fn the_checkpoint_archive_has_plain_files_only_and_is_measured() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("ck-{}", uuid::Uuid::new_v4().simple()));
        let outside = d.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), "s3cret").unwrap();
        let tree = d.join("tree");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::write(tree.join("sub/f"), vec![1u8; 10_000]).unwrap();
        std::fs::write(tree.join("run.sh"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(tree.join("run.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let long = "n".repeat(150);
        std::fs::write(tree.join(&long), "long").unwrap();
        std::os::unix::fs::symlink(&outside, tree.join("dir-link")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), tree.join("file-link")).unwrap();
        let mut a = Vec::new();
        write_tree_tar(&tree, (4242, 77), &mut a).unwrap();
        assert_eq!(a.len() % 512, 0);
        assert!(!a.windows(6).any(|w| w == b"s3cret"));
        // The archive measures as written; over a smaller limit it is over.
        let n = a.len() as u64;
        assert_eq!(tree_tar_size(&tree, (4242, 77), u64::MAX).unwrap(), Some(n));
        assert_eq!(tree_tar_size(&tree, (4242, 77), n - 1).unwrap(), None);
        // The system's tar reads it: names (relative, under `.`: unpacked into /work), ids
        // and modes as planned, no link.
        let f = d.join("a.tar");
        std::fs::write(&f, &a).unwrap();
        let list = std::process::Command::new("tar")
            .arg("-tf")
            .arg(&f)
            .output()
            .unwrap();
        let names = String::from_utf8_lossy(&list.stdout).to_string();
        let want = format!("./\n./{long}\n./run.sh\n./sub/\n./sub/f\n");
        assert_eq!(names, want);
        let x = d.join("x");
        std::fs::create_dir_all(&x).unwrap();
        let st = std::process::Command::new("tar")
            .arg("-xf")
            .arg(&f)
            .arg("-C")
            .arg(&x)
            .status()
            .unwrap();
        assert!(st.success());
        let mode = |p: &str| {
            std::fs::symlink_metadata(x.join(p))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("sub"), 0o700);
        assert_eq!(mode("run.sh"), 0o700);
        assert_eq!(mode("sub/f"), 0o600);
        assert_eq!(std::fs::read(x.join("sub/f")).unwrap(), vec![1u8; 10_000]);
        assert_eq!(std::fs::read_to_string(x.join(&long)).unwrap(), "long");
        assert!(!x.join("dir-link").exists() && !x.join("file-link").exists());
        // The ids are in the headers (octal, ustar fields).
        assert_eq!(&a[108..116], b"0010222\0");
        assert_eq!(&a[116..124], b"0000115\0");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn leading_docker_warnings_are_dropped_and_later_ones_kept() {
        let w = b"WARNING: The requested image's platform (linux/amd64) does not match\nWARNING: x\nok\nWARNING: mine\n";
        assert_eq!(skip_docker_warnings(w), b"ok\nWARNING: mine\n");
        assert_eq!(skip_docker_warnings(b"WARNING: only"), b"");
        assert_eq!(
            skip_docker_warnings(b"out\nWARNING: x\n"),
            b"out\nWARNING: x\n"
        );
        assert_eq!(skip_docker_warnings(b"WARNING:x\n"), b"WARNING:x\n");
        let o = outcome_of(End::Exit(0), b"WARNING: platform\nok\n", false).unwrap();
        assert_eq!(o.output, "ok\n");
        // A cut tail does not begin with docker's lines: kept as it is.
        let o = outcome_of(End::Exit(0), b"WARNING: late\n", true).unwrap();
        assert_eq!(o.output, "WARNING: late\n");
    }

    #[test]
    fn a_full_folder_ends_as_an_error_with_its_output() {
        let o = outcome_of(End::WorkFull, b"writing\n", false).unwrap();
        assert_eq!((o.state, o.exit_code), ("error", None));
        assert_eq!(o.output, format!("{WORK_FULL}\nwriting\n"));
        assert!(WORK_FULL.chars().all(|c| !board_refuses(c)) && !WORK_FULL.contains('/'));
    }

    /// Piece D fix round: a checkpoint whose archive is over `work_mb` is not run (`WORK_FULL`,
    /// nothing else); one that cannot be read is `LOCAL_FAILED`; one that fits runs.
    #[test]
    fn a_checkpoint_over_work_mb_is_refused_before_the_run() {
        let d = std::env::temp_dir().join(format!("ck-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("big"), vec![b'a'; 4096]).unwrap();
        let n = tree_tar_size(&d, (1, 1), u64::MAX).unwrap().unwrap();
        assert_eq!(refused_before_run(&d, (1, 1), n), None);
        let o = refused_before_run(&d, (1, 1), n - 1).unwrap();
        assert_eq!(
            (o.state, o.exit_code, o.output.as_str()),
            ("error", None, format!("{WORK_FULL}\n").as_str())
        );
        let o = refused_before_run(&d.join("absent"), (1, 1), u64::MAX).unwrap();
        assert_eq!((o.state, o.output.as_str()), ("error", LOCAL_FAILED));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn check_keys_are_stable_per_runner_check_and_op_and_valid_header_text() {
        let a = check_key("claim", "r-1", ("team", 3, 7));
        assert_eq!(a, check_key("claim", "r-1", ("team", 3, 7)));
        for other in [
            check_key("result", "r-1", ("team", 3, 7)),
            check_key("claim", "r-2", ("team", 3, 7)),
            check_key("claim", "r-1", ("team", 3, 8)),
            check_key("claim", "r-1", ("team", 37, 7)),
            check_key("claim", "r-1", ("team3", 7, 7)),
        ] {
            assert_ne!(a, other);
        }
        for k in [a, check_key("result", "", ("팀", -1, i64::MAX))] {
            assert!(!k.is_empty() && k.len() <= 128, "{k}");
            assert!(k.bytes().all(|c| (0x21..=0x7e).contains(&c)), "{k}");
        }
    }

    #[test]
    fn a_claim_key_differs_between_processes_and_stays_within_one() {
        // Two relay processes sharing one token (one runner uid): different claim keys for the
        // same check, so the server does not replay one's 2xx to the other.
        let (s1, s2) = (process_salt(), process_salt());
        assert_ne!(s1, s2);
        assert!(
            s1.len() == 32 && s1.bytes().all(|c| c.is_ascii_hexdigit()),
            "{s1}"
        );
        let at = ("team", 3, 7);
        let k1 = claim_key("r-1", &s1, at);
        assert_ne!(k1, claim_key("r-1", &s2, at));
        // The same process: the same key on every send.
        assert_eq!(k1, claim_key("r-1", &s1, at));
        assert_ne!(k1, claim_key("r-1", &s1, ("team", 3, 8)));
        assert_ne!(k1, claim_key("r-2", &s1, at));
        assert!(
            k1.starts_with("cosmea-check-claim-") && k1.len() <= 128,
            "{k1}"
        );
        assert!(k1.bytes().all(|c| (0x21..=0x7e).contains(&c)), "{k1}");
        // The result key has no process part.
        assert_eq!(
            check_key("result", "r-1", at),
            check_key("result", "r-1", at)
        );
        assert_ne!(k1, check_key("claim", "r-1", at));
    }

    /// A local server answering every request 503 on a connection of its own; the number of
    /// requests it got.
    async fn always_503() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = n.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 8192];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
            }
        });
        (origin, n)
    }

    #[tokio::test]
    async fn a_resend_stops_once_the_runner_stops() {
        let token = Token::new(format!("cosmea_abcdefgh_{}", "a".repeat(52)));
        let body = json!({});
        // Stopping already: one send only (not 6 over 31 s).
        let (origin, n) = always_503().await;
        let api = Api::new(&origin).unwrap();
        let (tx, rx) = watch::channel(true);
        let r = post_keyed(&api, &token, "/x", &body, "k", Resend::long(rx)).await;
        assert_eq!(r.unwrap().status.as_u16(), 503);
        assert_eq!(n.load(Ordering::SeqCst), 1);
        // The stop comes during the first pause (1 s): no second send.
        let (origin, n) = always_503().await;
        let api = Api::new(&origin).unwrap();
        tx.send_replace(false);
        let rx = tx.subscribe();
        let flip = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            tx.send_replace(true);
        });
        post_keyed(&api, &token, "/x", &body, "k", Resend::long(rx))
            .await
            .unwrap();
        flip.await.unwrap();
        assert_eq!(n.load(Ordering::SeqCst), 1);
        // The short resend (a claim, a result inside the relay's loop): 3 sends.
        let (origin, n) = always_503().await;
        let api = Api::new(&origin).unwrap();
        post_keyed(&api, &token, "/x", &body, "k", Resend::short())
            .await
            .unwrap();
        assert_eq!(n.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn only_no_answer_a_5xx_or_in_progress_is_sent_again() {
        let r = |s: u16, e: &str| {
            Ok(Reply {
                status: reqwest::StatusCode::from_u16(s).unwrap(),
                retry_after: None,
                body: json!({ "error": e }),
            })
        };
        assert!(send_again(&Err("cannot connect".into())));
        assert!(send_again(&r(502, "")));
        assert!(send_again(&r(409, "in_progress")));
        assert!(!send_again(&r(409, "conflict")));
        assert!(!send_again(&r(200, "")));
        assert!(!send_again(&r(422, "idempotency_key_reused")));
        assert!(!send_again(&r(429, "")));
    }

    #[test]
    fn a_result_is_sent_for_about_half_a_minute_and_a_claim_briefly() {
        let ms = Duration::from_millis;
        let s = Duration::from_secs;
        // The claim: 3 sends, 0.5 s then 1 s (the relay's next pass sends it again anyway).
        assert_eq!(resend_pauses(KEYED_TRIES, KEYED_PAUSE), vec![ms(500), s(1)]);
        // The result: 6 sends, doubling pauses, 31 s in all.
        let p = resend_pauses(RESULT_TRIES, RESULT_PAUSE);
        assert_eq!(p, vec![s(1), s(2), s(4), s(8), s(16)]);
        assert_eq!(p.iter().sum::<Duration>(), s(31));
        assert!(resend_pauses(1, s(1)).is_empty() && resend_pauses(0, s(1)).is_empty());
    }

    #[test]
    fn a_check_is_refused_only_without_a_configured_check() {
        assert_eq!(way_of(false, true), Way::Refuse);
        assert_eq!(way_of(false, false), Way::Refuse);
        // Configured, but checks are off on this runner (its ids unknown): left unclaimed.
        assert_eq!(way_of(true, false), Way::Leave);
        assert_eq!(way_of(true, true), Way::Run);
    }
}
