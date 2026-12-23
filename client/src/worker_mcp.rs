//! `cosmea worker-mcp`: the per-worker MCP server, started by the agent program over stdio
//! (newline-delimited JSON-RPC). It holds no token: every tool call goes, with the one-time
//! worker key from its key file (`--key-file`, else `COSMEA_WORKER_KEY`), to the runner's worker socket
//! (`COSMEA_WORKER_SOCKET`), and the runner decides what it may do
//! (`runner::worker_api`). Protocol: the legacy (handshake) era the agent programs speak:
//! `initialize`, `notifications/*` (ignored), `ping`, `tools/list`, `tools/call`.

use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, BufReader};

use crate::runner::worker::claude::read_line_capped;
use crate::runner::worker_api::MAX_REQUEST;

pub const ENV_KEY: &str = "COSMEA_WORKER_KEY";
pub const ENV_SOCKET: &str = "COSMEA_WORKER_SOCKET";
pub const VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

/// Stage M4h step 2: how long a connection to the in-container socket is tried again while
/// the socket is missing or refuses (the worker's gate may come up a moment late).
pub const CONNECT_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// Connect to the runner's worker socket. Only for the in-container path
/// ([`crate::runner::isolation::SOCKET`]) a missing or refusing socket is tried again for up
/// to [`CONNECT_RETRY`]; on the host it is one attempt, as before.
pub async fn connect(socket: &str) -> std::io::Result<tokio::net::UnixStream> {
    connect_with(socket, socket == crate::runner::isolation::SOCKET).await
}

async fn connect_with(socket: &str, retry: bool) -> std::io::Result<tokio::net::UnixStream> {
    let deadline = tokio::time::Instant::now() + CONNECT_RETRY;
    loop {
        match tokio::net::UnixStream::connect(socket).await {
            Ok(s) => return Ok(s),
            Err(e)
                if retry
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    )
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

fn answer(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Ask the runner: one line out, one line back.
async fn call_runner(socket: &str, key: &str, tool: &str, args: &Value) -> (String, bool) {
    let r = async {
        let s = connect(socket).await.map_err(|_| {
            "the runner is not reachable (it may have stopped this worker)".to_string()
        })?;
        let (r, mut w) = s.into_split();
        let line = json!({ "key": key, "tool": tool, "args": args }).to_string() + "\n";
        w.write_all(line.as_bytes())
            .await
            .map_err(|e| format!("write: {e}"))?;
        let mut r = tokio::io::BufReader::new(r);
        let back = read_line_capped(&mut r, 16 * 1024 * 1024)
            .await?
            .ok_or("the runner closed the connection")?;
        let v: Value = serde_json::from_slice(&back).map_err(|_| "a broken answer".to_string())?;
        Ok::<_, String>((
            v["text"].as_str().unwrap_or("").to_string(),
            v["isError"].as_bool().unwrap_or(true),
        ))
    };
    // Stage M3j: a checkpoint commits and pushes before it answers (bounded by the runner);
    // stage M4l C-R3: so does `run_checks` (commit, scan, upload, request).
    let wait = crate::runner::worker_api::long_call_wait(tool)
        .unwrap_or(std::time::Duration::from_secs(90));
    match tokio::time::timeout(wait, r).await {
        Ok(Ok(x)) => x,
        Ok(Err(e)) => (e, true),
        Err(_) => ("the runner did not answer in time".into(), true),
    }
}

/// Answer one message (None for notifications).
pub async fn handle(msg: &Value, socket: &str, key: &str) -> Option<Value> {
    handle_with(msg, socket, key, false).await
}

/// [`handle`]; `closed` (stage M4k C-W4, `--closed`): the closed tool descriptions.
pub async fn handle_with(msg: &Value, socket: &str, key: &str, closed: bool) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg["method"].as_str().unwrap_or("");
    Some(match method {
        "initialize" => {
            let asked = msg["params"]["protocolVersion"].as_str().unwrap_or("");
            let v = if VERSIONS.contains(&asked) {
                asked
            } else {
                VERSIONS[1]
            };
            answer(
                &id,
                json!({
                    "protocolVersion": v,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "cosmea-worker", "version": crate::api::VERSION },
                    "instructions": "Tools for your one task on the Cosmea board: read it, post notes, ask, checkpoint, submit. Your task is fixed; no tool takes another.",
                }),
            )
        }
        "ping" => answer(&id, json!({})),
        "tools/list" => answer(
            &id,
            json!({ "tools": crate::runner::worker_api::tools_for(closed) }),
        ),
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("");
            let args = msg["params"]
                .get("arguments")
                .cloned()
                .unwrap_or(Value::Null);
            let (text, is_error) = call_runner(socket, key, name, &args).await;
            answer(
                &id,
                json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }),
            )
        }
        _ => rpc_error(&id, -32601, "method not found"),
    })
}

