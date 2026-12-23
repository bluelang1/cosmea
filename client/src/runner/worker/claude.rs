//! Claude Code as a worker product.
//!
//! ```text
//! claude -p --input-format stream-json --output-format stream-json --verbose
//!        --permission-mode dontAsk --setting-sources "" --strict-mcp-config
//!        --mcp-config <file> --session-id <uuid> --append-system-prompt-file <rules>
//!        [--model <model>]
//! cwd = the task's worktree; env = ENV_ALLOW from the runner's environment + the worker key
//! ```
//!
//! Stdin takes one JSON object per line (`{"type":"user","message":{"role":"user","content":
//! "<text>"},"parent_tool_use_id":null}`); stdout gives one JSON event per line and exactly
//! one `result` event per turn. Closing stdin ends the process (exit 0). The child runs in its
//! own process group; a kill ends the group. Every line is read with a cap.
//! Minimum version: [`MIN_VERSION`] (headless runs start in manual mode from there on).

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, Once};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use super::{Denial, Event, Limit, Meter, Product, StartSpec, Usage, Worker};
use crate::credentials::{ENV_DIR, ENV_WORKER};
use crate::runner::isolation::{self, ContainerSpec, Isolation};
use crate::runner::log::Log;
use crate::runner::profile::Profile;
use crate::runner::usage::{model_name, UNKNOWN};

pub const MIN_VERSION: (u64, u64, u64) = (2, 1, 302);
/// The longest stdout line read (a `result` with a long answer fits).
pub const MAX_LINE: usize = 8 * 1024 * 1024;
/// The longest final answer kept from a `result` event.
pub const MAX_RESULT_TEXT: usize = 16 * 1024;
/// How much of stderr is kept for the exit message.
pub const STDERR_TAIL: usize = 2048;
/// Most `permission_denials` entries read from one result.
pub const MAX_DENIALS: usize = 100;

/// Variables passed through from the runner's environment, by exact name: what a shell and
/// `claude` need to run and to find the user's own sign-in. Nothing else (the runner's
/// environment can hold anything, and the token is never in it anyway).
pub const ENV_ALLOW: [&str; 12] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TERM",
    "CLAUDE_CONFIG_DIR",
    "XDG_CONFIG_HOME",
];

/// Allowed without asking for every worker (M2c adds the repository's command prefixes):
/// read, edit and write files inside the worktree (`./` is the working directory) and its own
/// MCP server. Never a bare `Bash` (a unit test fails if one appears).
pub const BASE_ALLOW: [&str; 4] = ["Read(./**)", "Edit(./**)", "Write(./**)", "mcp__cosmea"];

/// Refused outright (deny wins over allow): the network tools and the worktree's `.git` (a
/// file pointing into the user's real repository).
pub const BASE_DENY: [&str; 8] = [
    "WebFetch",
    "WebSearch",
    "Read(./.git)",
    "Read(./.git/**)",
    "Edit(./.git)",
    "Edit(./.git/**)",
    "Write(./.git)",
    "Write(./.git/**)",
];

/// With a shell: never-approvable commands also refused by rule (the hook refuses them first;
/// this holds if the hook is ever skipped).
pub const SHELL_DENY: [&str; 12] = [
    "Bash(git push)",
    "Bash(git push *)",
    "Bash(git *)",
    "Bash(sudo *)",
    "Bash(curl *)",
    "Bash(wget *)",
    "Bash(ssh *)",
    "Bash(scp *)",
    "Bash(rsync *)",
    "Bash(nc *)",
    "Bash(sh *)",
    "Bash(bash *)",
];

/// Deny rules for one path outside the worktree (absolute: `//path`).
pub fn deny_path_rules(dir: &std::path::Path) -> Vec<String> {
    let d = dir.display().to_string();
    let d = d.trim_end_matches('/');
    let mut out = Vec::new();
    for t in ["Read", "Edit", "Write"] {
        out.push(format!("{t}(/{d})"));
        out.push(format!("{t}(/{d}/**)"));
    }
    out
}

/// A word for `sh -c` (the hook command line): single quotes, `'` as `'\''`.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The `--settings` file for `profile` (pure; snapshot-tested): permission rules, the
/// sandbox and the `PreToolUse` hook that asks the runner (`hook` is the program and its
/// arguments, `cosmea worker-hook`).
pub fn render_settings(profile: &Profile, hook: &[String]) -> Value {
    let (allow, mut deny) = tool_rules(profile);
    // The shell may read nothing in the home directory but the worktree and the re-allowed
    // paths (measured: denyRead of the home with allowRead inside it works, and a denyRead
    // inside an allowRead wins); credential places stay denied explicitly.
    let mut deny_read: Vec<String> = profile
        .home
        .iter()
        .map(|h| h.display().to_string())
        .collect();
    let mut allow_read: Vec<String> = vec![profile.worktree.display().to_string()];
    allow_read.extend(profile.read_allow.iter().map(|p| p.display().to_string()));
    for p in profile.credentials.iter().chain(&profile.deny_read) {
        deny.extend(deny_path_rules(p));
        deny_read.push(p.display().to_string());
    }
    json!({
        "permissions": {
            "allow": allow,
            "deny": deny,
            "disableBypassPermissionsMode": "disable",
        },
        "sandbox": {
            "enabled": true,
            "allowUnsandboxedCommands": false,
            "failIfUnavailable": true,
            "filesystem": {
                "denyRead": deny_read,
                "allowRead": allow_read,
                "denyWrite": profile.deny_write.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            },
            "network": {
                "allowedDomains": profile.domains,
                "strictAllowlist": true,
            },
        },
        "hooks": hooks_value(hook),
    })
}

/// Stage M4h step 1: the settings for a worker inside a container (pure; snapshot-tested).
/// The same tool allow and deny rules, the same hook (`hook` holds in-container paths), no
/// host path at all (the host's path rules name places the container does not have), and
/// Claude Code's own sandbox **off**: it cannot start inside a default container (Docker's
/// seccomp profile blocks the user namespaces bubblewrap needs; measured in
/// the container spike research notes M13-M15, not in this repository), so the container is
/// the boundary.
pub fn render_settings_container(profile: &Profile, hook: &[String]) -> Value {
    let (allow, deny) = tool_rules(profile);
    json!({
        "permissions": {
            "allow": allow,
            "deny": deny,
            "disableBypassPermissionsMode": "disable",
        },
        "sandbox": {
            "enabled": false,
        },
        "hooks": hooks_value(hook),
    })
}

/// The hook inside a container: the image's cosmea and the mounted key file. Empty when the
/// runner has no hook.
pub fn container_hook(hook: &[String]) -> Vec<String> {
    if hook.is_empty() {
        return Vec::new();
    }
    vec![
        crate::runner::isolation::COSMEA_IN_IMAGE.into(),
        "worker-hook".into(),
        "--key-file".into(),
        crate::runner::isolation::KEY_FILE.into(),
    ]
}

/// The tool rules of every worker: (allow, deny) before any path rule.
fn tool_rules(profile: &Profile) -> (Vec<String>, Vec<String>) {
    let mut allow: Vec<String> = BASE_ALLOW.iter().map(|s| s.to_string()).collect();
    for c in &profile.commands {
        let c = c.join(" ");
        allow.push(format!("Bash({c})"));
        allow.push(format!("Bash({c} *)"));
    }
    let mut deny: Vec<String> = BASE_DENY.iter().map(|s| s.to_string()).collect();
    if profile.shell {
        deny.extend(SHELL_DENY.iter().map(|s| s.to_string()));
    } else if profile.closed {
        // Stage M3k: the closed tool list (`none`, and write-only since C-W3): every tool
        // that runs or watches commands.
        deny.extend(
            crate::runner::profile::SHELL_TOOLS
                .iter()
                .map(|s| s.to_string()),
        );
    } else {
        deny.push("Bash".into());
    }
    (allow, deny)
}

/// The `PreToolUse` hook (every tool; a failing hook blocks the call).
fn hooks_value(hook: &[String]) -> Value {
    let command = hook
        .iter()
        .map(|w| sh_quote(w))
        .collect::<Vec<_>>()
        .join(" ");
    json!({
        "PreToolUse": [{
            "matcher": "*",
            "hooks": [{
                "type": "command",
                "command": command,
                "timeout": HOOK_TIMEOUT_SECS,
                "onFailure": "block",
            }],
        }],
    })
}

/// The generated settings file's name in the task's private directory.
pub const SETTINGS_FILE: &str = "settings.json";

/// How long the agent program waits for the hook (the hook itself gives up sooner).
pub const HOOK_TIMEOUT_SECS: u64 = 30;

/// Stage M3k: the built-in tools a closed job's program offers (`none`, and write-only since
/// C-W3) (`--tools`, Claude Code 2.1.332:
/// "Built-in tools to make available: \"\" for none, \"default\" for the default set, or
/// tool names").
pub const SCRATCH_TOOLS: [&str; 6] = ["Read", "Edit", "Write", "Glob", "Grep", "TodoWrite"];

/// Stage M4l C-R4: the built-in tools the issuer's security review worker is offered (read
/// only: no edit, no write, no shell).
pub const REVIEW_TOOLS: [&str; 3] = ["Read", "Glob", "Grep"];

/// Stage M3k: set for a closed job only (`none`, and write-only since C-W3: a repository's own
/// `CLAUDE.md` is data, never loaded as instructions): the program loads no CLAUDE.md or other
/// memory file (Claude Code 2.1.332's memory loader returns nothing when it is set).
pub const ENV_SCRATCH: [(&str, &str); 1] = [("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")];

/// Stage M4j C-W3: what `profile` adds to the worker's environment: [`ENV_SCRATCH`] under the
/// closed tool list (`none` and write-only), nothing otherwise. Used only by
/// [`StartSpec::for_profile`], which sets [`StartSpec::closed`] from the same field.
pub fn closed_env(profile: &Profile) -> Vec<(String, String)> {
    if profile.closed {
        ENV_SCRATCH
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    } else {
        Vec::new()
    }
}

/// Set for every worker, on the host and in a container: no update checks or other traffic the
/// task does not need, and the marker that makes `cosmea` refuse this computer's sign-in.
pub const ENV_SET: [(&str, &str); 3] = [
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ("DISABLE_AUTOUPDATER", "1"),
    (ENV_WORKER, "1"),
];

/// Never in a worker's environment, whoever asks: the names that lead to a secure store or to
/// this computer's sign-in, and the marker with any other value than [`ENV_SET`]'s.
pub const ENV_NEVER: [&str; 7] = [
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "GNOME_KEYRING_CONTROL",
    "GNOME_KEYRING_PID",
    crate::token_store::ENV_MODE,
    ENV_DIR,
    ENV_WORKER,
];

#[derive(Debug, Clone)]
pub struct ClaudeCode {
    /// The program (`claude` from PATH by default).
    pub command: PathBuf,
    /// Arguments put before the product's own (tests run a stand-in as `sh <script>`).
    pub launcher_args: Vec<String>,
    pub model: Option<String>,
    /// Stage M4h step 1: on the host (default) or in a container per worker.
    pub isolation: Isolation,
}

