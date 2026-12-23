//! Stage M4h step 1: container mode against a scripted stand-in for the docker CLI (run as
//! `sh <script>`; it records every call and, for `run`, runs the scripted `claude` with the
//! arguments after the image). No real docker is run. Covered: the version check inside the
//! image, a turn through `docker run -i`, the stop sequence on a normal end (`docker stop -t 5`,
//! `docker rm -f`), a kill that removes the container, the reaper by label, a docker CLI that
//! does not answer, and the environment allowlist.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use cosmea::runner::isolation::{self, ContainerSpec, Isolation, TransportKind, Upstream};
use cosmea::runner::transport::Transport;
use cosmea::runner::worker::claude::ClaudeCode;
use cosmea::runner::worker::{Event, Product, StartSpec, Worker};
use cosmea::runner::worker_api::{Grant, Grants, WorkerApi};

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn scratch() -> PathBuf {
    let d = std::env::temp_dir().join(format!("ct-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn image() -> String {
    format!("example.test/worker@sha256:{DIGEST}")
}

/// The docker stand-in: one line per call (`CALL [arg] [arg] …`) in `docker.log`.
fn fake_docker(dir: &Path, version_answers: bool) -> PathBuf {
    let p = dir.join("docker.sh");
    let version = if version_answers {
        "echo 29.0.0; exit 0"
    } else {
        "echo 'Cannot connect to the Docker daemon' >&2; exit 1"
    };
    std::fs::write(
        &p,
        format!(
            r#"D='{d}'
IMG='{img}'
{{ printf 'CALL'; for a in "$@"; do printf ' [%s]' "$a"; done; printf '\n'; }} >> "$D/docker.log"
printf '%s %s|%s|%s|%s\n' "$1" "$2" "${{DOCKER_CONFIG-unset}}" "${{DOCKER_HOST-unset}}" "${{DOCKER_CONTEXT-unset}}" >> "$D/env.log"
case "$1" in
  version) {version} ;;
  ps)
    case "$*" in
      *name=^cosmea-g-*) if [ -f "$D/stuck" ] || [ -f "$D/gate-stuck" ]; then echo deadbeef; fi; exit 0 ;;
      *name=*) if [ -f "$D/stuck" ]; then echo deadbeef; fi; exit 0 ;;
    esac
    cat "$D/ps.txt" 2>/dev/null; exit 0 ;;
  rm) if [ -f "$D/rm-hangs" ]; then sleep 30; fi; if [ -f "$D/rm-fails" ]; then exit 1; fi; exit 0 ;;
  stop) exit 0 ;;
  volume)
    case "$2" in
      create)
        if [ -f "$D/volume-fails" ]; then exit 1; fi
        case "$*" in *cosmea.role=cache*) if [ -f "$D/cache-fails" ]; then exit 1; fi ;; esac
        exit 0 ;;
      rm) exit 0 ;;
      ls)
        case "$*" in
          *label=*) cat "$D/vols.txt" 2>/dev/null; exit 0 ;;
          *name=*) if [ -f "$D/volume-stuck" ]; then printf '%s\n' "${{5#name=}}"; fi; exit 0 ;;
        esac
        exit 0 ;;
    esac
    exit 1 ;;
  inspect) if [ -f "$D/gate-down" ]; then echo false; else echo true; fi; exit 0 ;;
  run)
    if [ "$2" = "-d" ]; then
      if [ -f "$D/gate-fails" ]; then exit 125; fi
      if [ -f "$D/gate-slow" ]; then sleep 0.5; fi
      echo 0123abcd; exit 0
    fi
    while [ "$#" -gt 0 ] && [ "$1" != "$IMG" ]; do shift; done
    shift; shift
    exec sh "$D/claude.sh" "$@"
    ;;
esac
exit 1
"#,
            d = dir.display(),
            img = image(),
        ),
    )
    .unwrap();
    p
}

const FAKE_CLAUDE: &str = r#"if [ "$1" = "--version" ]; then echo "2.1.325 (Claude Code)"; exit 0; fi
printf '%s\n' "$@" > "$PWD/args.txt"
while IFS= read -r line; do
  echo '{"type":"system","subtype":"init","permissionMode":"dontAsk"}'
  echo '{"type":"result","subtype":"success","is_error":false,"result":"all done","usage":{"input_tokens":1,"output_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}'
done
exit 0
"#;

/// Answers one turn, then never ends by itself (stdin closing is ignored).
const STUBBORN_CLAUDE: &str = r#"read -r line
echo '{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":1,"output_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}'
while true; do sleep 1; done
"#;

fn spec_of(script: &Path) -> ContainerSpec {
    ContainerSpec {
        docker: "/bin/sh".into(),
        docker_launcher_args: vec![script.display().to_string()],
        image: image(),
        runner_id: isolation::runner_id("/test/runner.workers.sock"),
        uid: 501,
        gid: 20,
        cpus: 2,
        memory_mb: 1024,
        pids: 256,
        tmp_mb: 64,
        home_mb: 64,
        cache_mb: 128,
        // A hanging docker call is cut after a second here.
        call_secs: 1,
        // These tests drive the launcher itself; the runner refuses work without the switch.
        allow_unreleased_image: true,
        transport: TransportKind::Tcp,
        gate_image: format!("example.test/gate@sha256:{}", "c".repeat(64)),
        clean_cli: None,
        // Stage M4i phase 2: every worker has its egress proxy (an obviously fake key; the
        // upstream is never reached here).
        egress: Some(Box::new(isolation::EgressSpec {
            upstream: "http://127.0.0.1:9".into(),
            key: cosmea::runner::egress::Secret::new(FAKE_KEY.into()).unwrap(),
        })),
    }
}

