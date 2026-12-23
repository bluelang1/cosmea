//! Workers: one agent program driven by the runner (stage M2b: Claude Code; the interface is
//! what M2d's pool and M2f's Codex build on).
//!
//! A [`Product`] starts a [`Worker`] *warm*: the process runs and has been given no message, so
//! it has cost nothing yet (measured for Claude Code: the warm worker spike research notes,
//! not in this repository).
//! The runner writes the brief with [`Worker::send`]; every turn ends with one
//! [`Event::TurnDone`] carrying the turn's own token numbers. [`Worker::close_input`] lets the
//! program end by itself; [`Worker::kill`] ends its whole process group at once.
//!
//! - [`claude`]: Claude Code (`claude -p` with stream-json on stdin and stdout).
//! - [`fake`]: an in-process product for tests of everything above the worker.

pub mod claude;
pub mod fake;

use std::path::PathBuf;

use tokio::sync::mpsc;

pub use crate::runner::usage::{Meter, Usage};

/// What a worker reports.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A turn ended (Claude Code: the `result` event). `ok` is false when the program says
    /// the turn failed; `text` is its final answer (agent output, capped; never logged as is).
    TurnDone {
        ok: bool,
        text: String,
        /// The turn's tokens, every model together (`meter.sum()`).
        usage: Usage,
        model: Option<String>,
        /// The turn's tokens per model, merged from the stream's messages and the result by
        /// the rule in `worker::claude` (stage M2e).
        meter: Meter,
        /// The program's running total for the process (Claude Code's `modelUsage`): a floor
        /// for the attempt, never added to it.
        cumulative: Meter,
        /// Calls the program refused this turn (`permission_denials`).
        denied: Vec<Denial>,
        /// The product said its usage limit is reached (stage M2d).
        limited: Option<Limit>,
    },
    /// A line of output that is not the turn's end (stage M2e): the worker is alive. With
    /// `Some`, the current turn's tokens so far (per model, deduplicated; they only grow).
    Progress(Option<Meter>),
    /// The model the main loop runs on, as the program says (`system/init`, its messages),
    /// when it is first seen or changes (stage M2e; the runner prices a configured alias by it).
    Model(String),
    /// The process ended. `detail` is the end of its stderr (cleaned, capped).
    Exited { code: Option<i32>, detail: String },
    /// Something went wrong reading it (a line too long, …); the worker is killed.
    Error(String),
}

/// A usage limit the product reported: no more work for it until `resets_at` (Unix seconds,
/// when the product said; else the runner's default backoff).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    pub resets_at: Option<i64>,
}

/// One call the agent program refused (from its own report; its input is agent output).
#[derive(Debug, Clone, PartialEq)]
pub struct Denial {
    pub tool: String,
    /// The program's id of the call (`tool_use_id`): the hook's record of the same call has it.
    pub id: Option<String>,
    pub input: serde_json::Value,
}

/// How to start one worker.
#[derive(Debug, Clone)]
pub struct StartSpec {
    /// The task's worktree.
    pub cwd: PathBuf,
    /// Added to the product's own short allowlist (the worker key and socket). Never the
    /// runner's token.
    pub env: Vec<(String, String)>,
    /// The generated MCP configuration (the per-worker `cosmea worker-mcp` only).
    pub mcp_config: PathBuf,
    /// The worker rules (appended to the program's system prompt).
    pub rules_file: PathBuf,
    /// The session id, chosen by the runner.
    pub session_id: String,
    /// The generated settings (the permission profile rendered for the product; written 0600
    /// in the task's private directory, removed after the run). None: refused by products
    /// that need one.
    pub settings_file: Option<PathBuf>,
    /// Stage M3k: the closed tool list (a `none` workspace, and write-only since C-W3): the
    /// product offers only the file tools (its other built-in tools do not exist for the
    /// agent), no slash commands, and reads no memory file. Jobs set it only through
    /// [`StartSpec::for_profile`], with the matching environment.
    pub closed: bool,
}

impl StartSpec {
    /// Stage M4j C-W3: the one way a job builds a worker's start: the closed tool list flag
    /// and its environment (no memory files) both come from `profile.closed`, so a closed
    /// profile (`none`, write-only) can never start with the full tool set or the memory
    /// files on. `env` is the job's own (the socket); the closed pair is appended after it.
    pub fn for_profile(
        profile: &crate::runner::profile::Profile,
        cwd: PathBuf,
        mut env: Vec<(String, String)>,
        mcp_config: PathBuf,
        rules_file: PathBuf,
        session_id: String,
        settings_file: Option<PathBuf>,
    ) -> StartSpec {
        env.extend(claude::closed_env(profile));
        StartSpec {
            cwd,
            env,
            mcp_config,
            rules_file,
            session_id,
            settings_file,
            closed: profile.closed,
        }
    }

    /// Stage M4h step 5: another account's task (`foreign`) never loads a `CLAUDE.md` or other
    /// memory file: every entry of [`claude::ENV_SCRATCH`]'s names is replaced by exactly one
    /// `=1` (it already is set for the closed profiles foreign tasks get today; this keeps it
    /// if that changes). It stops memory files only: repository skills, agents and commands
    /// are kept out by the closed profile's flags, not by this. An own task is left as it is:
    /// its repository's `CLAUDE.md` is the owner's own instructions and stays loaded unless
    /// the profile is closed.
    pub fn foreign(mut self, foreign: bool) -> StartSpec {
        if foreign {
            for (k, v) in claude::ENV_SCRATCH {
                self.env.retain(|(a, _)| a != k);
                self.env.push((k.to_string(), v.to_string()));
            }
        }
        self
    }
}