/// Serve stdin/stdout until stdin ends. The worker key comes from `key_file` (how the runner
/// starts it since stage M2e: a 0600 file beside the worktree), else the environment.
pub async fn run(key_file: Option<&std::path::Path>) -> Result<(), String> {
    run_with(key_file, false).await
}

/// [`run`]; `closed`: the tool descriptions of a write-only job (stage M4k C-W4).
pub async fn run_with(key_file: Option<&std::path::Path>, closed: bool) -> Result<(), String> {
    let key = match key_file {
        Some(f) => read_key_file(f).ok_or_else(|| {
            "the worker key file is missing or not a key: `cosmea worker-mcp` is started by the runner's workers only".to_string()
        })?,
        None => std::env::var(ENV_KEY).map_err(|_| {
            format!("{ENV_KEY} is not set: `cosmea worker-mcp` is started by the runner's workers only")
        })?,
    };
    let socket = std::env::var(ENV_SOCKET).map_err(|_| format!("{ENV_SOCKET} is not set"))?;
    let mut input = BufReader::new(tokio::io::stdin());
    let mut out = tokio::io::stdout();
    loop {
        let line = match read_line_capped(&mut input, MAX_REQUEST).await {
            Ok(Some(l)) => l,
            Ok(None) => return Ok(()),
            Err(e) => return Err(e),
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let reply = match serde_json::from_slice::<Value>(&line) {
            Ok(Value::Object(m)) => handle_with(&Value::Object(m), &socket, &key, closed).await,
            _ => Some(rpc_error(&Value::Null, -32700, "parse error")),
        };
        if let Some(r) = reply {
            let s = r.to_string() + "\n";
            out.write_all(s.as_bytes())
                .await
                .map_err(|e| format!("stdout: {e}"))?;
            out.flush().await.map_err(|e| format!("stdout: {e}"))?;
        }
    }
}

/// The reason shown when the runner cannot be asked (fixed: no local detail).
pub const HOOK_UNREACHABLE: &str =
    "refused: the runner could not be asked about this call, so it is not allowed";
/// The longest hook input read from the agent program.
pub const MAX_HOOK_INPUT: usize = 1024 * 1024;
/// How long the hook waits for the runner (below the agent program's hook timeout).
pub const HOOK_WAIT_SECS: u64 = 20;

/// What `cosmea worker-hook` prints and how it exits for one decision: a refusal prints the
/// `PreToolUse` deny JSON on stdout and the reason on stderr and exits 2 (both forms block);
/// no objection prints nothing and exits 0 (the agent program's own rules still decide).
pub fn hook_output(answer: &Value) -> (String, String, i32) {
    if answer["decision"] == "allow" {
        return (String::new(), String::new(), 0);
    }
    let reason = answer["reason"]
        .as_str()
        .filter(|r| r.starts_with("refused") && r.len() < 200 && !r.chars().any(char::is_control))
        .unwrap_or(HOOK_UNREACHABLE);
    let out = json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    });
    (out.to_string() + "\n", reason.to_string() + "\n", 2)
}

/// Ask the runner about one hook input; any failure is a refusal.
pub async fn hook_decision(input: &[u8], socket: Option<&str>, key: Option<&str>) -> Value {
    let deny = || json!({ "decision": "deny", "reason": HOOK_UNREACHABLE });
    let (Some(socket), Some(key)) = (socket, key) else {
        return deny();
    };
    let Ok(ev) = serde_json::from_slice::<Value>(input) else {
        return deny();
    };
    let req = json!({
        "key": key,
        "op": "pre_tool",
        "tool": ev["tool_name"].as_str().unwrap_or(""),
        "input": ev.get("tool_input").cloned().unwrap_or(Value::Null),
        "id": ev["tool_use_id"].as_str(),
        // Stage M3m: where the call runs (an allow-once entry is for that directory only).
        "cwd": ev["cwd"].as_str(),
    });
    let ask = async {
        let s = connect(socket).await.ok()?;
        let (r, mut w) = s.into_split();
        w.write_all((req.to_string() + "\n").as_bytes())
            .await
            .ok()?;
        let mut r = BufReader::new(r);
        let back = read_line_capped(&mut r, 64 * 1024).await.ok()??;
        serde_json::from_slice::<Value>(&back).ok()
    };
    match tokio::time::timeout(std::time::Duration::from_secs(HOOK_WAIT_SECS), ask).await {
        Ok(Some(v)) if v["decision"] == "allow" || v["decision"] == "deny" => v,
        _ => deny(),
    }
}