/// Never a real key.
const FAKE_KEY: &str = "sk-ant-test-key-not-real-container";

/// A worker socket service with one grant (`KEY`), as the runner builds per worker.
fn api() -> WorkerApi {
    let (log, _) = cosmea::runner::log::Log::buffer(false);
    let grants = Grants::default();
    grants.insert(KEY, std::sync::Arc::new(Grant::new("t", 7, 1)));
    WorkerApi {
        api: cosmea::api::Api::new("http://127.0.0.1:9").unwrap(),
        token: cosmea::Token::new("cosmea_abcdefgh_not-a-real-token"),
        grants,
        log,
        status: None,
        max_connections: 8,
    }
}

const KEY: &str = "abababababababababababababababababababababababababababababababab";

/// Where the per-worker TCP listener of `t` is (from the gate's fixed argv).
fn port_of(t: &Transport) -> u16 {
    match &t.gate.upstream {
        Upstream::Tcp(p) => *p,
        Upstream::Unix(_) => panic!("not tcp"),
    }
}

/// Whether something answers on 127.0.0.1:`port`.
async fn listening(port: u16) -> bool {
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .is_ok()
}

/// A task directory like the runner's: `<dir>/core-7-ab/{tree/.git, settings.json, …}`.
fn task_dir(dir: &Path) -> (PathBuf, StartSpec) {
    let t = dir.join("core-7-ab");
    let tree = t.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(
        tree.join(".git"),
        "gitdir: /elsewhere/cache/x.git/worktrees/w\n",
    )
    .unwrap();
    for f in ["settings.json", "mcp.json", "rules.md"] {
        std::fs::write(t.join(f), "{}").unwrap();
    }
    std::fs::write(t.join("hook.key"), "key-placeholder\n").unwrap();
    let spec = StartSpec {
        cwd: tree,
        env: vec![("COSMEA_WORKER_SOCKET".into(), isolation::SOCKET.to_string())],
        mcp_config: t.join("mcp.json"),
        rules_file: t.join("rules.md"),
        session_id: "00000000-0000-4000-8000-000000000009".into(),
        settings_file: Some(t.join("settings.json")),
        closed: false,
    };
    (t, spec)
}

fn product(dir: &Path, claude: &str, version_answers: bool) -> (ClaudeCode, ContainerSpec) {
    std::fs::write(dir.join("claude.sh"), claude).unwrap();
    let script = fake_docker(dir, version_answers);
    let c = spec_of(&script);
    let mut cc = ClaudeCode::new(None, None);
    cc.isolation = Isolation::Container(Box::new(c.clone()));
    (cc, c)
}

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