/// An agent product.
pub trait Product: Send + Sync {
    /// The product name as tasks and presence call it (`claude`).
    fn name(&self) -> &str;
    /// The model the runner's settings chose, if any.
    fn model(&self) -> Option<String>;
    /// Check that the program is here and new enough; its version. Blocking (runs it).
    fn check(&self) -> Result<String, String>;
    /// The permission profile as this product's settings file: (file name, contents). `hook`
    /// is the pre-tool hook program and its arguments. None: the product takes no file.
    fn settings(
        &self,
        profile: &crate::runner::profile::Profile,
        hook: &[String],
    ) -> Option<(String, String)> {
        let _ = (profile, hook);
        None
    }
    /// Start a warm worker.
    fn start(&self, spec: StartSpec) -> Result<Worker, String>;
    /// Stage M4l C-R4: start the issuer's read-only security review worker (`Read`, `Glob`,
    /// `Grep` only, no slash commands, no memory files). A product that cannot: Err, and the
    /// result is held for a person (never landed).
    fn start_review(&self, spec: StartSpec) -> Result<Worker, String> {
        let _ = spec;
        Err("this product does not run security reviews".into())
    }
    /// Stage M4h step 1: the container its workers run in (None: on the host).
    fn container(&self) -> Option<&crate::runner::isolation::ContainerSpec> {
        None
    }
    /// Stage M4h step 2: start a container worker on `transport` (its run volume mounted; the
    /// transport is torn down after the container's confirmed removal, and the worker's
    /// [`Worker::wait_removed`] says true only when that succeeded too). A product without
    /// containers refuses.
    fn start_contained(
        &self,
        spec: StartSpec,
        transport: std::sync::Arc<crate::runner::transport::Transport>,
    ) -> Result<Worker, String> {
        let _ = (spec, transport);
        Err("this product does not run workers in containers".into())
    }
}

/// A running worker.
pub struct Worker {
    input: Option<mpsc::UnboundedSender<String>>,
    pub events: mpsc::UnboundedReceiver<Event>,
    killer: Box<dyn Fn() + Send + Sync>,
    pub pid: Option<u32>,
    exited: bool,
    /// Stage M4h: the worker's container: whether its removal is confirmed (None: not yet
    /// known) and how long to wait for that answer. None: no container (on the host).
    removal: Option<(
        tokio::sync::watch::Receiver<Option<bool>>,
        std::time::Duration,
    )>,
}

impl Worker {
    pub fn new(
        input: mpsc::UnboundedSender<String>,
        events: mpsc::UnboundedReceiver<Event>,
        killer: Box<dyn Fn() + Send + Sync>,
        pid: Option<u32>,
    ) -> Worker {
        Worker {
            input: Some(input),
            events,
            killer,
            pid,
            exited: false,
            removal: None,
        }
    }

    /// Stage M4h: the worker runs in a container; `removal` says when it is confirmed gone.
    pub fn with_removal(
        mut self,
        removal: tokio::sync::watch::Receiver<Option<bool>>,
        limit: std::time::Duration,
    ) -> Worker {
        self.removal = Some((removal, limit));
        self
    }

    /// Whether nothing of the worker can still write into its worktree: always on the host
    /// (its process group is killed); in a container, once its removal is confirmed. Waits
    /// without blocking the runtime, at most the removal's own limit; false: not confirmed
    /// (the caller must not commit; removal goes on in the background).
    pub async fn wait_removed(&self) -> bool {
        let Some((rx, limit)) = &self.removal else {
            return true;
        };
        let mut rx = rx.clone();
        let answer = tokio::time::timeout(*limit, async {
            rx.wait_for(|v| v.is_some())
                .await
                .ok()
                .map(|v| *v == Some(true))
        })
        .await;
        matches!(answer, Ok(Some(true)))
    }

    /// The runner saw [`Event::Exited`]: dropping the worker kills nothing.
    pub fn mark_exited(&mut self) {
        self.exited = true;
    }

    /// Give the worker a user message (a new turn).
    pub fn send(&self, text: &str) -> Result<(), String> {
        self.input
            .as_ref()
            .ok_or("the worker's input is closed")?
            .send(text.to_string())
            .map_err(|_| "the worker no longer reads its input".to_string())
    }

    /// Close its input: the program ends by itself after the current turn.
    pub fn close_input(&mut self) {
        self.input = None;
    }

    /// End the process group now.
    pub fn kill(&self) {
        (self.killer)()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if !self.exited {
            (self.killer)()
        }
    }
}

/// A random hex string of `bytes` bytes (from the system's random source; no `rand` crate).
pub fn random_hex(bytes: usize) -> Result<String, String> {
    use std::io::Read;
    let mut b = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| format!("cannot read random bytes: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// A version 4 UUID from the system's random source.
pub fn uuid_v4() -> Result<String, String> {
    let h = random_hex(16)?;
    let mut b: Vec<u8> = (0..16)
        .map(|i| u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).unwrap_or(0))
        .collect();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let s: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &s[0..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..32]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uuid_has_the_v4_shape() {
        let u = uuid_v4().unwrap();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(u, uuid_v4().unwrap());
    }

    #[test]
    fn usage_adds_up() {
        let mut a = Usage {
            input: 1,
            output: 2,
            cache_read: 3,
            cache_write: 4,
        };
        a.add(&a.clone());
        assert_eq!(a.total(), 20);
    }
}
