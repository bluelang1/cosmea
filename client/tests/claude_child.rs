//! The Claude Code product against a scripted stand-in for `claude` (a shell script run as
//! `sh <script>`): the command line, the child's whole environment, the stdin line, a turn's
//! result, the exit on closed stdin, the version check, a kill that ends the whole process
//! group, grandchildren ended after a normal exit too, and leftover groups reaped at start.
#![cfg(unix)]

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use cosmea::runner::job::{reap_leftovers, PID_FILE};
use cosmea::runner::log::Log;
use cosmea::runner::worker::claude::ClaudeCode;
use cosmea::runner::worker::{Event, Product, StartSpec, Usage, Worker};

fn scratch() -> PathBuf {
    let d = std::env::temp_dir().join(format!("cc-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The stand-in, run through `sh` (no exec of a file just written: no "text file busy").
fn stand_in(dir: &Path, body: &str, model: Option<&str>) -> ClaudeCode {
    let p = dir.join("claude.sh");
    std::fs::write(&p, body).unwrap();
    let mut c = ClaudeCode::new(Some("/bin/sh".into()), model.map(String::from));
    c.launcher_args = vec![p.display().to_string()];
    c
}

const FAKE: &str = r#"if [ "$1" = "--version" ]; then echo "2.1.325 (Claude Code)"; exit 0; fi
env > "$PWD/env.txt"
printf '%s\n' "$@" > "$PWD/args.txt"
while IFS= read -r line; do
  printf '%s\n' "$line" > "$PWD/stdin.txt"
  echo '{"type":"system","subtype":"init","permissionMode":"dontAsk"}'
  echo 'not json'
  echo '{"type":"result","subtype":"success","is_error":false,"result":"all done","usage":{"input_tokens":5,"output_tokens":6,"cache_read_input_tokens":7,"cache_creation_input_tokens":8},"model_usage_since_last_result":{"claude-haiku-4-5":{}},"permission_denials":[{"tool_name":"Bash","tool_use_id":"tu1","tool_input":{"command":"ls"}}]}'
done
echo "bye" >&2
exit 0
"#;

fn spec(dir: &Path) -> StartSpec {
    StartSpec {
        cwd: dir.to_path_buf(),
        env: vec![("COSMEA_WORKER_KEY".into(), "k".repeat(64))],
        mcp_config: dir.join("mcp.json"),
        rules_file: dir.join("rules.md"),
        session_id: "00000000-0000-4000-8000-000000000001".into(),
        settings_file: Some(dir.join("settings.json")),
        closed: false,
    }
}

/// The next event that is not progress (stage M2e: every other line is one).
async fn next(w: &mut Worker) -> Event {
    loop {
        let e = tokio::time::timeout(Duration::from_secs(30), w.events.recv())
            .await
            .expect("an event in time")
            .expect("the channel is open");
        if !matches!(e, Event::Progress(_) | Event::Model(_)) {
            return e;
        }
    }
}

/// Wait for a file with content (written to a temporary name and moved into place).
async fn read_when_ready(p: &Path) -> String {
    for _ in 0..500 {
        if let Ok(t) = std::fs::read_to_string(p) {
            if !t.trim().is_empty() {
                return t.trim().to_string();
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{} never appeared", p.display());
}

/// Gone, or a zombie nobody waits for (its parent is gone too): up to 5 s.
async fn gone(pid: &str) -> bool {
    for _ in 0..100 {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if stat.is_empty() || stat.starts_with('Z') {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn a_turn_goes_in_as_one_line_and_comes_back_as_one_result_with_a_clean_environment() {
    let dir = scratch();
    let cc = stand_in(&dir, FAKE, Some("haiku"));
    assert_eq!(cc.check().unwrap(), "2.1.325");
    let mut w = cc.start(spec(&dir)).unwrap();
    w.send("do the task").unwrap();
    assert_eq!(
        next(&mut w).await,
        Event::TurnDone {
            ok: true,
            text: "all done".into(),
            usage: Usage {
                input: 5,
                output: 6,
                cache_read: 7,
                cache_write: 8
            },
            model: Some("claude-haiku-4-5".into()),
            meter: {
                let mut m = cosmea::runner::worker::Meter::default();
                m.add_usage(
                    "claude-haiku-4-5",
                    &Usage {
                        input: 5,
                        output: 6,
                        cache_read: 7,
                        cache_write: 8,
                    },
                );
                m
            },
            cumulative: Default::default(),
            denied: vec![cosmea::runner::worker::Denial {
                tool: "Bash".into(),
                id: Some("tu1".into()),
                input: serde_json::json!({ "command": "ls" }),
            }],
            limited: None,
        }
    );
    w.close_input();
    match next(&mut w).await {
        Event::Exited { code, detail } => {
            assert_eq!(code, Some(0));
            assert_eq!(detail, "bye");
        }
        e => panic!("{e:?}"),
    }
    w.mark_exited();
    let stdin = std::fs::read_to_string(dir.join("stdin.txt")).unwrap();
    assert_eq!(
        stdin.trim(),
        r#"{"message":{"content":"do the task","role":"user"},"parent_tool_use_id":null,"type":"user"}"#
    );
    let args = std::fs::read_to_string(dir.join("args.txt")).unwrap();
    assert!(
        args.contains(&format!(
            "--permission-mode\ndontAsk\n--setting-sources\n\n--strict-mcp-config\n--settings\n{}\n--mcp-config\n",
            dir.join("settings.json").display()
        )),
        "{args}"
    );
    assert!(
        !args.contains("--allowedTools") && !args.contains("Bash"),
        "{args}"
    );
    // The whole environment: the allowlist (as far as this test's own environment has them),
    // the fixed settings and the worker key. `sh` adds PWD, SHLVL and `_` itself.
    let env = std::fs::read_to_string(dir.join("env.txt")).unwrap();
    assert!(env.lines().any(|l| l == "COSMEA_WORKER=1"), "{env}");
    for line in env.lines() {
        let name = line.split('=').next().unwrap();
        assert!(
            cosmea::runner::worker::claude::ENV_ALLOW.contains(&name)
                || [
                    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
                    "DISABLE_AUTOUPDATER",
                    "COSMEA_WORKER",
                    "COSMEA_WORKER_KEY",
                    "PWD",
                    "SHLVL",
                    "_",
                    "OLDPWD"
                ]
                .contains(&name),
            "unexpected variable {name} in the child's environment"
        );
        assert!(!line.contains("cosmea_"), "{line}");
    }
    assert!(env.contains("COSMEA_WORKER_KEY=kkkk"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_old_claude_is_refused() {
    let dir = scratch();
    let cc = stand_in(&dir, "echo '2.1.301 (Claude Code)'\n", None);
    let e = cc.check().unwrap_err();
    assert!(e.contains("too old") && e.contains("2.1.302"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The "agent" starts a grandchild that would outlive a plain kill of the child, records its
/// pid atomically (temporary name, then `mv`), then waits on stdin.
const GRANDCHILD: &str = r#"sleep 300 &
echo $! > "$PWD/grandchild.tmp" && mv "$PWD/grandchild.tmp" "$PWD/grandchild.txt"
while IFS= read -r line; do :; done
"#;

#[tokio::test]
async fn a_kill_ends_the_whole_process_group() {
    let dir = scratch();
    let cc = stand_in(&dir, GRANDCHILD, None);
    let mut w = cc.start(spec(&dir)).unwrap();
    let gc = read_when_ready(&dir.join("grandchild.txt")).await;
    w.kill();
    match next(&mut w).await {
        Event::Exited { code, .. } => assert_eq!(code, None, "ended by a signal"),
        e => panic!("{e:?}"),
    }
    w.mark_exited();
    assert!(gone(&gc).await, "the grandchild {gc} survived the kill");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_normal_exit_ends_the_grandchildren_too() {
    let dir = scratch();
    let cc = stand_in(&dir, GRANDCHILD, None);
    let mut w = cc.start(spec(&dir)).unwrap();
    let gc = read_when_ready(&dir.join("grandchild.txt")).await;
    w.close_input();
    match next(&mut w).await {
        Event::Exited { code, .. } => assert_eq!(code, Some(0)),
        e => panic!("{e:?}"),
    }
    w.mark_exited();
    assert!(
        gone(&gc).await,
        "the grandchild {gc} outlived a normal exit"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn leftover_worker_groups_are_reaped_only_when_they_are_ours() {
    let work = scratch();
    // Ours: its command line carries the recorded session id.
    let mut ours = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "sleep 300; :",
            "worker",
            "--session-id",
            "11111111-2222-4333-8444-555555555555",
        ])
        .process_group(0)
        .spawn()
        .unwrap();
    // Not ours: the recorded session id is not in its command line.
    let mut other = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 300; :"])
        .process_group(0)
        .spawn()
        .unwrap();
    for (name, pid, session) in [
        (
            "t-1-aaaa",
            ours.id(),
            "11111111-2222-4333-8444-555555555555",
        ),
        (
            "t-2-bbbb",
            other.id(),
            "99999999-2222-4333-8444-555555555555",
        ),
    ] {
        std::fs::create_dir_all(work.join(name)).unwrap();
        std::fs::write(work.join(name).join(PID_FILE), format!("{pid} {session}\n")).unwrap();
    }
    let (log, buf) = Log::buffer(false);
    reap_leftovers(&work, &log);
    assert!(gone(&ours.id().to_string()).await, "our leftover survived");
    assert!(
        !gone(&other.id().to_string()).await,
        "someone else's process was killed"
    );
    assert!(!work.join("t-1-aaaa").join(PID_FILE).exists());
    assert!(!work.join("t-2-bbbb").join(PID_FILE).exists());
    assert_eq!(
        buf.text().matches("killed a worker left running").count(),
        1
    );
    cosmea::runner::worker::claude::kill_group(other.id());
    let _ = other.wait();
    let _ = ours.wait();
    let _ = std::fs::remove_dir_all(&work);
}

/// The usage limit as the program reports it: a `rate_limit_event` with status `rejected`
/// before a failed result; the turn carries the limit and its reset time.
const LIMITED: &str = r#"if [ "$1" = "--version" ]; then echo "2.1.325 (Claude Code)"; exit 0; fi
while IFS= read -r line; do
  echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":RESET}}'
  echo '{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":RESET,"rateLimitType":"five_hour"}}'
  echo '{"type":"result","subtype":"success","is_error":true,"result":"limit reached","usage":{}}'
done
exit 0
"#;

#[tokio::test]
async fn a_rejected_rate_limit_event_marks_the_turn_as_limited() {
    let dir = scratch();
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 1800;
    let cc = stand_in(&dir, &LIMITED.replace("RESET", &at.to_string()), None);
    let mut w = cc.start(spec(&dir)).unwrap();
    w.send("do the task").unwrap();
    match next(&mut w).await {
        Event::TurnDone { ok, limited, .. } => {
            assert!(!ok);
            assert_eq!(
                limited,
                Some(cosmea::runner::worker::Limit {
                    resets_at: Some(at)
                })
            );
        }
        e => panic!("{e:?}"),
    }
    w.close_input();
    let _ = next(&mut w).await;
    w.mark_exited();
    let _ = std::fs::remove_dir_all(&dir);
}