impl ClaudeCode {
    pub fn new(command: Option<PathBuf>, model: Option<String>) -> ClaudeCode {
        ClaudeCode {
            command: command.unwrap_or_else(|| PathBuf::from("claude")),
            launcher_args: Vec::new(),
            model,
            isolation: Isolation::Host,
        }
    }

    /// The arguments for `spec` (pure; tested).
    pub fn args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = self.launcher_args.clone();
        a.extend(self.product_args(spec));
        a
    }

    /// Stage M4l C-R4: the arguments of a security review worker for `spec` (pure; tested):
    /// the closed command line with the tool list narrowed to [`REVIEW_TOOLS`] (`--tools
    /// Read,Glob,Grep --disable-slash-commands`, `--setting-sources ""`, `--strict-mcp-config`).
    pub fn review_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut s = spec.clone();
        s.closed = true;
        let mut a = self.args(&s);
        if let Some(i) = a.iter().position(|x| x == "--tools") {
            if let Some(v) = a.get_mut(i + 1) {
                *v = REVIEW_TOOLS.join(",");
            }
        }
        a
    }

    /// The product's own arguments (no launcher).
    fn product_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a: Vec<String> = Vec::new();
        a.extend(
            [
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                // Stage M2e: the API's streaming events, for each message's final output
                // count before the turn's result (see `TurnMeter`).
                "--include-partial-messages",
                "--permission-mode",
                "dontAsk",
                "--setting-sources",
                "",
                "--strict-mcp-config",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        if let Some(f) = &spec.settings_file {
            a.push("--settings".into());
            a.push(f.display().to_string());
        }
        if spec.closed {
            // Stage M3k: only these built-in tools exist (MCP tools are not built-in and stay
            // reachable); no skills or slash commands. The settings' deny rules and the hook
            // remain the second layer.
            a.push("--tools".into());
            a.push(SCRATCH_TOOLS.join(","));
            a.push("--disable-slash-commands".into());
        }
        a.push("--mcp-config".into());
        a.push(spec.mcp_config.display().to_string());
        a.push("--session-id".into());
        a.push(spec.session_id.clone());
        a.push("--append-system-prompt-file".into());
        a.push(spec.rules_file.display().to_string());
        if let Some(m) = &self.model {
            a.push("--model".into());
            a.push(m.clone());
        }
        a
    }
}