/// The docker calls so far, once `want` appears among them (polled, up to 20 s).
async fn calls_with(dir: &Path, want: &str) -> String {
    for _ in 0..400 {
        let t = std::fs::read_to_string(dir.join("docker.log")).unwrap_or_default();
        if t.contains(want) {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "{want} never called; calls: {}",
        std::fs::read_to_string(dir.join("docker.log")).unwrap_or_default()
    );
}

fn run_line(log: &str) -> String {
    log.lines()
        .find(|l| l.starts_with("CALL [run] [-i]") && !l.contains("[--version]"))
        .expect("a docker run call")
        .to_string()
}

#[tokio::test]
async fn a_turn_runs_through_docker_run_with_only_in_container_paths() {
    let dir = scratch();
    let (cc, c) = product(&dir, FAKE_CLAUDE, true);
    assert_eq!(isolation::check_docker(&c).unwrap(), "29.0.0");
    // The version is asked inside the image.
    assert_eq!(cc.check().unwrap(), "2.1.325");
    let log = calls_with(&dir, "[--version]").await;
    assert!(
        log.contains(&format!("[{}] [claude] [--version]", image())),
        "{log}"
    );

    let (t, spec) = task_dir(&dir);
    let tree = spec.cwd.clone();
    let mut w = cc.start(spec).unwrap();
    w.send("do the task").unwrap();
    match next(&mut w).await {
        Event::TurnDone { ok, text, .. } => assert!(ok && text == "all done"),
        e => panic!("{e:?}"),
    }
    w.close_input();
    match next(&mut w).await {
        Event::Exited { code, .. } => assert_eq!(code, Some(0)),
        e => panic!("{e:?}"),
    }
    w.mark_exited();

    let log = calls_with(&dir, "[rm] [-f] [cosmea-w-").await;
    let run = run_line(&log);
    let name = run
        .split("[--name] [")
        .nth(1)
        .and_then(|r| r.split(']').next())
        .unwrap()
        .to_string();
    assert!(
        name.starts_with("cosmea-w-") && name.contains("-core-7-ab-"),
        "{name}"
    );
    for want in [
        "[run] [-i] [--rm] [--init]".to_string(),
        "[--network] [none] [--read-only]".into(),
        "[--user] [501:20] [--cap-drop] [ALL] [--security-opt] [no-new-privileges]".into(),
        format!("[--label] [cosmea.runner={}]", c.runner_id),
        "[--label] [cosmea.task=core-7-ab]".into(),
        format!(
            "[--mount] [type=bind,source={},target=/work]",
            tree.display()
        ),
        format!(
            "[--mount] [type=bind,source={}/.git,target=/work/.git,readonly]",
            tree.display()
        ),
        format!(
            "[--mount] [type=bind,source={}/hook.key,target=/cosmea/hook.key,readonly]",
            t.display()
        ),
        "[-e] [HOME=/home/worker] [-e] [CLAUDE_CONFIG_DIR=/home/worker/.claude]".into(),
        "[-e] [COSMEA_WORKER_SOCKET=/run/cosmea/worker.sock]".into(),
    ] {
        assert!(run.contains(&want), "missing {want} in {run}");
    }
    assert!(
        !run.contains("--privileged") && !run.contains("docker.sock"),
        "{run}"
    );
    // Only the allowlist is passed, each with its value.
    let names: Vec<&str> = run
        .split("[-e] [")
        .skip(1)
        .map(|r| r.split('=').next().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "HOME",
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
            "DISABLE_AUTOUPDATER",
            "COSMEA_WORKER",
            "COSMEA_WORKER_SOCKET"
        ]
    );
    // The product's arguments inside the container: no host path.
    let args = std::fs::read_to_string(tree.join("args.txt")).unwrap();
    assert!(
        args.contains("--settings\n/cosmea/settings.json\n"),
        "{args}"
    );
    assert!(args.contains("--mcp-config\n/cosmea/mcp.json\n"), "{args}");
    assert!(
        args.contains("--append-system-prompt-file\n/cosmea/rules.md\n"),
        "{args}"
    );
    assert!(!args.contains(&dir.display().to_string()), "{args}");
    // The end: stop with a grace, then remove.
    assert!(
        log.contains(&format!("CALL [stop] [-t] [5] [{name}]")),
        "{log}"
    );
    assert!(log.contains(&format!("CALL [rm] [-f] [{name}]")), "{log}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stage M5c: what leads to a secure store or to the sign-in.
const STORE_NAMES: [&str; 6] = [
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "GNOME_KEYRING_CONTROL",
    "GNOME_KEYRING_PID",
    "COSMEA_TOKEN_STORE",
    "COSMEA_CONFIG_DIR",
];

/// Stage M5c. Runs itself again with [`STORE_NAMES`] set, so that the runner's side really has
/// something to leak.
#[tokio::test]
async fn a_worker_container_has_the_marker_and_no_way_to_the_sign_in() {
    const OUTER: &str = "/nonexistent/cosmea-m5c";
    let inner = STORE_NAMES
        .iter()
        .all(|k| std::env::var(k).is_ok_and(|v| v.starts_with(OUTER)));
    if !inner {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_worker_container_has_the_marker_and_no_way_to_the_sign_in",
            ])
            .envs(STORE_NAMES.map(|k| (k, format!("{OUTER}/{k}"))))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
        return;
    }

    let dir = scratch();
    let (cc, c) = product(&dir, FAKE_CLAUDE, true);
    let (t_dir, spec) = task_dir(&dir);
    // As the runner starts it: with the gate, the egress proxy and their volumes.
    let t = Transport::open(api(), KEY, &c, &t_dir, &dir).await.unwrap();
    let mut w = cc.start_contained(spec, t.clone()).unwrap();
    w.send("go").unwrap();
    assert!(matches!(next(&mut w).await, Event::TurnDone { .. }));
    w.close_input();
    assert!(matches!(next(&mut w).await, Event::Exited { .. }));
    assert!(w.wait_removed().await);
    w.mark_exited();
    let run = run_line(&std::fs::read_to_string(dir.join("docker.log")).unwrap());
    assert_eq!(run.matches("[-e] [COSMEA_WORKER=").count(), 1, "{run}");
    assert!(run.contains("[-e] [COSMEA_WORKER=1]"), "{run}");
    for name in STORE_NAMES {
        assert!(!run.contains(name), "{name}: {run}");
    }
    assert!(!run.contains(OUTER), "{run}");
    // Every mount is the task's own directory or one of this worker's volumes: neither the
    // configuration directory (COSMEA_CONFIG_DIR here) nor $XDG_RUNTIME_DIR.
    let task = format!("type=bind,source={}/", t_dir.display());
    let volumes = [
        "type=volume,source=cosmea-v-",
        "type=volume,source=cosmea-c-",
    ];
    let mounts: Vec<&str> = run.split("[--mount] [").skip(1).collect();
    assert!(!mounts.is_empty());
    for m in mounts {
        assert!(
            m.starts_with(&task) || volumes.iter().any(|v| m.starts_with(v)),
            "{m}"
        );
    }
    assert!(!run.contains("[-v]") && !run.contains("[--volume"), "{run}");

    // Asked for by name, they (and another value of the marker) refuse the start.
    for name in STORE_NAMES.iter().chain(&["COSMEA_WORKER"]) {
        let other = scratch();
        let (cc, _) = product(&other, FAKE_CLAUDE, true);
        let (_, mut spec) = task_dir(&other);
        spec.env.push((name.to_string(), "0".into()));
        let e = cc.start(spec).err().expect("refused");
        assert!(e.contains(&format!("{name} is not passed")), "{e}");
        let _ = std::fs::remove_dir_all(&other);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_kill_removes_the_container_not_only_the_docker_cli() {
    let dir = scratch();
    let (cc, _) = product(&dir, STUBBORN_CLAUDE, true);
    let (_, spec) = task_dir(&dir);
    let mut w = cc.start(spec).unwrap();
    w.send("go").unwrap();
    assert!(matches!(next(&mut w).await, Event::TurnDone { .. }));
    w.kill();
    let log = calls_with(&dir, "CALL [rm] [-f] [cosmea-w-").await;
    assert!(run_line(&log).contains("[--rm]"));
    match next(&mut w).await {
        Event::Exited { .. } => {}
        e => panic!("{e:?}"),
    }
    w.mark_exited();
    calls_with(&dir, "CALL [stop] [-t] [5] [cosmea-w-").await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_reaper_removes_this_runners_containers_by_label() {
    let dir = scratch();
    let (_, c) = product(&dir, FAKE_CLAUDE, true);
    assert_eq!(isolation::reap(&c).unwrap(), 0);
    std::fs::write(dir.join("ps.txt"), "abc123\ndef456\n").unwrap();
    assert_eq!(isolation::reap(&c).unwrap(), 2);
    let log = calls_with(&dir, "CALL [rm] [-f] [abc123] [def456]").await;
    assert!(
        log.contains(&format!(
            "CALL [ps] [-a] [-q] [--filter] [label=cosmea.runner={}]",
            c.runner_id
        )),
        "{log}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_docker_that_does_not_answer_is_a_plain_error() {
    let dir = scratch();
    let (_, c) = product(&dir, FAKE_CLAUDE, false);
    let e = isolation::check_docker(&c).unwrap_err();
    assert!(
        e.contains("did not answer") && e.contains("Docker daemon"),
        "{e}"
    );
    let mut missing = c.clone();
    missing.docker = dir.join("no-such-docker");
    missing.docker_launcher_args.clear();
    let e = isolation::check_docker(&missing).unwrap_err();
    assert!(
        e.contains("cannot run") && e.contains("mode = \"host\""),
        "{e}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_variable_outside_the_allowlist_is_refused_before_anything_starts() {
    let dir = scratch();
    let (cc, _) = product(&dir, FAKE_CLAUDE, true);
    let (_, mut spec) = task_dir(&dir);
    spec.env
        .push(("COSMEA_WORKER_KEY".into(), "k-placeholder".into()));
    let e = cc.start(spec).err().expect("refused");
    assert!(e.contains("COSMEA_WORKER_KEY is not passed"), "{e}");
    assert!(!dir.join("docker.log").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_removal_is_confirmed_before_the_exit_is_reported() {
    let dir = scratch();
    let (cc, _) = product(&dir, FAKE_CLAUDE, true);
    let (_, spec) = task_dir(&dir);
    let mut w = cc.start(spec).unwrap();
    w.send("go").unwrap();
    assert!(matches!(next(&mut w).await, Event::TurnDone { .. }));
    w.close_input();
    assert!(matches!(next(&mut w).await, Event::Exited { .. }));
    // Read at once (no polling): stop, rm and the existence check all happened before Exited.
    let log = std::fs::read_to_string(dir.join("docker.log")).unwrap();
    let pos = |p: &str| log.find(p).unwrap_or_else(|| panic!("no {p} in {log}"));
    assert!(pos("CALL [stop] [-t] [5] [cosmea-w-") < pos("CALL [rm] [-f] [cosmea-w-"));
    assert!(
        pos("CALL [rm] [-f] [cosmea-w-") < pos("CALL [ps] [-a] [-q] [--filter] [name=^cosmea-w-")
    );
    assert!(w.wait_removed().await);
    w.mark_exited();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_hanging_rm_never_blocks_the_runner_and_is_not_confirmed() {
    let dir = scratch();
    let (cc, _) = product(&dir, STUBBORN_CLAUDE, true);
    let (_, spec) = task_dir(&dir);
    let mut w = cc.start(spec).unwrap();
    w.send("go").unwrap();
    assert!(matches!(next(&mut w).await, Event::TurnDone { .. }));
    std::fs::write(dir.join("rm-hangs"), "").unwrap();
    std::fs::write(dir.join("stuck"), "").unwrap();
    // Ticks on this (current-thread) runtime keep coming while the removal hangs.
    let ticks = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let t = ticks.clone();
    let ticker = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            t.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    let at = std::time::Instant::now();
    w.kill();
    assert!(
        at.elapsed() < Duration::from_millis(900),
        "kill blocked: {:?}",
        at.elapsed()
    );
    // Not confirmed: the container still exists after the capped rm (the caller commits
    // nothing and releases the task).
    assert!(!w.wait_removed().await);
    assert!(
        ticks.load(std::sync::atomic::Ordering::SeqCst) >= 5,
        "the runtime was blocked"
    );
    ticker.abort();
    let log = calls_with(&dir, "CALL [ps] [-a] [-q] [--filter] [name=^cosmea-w-").await;
    assert!(log.contains("CALL [rm] [-f] [cosmea-w-"), "{log}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_git_entry_that_is_not_a_regular_file_refuses_the_start() {
    let dir = scratch();
    let (cc, _) = product(&dir, FAKE_CLAUDE, true);
    let (_, spec) = task_dir(&dir);
    std::fs::remove_file(spec.cwd.join(".git")).unwrap();
    std::fs::create_dir(spec.cwd.join(".git")).unwrap();
    let e = cc.start(spec).err().expect("refused");
    assert!(e.contains(".git is not a regular file"), "{e}");
    assert!(!dir.join("docker.log").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stage M4h step 2: listener, volume, gate (confirmed running), then the worker with the run
/// volume only added; at the end the worker is removed before the gate, the gate before the
/// volume, and the listener is closed.
#[tokio::test]
async fn a_transport_starts_in_order_and_is_torn_down_after_the_worker() {
    let dir = scratch();
    let (cc, c) = product(&dir, FAKE_CLAUDE, true);
    let (t_dir, spec) = task_dir(&dir);
    let t = Transport::open(api(), KEY, &c, &t_dir, &dir).await.unwrap();
    let port = port_of(&t);
    assert!(listening(port).await);
    if let Some(cosmea::runner::isolation::EgressGate {
        upstream: cosmea::runner::isolation::Upstream::Tcp(p),
        ..
    }) = &t.gate.egress
    {
        assert!(listening(*p).await, "the egress listener serves");
    }
    let mut w = cc.start_contained(spec, t.clone()).unwrap();
    w.send("go").unwrap();
    assert!(matches!(next(&mut w).await, Event::TurnDone { .. }));
    w.close_input();
    assert!(matches!(next(&mut w).await, Event::Exited { .. }));
    assert!(w.wait_removed().await);
    w.mark_exited();
    let log = std::fs::read_to_string(dir.join("docker.log")).unwrap();
    let pos = |p: &str| log.find(p).unwrap_or_else(|| panic!("no {p} in {log}"));
    let suffix = &t.suffix;
    let vol = format!("cosmea-v-{}-core-7-ab-{suffix}", c.runner_id);
    let gate = format!("cosmea-g-{}-core-7-ab-{suffix}", c.runner_id);
    let worker = format!("cosmea-w-{}-core-7-ab-{suffix}", c.runner_id);
    // Start order.
    let create = pos("CALL [volume] [create]");
    let gate_run = pos("CALL [run] [-d]");
    let inspect = pos(&format!(
        "CALL [inspect] [--format] [{{{{.State.Running}}}}] [{gate}]"
    ));
    let worker_run = pos("CALL [run] [-i]");
    assert!(
        create < gate_run && gate_run < inspect && inspect < worker_run,
        "{log}"
    );
    // The gate's argv is the fixed one, with this listener's port.
    let gate_line = log[gate_run..].lines().next().unwrap();
    assert!(
        gate_line.contains(&format!("[--name] [{gate}]")),
        "{gate_line}"
    );
    assert!(
        gate_line.ends_with(&format!(
            "[--entrypoint] [socat] [{}] [UNIX-LISTEN:/run/cosmea/worker.sock,fork,mode=600,unlink-early,max-children=16] [TCP:host.docker.internal:{port},connect-timeout=5]",
            c.gate_image
        )),
        "{gate_line}"
    );
    assert!(log[create..]
        .lines()
        .next()
        .unwrap()
        .ends_with(&format!("[{vol}]")));
    // The worker gains only the run volume mount.
    let run = run_line(&log);
    assert!(run.contains(&format!("[--name] [{worker}]")), "{run}");
    assert!(
        run.contains(&format!(
            "[--mount] [type=volume,source={vol},target=/run/cosmea,readonly]"
        )),
        "{run}"
    );
    // Stage M4h step 5: and its own cache volume, read-write at /cache, created after the run
    // volume and before the gate, named by randomness (no task text), labelled for the reaper.
    let cache = t.gate.cache.clone().expect("a cache volume");
    assert!(
        cache.starts_with(&format!("cosmea-c-{}-", c.runner_id)) && !cache.contains("core-7"),
        "{cache}"
    );
    let c_create = pos(&format!("[cosmea.role=cache] [{cache}]"));
    assert!(create < c_create && c_create < gate_run, "{log}");
    let c_line = log
        .lines()
        .find(|l| l.starts_with("CALL [volume] [create]") && l.ends_with(&format!("[{cache}]")))
        .unwrap();
    assert!(
        c_line.contains(&format!(
            "[--opt] [o=size={}m,uid={},gid={},mode=0700,nosuid,nodev]",
            c.cache_mb, c.uid, c.gid
        )) && c_line.contains(&format!("[--label] [cosmea.runner={}]", c.runner_id)),
        "{c_line}"
    );
    assert!(
        run.contains(&format!(
            "[--mount] [type=volume,source={cache},target=/cache]"
        )),
        "{run}"
    );
    assert!(run.contains("[-e] [XDG_CACHE_HOME=/cache]"), "{run}");
    assert_eq!(run.matches("type=volume").count(), 2, "{run}");
    // Stage M4i phase 2: the egress gate starts after the gate is confirmed running and
    // before the worker, on the same volume, relaying its own socket to its own listener.
    let egate = format!("cosmea-e-{}-core-7-ab-{suffix}", c.runner_id);
    let eport = match &t.gate.egress.as_ref().unwrap().upstream {
        cosmea::runner::isolation::Upstream::Tcp(p) => *p,
        u => panic!("{u:?}"),
    };
    assert_ne!(eport, port);
    let e_run = pos(&format!(
        "CALL [run] [-d] [--pull] [never] [--name] [{egate}]"
    ));
    let e_inspect = pos(&format!(
        "CALL [inspect] [--format] [{{{{.State.Running}}}}] [{egate}]"
    ));
    assert!(
        inspect < e_run && e_run < e_inspect && e_inspect < worker_run,
        "{log}"
    );
    let e_line = log[e_run..].lines().next().unwrap();
    assert!(
        e_line.contains("[--label] [cosmea.role=egress-gate]"),
        "{e_line}"
    );
    assert!(
        e_line.ends_with(&format!(
            "[--entrypoint] [socat] [{}] [UNIX-LISTEN:/run/cosmea/egress.sock,fork,mode=600,unlink-early,max-children=16] [TCP:host.docker.internal:{eport},connect-timeout=5]",
            c.gate_image
        )),
        "{e_line}"
    );
    // The worker: the forwarder first, the dummy and the local base URL, never the key.
    assert!(run.contains("[--entrypoint] [/bin/sh] ["), "{run}");
    assert!(
        run.contains("[-e] [ANTHROPIC_BASE_URL=http://127.0.0.1:8787]"),
        "{run}"
    );
    // Fix round: the dummy by the private env file, never in the argv.
    assert!(
        run.contains(&format!("[--env-file] [{}]", t.env_file.display())),
        "{run}"
    );
    assert!(
        !run.contains(t.dummy.expose()) && !run.contains("ANTHROPIC_AUTH_TOKEN"),
        "{run}"
    );
    assert!(
        !log.contains(t.dummy.expose()),
        "the dummy reached a docker argument"
    );
    assert!(!log.contains(FAKE_KEY), "the key reached a docker call");
    assert!(!run.contains("ANTHROPIC_API_KEY"), "{run}");
    // Teardown order, all before Exited (read at once above).
    let w_rm = pos(&format!("CALL [rm] [-f] [{worker}]"));
    let e_rm = pos(&format!("CALL [rm] [-f] [{egate}]"));
    let g_rm = pos(&format!("CALL [rm] [-f] [{gate}]"));
    let v_rm = pos(&format!("CALL [volume] [rm] [-f] [{vol}]"));
    let v_ls = pos(&format!("CALL [volume] [ls] [-q] [--filter] [name={vol}]"));
    assert!(
        w_rm < e_rm && e_rm < g_rm && g_rm < v_rm && v_rm < v_ls,
        "{log}"
    );
    // Stage M4h step 5: the cache volume last, after the run volume is confirmed gone, and
    // confirmed gone itself.
    let c_rm = pos(&format!("CALL [volume] [rm] [-f] [{cache}]"));
    let c_ls = pos(&format!(
        "CALL [volume] [ls] [-q] [--filter] [name={cache}]"
    ));
    assert!(v_ls < c_rm && c_rm < c_ls, "{log}");
    assert!(!listening(port).await, "the listener is closed");
    assert!(!listening(eport).await, "the egress listener is closed");
    // Fix round: the env file (the dummy) goes with the teardown.
    assert!(!t.env_file.exists(), "{}", t.env_file.display());
    // Closing again is a no-op.
    assert!(t.close());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stage M4i phase 2: no worker transport without the egress key: refused with the plain
/// text before any docker call.
#[tokio::test]
async fn a_transport_without_the_egress_key_is_refused_before_docker() {
    let dir = scratch();
    let (_cc, mut c) = product(&dir, FAKE_CLAUDE, true);
    c.egress = None;
    let (t_dir, _spec) = task_dir(&dir);
    let e = Transport::open(api(), KEY, &c, &t_dir, &dir)
        .await
        .err()
        .unwrap();
    assert_eq!(e, cosmea::runner::settings::API_KEY_NEEDED_IN_CONTAINER);
    let log = std::fs::read_to_string(dir.join("docker.log")).unwrap_or_default();
    assert!(
        !log.contains("CALL [run]") && !log.contains("CALL [volume]"),
        "{log}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stage M4h step 2: a failure at each start step undoes what was made and refuses the start.
#[tokio::test]
async fn a_failing_transport_step_tears_down_and_refuses() {
    for (flag, made_gate) in [
        ("volume-fails", false),
        ("cache-fails", false),
        ("gate-fails", true),
        ("gate-down", true),
    ] {
        let dir = scratch();
        let (_, c) = product(&dir, FAKE_CLAUDE, true);
        let (t_dir, _) = task_dir(&dir);
        std::fs::write(dir.join(flag), "").unwrap();
        let e = Transport::open(api(), KEY, &c, &t_dir, &dir)
            .await
            .err()
            .expect("refused");
        assert!(e.contains("gate container"), "{flag}: {e}");
        let log = std::fs::read_to_string(dir.join("docker.log")).unwrap();
        let pos = |p: &str| log.find(p);
        assert_eq!(pos("CALL [run] [-d]").is_some(), made_gate, "{flag}: {log}");
        assert!(pos("CALL [run] [-i]").is_none(), "{flag}: no worker: {log}");
        if made_gate {
            assert!(
                pos("CALL [rm] [-f] [cosmea-g-").unwrap() < pos("CALL [volume] [rm]").unwrap(),
                "{flag}: {log}"
            );
        } else {
            assert!(pos("CALL [volume] [rm]").is_some(), "{flag}: {log}");
        }
        // Stage M4h step 5: a failed start removes the cache volume too (whether or not it
        // was made: `rm -f` of a missing volume is harmless).
        assert!(
            pos("CALL [volume] [rm] [-f] [cosmea-c-").is_some(),
            "{flag}: {log}"
        );
        if flag == "cache-fails" {
            assert!(
                pos("CALL [volume] [rm] [-f] [cosmea-v-").is_some(),
                "{flag}: the run volume is removed: {log}"
            );
        }
        // The per-worker listener is closed (its port is in the gate's argv).
        if made_gate {
            let port = gate_port(&log);
            assert!(
                closed_soon(port).await,
                "{flag}: the listener is still open"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    // `unix` transport: the per-worker directory (the listener) is gone after each failure.
    for flag in ["volume-fails", "gate-fails", "gate-down"] {
        let dir = scratch();
        let (_, mut c) = product(&dir, FAKE_CLAUDE, true);
        c.transport = TransportKind::Unix;
        let (t_dir, _) = task_dir(&dir);
        let state = short_state();
        std::fs::write(dir.join(flag), "").unwrap();
        assert!(Transport::open(api(), KEY, &c, &t_dir, &state)
            .await
            .is_err());
        assert_eq!(
            std::fs::read_dir(&state).unwrap().count(),
            0,
            "{flag}: a per-worker directory is left"
        );
        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The per-worker port in the gate's argv (`TCP:host.docker.internal:<port>,…`).
fn gate_port(log: &str) -> u16 {
    let line = log
        .lines()
        .find(|l| l.starts_with("CALL [run] [-d]"))
        .expect("a gate run");
    // `TCP:` first: on Linux the argv also holds `--add-host host.docker.internal:host-gateway`.
    let at = line.find("TCP:host.docker.internal:").unwrap() + "TCP:host.docker.internal:".len();
    line[at..]
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

/// Whether 127.0.0.1:`port` stops answering within a second (an aborted serve task is
/// dropped at the runtime's next turn).
async fn closed_soon(port: u16) -> bool {
    for _ in 0..20 {
        if !listening(port).await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// A short state directory (a socket path is limited to about 100 bytes; the system's
/// temporary directory on macOS is long).
fn short_state() -> PathBuf {
    let state = PathBuf::from("/tmp").join(format!(
        "cu-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    std::fs::create_dir_all(&state).unwrap();
    state
}

/// Stage M4h step 2 (review): the worker container is removed but its gate, or its run
/// volume, is not: the removal is not confirmed (the caller commits nothing), and the listener
/// stays open until a later teardown removes the gate and the volume (the teardown order:
/// gate, volume, then listener). Once they go, the listener closes.
#[tokio::test]
async fn a_gate_or_volume_left_is_not_a_confirmed_removal() {
    for flag in ["gate-stuck", "volume-stuck"] {
        let dir = scratch();
        let (cc, c) = product(&dir, FAKE_CLAUDE, true);
        let (t_dir, spec) = task_dir(&dir);
        let t = Transport::open(api(), KEY, &c, &t_dir, &dir).await.unwrap();
        let port = port_of(&t);
        let mut w = cc.start_contained(spec, t.clone()).unwrap();
        w.send("go").unwrap();
        assert!(matches!(next(&mut w).await, Event::TurnDone { .. }));
        std::fs::write(dir.join(flag), "").unwrap();
        w.close_input();
        assert!(matches!(next(&mut w).await, Event::Exited { .. }));
        assert!(!w.wait_removed().await, "{flag}: confirmed");
        w.mark_exited();
        let log = std::fs::read_to_string(dir.join("docker.log")).unwrap();
        let worker = format!("cosmea-w-{}-core-7-ab-{}", c.runner_id, t.suffix);
        assert!(
            log.contains(&format!("CALL [rm] [-f] [{worker}]")),
            "{flag}: {log}"
        );
        assert!(log.contains("CALL [rm] [-f] [cosmea-g-"), "{flag}: {log}");
        assert!(listening(port).await, "{flag}: closed before the gate went");
        // The gate and the volume go: the next teardown succeeds and closes the listener.
        std::fs::remove_file(dir.join(flag)).unwrap();
        let t2 = t.clone();
        assert!(tokio::task::spawn_blocking(move || t2.close())
            .await
            .unwrap());
        assert!(
            closed_soon(port).await,
            "{flag}: the listener is still open"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Stage M4h step 2 (review): the reaper tries the run volumes even when removing the
/// containers failed, and returns that error.
#[tokio::test]
async fn the_reaper_tries_volumes_after_a_failed_container_removal() {
    let dir = scratch();
    let (_, c) = product(&dir, FAKE_CLAUDE, true);
    std::fs::write(dir.join("ps.txt"), "abc123\n").unwrap();
    std::fs::write(dir.join("vols.txt"), "cosmea-v-x-core-7-ab-1\n").unwrap();
    std::fs::write(dir.join("rm-fails"), "").unwrap();
    let e = isolation::reap(&c).unwrap_err();
    assert!(e.contains("rm -f failed"), "{e}");
    let log = std::fs::read_to_string(dir.join("docker.log")).unwrap();
    assert!(
        log.contains("CALL [volume] [rm] [-f] [cosmea-v-x-core-7-ab-1]\n"),
        "{log}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stage M4h step 2 (review): an open dropped while its gate starts (the job cancelled)
/// still removes the gate and the volume and closes the listener, once the start ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_dropped_mid_start_removes_what_it_made() {
    let dir = scratch();
    let (_, c) = product(&dir, FAKE_CLAUDE, true);
    let (t_dir, _) = task_dir(&dir);
    std::fs::write(dir.join("gate-slow"), "").unwrap();
    let (c2, t2) = (c.clone(), t_dir.clone());
    let d2 = dir.clone();
    let job = tokio::spawn(async move { Transport::open(api(), KEY, &c2, &t2, &d2).await });
    calls_with(&dir, "CALL [run] [-d]").await;
    job.abort();
    assert!(job.await.err().expect("cancelled").is_cancelled());
    let log = calls_with(&dir, "CALL [volume] [ls] [-q] [--filter] [name=").await;
    let port = gate_port(&log);
    let gate_run = log.find("CALL [run] [-d]").unwrap();
    let g_rm = log
        .find("CALL [rm] [-f] [cosmea-g-")
        .expect("the gate removed");
    let v_rm = log.find("CALL [volume] [rm] [-f] [cosmea-v-").unwrap();
    assert!(gate_run < g_rm && g_rm < v_rm, "{log}");
    assert!(closed_soon(port).await, "the listener is still open");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stage M4h step 2 (`unix` transport): a 0700 directory with the socket in the state
/// directory, bind-mounted into a gate without a network; removed at the end.
#[tokio::test]
async fn a_unix_transport_uses_its_own_directory_and_no_network() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch();
    let (_, mut c) = product(&dir, FAKE_CLAUDE, true);
    c.transport = TransportKind::Unix;
    let (t_dir, _) = task_dir(&dir);
    // A short state directory (a socket path is limited to about 100 bytes; the system's
    // temporary directory on macOS is long).
    let state = PathBuf::from("/tmp").join(format!(
        "cu-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    std::fs::create_dir_all(&state).unwrap();
    let t = Transport::open(api(), KEY, &c, &t_dir, &state)
        .await
        .unwrap();
    let Upstream::Unix(up) = t.gate.upstream.clone() else {
        panic!("not unix")
    };
    assert!(up.starts_with(&state));
    let mode = std::fs::metadata(&up).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    let sock = up.join(isolation::UP_SOCKET);
    assert!(tokio::net::UnixStream::connect(&sock).await.is_ok());
    let log = std::fs::read_to_string(dir.join("docker.log")).unwrap();
    let gate_line = log
        .lines()
        .find(|l| l.starts_with("CALL [run] [-d]"))
        .unwrap();
    assert!(gate_line.contains("[--network] [none]"), "{gate_line}");
    assert!(gate_line.contains(&format!("[type=bind,source={},target=/up]", up.display())));
    assert!(
        gate_line.ends_with("[UNIX-CONNECT:/up/worker.sock]"),
        "{gate_line}"
    );
    let t2 = t.clone();
    assert!(tokio::task::spawn_blocking(move || t2.close())
        .await
        .unwrap());
    assert!(!up.exists());
    let _ = std::fs::remove_dir_all(&state);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stage M4h step 2: the reaper removes this runner's containers (workers and gates), then its
/// run volumes.
#[tokio::test]
async fn the_reaper_removes_gates_and_then_run_volumes() {
    let dir = scratch();
    let (_, c) = product(&dir, FAKE_CLAUDE, true);
    std::fs::write(dir.join("ps.txt"), "abc123\n").unwrap();
    std::fs::write(dir.join("vols.txt"), "cosmea-v-x-core-7-ab-1\n--bad\n").unwrap();
    assert_eq!(isolation::reap(&c).unwrap(), 2);
    let log = std::fs::read_to_string(dir.join("docker.log")).unwrap();
    let pos = |p: &str| log.find(p).unwrap_or_else(|| panic!("no {p} in {log}"));
    assert!(
        pos("CALL [rm] [-f] [abc123]")
            < pos(&format!(
                "CALL [volume] [ls] [-q] [--filter] [label=cosmea.runner={}]",
                c.runner_id
            ))
    );
    assert!(
        log.contains("CALL [volume] [rm] [-f] [cosmea-v-x-core-7-ab-1]\n"),
        "{log}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stage M4h step 2: with a clean CLI every worker-side docker call (the version check, the
/// run volume, the gate, the worker, the teardown, the reaper) gets its `DOCKER_CONFIG` and
/// `DOCKER_HOST` and no `DOCKER_CONTEXT`.
#[tokio::test]
async fn worker_side_docker_calls_get_the_clean_configuration() {
    let dir = scratch();
    let (mut cc, mut c) = product(&dir, FAKE_CLAUDE, true);
    let config = isolation::clean_config_dir(&dir.join("r.dockercfg")).unwrap();
    c.clean_cli = Some(Box::new(isolation::CleanCli {
        config: config.clone(),
        host: "unix:///test/docker.sock".into(),
    }));
    cc.isolation = Isolation::Container(Box::new(c.clone()));
    assert_eq!(isolation::check_docker(&c).unwrap(), "29.0.0");
    assert_eq!(cc.check().unwrap(), "2.1.325");
    let (t_dir, spec) = task_dir(&dir);
    let t = Transport::open(api(), KEY, &c, &t_dir, &dir).await.unwrap();
    let mut w = cc.start_contained(spec, t.clone()).unwrap();
    w.send("go").unwrap();
    assert!(matches!(next(&mut w).await, Event::TurnDone { .. }));
    w.close_input();
    assert!(matches!(next(&mut w).await, Event::Exited { .. }));
    assert!(w.wait_removed().await);
    w.mark_exited();
    isolation::reap(&c).unwrap();
    let env = std::fs::read_to_string(dir.join("env.log")).unwrap();
    let want = format!("|{}|unix:///test/docker.sock|unset", config.display());
    for call in [
        "version ",
        "run -i",
        "volume create",
        "run -d",
        "inspect ",
        "rm -f",
        "volume rm",
        "ps ",
    ] {
        assert!(
            env.lines().any(|l| l.starts_with(call)),
            "no {call} call: {env}"
        );
    }
    for l in env.lines() {
        assert!(l.ends_with(&want), "{l}\n{env}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