/// `cosmea worker-hook`: the agent program's `PreToolUse` hook. Reads the hook JSON on stdin,
/// asks the runner over the worker socket with the worker key (both from the environment),
/// prints the decision; any failure (no key, no runner, a broken answer, a timeout) refuses.
/// Returns the exit code.
pub async fn hook(key_file: Option<&std::path::Path>) -> i32 {
    use tokio::io::AsyncReadExt;
    let mut input = Vec::new();
    let read = tokio::io::stdin()
        .take(MAX_HOOK_INPUT as u64 + 1)
        .read_to_end(&mut input)
        .await;
    let answer = if read.is_err() || input.len() > MAX_HOOK_INPUT {
        json!({ "decision": "deny", "reason": HOOK_UNREACHABLE })
    } else {
        // The key from its file (how the runner starts it); else the environment.
        let key = match key_file {
            Some(f) => read_key_file(f),
            None => std::env::var(ENV_KEY).ok(),
        };
        let socket = std::env::var(ENV_SOCKET).ok();
        hook_decision(&input, socket.as_deref(), key.as_deref()).await
    };
    let (out, err, code) = hook_output(&answer);
    let mut o = tokio::io::stdout();
    let _ = o.write_all(out.as_bytes()).await;
    let _ = o.flush().await;
    let mut e = tokio::io::stderr();
    let _ = e.write_all(err.as_bytes()).await;
    let _ = e.flush().await;
    code
}

/// A worker key file: one line of 32 to 128 hex digits (anything else: no key).
pub fn read_key_file(f: &std::path::Path) -> Option<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(f)
        .ok()?
        .take(256)
        .read_to_string(&mut text)
        .ok()?;
    let k = text.trim();
    ((32..=128).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| k.to_string())
}

#[cfg(test)]
mod hook_tests {
    use super::*;

    #[test]
    fn a_refusal_blocks_both_ways_and_allow_prints_nothing() {
        assert_eq!(
            hook_output(&json!({"decision": "allow"})),
            (String::new(), String::new(), 0)
        );
        let (out, err, code) = hook_output(&json!({"decision": "deny", "reason": "refused: x"}));
        assert_eq!(code, 2);
        assert_eq!(err, "refused: x\n");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        // A reason that is not one of ours is replaced.
        for odd in [
            json!({"decision": "deny", "reason": "/home/u/x"}),
            json!({}),
            json!({"decision": "maybe"}),
        ] {
            let (_, err, code) = hook_output(&odd);
            assert_eq!((err.as_str(), code), (&*format!("{HOOK_UNREACHABLE}\n"), 2));
        }
    }

    #[tokio::test]
    async fn no_runner_means_refused() {
        let ev = br#"{"tool_name":"Bash","tool_input":{"command":"ls"},"tool_use_id":"t1"}"#;
        for (sock, key) in [
            (Some("/nonexistent/cosmea-no-runner.sock"), Some("k")),
            (None, Some("k")),
            (Some("/nonexistent/x.sock"), None),
        ] {
            assert_eq!(hook_decision(ev, sock, key).await["decision"], "deny");
        }
        assert_eq!(
            hook_decision(b"not json", Some("/x"), Some("k")).await["reason"],
            HOOK_UNREACHABLE
        );
    }
}

#[cfg(test)]
mod connect_tests {
    use super::*;

    /// Stage M4h step 2: the in-container client waits a moment for a late gate; the host
    /// path is one attempt.
    #[tokio::test]
    async fn only_the_in_container_socket_is_tried_again() {
        let d = std::env::temp_dir().join(format!(
            "wm-{}",
            crate::runner::worker::random_hex(4).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let sock = d.join("s");
        let path = sock.display().to_string();
        // Missing, no retry: at once.
        let t0 = std::time::Instant::now();
        assert!(connect_with(&path, false).await.is_err());
        assert!(t0.elapsed() < std::time::Duration::from_secs(1));
        // The host path never retries (it is not the in-container one).
        assert!(connect(&path).await.is_err());
        assert!(t0.elapsed() < std::time::Duration::from_secs(1));
        // With retry: the socket shows up late and is reached.
        let s2 = sock.clone();
        let late = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            tokio::net::UnixListener::bind(&s2).unwrap()
        });
        let t1 = std::time::Instant::now();
        let c = connect_with(&path, true).await;
        let _l = late.await.unwrap();
        assert!(c.is_ok(), "{c:?}");
        assert!(t1.elapsed() >= std::time::Duration::from_millis(300));
        // Never longer than the bound.
        let _ = std::fs::remove_file(&sock);
        let t2 = std::time::Instant::now();
        assert!(connect_with(&path, true).await.is_err());
        let e = t2.elapsed();
        assert!(e >= CONNECT_RETRY && e < CONNECT_RETRY + std::time::Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod key_file_tests {
    #[test]
    fn a_key_file_holds_one_hex_key_or_nothing() {
        let d = std::env::temp_dir().join(format!(
            "kf-{}",
            crate::runner::worker::random_hex(4).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("hook.key");
        let k = "ab".repeat(32);
        std::fs::write(&f, format!("{k}\n")).unwrap();
        assert_eq!(super::read_key_file(&f), Some(k));
        std::fs::write(&f, "not a key\n").unwrap();
        assert_eq!(super::read_key_file(&f), None);
        assert_eq!(super::read_key_file(&d.join("missing")), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