/// The child's whole environment: allowed names from `parent`, the fixed settings, then
/// `extra`; nothing of [`ENV_NEVER`] from either (pure; tested).
pub fn child_env(
    parent: impl IntoIterator<Item = (String, String)>,
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    let never = |k: &str| ENV_NEVER.contains(&k);
    let mut out: Vec<(String, String)> = parent
        .into_iter()
        .filter(|(k, _)| ENV_ALLOW.contains(&k.as_str()) && !never(k))
        .collect();
    out.sort();
    out.extend(ENV_SET.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    out.extend(extra.iter().filter(|(k, _)| !never(k)).cloned());
    out
}

/// `2.1.325 (Claude Code)` → (2, 1, 325).
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let first = s.split_whitespace().next()?;
    let mut it = first.split('.').map(|p| p.parse::<u64>().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

/// The stdin line for a user message.
pub fn user_line(text: &str) -> String {
    json!({
        "type": "user",
        "message": { "role": "user", "content": text },
        "parent_tool_use_id": null,
    })
    .to_string()
}

/// A sane reset time (Unix seconds; milliseconds are converted): within a week from now.
fn reset_time(n: i64) -> Option<i64> {
    let n = if n > 100_000_000_000 { n / 1000 } else { n };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (n > now && n <= now + 7 * 24 * 3600).then_some(n)
}

/// A `rate_limit_event` that says the usage limit is reached (`rate_limit_info.status`
/// `rejected`), with its reset time (`resetsAt`) when given. Warnings are not limits.
pub fn rate_limit_of(v: &Value) -> Option<Limit> {
    if v["type"].as_str() != Some("rate_limit_event") {
        return None;
    }
    let info = &v["rate_limit_info"];
    if info["status"].as_str() != Some("rejected") {
        return None;
    }
    Some(Limit {
        resets_at: info["resetsAt"].as_i64().and_then(reset_time),
    })
}

/// The message Claude Code puts in an API-error result when the subscription's usage limit
/// is reached: exactly `Claude AI usage limit reached|<reset time>`.
const LIMIT_MESSAGE: &str = "Claude AI usage limit reached|";

/// A failed `result` that is a usage limit, from signals the model cannot write: HTTP 429 from
/// the API (`api_error_status`), or an API-error result (`subtype` `success` with `is_error`,
/// whose `result` is the program's error, not the model's answer) that is exactly the limit
/// message. Text anywhere else (a failed turn's answer, tool output) never counts.
fn result_limit(v: &Value, ok: bool) -> Option<Limit> {
    if ok {
        return None;
    }
    if v["api_error_status"].as_i64() == Some(429) {
        return Some(Limit { resets_at: None });
    }
    let api_error =
        v["subtype"].as_str() == Some("success") && v["is_error"].as_bool() == Some(true);
    let at = v["result"]
        .as_str()
        .and_then(|t| t.trim().strip_prefix(LIMIT_MESSAGE))
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<i64>().ok())?;
    api_error.then(|| Limit {
        resets_at: reset_time(at),
    })
}

/// Most distinct message ids kept per turn; messages past it are added without
/// deduplication (counting too much, never too little).
pub const MAX_MESSAGES: usize = 100_000;

/// The current turn's tokens as the stream shows them (stage M2e).
///
/// **The rule.** Measured with Claude Code 2.1.325 (2026-11-25): an `assistant` event repeats
/// its message's usage *as it stood when the message started* (output 8 where the message's
/// final count was 37), so `assistant` events never reach the final output. The worker
/// therefore runs with `--include-partial-messages`, which adds `stream_event` lines (the API's
/// own streaming events, each with `api_message_id`): `message_start` carries the message's
/// model and its input and cache numbers, `message_delta` its **final** output count (and the
/// input and cache again) when the message ends. Per message id:
///
/// - every usage seen (`message_start`, `message_delta`, `assistant`) is merged taking the
///   larger number of each kind: a message counts once, and nothing seen later lowers it;
/// - while a message is still streaming (no `message_delta` yet) its output is at least the
///   bytes of text, tool input and thinking streamed so far divided by 3 (an estimate for the
///   budget check and for a worker stopped mid-message; replaced by the measured count when it
///   arrives).
///
/// At the turn's `result`: per model and kind the larger of the messages and
/// `model_usage_since_last_result`; main-loop `usage` above that goes to the main loop's model
/// (from `system/init` or its own messages; else the configured model; else `unknown`, which
/// has no price). `modelUsage` (a running total for the process) is never added, only passed on
/// as a floor; `total_cost_usd` and `costUSD` are ignored.
#[derive(Debug, Default)]
pub struct TurnMeter {
    messages: std::collections::HashMap<String, Msg>,
    /// Messages without an id, and past [`MAX_MESSAGES`].
    loose: Meter,
    /// The main loop's model as the stream says (`system/init`, its messages).
    main_model: Option<String>,
    /// The model the runner's settings chose (a fallback).
    configured: Option<String>,
    /// The main model last announced as [`Event::Model`].
    announced: Option<String>,
}

#[derive(Debug, Default)]
struct Msg {
    model: String,
    measured: Usage,
    /// Bytes streamed while it has not ended.
    streamed: u64,
    ended: bool,
}

impl Msg {
    fn usage(&self) -> Usage {
        let mut u = self.measured;
        if !self.ended {
            let est = (self.streamed / 3).min(crate::runner::usage::MAX_REPORTED as u64) as i64;
            u.output = u.output.max(est);
        }
        u
    }
}

impl TurnMeter {
    /// The main loop's model when it is new since the last call.
    pub fn new_main_model(&mut self) -> Option<String> {
        let m = self.main_model.clone().filter(|m| m != UNKNOWN)?;
        if self.announced.as_ref() == Some(&m) {
            return None;
        }
        self.announced = Some(m.clone());
        Some(m)
    }

    pub fn new(configured: Option<String>) -> TurnMeter {
        TurnMeter {
            configured: configured.map(|m| model_name(&m)),
            ..TurnMeter::default()
        }
    }

    fn msg(&mut self, id: Option<&str>, model: &str) -> Option<&mut Msg> {
        let id = id.filter(|i| !i.is_empty() && i.len() <= 256)?;
        if !self.messages.contains_key(id) && self.messages.len() >= MAX_MESSAGES {
            return None;
        }
        let m = self.messages.entry(id.to_string()).or_default();
        if m.model.is_empty() || (m.model == UNKNOWN && model != UNKNOWN) {
            m.model = model.to_string();
        }
        Some(m)
    }

    /// One line of the stream: the turn so far when it changed the numbers, else None.
    pub fn line(&mut self, v: &Value) -> Option<Meter> {
        let main = v["parent_tool_use_id"].is_null();
        match v["type"].as_str() {
            Some("system") if v["subtype"] == "init" => {
                if let Some(m) = v["model"].as_str() {
                    self.main_model = Some(model_name(m));
                }
                None
            }
            Some("assistant") => {
                let msg = &v["message"];
                if !msg["usage"].is_object() {
                    return None;
                }
                let model = model_name(msg["model"].as_str().unwrap_or(""));
                self.usage(msg["id"].as_str(), &model, &msg["usage"], main, false);
                Some(self.meter())
            }
            Some("stream_event") => {
                let ev = &v["event"];
                let id = v["api_message_id"]
                    .as_str()
                    .or_else(|| ev["message"]["id"].as_str());
                match ev["type"].as_str() {
                    Some("message_start") => {
                        let model = model_name(ev["message"]["model"].as_str().unwrap_or(""));
                        self.usage(id, &model, &ev["message"]["usage"], main, false);
                        Some(self.meter())
                    }
                    Some("message_delta") => {
                        self.usage(id, UNKNOWN, &ev["usage"], main, true);
                        Some(self.meter())
                    }
                    Some("content_block_delta") => {
                        let d = &ev["delta"];
                        let n = ["text", "partial_json", "thinking"]
                            .iter()
                            .filter_map(|k| d[*k].as_str())
                            .map(|t| t.len() as u64)
                            .sum::<u64>();
                        if n == 0 {
                            return None;
                        }
                        let m = self.msg(id, UNKNOWN)?;
                        if m.ended {
                            return None;
                        }
                        m.streamed = m.streamed.saturating_add(n);
                        Some(self.meter())
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Merge `usage` into message `id` (larger wins); `end`: its final count came.
    fn usage(&mut self, id: Option<&str>, model: &str, usage: &Value, main: bool, end: bool) {
        let u = Usage::from_json(usage);
        let known = self.msg(id, model).map(|m| m.model.clone());
        let model = match known {
            Some(k) => {
                if let Some(m) = self.msg(id, model) {
                    m.measured = m.measured.max(&u);
                    m.ended |= end;
                }
                k
            }
            None => {
                self.loose.add_usage(model, &u);
                self.loose.requests = self.loose.requests.saturating_add(1);
                model.to_string()
            }
        };
        if main && model != UNKNOWN {
            self.main_model = Some(model);
        }
    }

    /// The turn so far: every message once (its largest numbers), per model.
    pub fn meter(&self) -> Meter {
        let mut m = self.loose.clone();
        for msg in self.messages.values() {
            let name = if msg.model.is_empty() {
                UNKNOWN
            } else {
                &msg.model
            };
            m.add_usage(name, &msg.usage());
        }
        m.requests = m.requests.saturating_add(self.messages.len() as u64);
        m
    }

    /// The `result` event: (the turn's tokens by the rule above, the process's running total,
    /// the turn's model). The turn starts over (the configured model stays).
    pub fn finish(&mut self, v: &Value) -> (Meter, Meter, Option<String>) {
        let msgs = self.meter();
        let since = Meter::from_model_map(&v["model_usage_since_last_result"]);
        let cumulative = Meter::from_model_map(&v["modelUsage"]);
        // The main loop's model; never "the first key" of a map (that is alphabetical): the
        // stream's, else the one model of the result's maps, else the configured one.
        let only = |m: &Value| {
            m.as_object()
                .filter(|o| o.len() == 1)
                .and_then(|o| o.keys().next())
                .map(|k| model_name(k))
        };
        let model = self
            .main_model
            .clone()
            .or_else(|| only(&v["model_usage_since_last_result"]))
            .or_else(|| only(&v["modelUsage"]))
            .or_else(|| self.configured.clone());
        let mut turn = msgs.max(&since);
        // `usage` is the main loop only: compared with the main model's numbers (subagents'
        // models are not in it).
        let main = Usage::from_json(&v["usage"]);
        let name = model.clone().unwrap_or_else(|| UNKNOWN.to_string());
        let have = match &model {
            Some(m) => turn.by_model.get(m).copied().unwrap_or_default(),
            None => turn.sum(),
        };
        turn.add_usage(&name, &have.above(&main));
        let num_turns = v["num_turns"].as_u64().unwrap_or(0).min(1_000_000);
        turn.requests = msgs.requests.max(num_turns);
        let configured = self.configured.take();
        let announced = self.announced.take();
        *self = TurnMeter::new(configured);
        self.announced = announced;
        (turn, cumulative, model)
    }
}

/// A `result` event as [`Event::TurnDone`] (the turn's messages, if any, in `turn`); other
/// events are None.
pub fn parse_event_in(v: &Value, turn: &mut TurnMeter) -> Option<Event> {
    if v["type"].as_str() != Some("result") {
        return None;
    }
    let (meter, cumulative, model) = turn.finish(v);
    let usage = meter.sum();
    let ok = v["subtype"].as_str() == Some("success") && v["is_error"].as_bool() != Some(true);
    let mut text: String = v["result"].as_str().unwrap_or("").to_string();
    if text.len() > MAX_RESULT_TEXT {
        let mut cut = MAX_RESULT_TEXT;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    let denied = v["permission_denials"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_DENIALS)
        .map(|d| Denial {
            tool: crate::login::clean(d["tool_name"].as_str().unwrap_or("?"))
                .chars()
                .take(64)
                .collect(),
            id: d["tool_use_id"]
                .as_str()
                .map(|s| crate::login::clean(s).chars().take(128).collect()),
            input: d.get("tool_input").cloned().unwrap_or(Value::Null),
        })
        .collect();
    let limited = result_limit(v, ok);
    Some(Event::TurnDone {
        ok,
        text,
        usage,
        model,
        meter,
        cumulative,
        denied,
        limited,
    })
}

/// A `result` event seen alone (no messages before it).
pub fn parse_event(v: &Value) -> Option<Event> {
    parse_event_in(v, &mut TurnMeter::default())
}

/// Read one line of at most `cap` bytes (without the newline). Ok(None) at the end;
/// an error when a line is longer.
pub async fn read_line_capped<R: AsyncRead + Unpin>(
    r: &mut BufReader<R>,
    cap: usize,
) -> Result<Option<Vec<u8>>, String> {
    let mut out = Vec::new();
    loop {
        let buf = r.fill_buf().await.map_err(|e| format!("read: {e}"))?;
        if buf.is_empty() {
            return Ok(if out.is_empty() { None } else { Some(out) });
        }
        if let Some(i) = buf.iter().position(|b| *b == b'\n') {
            if out.len() + i > cap {
                return Err(format!("a line longer than {cap} bytes"));
            }
            out.extend_from_slice(&buf[..i]);
            r.consume(i + 1);
            return Ok(Some(out));
        }
        let n = buf.len();
        if out.len() + n > cap {
            return Err(format!("a line longer than {cap} bytes"));
        }
        out.extend_from_slice(buf);
        r.consume(n);
    }
}

const KILL_PROGRAMS: [&str; 2] = ["/bin/kill", "/usr/bin/kill"];

/// The first of `candidates` that is a file. None: said in `log`, the first time for `missing`.
fn kill_program<'a>(candidates: &[&'a str], missing: &Once, log: &Log) -> Option<&'a str> {
    let found = candidates
        .iter()
        .copied()
        .find(|p| std::path::Path::new(p).is_file());
    if found.is_none() {
        missing.call_once(|| {
            log.warn("neither /bin/kill nor /usr/bin/kill exists: processes that should be ended may keep running")
        });
    }
    found
}

/// Whether this process has said that there is no kill program.
static KILL_MISSING: Once = Once::new();

/// At the runner's start, before anything is killed: a missing kill program is said in the
/// runner's own `log` (a service's stderr goes nowhere).
pub fn warn_without_kill(log: &Log) {
    kill_program(&KILL_PROGRAMS, &KILL_MISSING, log);
}

/// End process group `pgid` (best effort; `kill` is run because `unsafe` is forbidden here).
/// Only the system's own program at a fixed path, never one a `PATH` leads to, and with no
/// environment; where neither path exists nothing is killed, which is logged once: by
/// [`warn_without_kill`] in the runner, else on stderr.
pub fn kill_group(pgid: u32) {
    let Some(kill) = kill_program(&KILL_PROGRAMS, &KILL_MISSING, &Log::stderr(false)) else {
        return;
    };
    let _ = std::process::Command::new(kill)
        .args(["-KILL", "--", &format!("-{pgid}")])
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Start `command args` as a stream-json worker (shared by every product speaking it).
pub fn spawn_stream_json(
    command: &std::path::Path,
    args: &[String],
    spec: &StartSpec,
    env: Vec<(String, String)>,
    model: Option<String>,
) -> Result<Worker, String> {
    spawn_inner(command, args, spec, env, model, None, None)
}

/// [`spawn_stream_json`]; with `container` (its spec and name) the child is the docker CLI
/// running it, and ending the child also stops and removes the container (killing the CLI
/// does not stop a container).
fn spawn_inner(
    command: &std::path::Path,
    args: &[String],
    spec: &StartSpec,
    env: Vec<(String, String)>,
    model: Option<String>,
    container: Option<(ContainerSpec, String)>,
    after: Option<isolation::After>,
) -> Result<Worker, String> {
    let has_after = after.is_some();
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args)
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", command.display()))?;
    let pid = child.id();
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<String>();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel::<Event>();
    let killed = Arc::new(Mutex::new(false));

    // Input: one line per message; the channel closing closes stdin.
    tokio::spawn(async move {
        while let Some(text) = in_rx.recv().await {
            let line = user_line(&text) + "\n";
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
        drop(stdin);
    });
    // Stderr: keep the end only.
    let tail = Arc::new(Mutex::new(Vec::<u8>::new()));
    let tail_w = tail.clone();
    let err_task = tokio::spawn(async move {
        let mut r = BufReader::new(stderr);
        while let Ok(Some(mut l)) = read_line_capped(&mut r, 64 * 1024).await {
            let mut t = tail_w.lock().unwrap_or_else(|e| e.into_inner());
            t.append(&mut l);
            t.push(b'\n');
            let len = t.len();
            if len > STDERR_TAIL {
                t.drain(..len - STDERR_TAIL);
            }
        }
    });
    // The exit: wait for the leader, then end its group (grandchildren of a normal exit too;
    // one of them could otherwise hold stdout open forever).
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    // Stage M4h: the container's removal (None: not known yet; Some(true): confirmed gone).
    let removal = Arc::new(tokio::sync::watch::channel(None::<bool>).0);
    let gone = container
        .clone()
        .map(|c| (c, removal.clone(), after.clone()));
    tokio::spawn(async move {
        let status = child.wait().await.ok();
        if let Some(p) = pid {
            kill_group(p);
        }
        // Stage M4h: the container is stopped and its removal confirmed (or given up on,
        // bounded) before the exit is reported, on a thread of its own (step 2: then its
        // gate, run volume and listener).
        if let Some(((c, name), done, after)) = gone {
            let mut rx = done.subscribe();
            isolation::remove_in_background(c, name, true, done, after);
            let _ = rx.wait_for(|v| v.is_some()).await;
        }
        let _ = exit_tx.send(status);
    });
    // Stdout: events until it closes; then the exit.
    let ev = ev_tx.clone();
    tokio::spawn(async move {
        let mut r = BufReader::new(stdout);
        // A limit announced before the turn's result goes with that result.
        let mut limit: Option<Limit> = None;
        // The turn's tokens from its messages (stage M2e).
        let mut turn = TurnMeter::new(model);
        loop {
            match read_line_capped(&mut r, MAX_LINE).await {
                Ok(Some(l)) => {
                    let Ok(v) = serde_json::from_slice::<Value>(&l) else {
                        let _ = ev.send(Event::Progress(None));
                        continue;
                    };
                    if let Some(x) = rate_limit_of(&v) {
                        limit = Some(x);
                    }
                    if v["type"] != "result" {
                        let p = turn.line(&v);
                        if let Some(m) = turn.new_main_model() {
                            let _ = ev.send(Event::Model(m));
                        }
                        let _ = ev.send(Event::Progress(p));
                        continue;
                    }
                    let Some(mut e) = parse_event_in(&v, &mut turn) else {
                        let _ = ev.send(Event::Progress(None));
                        continue;
                    };
                    {
                        if let Event::TurnDone { limited, .. } = &mut e {
                            // The result's own reset time wins; else the event's.
                            if let Some(seen) = limit.take() {
                                if limited.is_none_or(|l| l.resets_at.is_none()) {
                                    *limited = Some(seen);
                                }
                            }
                        }
                        let _ = ev.send(e);
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = ev.send(Event::Error(format!("worker output: {e}")));
                    if let Some(p) = pid {
                        kill_group(p);
                    }
                    break;
                }
            }
        }
        let status = exit_rx.await.ok().flatten();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), err_task).await;
        let detail = {
            let t = tail.lock().unwrap_or_else(|e| e.into_inner());
            crate::login::clean(String::from_utf8_lossy(&t).trim())
        };
        let _ = ev.send(Event::Exited {
            code: status.and_then(|s| s.code()),
            detail,
        });
    });
    let killed_removal = removal.clone();
    let for_kill = container.clone();
    let killer = Box::new(move || {
        let mut k = killed.lock().unwrap_or_else(|e| e.into_inner());
        if !*k {
            *k = true;
            if let Some(p) = pid {
                kill_group(p);
            }
            // Stage M4h: the container goes too, not only its CLI: `docker rm -f` on a thread
            // of its own (never blocking the runner); `Worker::wait_removed` learns the result.
            if let Some((c, name)) = &for_kill {
                isolation::remove_in_background(
                    c.clone(),
                    name.clone(),
                    false,
                    killed_removal.clone(),
                    after.clone(),
                );
            }
        }
    });
    let w = Worker::new(in_tx, ev_rx, killer, pid);
    Ok(match &container {
        Some((c, _)) => {
            // Stop, remove and check, each bounded, plus slack; step 2: the gate's removal
            // and check, the volume's removal and check.
            let calls = if has_after { 7 } else { 3 };
            let secs = calls * c.call_secs.max(1) + u64::from(isolation::STOP_SECS) + 5;
            w.with_removal(removal.subscribe(), std::time::Duration::from_secs(secs))
        }
        None => w,
    })
}

impl Product for ClaudeCode {
    fn name(&self) -> &str {
        "claude"
    }

    fn model(&self) -> Option<String> {
        self.model.clone()
    }

    fn container(&self) -> Option<&ContainerSpec> {
        self.isolation.container()
    }

    fn check(&self) -> Result<String, String> {
        if let Some(c) = self.isolation.container() {
            return check_version(&self.version_in_container(c)?);
        }
        let out = std::process::Command::new(&self.command)
            .args(&self.launcher_args)
            .arg("--version")
            .env_clear()
            .envs(child_env(std::env::vars(), &[]))
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run {} --version: {e}", self.command.display()))?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let v = parse_version(&text).ok_or_else(|| {
            format!(
                "{} --version did not print a version: {}",
                self.command.display(),
                crate::login::clean(&text)
            )
        })?;
        check_version(&v)
    }

    fn settings(&self, profile: &Profile, hook: &[String]) -> Option<(String, String)> {
        let v = match self.isolation {
            Isolation::Host => render_settings(profile, hook),
            Isolation::Container(_) => render_settings_container(profile, &container_hook(hook)),
        };
        Some((
            SETTINGS_FILE.into(),
            serde_json::to_string_pretty(&v).unwrap_or_default(),
        ))
    }

    fn start(&self, spec: StartSpec) -> Result<Worker, String> {
        if spec.settings_file.is_none() {
            return Err("no permission profile (settings file) for the worker".into());
        }
        if let Some(c) = self.isolation.container() {
            return self.start_container(c, spec, None);
        }
        let env = child_env(std::env::vars(), &spec.env);
        spawn_stream_json(
            &self.command,
            &self.args(&spec),
            &spec,
            env,
            self.model.clone(),
        )
    }

    fn start_contained(
        &self,
        spec: StartSpec,
        transport: Arc<crate::runner::transport::Transport>,
    ) -> Result<Worker, String> {
        if spec.settings_file.is_none() {
            return Err("no permission profile (settings file) for the worker".into());
        }
        let Some(c) = self.isolation.container() else {
            return Err("this product does not run workers in containers".into());
        };
        self.start_container(c, spec, Some(transport))
    }

    /// Stage M4l C-R4: a read-only review worker, always on the host (it runs nothing from the
    /// result); a product set up for containers does not review (the result is held).
    fn start_review(&self, spec: StartSpec) -> Result<Worker, String> {
        if spec.settings_file.is_none() {
            return Err("no settings file for the review worker".into());
        }
        if self.isolation.container().is_some() {
            return Err("reviews run only with a product on the host".into());
        }
        let mut env = child_env(std::env::vars(), &spec.env);
        for (k, v) in ENV_SCRATCH {
            if !env.iter().any(|(a, _)| a == k) {
                env.push((k.to_string(), v.to_string()));
            }
        }
        spawn_stream_json(
            &self.command,
            &self.review_args(&spec),
            &spec,
            env,
            self.model.clone(),
        )
    }
}

/// Refuse a version below [`MIN_VERSION`].
fn check_version(&v: &(u64, u64, u64)) -> Result<String, String> {
    if v < MIN_VERSION {
        return Err(format!(
            "Claude Code {}.{}.{} is too old: the runner needs {}.{}.{} or newer (`claude update`)",
            v.0, v.1, v.2, MIN_VERSION.0, MIN_VERSION.1, MIN_VERSION.2
        ));
    }
    Ok(format!("{}.{}.{}", v.0, v.1, v.2))
}

impl ClaudeCode {
    /// `claude --version` run inside the image (no mount, no network). Blocking.
    fn version_in_container(&self, c: &ContainerSpec) -> Result<(u64, u64, u64), String> {
        let suffix = super::random_hex(4)?;
        let launch = isolation::Launch {
            name: isolation::container_name(&c.runner_id, "version", &suffix),
            task: "version".into(),
            worktree: None,
            git_file: false,
            files: Vec::new(),
            env: isolation::container_env(&ENV_SET, &[])?,
            argv: vec![isolation::PROGRAM_IN_IMAGE.into(), "--version".into()],
            run_volume: None,
            egress: false,
            env_file: None,
            cache_volume: None,
        };
        let mut cmd = isolation::docker_command(c);
        cmd.args(isolation::docker_args(c, &launch));
        // Bounded (a container start plus `claude --version`); on a timeout the container
        // goes too.
        let limit = std::time::Duration::from_secs(3 * c.call_secs.max(1));
        let out = isolation::output_bounded(cmd, limit).map_err(|e| {
            isolation::ensure_removed(c, &launch.name, false);
            format!("{} run … claude --version: {e}", c.docker.display())
        })?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        parse_version(&text).ok_or_else(|| {
            format!(
                "claude --version in the image {} did not print a version: {}",
                c.image,
                crate::login::clean(&text)
                    .chars()
                    .take(200)
                    .collect::<String>()
            )
        })
    }

    /// Stage M4h step 1: `docker run -i … <image> claude <in-container arguments>`; the
    /// worktree, its `.git` file (read-only) and the task's files (read-only) are mounted.
    /// Stage M4h step 2: with `transport`, its run volume too (at `/run/cosmea`), the names
    /// share its suffix, and it is torn down after the container's confirmed removal.
    fn start_container(
        &self,
        c: &ContainerSpec,
        spec: StartSpec,
        transport: Option<Arc<crate::runner::transport::Transport>>,
    ) -> Result<Worker, String> {
        let suffix = match &transport {
            Some(t) => t.suffix.clone(),
            None => super::random_hex(4)?,
        };
        let mut launch = container_launch(self, c, &spec, &suffix)?;
        launch.run_volume = transport.as_ref().map(|t| t.gate.volume.clone());
        // Stage M4h step 5: the worker's own build cache volume (made with the run volume).
        launch.cache_volume = transport.as_ref().and_then(|t| t.gate.cache.clone());
        // Stage M4i phase 2: the model calls go through the in-container forwarder to this
        // worker's egress proxy, with its dummy (the key stays with the proxy). Fix round:
        // the dummy by the transport's private env file, never in docker's argv.
        if let Some(t) = &transport {
            launch.egress = true;
            launch.env.extend(isolation::egress_env());
            launch.env_file = Some(t.env_file.clone());
        }
        let mut args = c.docker_launcher_args.clone();
        args.extend(isolation::docker_args(c, &launch));
        spawn_inner(
            &c.docker,
            &args,
            &spec,
            isolation::spec_cli_env(c, std::env::vars()),
            self.model.clone(),
            Some((c.clone(), launch.name)),
            transport.map(|t| t.after()),
        )
    }
}

/// The container for `spec` (reads the file system only to see which files exist): host paths
/// become mounts, the product's arguments name only in-container paths.
pub fn container_launch(
    cc: &ClaudeCode,
    c: &ContainerSpec,
    spec: &StartSpec,
    suffix: &str,
) -> Result<isolation::Launch, String> {
    let tree = isolation::mount_source_ok(&spec.cwd)?;
    let dir = spec
        .mcp_config
        .parent()
        .ok_or("the MCP configuration has no directory")?;
    let inside = |p: &std::path::Path| -> Result<(PathBuf, String), String> {
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| isolation::sanitize(n, 64) == *n)
            .ok_or_else(|| format!("{}: not a plain file name", p.display()))?
            .to_string();
        isolation::mount_source_ok(p)?;
        Ok((p.to_path_buf(), name))
    };
    let settings = spec
        .settings_file
        .as_deref()
        .ok_or("no permission profile (settings file) for the worker")?;
    let mut files = vec![
        inside(settings)?,
        inside(&spec.mcp_config)?,
        inside(&spec.rules_file)?,
    ];
    // The worker key, for the hook and the tool server inside (see notes-m4h1: a hostile
    // agent in the container can read it, which gives it only its own grant).
    let key = dir.join("hook.key");
    if key.is_file() {
        files.push(inside(&key)?);
    }
    // The worktree's `.git` is mounted again read-only on top only when it is a plain file
    // (git's pointer to the mirror); a directory or link there is refused. None: `none`
    // workspace, nothing to protect.
    let git_file = match std::fs::symlink_metadata(spec.cwd.join(".git")) {
        Ok(m) if m.is_file() => true,
        Ok(_) => {
            return Err(format!(
                "{}/.git is not a regular file: the worker container is not started",
                spec.cwd.display()
            ))
        }
        Err(_) => false,
    };
    let at = |name: &str| PathBuf::from(format!("{}/{name}", isolation::FILES));
    let in_spec = StartSpec {
        cwd: isolation::WORK.into(),
        env: Vec::new(),
        mcp_config: at(&files[1].1),
        rules_file: at(&files[2].1),
        session_id: spec.session_id.clone(),
        settings_file: Some(at(&files[0].1)),
        closed: spec.closed,
    };
    let mut argv = vec![isolation::PROGRAM_IN_IMAGE.to_string()];
    argv.extend(cc.product_args(&in_spec));
    let task = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("task")
        .to_string();
    Ok(isolation::Launch {
        name: isolation::container_name(&c.runner_id, &task, suffix),
        task: isolation::sanitize(&task, 80),
        worktree: Some(PathBuf::from(tree)),
        git_file,
        files,
        env: isolation::container_env(&ENV_SET, &spec.env)?,
        argv,
        run_volume: None,
        egress: false,
        env_file: None,
        cache_volume: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_kill_program_is_logged_once() {
        let (log, buf) = Log::buffer(false);
        let missing = Once::new();
        let find = |c: &[&'static str]| kill_program(c, &missing, &log);
        // The first one that is there is taken, silently.
        assert_eq!(find(&["/nonexistent/kill", "/bin/sh"]), Some("/bin/sh"));
        assert_eq!(buf.text(), "");
        for _ in 0..3 {
            assert_eq!(find(&["/nonexistent/kill", "/nonexistent/k2"]), None);
        }
        let text = buf.text();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(
            text.contains(" WARN  neither /bin/kill nor /usr/bin/kill exists: "),
            "{text}"
        );
    }

    fn spec() -> StartSpec {
        StartSpec {
            cwd: "/w/tree".into(),
            env: vec![("COSMEA_WORKER_KEY".into(), "k".into())],
            mcp_config: "/w/mcp.json".into(),
            rules_file: "/w/rules.md".into(),
            session_id: "00000000-0000-4000-8000-000000000000".into(),
            settings_file: Some("/w/settings.json".into()),
            closed: false,
        }
    }

    fn profile(commands: &[&str], domains: &[&str]) -> Profile {
        Profile {
            worktree: "/home/u/.local/state/cosmea/work/core-1-ab/tree".into(),
            home: Some("/home/u".into()),
            read_allow: vec![],
            shell: !commands.is_empty(),
            commands: commands
                .iter()
                .map(|c| c.split(' ').map(String::from).collect())
                .collect(),
            domains: domains.iter().map(|d| d.to_string()).collect(),
            credentials: vec!["/home/u/.ssh".into(), "/home/u/.config/cosmea".into()],
            deny_read: vec![
                "/home/u/src/repo".into(),
                "/home/u/.local/state/cosmea/work/core-0-cd".into(),
            ],
            deny_write: vec!["/home/u/.local/state/cosmea/work/core-1-ab/tree/.git".into()],
            never: crate::runner::profile::NEVER.to_vec(),
            scratch: false,
            closed: false,
            read_only: false,
            in_container: false,
        }
    }

    fn hook() -> Vec<String> {
        vec!["/opt/cosmea it's/cosmea".into(), "worker-hook".into()]
    }

    #[test]
    fn no_commands_render_no_shell() {
        let v = render_settings(&profile(&[], &[]), &hook());
        let expected = json!({
            "permissions": {
                "allow": ["Read(./**)", "Edit(./**)", "Write(./**)", "mcp__cosmea"],
                "deny": [
                    "WebFetch", "WebSearch",
                    "Read(./.git)", "Read(./.git/**)", "Edit(./.git)", "Edit(./.git/**)", "Write(./.git)", "Write(./.git/**)",
                    "Bash",
                    "Read(//home/u/.ssh)", "Read(//home/u/.ssh/**)", "Edit(//home/u/.ssh)", "Edit(//home/u/.ssh/**)", "Write(//home/u/.ssh)", "Write(//home/u/.ssh/**)",
                    "Read(//home/u/.config/cosmea)", "Read(//home/u/.config/cosmea/**)", "Edit(//home/u/.config/cosmea)", "Edit(//home/u/.config/cosmea/**)", "Write(//home/u/.config/cosmea)", "Write(//home/u/.config/cosmea/**)",
                    "Read(//home/u/src/repo)", "Read(//home/u/src/repo/**)", "Edit(//home/u/src/repo)", "Edit(//home/u/src/repo/**)", "Write(//home/u/src/repo)", "Write(//home/u/src/repo/**)",
                    "Read(//home/u/.local/state/cosmea/work/core-0-cd)", "Read(//home/u/.local/state/cosmea/work/core-0-cd/**)", "Edit(//home/u/.local/state/cosmea/work/core-0-cd)", "Edit(//home/u/.local/state/cosmea/work/core-0-cd/**)", "Write(//home/u/.local/state/cosmea/work/core-0-cd)", "Write(//home/u/.local/state/cosmea/work/core-0-cd/**)"
                ],
                "disableBypassPermissionsMode": "disable"
            },
            "sandbox": {
                "enabled": true,
                "allowUnsandboxedCommands": false,
                "failIfUnavailable": true,
                "filesystem": {
                    "denyRead": ["/home/u", "/home/u/.ssh", "/home/u/.config/cosmea", "/home/u/src/repo", "/home/u/.local/state/cosmea/work/core-0-cd"],
                    "allowRead": ["/home/u/.local/state/cosmea/work/core-1-ab/tree"],
                    "denyWrite": ["/home/u/.local/state/cosmea/work/core-1-ab/tree/.git"]
                },
                "network": { "allowedDomains": [], "strictAllowlist": true }
            },
            "hooks": {
                "PreToolUse": [{
                    "matcher": "*",
                    "hooks": [{
                        "type": "command",
                        "command": "'/opt/cosmea it'\\''s/cosmea' 'worker-hook'",
                        "timeout": 30,
                        "onFailure": "block"
                    }]
                }]
            }
        });
        assert_eq!(v, expected, "{}", serde_json::to_string_pretty(&v).unwrap());
    }

    #[test]
    fn two_commands_and_one_domain_render_prefix_rules_and_the_allowlist() {
        let v = render_settings(&profile(&["cargo test", "ls"], &["crates.io"]), &hook());
        assert_eq!(
            v["permissions"]["allow"],
            json!([
                "Read(./**)",
                "Edit(./**)",
                "Write(./**)",
                "mcp__cosmea",
                "Bash(cargo test)",
                "Bash(cargo test *)",
                "Bash(ls)",
                "Bash(ls *)"
            ])
        );
        let deny: Vec<&str> = v["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        assert!(!deny.contains(&"Bash"));
        for d in SHELL_DENY {
            assert!(deny.contains(&d), "{d}");
        }
        assert_eq!(
            v["sandbox"]["network"],
            json!({ "allowedDomains": ["crates.io"], "strictAllowlist": true })
        );
        assert_eq!(v["sandbox"]["allowUnsandboxedCommands"], false);
        assert_eq!(v["sandbox"]["failIfUnavailable"], true);
        // Never a bare Bash allow, never a token, never bypass.
        for a in v["permissions"]["allow"].as_array().unwrap() {
            assert_ne!(a, "Bash");
            assert!(!a.as_str().unwrap().contains("Bash(*"));
        }
        let text = v.to_string();
        assert!(!text.contains("cosmea_") && !text.contains("bypassPermissions\""));
    }

    #[test]
    fn container_settings_turn_the_sandbox_off_and_name_no_host_path() {
        let p = profile(&["cargo test"], &["crates.io"]);
        let v = render_settings_container(&p, &container_hook(&hook()));
        assert_eq!(v["sandbox"], json!({ "enabled": false }));
        let host = render_settings(&p, &hook());
        // The same tool rules as on the host, without the host's path rules.
        let host_deny: Vec<String> =
            serde_json::from_value(host["permissions"]["deny"].clone()).unwrap();
        let deny: Vec<String> = serde_json::from_value(v["permissions"]["deny"].clone()).unwrap();
        assert_eq!(v["permissions"]["allow"], host["permissions"]["allow"]);
        assert_eq!(
            deny,
            host_deny
                .into_iter()
                .filter(|r| !r.contains("(//"))
                .collect::<Vec<_>>()
        );
        assert!(deny.contains(&"Bash(git *)".to_string()));
        assert_eq!(
            v["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            "'/usr/local/bin/cosmea' 'worker-hook' '--key-file' '/cosmea/hook.key'"
        );
        assert_eq!(
            v["hooks"]["PreToolUse"][0]["hooks"][0]["onFailure"],
            "block"
        );
        let text = v.to_string();
        assert!(
            !text.contains("/home/u") && !text.contains("it's"),
            "{text}"
        );
        assert!(container_hook(&[]).is_empty());
    }

    #[test]
    fn the_agent_gets_no_bare_shell() {
        for r in BASE_ALLOW {
            assert!(
                !r.contains("Bash"),
                "a Bash rule in the base allow list: {r}"
            );
        }
        let a = ClaudeCode::new(None, None).args(&spec());
        assert!(!a
            .iter()
            .any(|x| x == "--allowedTools" || x == "--dangerously-skip-permissions"));
        assert!(a
            .windows(2)
            .any(|w| w[0] == "--settings" && w[1] == "/w/settings.json"));
    }

    #[test]
    fn the_command_line_is_the_planned_one() {
        let c = ClaudeCode::new(None, Some("haiku".into()));
        let a = c.args(&spec());
        let joined = a.join(" ");
        assert!(joined.starts_with("-p --input-format stream-json --output-format stream-json --verbose --include-partial-messages --permission-mode dontAsk --setting-sources  --strict-mcp-config --settings /w/settings.json --mcp-config /w/mcp.json "), "{joined}");
        assert!(a
            .windows(2)
            .any(|w| w[0] == "--setting-sources" && w[1].is_empty()));
        assert!(joined.contains("--session-id 00000000-0000-4000-8000-000000000000"));
        assert!(joined.contains("--append-system-prompt-file /w/rules.md"));
        assert!(joined.ends_with("--model haiku"));
        assert!(!joined.contains("bypass") && !joined.contains("dangerously"));
    }

    /// Stage M3k: a `none` job's program offers only the file tools (`--tools`, MCP tools are
    /// not built-in so `mcp__cosmea` stays) and no slash commands; never the modes that skip
    /// hooks. Other jobs' command lines are unchanged.
    #[test]
    fn a_none_jobs_command_line_closes_the_tool_list() {
        let c = ClaudeCode::new(None, None);
        let mut s = spec();
        s.closed = true;
        let a = c.args(&s);
        assert!(a
            .windows(2)
            .any(|w| w[0] == "--tools" && w[1] == "Read,Edit,Write,Glob,Grep,TodoWrite"));
        assert!(a.iter().any(|x| x == "--disable-slash-commands"));
        for bad in [
            "--safe-mode",
            "--bare",
            "--dangerously-skip-permissions",
            "Bash",
        ] {
            assert!(!a.iter().any(|x| x.contains(bad)), "{bad}: {a:?}");
        }
        // The MCP configuration and the settings (deny rules, hook) are still passed.
        assert!(a.iter().any(|x| x == "--mcp-config") && a.iter().any(|x| x == "--settings"));
        let plain = c.args(&spec());
        assert!(!plain
            .iter()
            .any(|x| x == "--tools" || x == "--disable-slash-commands"));
        assert_eq!(plain.len() + 3, a.len());
        // The environment: the memory files off for `none` jobs only (the runner adds it).
        let env = child_env(Vec::new(), &ENV_SCRATCH.map(|(k, v)| (k.into(), v.into())));
        assert!(env
            .iter()
            .any(|(k, v)| k == "CLAUDE_CODE_DISABLE_CLAUDE_MDS" && v == "1"));
        assert!(!child_env(Vec::new(), &spec().env)
            .iter()
            .any(|(k, _)| k == "CLAUDE_CODE_DISABLE_CLAUDE_MDS"));
        // An inherited value never comes through the allowlist.
        assert!(!child_env(
            vec![("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "1".into())],
            &[]
        )
        .iter()
        .any(|(k, _)| k == "CLAUDE_CODE_DISABLE_CLAUDE_MDS"));
    }

    fn fixed_write_only() -> crate::runner::profile::Fixed {
        let base = std::path::PathBuf::from("/nonexistent/cosmea-cw3");
        crate::runner::profile::Fixed {
            worktree: base.join("work/core-1-ab/tree"),
            checkout: base.join("work/core-1-ab/repo"),
            home: Some(base.join("home")),
            deny_dirs: vec![base.join("home/.config/cosmea")],
            other_tasks: vec![base.join("work/core-0-cd")],
            other_checkouts: vec![],
        }
    }

    /// Stage M4j C-W3: a write-only job's command line is the plain one plus exactly
    /// `--tools Read,Edit,Write,Glob,Grep,TodoWrite --disable-slash-commands` (after
    /// `--settings`), with `--setting-sources ""` and `--strict-mcp-config` kept, and its
    /// environment adds exactly `CLAUDE_CODE_DISABLE_CLAUDE_MDS=1`.
    #[test]
    fn a_write_only_jobs_command_line_and_environment() {
        let p = crate::runner::profile::profile_write_only(&fixed_write_only());
        assert!(p.closed && !p.scratch && p.write_only() && !p.shell);
        let c = ClaudeCode::new(None, Some("haiku".into()));
        let mut s = spec();
        s.closed = p.closed;
        let a = c.args(&s);
        let plain = c.args(&spec());
        let at = plain.iter().position(|x| x == "--mcp-config").unwrap();
        let mut want = plain.clone();
        want.splice(
            at..at,
            [
                "--tools".to_string(),
                "Read,Edit,Write,Glob,Grep,TodoWrite".to_string(),
                "--disable-slash-commands".to_string(),
            ],
        );
        assert_eq!(a, want);
        assert!(a
            .windows(2)
            .any(|w| w[0] == "--setting-sources" && w[1].is_empty()));
        assert!(a.iter().any(|x| x == "--strict-mcp-config"));
        assert!(a
            .iter()
            .all(|x| !x.contains("dangerously") && !x.contains("bypass")));
        // The environment: exactly the memory-files switch added for closed profiles.
        assert_eq!(
            closed_env(&p),
            vec![(
                "CLAUDE_CODE_DISABLE_CLAUDE_MDS".to_string(),
                "1".to_string()
            )]
        );
        let none = crate::runner::profile::profile_none(&fixed_write_only());
        assert_eq!(closed_env(&none), closed_env(&p));
        assert!(closed_env(&profile(&[], &[])).is_empty());
        assert!(closed_env(&profile(&["cargo test"], &["example.com"])).is_empty());
    }

    /// Stage M4j C-W3 review: for every profile constructor, the start a job builds
    /// (`StartSpec::for_profile`) has `--tools`, `--disable-slash-commands` and the
    /// memory-files switch exactly when the profile is closed, and the job's own environment
    /// first and unchanged.
    #[test]
    fn the_closed_flag_and_environment_come_from_the_profile_together() {
        use crate::runner::profile::{profile as plain, profile_none, profile_write_only};
        let f = fixed_write_only();
        let wide = crate::runner::profile::Policy {
            commands: vec![vec!["cargo".into(), "test".into()]],
            domains: vec!["example.com".into()],
            ..Default::default()
        };
        let none_fixed = crate::runner::profile::Fixed {
            checkout: std::path::PathBuf::new(),
            ..fixed_write_only()
        };
        let cases = [
            ("local/git", plain(&Default::default(), &f), false),
            ("local/git with commands", plain(&wide, &f), false),
            ("none", profile_none(&none_fixed), true),
            ("write-only", profile_write_only(&f), true),
        ];
        let c = ClaudeCode::new(None, None);
        for (name, p, want) in cases {
            assert_eq!(p.closed, want, "{name}");
            let s = StartSpec::for_profile(
                &p,
                "/w/tree".into(),
                vec![("COSMEA_WORKER_SOCKET".into(), "/w/s".into())],
                "/w/mcp.json".into(),
                "/w/rules.md".into(),
                "00000000-0000-4000-8000-000000000000".into(),
                Some("/w/settings.json".into()),
            );
            assert_eq!(s.closed, want, "{name}");
            let a = c.args(&s);
            assert_eq!(
                a.windows(2)
                    .any(|w| w[0] == "--tools" && w[1] == "Read,Edit,Write,Glob,Grep,TodoWrite"),
                want,
                "{name}"
            );
            assert_eq!(
                a.iter().any(|x| x == "--disable-slash-commands"),
                want,
                "{name}"
            );
            assert_eq!(s.env[0].0, "COSMEA_WORKER_SOCKET", "{name}");
            let mds = s
                .env
                .iter()
                .any(|(k, v)| k == "CLAUDE_CODE_DISABLE_CLAUDE_MDS" && v == "1");
            assert_eq!(mds, want, "{name}");
            assert_eq!(s.env.len(), if want { 2 } else { 1 }, "{name}");
        }
    }

    /// Stage M4h step 5: a foreign task's start has `CLAUDE_CODE_DISABLE_CLAUDE_MDS=1` exactly
    /// once for every profile (closed or not), and it reaches the container's environment; an
    /// own task's start is unchanged (memory files on unless the profile is closed).
    #[test]
    fn a_foreign_start_never_loads_memory_files_and_an_own_one_is_unchanged() {
        use crate::runner::profile::{profile as plain, profile_none, profile_write_only};
        let f = fixed_write_only();
        let none_fixed = crate::runner::profile::Fixed {
            checkout: std::path::PathBuf::new(),
            ..fixed_write_only()
        };
        let cases = [
            ("local/git", plain(&Default::default(), &f)),
            ("none", profile_none(&none_fixed)),
            ("write-only", profile_write_only(&f)),
        ];
        let mds = |env: &[(String, String)]| {
            env.iter()
                .filter(|(k, _)| k == "CLAUDE_CODE_DISABLE_CLAUDE_MDS")
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>()
        };
        for (name, p) in cases {
            let make = || {
                StartSpec::for_profile(
                    &p,
                    "/w/tree".into(),
                    vec![("COSMEA_WORKER_SOCKET".into(), "/w/s".into())],
                    "/w/mcp.json".into(),
                    "/w/rules.md".into(),
                    "00000000-0000-4000-8000-000000000000".into(),
                    Some("/w/settings.json".into()),
                )
            };
            let own = make().foreign(false);
            assert_eq!(own.env, make().env, "{name}: own unchanged");
            assert_eq!(mds(&own.env).len(), usize::from(p.closed), "{name}");
            let foreign = make().foreign(true);
            assert_eq!(mds(&foreign.env), ["1"], "{name}");
            assert_eq!(foreign.env[0].0, "COSMEA_WORKER_SOCKET", "{name}");
            assert_eq!(
                foreign.closed, p.closed,
                "{name}: the tool list is the profile's"
            );
            // In a container: the switch is passed with -e (the allowlist takes it).
            let env = isolation::container_env(&ENV_SET, &foreign.env).unwrap();
            assert_eq!(mds(&env), ["1"], "{name}");
        }
        // A wrong value already there is replaced, not kept beside the right one.
        let mut s = StartSpec::for_profile(
            &plain(&Default::default(), &f),
            "/w/tree".into(),
            vec![],
            "/w/mcp.json".into(),
            "/w/rules.md".into(),
            "00000000-0000-4000-8000-000000000000".into(),
            None,
        );
        s.env
            .push(("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "0".into()));
        assert_eq!(mds(&s.foreign(true).env), ["1"]);
    }

    /// Stage M4j C-W3: a write-only job's settings deny every shell tool and keep the
    /// worktree's `.git` rules (permission rules and the sandbox's write denial), allow no
    /// `Bash`, open no network and deny the per-task repository and the credential places.
    #[test]
    fn write_only_settings_deny_the_shell_tools_and_keep_the_git_rules() {
        let f = fixed_write_only();
        let p = crate::runner::profile::profile_write_only(&f);
        let v = render_settings(&p, &hook());
        let list = |k: &str| -> Vec<String> {
            v["permissions"][k]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_str().unwrap().to_string())
                .collect()
        };
        let deny = list("deny");
        for t in crate::runner::profile::SHELL_TOOLS {
            assert!(deny.contains(&t.to_string()), "{t}: {v}");
        }
        for r in BASE_DENY {
            assert!(deny.contains(&r.to_string()), "{r}: {v}");
        }
        assert!(list("allow").iter().all(|a| !a.starts_with("Bash")), "{v}");
        assert_eq!(
            v["sandbox"]["filesystem"]["denyWrite"],
            json!([f.worktree.join(".git").display().to_string()])
        );
        assert_eq!(v["sandbox"]["network"]["allowedDomains"], json!([]));
        assert_eq!(
            v["sandbox"]["filesystem"]["allowRead"],
            json!([f.worktree.display().to_string()])
        );
        let repo = f.checkout.display().to_string();
        assert!(deny.contains(&format!("Read(/{repo}/**)")), "{v}");
        assert!(deny.contains(&format!("Edit(/{repo}/**)")), "{v}");
        let cosmea = f.home.as_ref().unwrap().join(".config/cosmea");
        assert!(
            deny.contains(&format!("Read(/{}/**)", cosmea.display())),
            "{v}"
        );
        assert_eq!(v["permissions"]["disableBypassPermissionsMode"], "disable");
        // The same tool rules inside a container.
        let cv = render_settings_container(&p, &hook());
        for t in crate::runner::profile::SHELL_TOOLS {
            assert!(cv["permissions"]["deny"]
                .as_array()
                .unwrap()
                .contains(&json!(t)));
        }
    }

    #[test]
    fn without_a_settings_file_the_worker_does_not_start() {
        let mut s = spec();
        s.settings_file = None;
        assert!(ClaudeCode::new(None, None).start(s).is_err());
    }

    #[test]
    fn the_environment_is_the_allowlist_plus_the_worker_key() {
        let parent = vec![
            ("PATH".to_string(), "/bin".to_string()),
            ("HOME".to_string(), "/home/u".to_string()),
            (
                "COSMEA_TOKEN".to_string(),
                "cosmea_abcdefgh_secret".to_string(),
            ),
            ("GITHUB_TOKEN".to_string(), "x".to_string()),
            ("AWS_SECRET_ACCESS_KEY".to_string(), "x".to_string()),
        ];
        let env = child_env(parent, &spec().env);
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            [
                "HOME",
                "PATH",
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
                "DISABLE_AUTOUPDATER",
                "COSMEA_WORKER",
                "COSMEA_WORKER_KEY"
            ]
        );
        assert!(!env.iter().any(|(_, v)| v.contains("cosmea_abcdefgh")));
    }

    /// Stage M5c: what leads to a secure store or to the sign-in, spelled out here so that a
    /// name dropped from the list fails.
    const STORE_NAMES: [&str; 6] = [
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "GNOME_KEYRING_CONTROL",
        "GNOME_KEYRING_PID",
        "COSMEA_TOKEN_STORE",
        "COSMEA_CONFIG_DIR",
    ];

    fn store_vars() -> Vec<(String, String)> {
        STORE_NAMES
            .iter()
            .map(|k| (k.to_string(), "/run/user/1000/x".to_string()))
            .collect()
    }

    #[test]
    fn the_runners_store_variables_never_reach_a_worker() {
        let mut parent = store_vars();
        parent.push(("HOME".into(), "/home/u".into()));
        let env = child_env(parent, &[]);
        assert!(env.iter().any(|(k, _)| k == "HOME"));
        for name in STORE_NAMES {
            assert!(!env.iter().any(|(k, _)| k == name), "{name}");
        }
        assert!(!ENV_ALLOW.iter().any(|k| ENV_NEVER.contains(k)));
    }

    #[test]
    fn extra_store_variables_are_dropped() {
        let mut extra = store_vars();
        extra.push(("COSMEA_WORKER_SOCKET".into(), "/w.sock".into()));
        let env = child_env(Vec::new(), &extra);
        assert!(env.iter().any(|(k, _)| k == "COSMEA_WORKER_SOCKET"));
        for name in STORE_NAMES {
            assert!(!env.iter().any(|(k, _)| k == name), "{name}");
        }
    }

    #[test]
    fn every_worker_has_the_marker_once_and_nothing_changes_it() {
        let marker = |v: &str| vec![("COSMEA_WORKER".to_string(), v.to_string())];
        for (parent, extra) in [
            (vec![], vec![]),
            (marker("0"), vec![]),
            (vec![], marker("")),
            (marker(""), [marker("0"), marker("2")].concat()),
        ] {
            let env = child_env(parent, &extra);
            let found: Vec<&str> = env
                .iter()
                .filter(|(k, _)| k == "COSMEA_WORKER")
                .map(|(_, v)| v.as_str())
                .collect();
            assert_eq!(found, ["1"]);
        }
    }

    #[test]
    fn versions_parse_and_compare() {
        assert_eq!(parse_version("2.1.325 (Claude Code)"), Some((2, 1, 325)));
        assert_eq!(parse_version("nope"), None);
        assert!(parse_version("2.1.301 (Claude Code)").unwrap() < MIN_VERSION);
        assert!(parse_version("2.1.302").unwrap() >= MIN_VERSION);
    }

    #[test]
    fn a_result_event_is_a_finished_turn_with_its_usage() {
        let v: Value = serde_json::from_str(
            r#"{"type":"result","subtype":"success","is_error":false,"result":"done",
            "usage":{"input_tokens":10,"output_tokens":20,"cache_read_input_tokens":30,"cache_creation_input_tokens":40},
            "model_usage_since_last_result":{"claude-haiku-4-5":{}}}"#,
        )
        .unwrap();
        let usage = Usage {
            input: 10,
            output: 20,
            cache_read: 30,
            cache_write: 40,
        };
        let mut meter = Meter::default();
        meter.add_usage("claude-haiku-4-5", &usage);
        assert_eq!(
            parse_event(&v),
            Some(Event::TurnDone {
                ok: true,
                text: "done".into(),
                usage,
                model: Some("claude-haiku-4-5".into()),
                meter,
                cumulative: Meter::default(),
                denied: vec![],
                limited: None,
            })
        );
        let d: Value = serde_json::from_str(
            r#"{"type":"result","subtype":"success","permission_denials":[{"tool_name":"Bash","tool_use_id":"x"}]}"#,
        )
        .unwrap();
        assert!(
            matches!(parse_event(&d), Some(Event::TurnDone { denied, .. }) if denied.len() == 1 && denied[0].tool == "Bash" && denied[0].id.as_deref() == Some("x"))
        );
        let err: Value = serde_json::from_str(
            r#"{"type":"result","subtype":"error_max_turns","is_error":true}"#,
        )
        .unwrap();
        assert!(matches!(
            parse_event(&err),
            Some(Event::TurnDone { ok: false, .. })
        ));
        assert_eq!(parse_event(&json!({"type":"assistant"})), None);
    }

    #[test]
    fn text_the_model_could_have_written_never_holds_the_product_back() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        for (subtype, text) in [
            (
                "error_during_execution",
                "5-hour limit reached ∙ resets 3pm".to_string(),
            ),
            (
                "success",
                "the docs say: 5-hour limit reached ∙ resets 3pm".to_string(),
            ),
            (
                "success",
                format!(
                    "as asked: Claude AI usage limit reached|{} and more",
                    now + 60
                ),
            ),
            (
                "error_max_turns",
                format!("Claude AI usage limit reached|{}", now + 60),
            ),
        ] {
            let r = json!({"type":"result","subtype":subtype,"is_error":true,"result":text});
            assert!(
                matches!(parse_event(&r), Some(Event::TurnDone { limited: None, .. })),
                "{r}"
            );
        }
    }

    #[test]
    fn a_usage_limit_is_read_from_the_rate_limit_event_and_from_a_failed_result() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let at = now + 3600;
        let ev = json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":at,"rateLimitType":"five_hour"}});
        assert_eq!(
            rate_limit_of(&ev),
            Some(Limit {
                resets_at: Some(at)
            })
        );
        // Milliseconds are read as seconds; a time in the past or far away is not trusted.
        let ms = json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":at * 1000}});
        assert_eq!(
            rate_limit_of(&ms),
            Some(Limit {
                resets_at: Some(at)
            })
        );
        let past = json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":now - 10}});
        assert_eq!(rate_limit_of(&past), Some(Limit { resets_at: None }));
        let warn = json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":at}});
        assert_eq!(rate_limit_of(&warn), None);
        assert_eq!(rate_limit_of(&json!({"type":"result"})), None);
        let r429 = json!({"type":"result","subtype":"success","is_error":true,"api_error_status":429,"result":"x"});
        assert!(matches!(
            parse_event(&r429),
            Some(Event::TurnDone {
                ok: false,
                limited: Some(Limit { resets_at: None }),
                ..
            })
        ));
        let text = json!({"type":"result","subtype":"success","is_error":true,"result":format!("Claude AI usage limit reached|{at}")});
        assert!(
            matches!(parse_event(&text), Some(Event::TurnDone { limited: Some(Limit { resets_at: Some(t) }), .. }) if t == at)
        );
        // A successful turn that mentions limits is not one.
        let fine = json!({"type":"result","subtype":"success","is_error":false,"result":"usage limit reached in the docs"});
        assert!(matches!(
            parse_event(&fine),
            Some(Event::TurnDone {
                ok: true,
                limited: None,
                ..
            })
        ));
        let other = json!({"type":"result","subtype":"error_during_execution","is_error":true,"api_error_status":500});
        assert!(matches!(
            parse_event(&other),
            Some(Event::TurnDone { limited: None, .. })
        ));
    }

    fn assistant(id: &str, model: &str, i: i64, o: i64, r: i64, w: i64) -> Value {
        json!({"type": "assistant", "message": {"id": id, "model": model, "role": "assistant",
            "content": [{"type": "text", "text": "x"}],
            "usage": {"input_tokens": i, "output_tokens": o, "cache_read_input_tokens": r, "cache_creation_input_tokens": w}},
            "parent_tool_use_id": null})
    }

    fn uu(i: i64, o: i64, r: i64, w: i64) -> Usage {
        Usage {
            input: i,
            output: o,
            cache_read: r,
            cache_write: w,
        }
    }

    #[test]
    fn one_message_in_several_events_counts_once_and_the_result_is_not_added_again() {
        let mut t = TurnMeter::default();
        // m1 comes as two `assistant` events (two content blocks), each repeating the usage as
        // it stood at the message's start (measured: output 8 there, 37 in the result).
        t.line(&assistant("m1", "claude-test-1", 100, 3, 1000, 50));
        t.line(&assistant("m1", "claude-test-1", 100, 3, 1000, 50));
        // A subagent's message on another model.
        let mut sub = assistant("s1", "claude-test-2", 10, 5, 0, 0);
        sub["parent_tool_use_id"] = json!("tu1");
        t.line(&sub);
        let so_far = t
            .line(&assistant("m2", "claude-test-1", 20, 7, 1100, 0))
            .unwrap();
        // A lower bound until the result: the final output is not in these events.
        assert_eq!(so_far.by_model["claude-test-1"], uu(120, 10, 2100, 50));
        assert_eq!(so_far.requests, 3);
        // The result: main-loop usage = m1 + m2; per model since the last result = all three;
        // modelUsage a running total (larger, it holds an earlier turn).
        let r = json!({"type": "result", "subtype": "success", "is_error": false, "result": "ok", "num_turns": 2,
            "usage": {"input_tokens": 120, "output_tokens": 47, "cache_read_input_tokens": 2100, "cache_creation_input_tokens": 50},
            "model_usage_since_last_result": {
                "claude-test-1": {"inputTokens": 120, "outputTokens": 47, "cacheReadInputTokens": 2100, "cacheCreationInputTokens": 50, "costUSD": 99.0},
                "claude-test-2": {"inputTokens": 10, "outputTokens": 5, "cacheReadInputTokens": 0, "cacheCreationInputTokens": 0}},
            "modelUsage": {"claude-test-1": {"inputTokens": 999, "outputTokens": 99, "cacheReadInputTokens": 9999, "cacheCreationInputTokens": 99}},
            "total_cost_usd": 1234.5});
        let Some(Event::TurnDone {
            usage,
            meter,
            cumulative,
            model,
            ..
        }) = parse_event_in(&r, &mut t)
        else {
            panic!("no turn")
        };
        assert_eq!(usage, uu(130, 52, 2100, 50), "counted once, not twice");
        assert_eq!(meter.by_model["claude-test-2"], uu(10, 5, 0, 0));
        assert_eq!(meter.requests, 3);
        assert_eq!(model.as_deref(), Some("claude-test-1"));
        assert_eq!(cumulative.by_model["claude-test-1"].input, 999);
        // The next turn starts from nothing.
        assert_eq!(t.meter(), Meter::default());
    }

    #[test]
    fn a_result_larger_than_its_messages_wins_and_a_smaller_one_lowers_nothing() {
        let mut t = TurnMeter::default();
        t.line(&assistant("m1", "claude-test-1", 100, 10, 0, 0));
        // The result says less than was seen (or nothing per model): the messages stand.
        let low = json!({"type": "result", "subtype": "success", "usage": {"input_tokens": 5}});
        let Some(Event::TurnDone { usage, .. }) = parse_event_in(&low, &mut t) else {
            panic!()
        };
        assert_eq!(usage, uu(100, 10, 0, 0));
        // More in the result than in the messages (a message never seen): the result's numbers.
        t.line(&assistant("m2", "claude-test-1", 100, 10, 0, 0));
        let high = json!({"type": "result", "subtype": "success",
            "usage": {"input_tokens": 150, "output_tokens": 10, "cache_read_input_tokens": 7}});
        let Some(Event::TurnDone { usage, meter, .. }) = parse_event_in(&high, &mut t) else {
            panic!()
        };
        assert_eq!(usage, uu(150, 10, 7, 0));
        assert_eq!(meter.by_model["claude-test-1"], uu(150, 10, 7, 0));
        // Hostile numbers: negative, absurd, not numbers.
        t.line(&json!({"type": "assistant", "message": {"id": "m3", "model": "<synthetic>",
            "usage": {"input_tokens": -50, "output_tokens": 1e40, "cache_read_input_tokens": "9"}}}));
        let m = t.meter();
        assert_eq!(
            m.by_model["unknown"],
            uu(0, crate::runner::usage::MAX_REPORTED, 0, 0)
        );
    }

    /// The real stream of `claude -p --output-format stream-json --verbose
    /// --include-partial-messages` (Claude Code 2.1.325, 2026-11-25, stdin stream-json, the
    /// worker's flags), usage lines as printed; ids replaced, session ids and uuids left out.
    const REAL_PARTIAL: [&str; 9] = [
        r#"{"type":"system","subtype":"init","model":"claude-haiku-5-5","permissionMode":"dontAsk"}"#,
        r#"{"type":"stream_event","event":{"type":"message_start","message":{"model":"claude-haiku-5-5","id":"msg_test_1","type":"message","role":"assistant","content":[],"stop_reason":null,"usage":{"input_tokens":2,"cache_creation_input_tokens":18513,"cache_read_input_tokens":0,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":18513},"output_tokens":4,"service_tier":"standard"}}},"parent_tool_use_id":null,"ttft_ms":606,"api_message_id":"msg_test_1"}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"parent_tool_use_id":null,"api_message_id":"msg_test_1"}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi!"}},"parent_tool_use_id":null,"api_message_id":"msg_test_1"}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" What can I help you with today?"}},"parent_tool_use_id":null,"api_message_id":"msg_test_1"}"#,
        r#"{"type":"assistant","message":{"model":"claude-haiku-5-5","id":"msg_test_1","type":"message","role":"assistant","content":[{"type":"text","text":"Hi! What can I help you with today?"}],"stop_reason":null,"usage":{"input_tokens":2,"cache_creation_input_tokens":18513,"cache_read_input_tokens":0,"output_tokens":4}},"parent_tool_use_id":null}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_stop","index":0},"parent_tool_use_id":null,"api_message_id":"msg_test_1"}"#,
        r#"{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":2,"cache_creation_input_tokens":18513,"cache_read_input_tokens":0,"output_tokens":14,"output_tokens_details":{"thinking_tokens":0},"iterations":[{"input_tokens":2,"output_tokens":14,"cache_read_input_tokens":0,"cache_creation_input_tokens":18513,"type":"message"}]}},"parent_tool_use_id":null,"api_message_id":"msg_test_1"}"#,
        r#"{"type":"stream_event","event":{"type":"message_stop"},"parent_tool_use_id":null,"api_message_id":"msg_test_1"}"#,
    ];
    const REAL_PARTIAL_RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"Hi! What can I help you with today?","usage":{"input_tokens":2,"cache_creation_input_tokens":18513,"cache_read_input_tokens":0,"output_tokens":14,"iterations":[{"input_tokens":2,"output_tokens":14,"cache_read_input_tokens":0,"cache_creation_input_tokens":18513,"type":"message"}]},"modelUsage":{"claude-haiku-5-5":{"inputTokens":2,"outputTokens":14,"cacheReadInputTokens":0,"cacheCreationInputTokens":18513,"costUSD":0.0037098}},"model_usage_since_last_result":{"claude-haiku-5-5":{"inputTokens":2,"outputTokens":14,"cacheReadInputTokens":0,"cacheCreationInputTokens":18513,"costUSD":0.0037098}}}"#;

    fn feed(t: &mut TurnMeter, lines: &[&str]) -> Vec<Option<Meter>> {
        lines
            .iter()
            .map(|l| t.line(&serde_json::from_str::<Value>(l).unwrap()))
            .collect()
    }

    #[test]
    fn the_real_partial_stream_reaches_the_final_output_before_the_result_and_counts_once() {
        let mut t = TurnMeter::default();
        let seen = feed(&mut t, &REAL_PARTIAL);
        // message_start: input and cache at once.
        let start = seen[1].clone().unwrap();
        assert_eq!(start.by_model["claude-haiku-5-5"], uu(2, 4, 0, 18513));
        // While the message streams, its output is at least the streamed text / 3 (here 35
        // bytes: 11, above message_start's 4).
        let mid = seen[4].clone().unwrap();
        assert_eq!(mid.by_model["claude-haiku-5-5"].output, 11);
        // The assistant event (output 4 as at the start) lowers nothing.
        assert_eq!(
            seen[5].clone().unwrap().by_model["claude-haiku-5-5"].output,
            11
        );
        // message_delta: the final count, before the result.
        let end = seen[7].clone().unwrap();
        assert_eq!(end.by_model["claude-haiku-5-5"], uu(2, 14, 0, 18513));
        assert_eq!(end.requests, 1);
        let r: Value = serde_json::from_str(REAL_PARTIAL_RESULT).unwrap();
        let Some(Event::TurnDone {
            usage,
            meter,
            model,
            ..
        }) = parse_event_in(&r, &mut t)
        else {
            panic!("no turn")
        };
        assert_eq!(usage, uu(2, 14, 0, 18513), "once, not twice");
        assert_eq!(meter.requests, 1);
        assert_eq!(model.as_deref(), Some("claude-haiku-5-5"));
    }

    #[test]
    fn an_unfinished_message_counts_its_streamed_output_and_the_final_count_replaces_the_estimate()
    {
        let mut t = TurnMeter::default();
        feed(&mut t, &REAL_PARTIAL[..2]);
        // A long tool call streaming its input: 3000 bytes of JSON, no message_delta yet.
        let chunk = "x".repeat(300);
        let mut last = None;
        for _ in 0..10 {
            let d = json!({"type":"stream_event","event":{"type":"content_block_delta","index":1,
                "delta":{"type":"input_json_delta","partial_json": chunk}},
                "parent_tool_use_id":null,"api_message_id":"msg_test_1"});
            last = t.line(&d);
        }
        assert_eq!(last.unwrap().by_model["claude-haiku-5-5"].output, 1000);
        // Its end says 600: the measured count stands, the estimate goes.
        let end = json!({"type":"stream_event","event":{"type":"message_delta","delta":{},
            "usage":{"output_tokens":600}},"parent_tool_use_id":null,"api_message_id":"msg_test_1"});
        assert_eq!(
            t.line(&end).unwrap().by_model["claude-haiku-5-5"].output,
            600
        );
        // A later, lower usage for the same message lowers nothing.
        let again = json!({"type":"stream_event","event":{"type":"message_delta","delta":{},
            "usage":{"output_tokens":1}},"parent_tool_use_id":null,"api_message_id":"msg_test_1"});
        assert_eq!(
            t.line(&again).unwrap().by_model["claude-haiku-5-5"].output,
            600
        );
    }

    #[test]
    fn without_partial_messages_the_result_brings_the_final_output() {
        // The real stream without the flag (2026-11-25): the assistant event says 8, the
        // result's per-model numbers 37.
        let mut t = TurnMeter::default();
        let a = t
            .line(&json!({"type":"assistant","message":{"id":"msg_test_2","model":"claude-test-5-2","role":"assistant",
                "content":[{"type":"text","text":"Hi!"}],
                "usage":{"input_tokens":2,"cache_creation_input_tokens":39496,"cache_read_input_tokens":0,"output_tokens":8}},
                "parent_tool_use_id":null}))
            .unwrap();
        assert_eq!(a.by_model["claude-test-5-2"].output, 8);
        let r = json!({"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"Hi!",
            "usage":{"input_tokens":2,"cache_creation_input_tokens":39496,"cache_read_input_tokens":0,"output_tokens":37},
            "modelUsage":{"claude-test-5-2":{"inputTokens":2,"outputTokens":37,"cacheReadInputTokens":0,"cacheCreationInputTokens":39496}},
            "model_usage_since_last_result":{"claude-test-5-2":{"inputTokens":2,"outputTokens":37,"cacheReadInputTokens":0,"cacheCreationInputTokens":39496}}});
        let Some(Event::TurnDone { usage, .. }) = parse_event_in(&r, &mut t) else {
            panic!()
        };
        assert_eq!(usage, uu(2, 37, 0, 39496));
    }

    #[test]
    fn unattributed_main_loop_tokens_go_to_the_main_loops_model_not_the_first_key() {
        // The main loop runs on claude-z-main (init and its messages); a subagent on
        // claude-a-cheap, alphabetically first. The result's main-loop usage has 500 output
        // tokens no message showed: they are booked to the main loop's model.
        let mut t = TurnMeter::default();
        t.line(&json!({"type":"system","subtype":"init","model":"claude-z-main"}));
        t.line(&assistant("m1", "claude-z-main", 10, 5, 0, 0));
        let mut sub = assistant("s1", "claude-a-cheap", 10, 5, 0, 0);
        sub["parent_tool_use_id"] = json!("tu1");
        t.line(&sub);
        let r = json!({"type":"result","subtype":"success","usage":{"input_tokens":10,"output_tokens":505},
            "model_usage_since_last_result":{"claude-a-cheap":{"inputTokens":10,"outputTokens":5},"claude-z-main":{"inputTokens":10,"outputTokens":5}}});
        let Some(Event::TurnDone { meter, model, .. }) = parse_event_in(&r, &mut t) else {
            panic!()
        };
        assert_eq!(meter.by_model["claude-z-main"].output, 505);
        assert_eq!(meter.by_model["claude-a-cheap"].output, 5);
        assert_eq!(model.as_deref(), Some("claude-z-main"));
        // No stream model at all: the configured one (else `unknown`, which has no price).
        let mut t = TurnMeter::new(Some("claude-configured".into()));
        let r = json!({"type":"result","subtype":"success","usage":{"input_tokens":7}});
        let Some(Event::TurnDone { meter, .. }) = parse_event_in(&r, &mut t) else {
            panic!()
        };
        assert_eq!(meter.by_model["claude-configured"].input, 7);
    }

    #[test]
    fn the_stdin_line_has_the_measured_shape() {
        let v: Value = serde_json::from_str(&user_line("hi")).unwrap();
        assert_eq!(
            v,
            json!({"type":"user","message":{"role":"user","content":"hi"},"parent_tool_use_id":null})
        );
    }

    #[tokio::test]
    async fn long_lines_are_refused() {
        let data: &[u8] = b"short\nlonger than ten bytes\n";
        let mut r = BufReader::new(data);
        assert_eq!(
            read_line_capped(&mut r, 10).await.unwrap().unwrap(),
            b"short"
        );
        assert!(read_line_capped(&mut r, 10).await.is_err());
    }
}
