//! Stage M4h step 2: the container transport against a real docker daemon (piece J,
//! stage M4h2 design notes, "Real daemon results", not in this repository). Each test returns
//! at once (counted as
//! passed) unless `COSMEA_TEST_REAL_DOCKER=1`. The images must already be present
//! (`--pull never`); nothing is pulled here. CI's `worker-image` job (Linux, `unix` transport)
//! runs the whole file after building the worker image and pulling [`SOCAT_IMAGE`] by digest.
//!
//! The real code path: [`Transport::open`] with the real docker CLI and the clean CLI
//! configuration, the runner's per-worker listener serving one key, the gate and its tmpfs run
//! volume. The worker is a stand-in container (the gate image, `--entrypoint sh`) started with
//! the real worker argv ([`isolation::docker_args`]: `--network none`, `--user`,
//! `--read-only`, `--cap-drop ALL`, the run volume at `/run/cosmea`). Everything carries a fresh
//! runner id and is removed by a drop guard, also on failure.
//!
//! Stage M4h step 3 (piece K, stage M4h3 design notes, not in this repository): the
//! `real_image_*` tests run the
//! worker image itself (`client/worker-image/Dockerfile`; tag `cosmea/worker:dev`, or
//! `COSMEA_TEST_WORKER_IMAGE`), as the worker and as the gate. They are skipped, with how to
//! build it, when that tag is not present locally.
//!
//! Stage M4i phase 2: every transport also has its egress gate and proxy (an obviously fake
//! key). `real_egress_*` runs the image with the in-container forwarder against a fake model
//! API on the host's loopback (never a real key, never the real API).
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cosmea::runner::egress::Secret;
use cosmea::runner::isolation::{self, CleanCli, ContainerSpec, Launch, TransportKind, Upstream};
use cosmea::runner::transport::Transport;
use cosmea::runner::worker_api::{Grant, Grants, WorkerApi, NO_CHECKS_HERE};
use serde_json::{json, Value};

/// The gate image (entrypoint socat); also the worker stand-in (alpine: it has `sh`).
const SOCAT_IMAGE: &str =
    "alpine/socat@sha256:beb4a68d9e4fe6b0f21ea774a0fde6c31f580dde6368939ed70100c5385b015e";

const KEY_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// The fake proxy of test (e): a reserved `.invalid` host, no user or password.
const FAKE_PROXY: &str = "http://proxy.invalid:3128";

/// The real docker CLI's path, or `None` (skipped).
fn real_docker() -> Option<String> {
    if !std::env::var("COSMEA_TEST_REAL_DOCKER").is_ok_and(|v| v.trim() == "1") {
        eprintln!("skipped: set COSMEA_TEST_REAL_DOCKER=1 to run the real docker tests");
        return None;
    }
    let o = std::process::Command::new("sh")
        .args(["-c", "command -v docker"])
        .output()
        .unwrap();
    let docker = String::from_utf8_lossy(&o.stdout).trim().to_string();
    assert!(
        !docker.is_empty(),
        "COSMEA_TEST_REAL_DOCKER=1 but no docker CLI"
    );
    Some(docker)
}

/// Run the docker CLI with the user's own environment (checks and cleanup only):
/// (success, stdout).
fn docker_out(docker: &str, args: &[&str]) -> (bool, String) {
    let o = std::process::Command::new(docker)
        .args(args)
        .output()
        .unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).trim().to_string(),
    )
}

/// What carries this runner's label: (containers, volumes).
fn labelled(docker: &str, runner_id: &str) -> (String, String) {
    let f = format!("label=cosmea.runner={runner_id}");
    let (ok1, ps) = docker_out(docker, &["ps", "-a", "-q", "--filter", &f]);
    let (ok2, vols) = docker_out(docker, &["volume", "ls", "-q", "--filter", &f]);
    assert!(ok1 && ok2, "docker ps / volume ls failed");
    (ps, vols)
}

/// Removes every container and volume with the test's runner id, also when the test fails.
struct Guard {
    docker: String,
    runner_id: String,
    dir: PathBuf,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let (ps, vols) = labelled(&self.docker, &self.runner_id);
        for c in ps.split_whitespace() {
            let _ = docker_out(&self.docker, &["rm", "-f", c]);
        }
        for v in vols.split_whitespace() {
            let _ = docker_out(&self.docker, &["volume", "rm", "-f", v]);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A fresh scratch directory (short: a `unix` socket path must fit).
fn scratch() -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "cr-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The daemon the user's own docker configuration reaches (the runner resolves it once at
/// start the same way).
fn user_daemon(docker: &str) -> String {
    isolation::daemon_host(
        Path::new(docker),
        &[],
        std::env::vars(),
        isolation::CALL_SECS,
    )
    .expect("the user's docker daemon")
}

/// A container-mode spec as the runner builds it: this computer's ids, the clean CLI, a fresh
/// runner id; the stand-in image is the gate image.
fn real_spec(docker: &str, dir: &Path) -> ContainerSpec {
    let (uid, gid) = isolation::current_ids().unwrap();
    let config = isolation::clean_config_dir(&dir.join("r.dockercfg")).unwrap();
    ContainerSpec {
        docker: docker.into(),
        docker_launcher_args: vec![],
        image: SOCAT_IMAGE.into(),
        runner_id: isolation::runner_id(&format!("/test/real-{}.sock", uuid::Uuid::new_v4())),
        uid,
        gid,
        cpus: 1,
        memory_mb: 256,
        pids: 64,
        tmp_mb: 16,
        home_mb: 16,
        cache_mb: 16,
        call_secs: isolation::CALL_SECS,
        allow_unreleased_image: true,
        transport: TransportKind::default_here(),
        gate_image: SOCAT_IMAGE.into(),
        clean_cli: Some(Box::new(CleanCli {
            config,
            host: user_daemon(docker),
        })),
        // Stage M4i phase 2: every worker has its egress proxy (an obviously fake key; the
        // upstream is never reached unless a test serves it).
        egress: Some(Box::new(isolation::EgressSpec {
            upstream: "http://127.0.0.1:9".into(),
            key: Secret::new(FAKE_REAL_KEY.into()).unwrap(),
        })),
    }
}

/// The model key the runner holds (obviously fake; never a real key).
const FAKE_REAL_KEY: &str = "sk-ant-api03-test-key-not-real-0123456789abcdef";

fn guard(docker: &str, spec: &ContainerSpec, dir: &Path) -> Guard {
    Guard {
        docker: docker.into(),
        runner_id: spec.runner_id.clone(),
        dir: dir.to_path_buf(),
    }
}

/// The runner's worker socket service with two workers' grants, A and B.
fn api() -> WorkerApi {
    let (log, _) = cosmea::runner::log::Log::buffer(false);
    let grants = Grants::default();
    grants.insert(KEY_A, Arc::new(Grant::new("t", 7, 1)));
    grants.insert(KEY_B, Arc::new(Grant::new("t", 8, 1)));
    WorkerApi {
        api: cosmea::api::Api::new("http://127.0.0.1:9").unwrap(),
        token: cosmea::Token::new("cosmea_abcdefgh_not-a-real-token"),
        grants,
        log,
        status: None,
        max_connections: 8,
    }
}

/// A task directory named like the runner's (only its name is used).
fn task(dir: &Path, name: &str) -> PathBuf {
    let t = dir.join(name);
    std::fs::create_dir_all(&t).unwrap();
    t
}

/// The real worker `docker run` argv ([`isolation::docker_args`]) for a stand-in running
/// `sh -c <script> sh <args…>`: `--entrypoint sh` is put before the image, nothing else
/// changes.
fn stand_in_args(
    spec: &ContainerSpec,
    name: &str,
    run_volume: Option<&str>,
    script: &str,
    args: &[&str],
) -> Vec<String> {
    stand_in_cache_args(spec, name, run_volume, None, script, args)
}

/// [`stand_in_args`] with (stage M4h step 5) the worker's cache volume as the runner mounts it.
fn stand_in_cache_args(
    spec: &ContainerSpec,
    name: &str,
    run_volume: Option<&str>,
    cache_volume: Option<&str>,
    script: &str,
    args: &[&str],
) -> Vec<String> {
    let mut argv = vec!["-c".to_string(), script.to_string(), "sh".to_string()];
    argv.extend(args.iter().map(|s| s.to_string()));
    let l = Launch {
        name: name.into(),
        task: "real".into(),
        worktree: None,
        git_file: false,
        files: vec![],
        env: vec![],
        argv,
        run_volume: run_volume.map(String::from),
        egress: false,
        env_file: None,
        cache_volume: cache_volume.map(String::from),
    };
    let mut a = isolation::docker_args(spec, &l);
    let at = a.iter().position(|x| x == &spec.image).unwrap();
    a.insert(at, "sh".into());
    a.insert(at, "--entrypoint".into());
    a
}

/// What one stand-in run printed.
struct Ran {
    ok: bool,
    stdout: String,
    stderr: String,
}

/// Run `args` with the CLI environment `env` (blocking, on a blocking thread, bounded).
async fn run_with(spec: &ContainerSpec, env: Vec<(String, String)>, args: Vec<String>) -> Ran {
    let docker = spec.docker.clone();
    tokio::task::spawn_blocking(move || {
        let mut c = std::process::Command::new(&docker);
        c.args(&args)
            .env_clear()
            .envs(env)
            .stdin(std::process::Stdio::null());
        // Two whole-filesystem scans of up to 50 s each fit in one run.
        let o = isolation::output_bounded(c, Duration::from_secs(180)).expect("docker run");
        Ran {
            ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).to_string(),
            stderr: String::from_utf8_lossy(&o.stderr).to_string(),
        }
    })
    .await
    .unwrap()
}

/// Run a stand-in as the runner runs a worker (the clean CLI environment).
async fn run(spec: &ContainerSpec, args: Vec<String>) -> Ran {
    run_with(spec, isolation::spec_cli_env(spec, std::env::vars()), args).await
}

/// One request line from inside the worker container to its socket, as the tool server and
/// the hook send it.
const SEND: &str = "printf '%s\\n' \"$1\" | socat -t 10 - UNIX-CONNECT:/run/cosmea/worker.sock";

/// A harmless request whose answer only the runner gives: `run_checks` on a task that has
/// none ([`NO_CHECKS_HERE`]).
fn request(key: &str) -> String {
    json!({ "key": key, "tool": "run_checks", "args": {} }).to_string()
}

fn answer_of(r: &Ran) -> Value {
    serde_json::from_str(r.stdout.trim())
        .unwrap_or_else(|_| panic!("no answer: {}\nstderr: {}", r.stdout, r.stderr))
}

fn name(spec: &ContainerSpec, what: &str) -> String {
    isolation::container_name(
        &spec.runner_id,
        what,
        &uuid::Uuid::new_v4().simple().to_string()[..8],
    )
}

/// (a) and (b): worker A reaches the runner through its own socket; A's key on B's socket is
/// an unknown key; B's container sees only its own socket; another uid on A's volume is
/// refused by the volume itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_each_worker_reaches_only_its_own_listener() {
    let Some(docker) = real_docker() else { return };
    let dir = scratch();
    let spec = real_spec(&docker, &dir);
    let _g = guard(&docker, &spec, &dir);
    let api = api();
    let a = Transport::open(api.clone(), KEY_A, &spec, &task(&dir, "core-7-aa"), &dir)
        .await
        .unwrap();
    let b = Transport::open(api.clone(), KEY_B, &spec, &task(&dir, "core-8-bb"), &dir)
        .await
        .unwrap();
    println!(
        "gates: {} {} ({:?}, {:?})",
        a.gate.name, b.gate.name, a.gate.upstream, b.gate.upstream
    );

    // (a) A's key on A's socket: the runner's own answer.
    let r = run(
        &spec,
        stand_in_args(
            &spec,
            &name(&spec, "a"),
            Some(&a.gate.volume),
            SEND,
            &[&request(KEY_A)],
        ),
    )
    .await;
    let ans = answer_of(&r);
    println!("(a) A's key on A's socket -> {ans}");
    assert_eq!(ans["text"], NO_CHECKS_HERE, "{ans}");
    assert_eq!(ans["isError"], true);

    // (a') The run volume is read-only in the worker (the connect above went through it):
    // code in the worker can not unlink the gate's socket, nor bind a socket of its own there
    // (a fake gate answering its hook), nor write a file.
    let r = run(
        &spec,
        stand_in_args(
            &spec,
            &name(&spec, "a"),
            Some(&a.gate.volume),
            "grep ' /run/cosmea ' /proc/mounts | cut -d' ' -f4 | cut -d, -f1; \
             rm -f /run/cosmea/worker.sock 2>/dev/null; echo rm=$?; \
             touch /run/cosmea/x 2>/dev/null; echo touch=$?; \
             socat UNIX-LISTEN:/run/cosmea/fake.sock - </dev/null >/dev/null 2>&1 & p=$!; \
             sleep 1; [ -S /run/cosmea/fake.sock ] && echo bound=yes || echo bound=no; \
             kill $p 2>/dev/null; ls -A /run/cosmea",
            &[],
        ),
    )
    .await;
    println!("(a') read-only run volume in the worker -> {:?}", r.stdout);
    assert!(r.ok, "{}", r.stderr);
    assert_eq!(
        // Stage M4i phase 2: the egress gate's socket is beside the gate's.
        r.stdout,
        "ro\nrm=1\ntouch=1\nbound=no\negress.sock\nworker.sock\n",
        "{}",
        r.stderr
    );
    // The gate's socket still answers after the attempts.
    let r = run(
        &spec,
        stand_in_args(
            &spec,
            &name(&spec, "a"),
            Some(&a.gate.volume),
            SEND,
            &[&request(KEY_A)],
        ),
    )
    .await;
    assert_eq!(answer_of(&r)["text"], NO_CHECKS_HERE);

    // (b) A's key on B's socket: exactly the refusal of an unknown key.
    let unknown = api
        .handle(&json!({ "key": "", "tool": "run_checks", "args": {} }))
        .await;
    let r = run(
        &spec,
        stand_in_args(
            &spec,
            &name(&spec, "b"),
            Some(&b.gate.volume),
            SEND,
            &[&request(KEY_A)],
        ),
    )
    .await;
    let ans = answer_of(&r);
    println!("(b) A's key on B's socket -> {ans}");
    assert_eq!(ans["text"], unknown.text.as_str(), "{ans}");
    assert_eq!(ans["isError"], true);
    // B's own key on B's socket works (the refusal above is the key, not the socket).
    let r = run(
        &spec,
        stand_in_args(
            &spec,
            &name(&spec, "b"),
            Some(&b.gate.volume),
            SEND,
            &[&request(KEY_B)],
        ),
    )
    .await;
    assert_eq!(answer_of(&r)["text"], NO_CHECKS_HERE);

    // (b) B's container: only its own socket under /run/cosmea, no A's volume anywhere.
    let r = run(
        &spec,
        stand_in_args(
            &spec,
            &name(&spec, "b"),
            Some(&b.gate.volume),
            "ls -A /run/cosmea; grep -c ' /run/cosmea ' /proc/mounts",
            &[],
        ),
    )
    .await;
    println!(
        "(b) B's container: ls -A /run/cosmea; mounts at /run/cosmea -> {:?}",
        r.stdout
    );
    assert!(r.ok, "{}", r.stderr);
    assert_eq!(r.stdout, "egress.sock\nworker.sock\n1\n");

    // (b) Another uid (1000:1000) on A's volume: the volume (uid, 0700) refuses it.
    let mut other = spec.clone();
    other.uid = 1000;
    other.gid = 1000;
    let r = run(
        &other,
        stand_in_args(
            &other,
            &name(&spec, "x"),
            Some(&a.gate.volume),
            &format!("ls /run/cosmea; {SEND}"),
            &[&request(KEY_A)],
        ),
    )
    .await;
    println!(
        "(b) uid 1000 on A's volume -> ok={} stdout={:?} stderr={:?}",
        r.ok, r.stdout, r.stderr
    );
    assert!(!r.ok);
    assert!(r.stdout.trim().is_empty(), "{}", r.stdout);
    assert!(r.stderr.contains("Permission denied"), "{}", r.stderr);

    // Teardown (as after the worker container is confirmed removed).
    assert!(tokio::task::spawn_blocking({
        let a = a.clone();
        move || a.close()
    })
    .await
    .unwrap());
    assert!(tokio::task::spawn_blocking({
        let b = b.clone();
        move || b.close()
    })
    .await
    .unwrap());
}

/// (c): a `--network none` worker container cannot reach the per-worker TCP listener by the
/// host's name (or Docker Desktop's usual host address), though the gate does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_a_worker_without_network_cannot_reach_the_listener() {
    let Some(docker) = real_docker() else { return };
    let dir = scratch();
    let spec = real_spec(&docker, &dir);
    let _g = guard(&docker, &spec, &dir);
    if spec.transport != TransportKind::Tcp {
        eprintln!("skipped: the tcp transport is not this computer's default");
        return;
    }
    let api = api();
    let a = Transport::open(api, KEY_A, &spec, &task(&dir, "core-7-aa"), &dir)
        .await
        .unwrap();
    let Upstream::Tcp(port) = a.gate.upstream else {
        unreachable!()
    };
    // The gate itself reaches it (the same port): the path exists.
    let r = run(
        &spec,
        stand_in_args(
            &spec,
            &name(&spec, "a"),
            Some(&a.gate.volume),
            SEND,
            &[&request(KEY_A)],
        ),
    )
    .await;
    assert_eq!(answer_of(&r)["text"], NO_CHECKS_HERE);
    for host in ["host.docker.internal", "192.168.65.254"] {
        let script = "printf '%s\\n' \"$1\" | socat -t 3 - TCP:\"$2\",connect-timeout=3";
        let target = format!("{host}:{port}");
        let r = run(
            &spec,
            stand_in_args(
                &spec,
                &name(&spec, "c"),
                None,
                script,
                &[&request(KEY_A), &target],
            ),
        )
        .await;
        println!(
            "(c) --network none -> {target}: ok={} stdout={:?} stderr={:?}",
            r.ok,
            r.stdout,
            r.stderr.trim()
        );
        assert!(!r.ok);
        assert!(r.stdout.trim().is_empty(), "{}", r.stdout);
    }
    assert!(tokio::task::spawn_blocking(move || a.close())
        .await
        .unwrap());
}

/// (d): after the teardown nothing with this runner's label is left, the listener is closed;
/// after a simulated crash (open, no close) the reaper removes the gate and the volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_teardown_and_reaper_leave_nothing() {
    let Some(docker) = real_docker() else { return };
    let dir = scratch();
    let spec = real_spec(&docker, &dir);
    let _g = guard(&docker, &spec, &dir);
    let a = Transport::open(api(), KEY_A, &spec, &task(&dir, "core-7-aa"), &dir)
        .await
        .unwrap();
    let (ps, vols) = labelled(&docker, &spec.runner_id);
    println!("(d) while open: containers {ps:?} volumes {vols:?}");
    // The gate and (stage M4i phase 2) the egress gate.
    assert_eq!(ps.lines().count(), 2);
    // The run volume and (stage M4h step 5) the cache volume.
    let mut want = vec![a.gate.volume.clone(), a.gate.cache.clone().unwrap()];
    want.sort();
    let mut got: Vec<String> = vols.lines().map(String::from).collect();
    got.sort();
    assert_eq!(got, want);
    let port = match a.gate.upstream {
        Upstream::Tcp(p) => Some(p),
        Upstream::Unix(_) => None,
    };
    assert!(tokio::task::spawn_blocking({
        let a = a.clone();
        move || a.close()
    })
    .await
    .unwrap());
    let (ps, vols) = labelled(&docker, &spec.runner_id);
    println!("(d) after close: containers {ps:?} volumes {vols:?}");
    assert!(ps.is_empty() && vols.is_empty());
    if let Some(p) = port {
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", p))
            .await
            .is_err());
    }
    drop(a);

    // A crash: open, never close.
    let c = Transport::open(api(), KEY_B, &spec, &task(&dir, "core-8-bb"), &dir)
        .await
        .unwrap();
    drop(c);
    let (ps, vols) = labelled(&docker, &spec.runner_id);
    println!("(d) after a crash: containers {ps:?} volumes {vols:?}");
    assert_eq!(ps.lines().count(), 2);
    assert_eq!(vols.lines().count(), 2);
    let s = spec.clone();
    let n = tokio::task::spawn_blocking(move || isolation::reap(&s))
        .await
        .unwrap()
        .unwrap();
    let (ps, vols) = labelled(&docker, &spec.runner_id);
    println!("(d) reaped {n}: containers {ps:?} volumes {vols:?}");
    assert_eq!(n, 4);
    assert!(ps.is_empty() && vols.is_empty());
}

/// Stage M4h step 5: each worker's cache volume exists while its transport is open, is
/// labelled for the reaper, is writable by the worker's uid (the image's 10001 here) at
/// `/cache` with `XDG_CACHE_HOME` there, is capped at `cache_mb`, is not visible to another
/// task's worker (A's file is not in B's cache while A is still running), and is gone after
/// the teardown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_cache_volume_is_per_task_writable_and_removed() {
    let Some(docker) = real_docker() else { return };
    let dir = scratch();
    let mut spec = real_spec(&docker, &dir);
    // The worker image's own user (any uid works: the volume is owned by the spec's ids).
    spec.uid = 10001;
    spec.gid = 10001;
    let _g = guard(&docker, &spec, &dir);
    let a = Transport::open(api(), KEY_A, &spec, &task(&dir, "core-7-aa"), &dir)
        .await
        .unwrap();
    let b = Transport::open(api(), KEY_B, &spec, &task(&dir, "core-8-bb"), &dir)
        .await
        .unwrap();
    let (ca, cb) = (a.gate.cache.clone().unwrap(), b.gate.cache.clone().unwrap());
    assert_ne!(ca, cb);
    assert!(!ca.contains("core-") && !cb.contains("core-"), "{ca} {cb}");
    let (_, vols) = labelled(&docker, &spec.runner_id);
    println!("(M) while open: volumes {vols:?}");
    assert!(vols.lines().any(|v| v == ca) && vols.lines().any(|v| v == cb));
    let (ok, labels) = docker_out(
        &docker,
        &[
            "volume",
            "inspect",
            "--format",
            "{{index .Labels \"cosmea.role\"}} {{index .Labels \"cosmea.task\"}}",
            &ca,
        ],
    );
    assert!(ok);
    assert_eq!(labels, "cache core-7-aa");

    // Worker A writes into its cache and stays up.
    let name_a = name(&spec, "ma");
    let args_a = stand_in_cache_args(
        &spec,
        &name_a,
        None,
        Some(&ca),
        "id -u; echo \"$XDG_CACHE_HOME\"; stat -c '%u %a' /cache; \
         echo from-a > /cache/a.txt && echo wrote; sleep 30",
        &[],
    );
    let run_a = {
        let spec = spec.clone();
        tokio::spawn(async move { run(&spec, args_a).await })
    };
    let mut seen = false;
    for _ in 0..100 {
        if docker_out(&docker, &["exec", &name_a, "test", "-e", "/cache/a.txt"]).0 {
            seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(seen, "A's file did not appear in A's cache");

    // Worker B, while A runs: an empty cache of its own, writable, capped at cache_mb (16).
    let r = run(
        &spec,
        stand_in_cache_args(
            &spec,
            &name(&spec, "mb"),
            None,
            Some(&cb),
            "ls -A /cache | wc -l; test -e /cache/a.txt && echo seen || echo unseen; \
             touch /cache/b && echo wrote; \
             dd if=/dev/zero of=/cache/big bs=1048576 count=32 2>/dev/null && echo over || echo capped",
            &[],
        ),
    )
    .await;
    println!("(M) B -> {:?} {:?}", r.stdout, r.stderr);
    assert!(r.ok, "{}", r.stderr);
    let lines: Vec<&str> = r.stdout.lines().map(str::trim).collect();
    assert_eq!(lines, ["0", "unseen", "wrote", "capped"]);

    let _ = docker_out(&docker, &["rm", "-f", &name_a]);
    let ra = run_a.await.unwrap();
    println!("(M) A -> {:?}", ra.stdout);
    assert!(
        ra.stdout.starts_with("10001\n/cache\n10001 700\nwrote\n"),
        "{:?} {:?}",
        ra.stdout,
        ra.stderr
    );

    // Measured, not required: whether a tmpfs volume keeps its files once no container
    // mounts it.
    let r = run(
        &spec,
        stand_in_cache_args(
            &spec,
            &name(&spec, "mc"),
            None,
            Some(&ca),
            "test -e /cache/a.txt && echo kept || echo gone",
            &[],
        ),
    )
    .await;
    println!(
        "(M) A's cache after A's container ended -> {:?}",
        r.stdout.trim()
    );

    for t in [a.clone(), b.clone()] {
        assert!(tokio::task::spawn_blocking(move || t.close())
            .await
            .unwrap());
    }
    let (ps, vols) = labelled(&docker, &spec.runner_id);
    println!("(M) after close: containers {ps:?} volumes {vols:?}");
    assert!(ps.is_empty() && vols.is_empty());
    for v in [&ca, &cb] {
        assert!(
            !docker_out(&docker, &["volume", "inspect", v]).0,
            "{v} is left"
        );
    }
}

/// (e): a user docker configuration with `proxies` makes the CLI add proxy variables to a
/// container it starts; the worker side's clean CLI does not, from the same parent
/// environment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_the_clean_cli_keeps_proxy_variables_out_of_the_worker() {
    let Some(docker) = real_docker() else { return };
    let dir = scratch();
    let host = user_daemon(&docker);
    // The user's configuration as the test makes it: proxies, and the daemon named directly.
    let user_cfg = dir.join("user.docker");
    std::fs::create_dir_all(&user_cfg).unwrap();
    std::fs::write(
        user_cfg.join("config.json"),
        json!({ "proxies": { "default": { "httpProxy": FAKE_PROXY } } }).to_string(),
    )
    .unwrap();
    let parent: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| !k.starts_with("DOCKER_"))
        .chain([
            ("DOCKER_CONFIG".to_string(), user_cfg.display().to_string()),
            ("DOCKER_HOST".to_string(), host.clone()),
        ])
        .collect();
    let mut spec = real_spec(&docker, &dir);
    // The runner resolves the daemon from the same parent environment.
    spec.clean_cli.as_mut().unwrap().host = isolation::daemon_host(
        Path::new(&docker),
        &[],
        parent.clone(),
        isolation::CALL_SECS,
    )
    .unwrap();
    let _g = guard(&docker, &spec, &dir);
    let proxied = |env: &str| {
        env.lines()
            .filter(|l| l.to_ascii_lowercase().contains("proxy"))
            .map(String::from)
            .collect::<Vec<_>>()
    };

    // Contrast: the same worker argv with the user's configuration.
    let dirty = run_with(
        &spec,
        isolation::docker_cli_env(parent.clone()),
        stand_in_args(&spec, &name(&spec, "e"), None, "env", &[]),
    )
    .await;
    assert!(dirty.ok, "{}", dirty.stderr);
    println!(
        "(e) user configuration: proxy variables in the container: {:?}",
        proxied(&dirty.stdout)
    );
    assert!(
        dirty.stdout.contains(&format!("HTTP_PROXY={FAKE_PROXY}")),
        "{}",
        dirty.stdout
    );
    assert!(
        dirty.stdout.contains(&format!("http_proxy={FAKE_PROXY}")),
        "{}",
        dirty.stdout
    );

    // The worker side: the clean CLI from the same parent environment.
    let clean = run_with(
        &spec,
        isolation::spec_cli_env(&spec, parent),
        stand_in_args(&spec, &name(&spec, "e"), None, "env", &[]),
    )
    .await;
    assert!(clean.ok, "{}", clean.stderr);
    println!(
        "(e) clean CLI: proxy variables in the container: {:?}",
        proxied(&clean.stdout)
    );
    assert!(proxied(&clean.stdout).is_empty(), "{}", clean.stdout);
}

// Stage M4h step 3 (piece K): the worker image itself (`client/worker-image/Dockerfile`,
// stage M4h3 design notes, not in this repository). Never with a model or any credential:
// `claude` runs only
// `--version`, the hook and the tool server talk only to this test's listener.

/// The tag the notes build the image as (`COSMEA_TEST_WORKER_IMAGE` overrides it).
const WORKER_IMAGE_TAG: &str = "cosmea/worker:dev";

/// The worker image to test, or `None` (skipped, with how to build it) when it is not
/// present locally (`--pull never`: nothing is pulled).
/// A tag named in `COSMEA_TEST_WORKER_IMAGE` must be present (a failure, not a skip: CI names
/// the image it just built).
fn worker_image(docker: &str) -> Option<String> {
    let named = std::env::var("COSMEA_TEST_WORKER_IMAGE")
        .ok()
        .filter(|t| !t.trim().is_empty());
    let tag = named
        .clone()
        .unwrap_or_else(|| WORKER_IMAGE_TAG.to_string());
    if !docker_out(docker, &["image", "inspect", "--format", "{{.Id}}", &tag]).0 {
        assert!(
            named.is_none(),
            "COSMEA_TEST_WORKER_IMAGE={tag} is not present locally"
        );
        eprintln!(
            "skipped: the worker image {tag} is not present locally; build it first: \
             docker build -f client/worker-image/Dockerfile -t {tag} . \
             (or set COSMEA_TEST_WORKER_IMAGE to a present tag)"
        );
        return None;
    }
    Some(tag)
}

/// [`real_spec`] with the worker image as the worker and as the gate (one image: socat is
/// in it, and the gate's default image is the worker's).
fn image_spec(docker: &str, dir: &Path, image: &str) -> ContainerSpec {
    let mut spec = real_spec(docker, dir);
    spec.image = image.into();
    spec.gate_image = image.into();
    spec
}

/// The real worker argv ([`isolation::docker_args`]) running `argv` in the image as it is (no
/// entrypoint change): the runner's container environment and socket variable, the worker key
/// file at [`isolation::KEY_FILE`] when given, the run volume when given.
fn image_args(
    spec: &ContainerSpec,
    name: &str,
    run_volume: Option<&str>,
    key_file: Option<&Path>,
    argv: &[&str],
) -> Vec<String> {
    let mut env = isolation::container_env(&[], &[]).unwrap();
    env.push(("COSMEA_WORKER_SOCKET".into(), isolation::SOCKET.into()));
    let l = Launch {
        name: name.into(),
        task: "real".into(),
        worktree: None,
        git_file: false,
        files: key_file
            .map(|f| vec![(f.to_path_buf(), "hook.key".to_string())])
            .unwrap_or_default(),
        env,
        argv: argv.iter().map(|s| s.to_string()).collect(),
        run_volume: run_volume.map(String::from),
        egress: false,
        env_file: None,
        cache_volume: None,
    };
    isolation::docker_args(spec, &l)
}

/// A worker key file as the runner writes it (one line, 0600).
fn key_file(dir: &Path, file: &str, key: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let f = dir.join(file);
    std::fs::write(&f, format!("{key}\n")).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    f
}

/// (K1) `claude --version` and `cosmea version` run with the runner's real worker flags (this
/// computer's uid and gid, no passwd entry, `--read-only`, HOME on the tmpfs, no network).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_image_runs_claude_and_cosmea_with_the_worker_flags() {
    let Some(docker) = real_docker() else { return };
    let Some(image) = worker_image(&docker) else {
        return;
    };
    let dir = scratch();
    let spec = image_spec(&docker, &dir, &image);
    let _g = guard(&docker, &spec, &dir);
    let ran = |argv: &'static [&'static str]| {
        let spec = spec.clone();
        async move {
            run(
                &spec,
                image_args(&spec, &name(&spec, "k1"), None, None, argv),
            )
            .await
        }
    };

    let r = ran(&["claude", "--version"]).await;
    println!("(K1) claude --version -> {:?}", r.stdout.trim());
    assert!(r.ok, "{}", r.stderr);
    assert!(r.stdout.contains("Claude Code"), "{}", r.stdout);

    let r = ran(&["cosmea", "version"]).await;
    println!("(K1) cosmea version -> {:?}", r.stdout.trim());
    assert!(r.ok, "{}", r.stderr);
    assert!(r.stdout.contains(env!("CARGO_PKG_VERSION")), "{}", r.stdout);

    let r = ran(&[
        "sh",
        "-c",
        "id -u; id -g; echo \"$HOME\"; touch \"$HOME/x\" && echo home=rw; \
         stat -c %a /var/tmp; touch /var/tmp/x 2>/dev/null || echo root=ro",
    ])
    .await;
    // `/var/tmp` is world-writable (1777) in the image: only `--read-only` stops the write.
    println!("(K1) ids, home, root -> {:?}", r.stdout);
    assert!(r.ok, "{}", r.stderr);
    assert_eq!(
        r.stdout,
        format!(
            "{}\n{}\n{}\nhome=rw\n1777\nroot=ro\n",
            spec.uid,
            spec.gid,
            isolation::HOME
        )
    );
}

/// (K2) The image's own user is not root, it has no entrypoint (the runner names `claude`, the
/// gate `--entrypoint socat`), and no credential file or secret-looking variable is in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_image_is_not_root_and_holds_no_credentials() {
    let Some(docker) = real_docker() else { return };
    let Some(image) = worker_image(&docker) else {
        return;
    };
    let dir = scratch();
    let spec = image_spec(&docker, &dir, &image);
    let _g = guard(&docker, &spec, &dir);
    let label = format!("cosmea.runner={}", spec.runner_id);

    let (ok, conf) = docker_out(
        &docker,
        &[
            "image",
            "inspect",
            "--format",
            "user={{.Config.User}} entrypoint={{json .Config.Entrypoint}}",
            &image,
        ],
    );
    println!("(K2) image config -> {conf}");
    assert!(ok);
    assert_eq!(conf, "user=10001:10001 entrypoint=null");
    let (ok, env) = docker_out(
        &docker,
        &[
            "image",
            "inspect",
            "--format",
            "{{range .Config.Env}}{{println .}}{{end}}",
            &image,
        ],
    );
    println!("(K2) image environment -> {env:?}");
    assert!(ok);
    for word in [
        "key",
        "token",
        "secret",
        "password",
        "anthropic",
        "credential",
    ] {
        assert!(!env.to_ascii_lowercase().contains(word), "{word}: {env}");
    }

    // A bare `docker run` (no `--user`): the image's own user.
    let (ok, id) = docker_out(
        &docker,
        &[
            "run",
            "--rm",
            "--pull",
            "never",
            "--network",
            "none",
            "--label",
            &label,
            &image,
            "id",
            "-u",
        ],
    );
    println!("(K2) default user -> {id}");
    assert!(ok);
    assert_eq!(id, "10001");

    // The whole image file system, read as root (this check only): no credential file of
    // Claude Code, npm, git, ssh, docker, cloud tools; no home with files in it.
    let scan = "find / -xdev \\( -name .credentials.json -o -name .claude -o -name .claude.json \
                -o -name .npmrc -o -name .netrc -o -name .git-credentials -o -name .ssh \
                -o -name .docker -o -name .aws -o -name .kube -o -name 'id_rsa*' \
                -o -name 'id_ed25519*' -o -name .env -o -name .config \\) -print 2>/dev/null; \
                echo home:; ls -A /home; echo setuid:; find / -xdev -perm /6000 -type f; \
                echo end";
    let (ok, found) = docker_out(
        &docker,
        &[
            "run",
            "--rm",
            "--pull",
            "never",
            "--network",
            "none",
            "--label",
            &label,
            "--user",
            "0:0",
            &image,
            "sh",
            "-c",
            scan,
        ],
    );
    // No setuid or setgid file either (the Dockerfile strips them).
    println!("(K2) credential and setuid scan -> {found:?}");
    assert!(ok);
    assert_eq!(found, "home:\nsetuid:\nend");
}

/// (K3) `cosmea worker-mcp --closed` in the image lists the write-only job's tools: no tool
/// commits or pushes, and the list is the one this source describes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_image_closed_tool_server_has_no_commit_or_push_tool() {
    let Some(docker) = real_docker() else { return };
    let Some(image) = worker_image(&docker) else {
        return;
    };
    let dir = scratch();
    let spec = image_spec(&docker, &dir, &image);
    let _g = guard(&docker, &spec, &dir);
    let key = key_file(&dir, "hook.key", KEY_A);
    let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18" } })
    .to_string();
    let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string();
    let r = run(
        &spec,
        image_args(
            &spec,
            &name(&spec, "k3"),
            None,
            Some(&key),
            &[
                "sh",
                "-c",
                "printf '%s\\n%s\\n' \"$1\" \"$2\" | cosmea worker-mcp --closed --key-file /cosmea/hook.key",
                "sh",
                &init,
                &list,
            ],
        ),
    )
    .await;
    assert!(r.ok, "{}", r.stderr);
    let tools = r
        .stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["id"] == 2)
        .unwrap_or_else(|| panic!("no tools/list answer: {}\n{}", r.stdout, r.stderr))["result"]
        ["tools"]
        .clone();
    let names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    println!("(K3) worker-mcp --closed tools -> {names:?}");
    assert_eq!(
        names,
        [
            "task_read",
            "post_note",
            "ask_question",
            "checkpoint",
            "submit",
            "run_checks",
            "check_files"
        ]
    );
    for n in &names {
        assert!(
            !n.contains("commit") && !n.contains("push") && !n.contains("git"),
            "{n}"
        );
    }
    let checkpoint = tools.as_array().unwrap()[3]["description"]
        .as_str()
        .unwrap();
    assert!(
        checkpoint.starts_with(cosmea::runner::worker_api::CHECKPOINT_CLOSED),
        "{checkpoint}"
    );
    assert_eq!(
        tools,
        cosmea::runner::worker_api::tools_for(true),
        "the image's cosmea is not built from this source"
    );
}

/// (K4) `cosmea worker-hook` in the image reaches the runner through J's transport, with the
/// image as the worker and as the gate, and the runner judges the call under that key's grant:
/// A's grant has a profile, so `git push` is refused by the push rule; the same call with a key
/// the runner never issued gets the unknown-key refusal; with no run volume the hook cannot ask
/// at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_image_hook_reaches_the_runner_through_the_gate() {
    let Some(docker) = real_docker() else { return };
    let Some(image) = worker_image(&docker) else {
        return;
    };
    let dir = scratch();
    let spec = image_spec(&docker, &dir, &image);
    let _g = guard(&docker, &spec, &dir);
    let api = api();
    let a = Transport::open(api.clone(), KEY_A, &spec, &task(&dir, "core-7-aa"), &dir)
        .await
        .unwrap();
    println!(
        "(K4) gate {} from {} ({:?})",
        a.gate.name, image, a.gate.upstream
    );
    // A's grant gets a profile (as the runner sets it once the worker starts).
    let base = dir.join("k4-profile");
    let profile = cosmea::runner::profile::profile(
        &Default::default(),
        &cosmea::runner::profile::Fixed {
            worktree: base.join("work/t-1/tree"),
            checkout: base.join("src/repo"),
            home: Some(base.join("home")),
            deny_dirs: vec![],
            other_tasks: vec![],
            other_checkouts: vec![],
        },
    );
    api.grants
        .get(KEY_A)
        .unwrap()
        .profile
        .set(Arc::new(profile))
        .unwrap();
    let key = key_file(&dir, "hook.key", KEY_A);
    let unknown = key_file(&dir, "unknown.key", &"c".repeat(64));
    let input = json!({ "tool_name": "Bash", "tool_input": { "command": "git push origin main" },
        "tool_use_id": "k4", "cwd": "/work" })
    .to_string();
    let script = "printf '%s' \"$1\" | cosmea worker-hook --key-file /cosmea/hook.key";
    let reason = |r: &Ran| {
        let v: Value = serde_json::from_str(r.stdout.trim())
            .unwrap_or_else(|_| panic!("no hook output: {}\nstderr: {}", r.stdout, r.stderr));
        v["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let r = run(
        &spec,
        image_args(
            &spec,
            &name(&spec, "k4"),
            Some(&a.gate.volume),
            Some(&key),
            &["sh", "-c", script, "sh", &input],
        ),
    )
    .await;
    let through = reason(&r);
    println!("(K4) A's key through the gate -> {through:?}");
    assert_eq!(through, cosmea::runner::profile::Rule::Push.reason());

    let r = run(
        &spec,
        image_args(
            &spec,
            &name(&spec, "k4"),
            Some(&a.gate.volume),
            Some(&unknown),
            &["sh", "-c", script, "sh", &input],
        ),
    )
    .await;
    let stranger = reason(&r);
    println!("(K4) an unissued key through the gate -> {stranger:?}");
    assert!(stranger.starts_with("refused"), "{stranger}");
    assert_ne!(stranger, through);
    assert_ne!(stranger, cosmea::worker_mcp::HOOK_UNREACHABLE);

    let r = run(
        &spec,
        image_args(
            &spec,
            &name(&spec, "k4"),
            None,
            Some(&key),
            &["sh", "-c", script, "sh", &input],
        ),
    )
    .await;
    let alone = reason(&r);
    println!("(K4) hook with no run volume -> {alone:?}");
    assert_eq!(alone, cosmea::worker_mcp::HOOK_UNREACHABLE);
}

/// Stage M4i phase 2: a fake model API on the host's loopback. It records each request head
/// it gets and answers every request with a fixed message carrying usage.
async fn fake_upstream() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let s2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut c, _)) = l.accept().await else {
                return;
            };
            let seen = s2.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    let Ok(n) = c.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                while buf.len() < head_end + len {
                    let Ok(n) = c.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                seen.lock().unwrap().push(head);
                let body = r#"{"id":"msg_fake","type":"message","role":"assistant","content":[{"type":"text","text":"fake upstream answer"}],"usage":{"input_tokens":11,"output_tokens":7}}"#;
                let _ = c
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
                let _ = c.shutdown().await;
            });
        }
    });
    (url, seen)
}

/// The real worker argv with the egress forwarder ([`isolation::egress_forwarder`], as the
/// runner starts a worker) running `argv` after it, with `dummy` as the worker's token.
fn egress_args(
    spec: &ContainerSpec,
    name: &str,
    volume: &str,
    dummy: &str,
    argv: &[&str],
) -> Vec<String> {
    let mut env = isolation::container_env(&[], &[]).unwrap();
    env.extend(isolation::egress_env());
    // Fix round: the dummy by a private env file (as the transport writes it), never argv.
    let env_file = std::env::temp_dir().join(format!("{name}.env"));
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::remove_file(&env_file);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&env_file)
            .unwrap()
            .write_all(isolation::egress_env_file_text(dummy).as_bytes())
            .unwrap();
    }
    let l = Launch {
        name: name.into(),
        task: "real".into(),
        worktree: None,
        git_file: false,
        files: vec![],
        env,
        argv: argv.iter().map(|s| s.to_string()).collect(),
        run_volume: Some(volume.into()),
        egress: true,
        env_file: Some(env_file),
        cache_volume: None,
    };
    let args = isolation::docker_args(spec, &l);
    assert!(args.iter().all(|x| !x.contains(dummy)), "{args:?}");
    args
}

/// Inside the worker: send one raw request (`$1`) to the forwarder on 127.0.0.1 and print the
/// answer; retried only while nothing listens yet (no connection reached the proxy then).
const EGRESS_SEND: &str = r#"nl=$'\r\n'
send() {
  for i in $(seq 100); do
    ( exec 3<>/dev/tcp/127.0.0.1/8787 || exit 99; printf '%s' "$1" >&3; timeout 20 cat <&3 ) 2>/dev/null
    [ "$?" -ne 99 ] && { echo; return 0; }
    sleep 0.1
  done
  echo NO-FORWARDER
}
body='{"model":"claude-test","max_tokens":1,"messages":[{"role":"user","content":"hi"}]}'
msg="POST /v1/messages HTTP/1.1${nl}Host: 127.0.0.1${nl}Authorization: Bearer ${ANTHROPIC_AUTH_TOKEN}${nl}Content-Type: application/json${nl}Content-Length: ${#body}${nl}Connection: close${nl}${nl}${body}"
"#;

/// The first line of each `== <name>` section of `out`.
fn section<'a>(out: &'a str, name: &str) -> &'a str {
    let start = out
        .find(&format!("== {name}\n"))
        .unwrap_or_else(|| panic!("no section {name} in:\n{out}"))
        + name.len()
        + 4;
    let rest = &out[start..];
    &rest[..rest.find("\n== ").unwrap_or(rest.len())]
}

/// (M4i) The egress path end to end with the worker image, the real gates, run volume and
/// per-worker proxies, and a fake model API on the host's loopback: (a) the product's call
/// with its dummy reaches the fake API with the runner's key and without the dummy; (b) from
/// the `--network none` worker nothing else is reachable (direct addresses, the host by name,
/// other paths and absolute URIs through the proxy), and worker A's dummy on worker B's proxy
/// is refused; (c) the key appears nowhere in the worker (environment, any process's
/// environment or command line, any file).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_egress_reaches_only_the_model_api_and_never_holds_the_key() {
    let Some(docker) = real_docker() else { return };
    let Some(image) = worker_image(&docker) else {
        return;
    };
    let (upstream, seen) = fake_upstream().await;
    let dir = scratch();
    let mut spec = image_spec(&docker, &dir, &image);
    spec.egress = Some(Box::new(isolation::EgressSpec {
        upstream: upstream.clone(),
        key: Secret::new(FAKE_REAL_KEY.into()).unwrap(),
    }));
    let _g = guard(&docker, &spec, &dir);
    let api = api();
    let a = Transport::open(api.clone(), KEY_A, &spec, &task(&dir, "core-7-aa"), &dir)
        .await
        .unwrap();
    let b = Transport::open(api.clone(), KEY_B, &spec, &task(&dir, "core-8-bb"), &dir)
        .await
        .unwrap();
    let port = match &a.gate.egress.as_ref().unwrap().upstream {
        Upstream::Tcp(p) => *p,
        Upstream::Unix(_) => 1,
    };
    println!(
        "(M4i) egress gate {} -> {:?}; fake upstream {upstream}",
        a.gate.egress.as_ref().unwrap().name,
        a.gate.egress.as_ref().unwrap().upstream
    );
    let (labelled_c, _) = labelled(&docker, &spec.runner_id);
    println!(
        "(M4i) containers while open (2 workers' gates and egress gates): {}",
        labelled_c.split_whitespace().count()
    );
    assert_eq!(labelled_c.split_whitespace().count(), 4);

    // (a) and (b): requests through the forwarder, then direct connections.
    let script = format!(
        r#"{EGRESS_SEND}
echo "== base"; echo "$ANTHROPIC_BASE_URL"
echo "== a"; send "$msg"
echo "== other-path"; send "GET /v1/files HTTP/1.1${{nl}}Host: x${{nl}}Authorization: Bearer ${{ANTHROPIC_AUTH_TOKEN}}${{nl}}Connection: close${{nl}}${{nl}}"
echo "== absolute"; send "GET http://example.com/v1/messages HTTP/1.1${{nl}}Host: example.com${{nl}}Authorization: Bearer ${{ANTHROPIC_AUTH_TOKEN}}${{nl}}Connection: close${{nl}}${{nl}}"
echo "== connect"; send "CONNECT example.com:443 HTTP/1.1${{nl}}Host: example.com:443${{nl}}${{nl}}"
echo "== direct"; timeout 5 bash -c 'exec 3<>/dev/tcp/1.1.1.1/443' 2>&1 | head -c 200; echo " rc=${{PIPESTATUS[0]}}"
echo "== host-by-name"; timeout 5 bash -c 'exec 3<>/dev/tcp/host.docker.internal/{port}' 2>&1 | head -c 200; echo " rc=${{PIPESTATUS[0]}}"
echo "== host-gateway"; timeout 5 bash -c 'exec 3<>/dev/tcp/192.168.65.254/{port}' 2>&1 | head -c 200; echo " rc=${{PIPESTATUS[0]}}"
echo "== end""#
    );
    let r = run(
        &spec,
        egress_args(
            &spec,
            &name(&spec, "m4i"),
            &a.gate.volume,
            a.dummy.expose(),
            &["bash", "-c", &script],
        ),
    )
    .await;
    let out = r.stdout.replace('\r', "");
    for s in [
        "base",
        "a",
        "other-path",
        "absolute",
        "connect",
        "direct",
        "host-by-name",
        "host-gateway",
    ] {
        let first = section(&out, s).lines().next().unwrap_or("").to_string();
        let last = section(&out, s).lines().last().unwrap_or("").to_string();
        println!("(M4i) {s}: {first} … {last}");
    }
    assert!(r.ok, "stdout: {}\nstderr: {}", r.stdout, r.stderr);
    assert_eq!(section(&out, "base").trim(), "http://127.0.0.1:8787");
    let ans = section(&out, "a");
    assert!(ans.starts_with("HTTP/1.1 200"), "{ans}");
    assert!(ans.contains("fake upstream answer"), "{ans}");
    for s in ["other-path", "absolute", "connect"] {
        let t = section(&out, s);
        assert!(t.starts_with("HTTP/1.1 4"), "{s}: {t}");
        assert!(!t.contains("fake upstream"), "{s}: {t}");
    }
    for s in ["direct", "host-by-name", "host-gateway"] {
        let t = section(&out, s);
        assert!(!t.trim_end().ends_with("rc=0"), "{s} connected: {t}");
    }
    // The fake API saw exactly one request: the runner's key, never the dummy.
    let heads = seen.lock().unwrap().clone();
    println!(
        "(M4i) fake upstream saw {} request(s): {:?}",
        heads.len(),
        heads
            .iter()
            .map(|h| h.lines().next().unwrap_or(""))
            .collect::<Vec<_>>()
    );
    assert_eq!(heads.len(), 1, "{heads:?}");
    let h = heads[0].to_ascii_lowercase();
    assert!(heads[0].starts_with("POST /v1/messages "), "{}", heads[0]);
    assert!(
        h.contains(&format!(
            "x-api-key: {}",
            FAKE_REAL_KEY.to_ascii_lowercase()
        )),
        "{h}"
    );
    assert!(!h.contains("authorization:"), "{h}");
    assert!(
        !heads[0].contains(a.dummy.expose()) && !heads[0].contains("cosmea-egress-"),
        "{h}"
    );

    // (b) A's dummy on B's proxy: refused for the token, nothing forwarded.
    let r = run(
        &spec,
        egress_args(
            &spec,
            &name(&spec, "m4i"),
            &b.gate.volume,
            a.dummy.expose(),
            &[
                "bash",
                "-c",
                &format!("{EGRESS_SEND}\necho '== a'; send \"$msg\"; echo '== end'"),
            ],
        ),
    )
    .await;
    let out_b = r.stdout.replace('\r', "");
    let cross = section(&out_b, "a");
    println!(
        "(M4i) A's dummy on B's proxy: {}",
        cross.lines().next().unwrap_or("")
    );
    assert!(cross.starts_with("HTTP/1.1 401"), "{cross}\n{}", r.stderr);
    assert_eq!(seen.lock().unwrap().len(), 1);

    // (c) The key nowhere in the worker: the pattern comes in two halves (never whole on a
    // command line) and is read by grep from a pipe. Controls: the dummy IS found.
    let half = FAKE_REAL_KEY.len() / 2;
    let (k1, k2) = FAKE_REAL_KEY.split_at(half);
    let check = r#"k="$1$2"
pat() { printf '%s' "$1"; }
echo "== env-key"; env | grep -c -F -f <(pat "$k")
echo "== env-names"; env | grep -c -E '^(ANTHROPIC_API_KEY|CLAUDE_CODE_OAUTH_TOKEN|ANTHROPIC_AUTH_TOKEN)='
echo "== env-dummy"; env | grep -c -F -f <(pat "$ANTHROPIC_AUTH_TOKEN")
echo "== proc-key"; grep -l -F -f <(pat "$k") /proc/[0-9]*/environ /proc/[0-9]*/cmdline 2>/dev/null; echo "found-end"
echo "== proc-dummy"; grep -l -F -f <(pat "$ANTHROPIC_AUTH_TOKEN") /proc/1/environ /proc/[0-9]*/environ 2>/dev/null | head -n 1 | sed 's/[0-9][0-9]*/N/'; echo "found-end"
echo "== files"; SECONDS=0; timeout 50 grep -rl -s -F -f <(pat "$k") --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev /; echo "rc=$? secs=$SECONDS"
echo "== files-control"; pat "$ANTHROPIC_AUTH_TOKEN" > /tmp/control; timeout 50 grep -rl -s -F -f <(pat "$ANTHROPIC_AUTH_TOKEN") --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev /; echo "rc=$?"
echo "== end""#;
    let args = egress_args(
        &spec,
        &name(&spec, "m4i"),
        &a.gate.volume,
        a.dummy.expose(),
        &["bash", "-c", check, "bash", k1, k2],
    );
    assert!(!args.iter().any(|x| x.contains(FAKE_REAL_KEY)));
    let r = run(&spec, args).await;
    let out = r.stdout.replace('\r', "");
    for s in [
        "env-key",
        "env-names",
        "env-dummy",
        "proc-key",
        "proc-dummy",
        "files",
        "files-control",
    ] {
        println!("(M4i) {s}: {:?}", section(&out, s).trim());
    }
    assert!(r.ok, "stdout: {}\nstderr: {}", r.stdout, r.stderr);
    assert_eq!(section(&out, "env-key").trim(), "0");
    // Only ANTHROPIC_AUTH_TOKEN (the dummy) of those names.
    assert_eq!(section(&out, "env-names").trim(), "1");
    assert_eq!(section(&out, "env-dummy").trim(), "1");
    assert_eq!(section(&out, "proc-key").trim(), "found-end");
    assert_ne!(section(&out, "proc-dummy").trim(), "found-end");
    // No file names, and grep ran to the end (1: none; 2: none, some unreadable).
    let files = section(&out, "files").trim();
    assert!(
        files.starts_with("rc=1 ") || files.starts_with("rc=2 "),
        "{files}"
    );
    // Control: the same scan finds a file holding the dummy.
    let control = section(&out, "files-control");
    assert_eq!(control.lines().next(), Some("/tmp/control"), "{control}");

    // The proxy's own count: one forwarded call with the fake API's usage; compared with what
    // the product would report.
    let u = a.egress.usage();
    println!("(M4i) A's proxy: {u:?}");
    assert_eq!((u.forwarded, u.tokens.input, u.tokens.output), (1, 11, 7));
    assert!(u.refused >= 3, "{u:?}");
    let reported = cosmea::runner::usage::Usage {
        input: 11,
        output: 7,
        ..Default::default()
    };
    assert!(!a.egress.compare_with(&reported).far_above);
    let ub = b.egress.usage();
    assert_eq!((ub.forwarded, ub.unauthorized), (0, 1), "{ub:?}");

    // Teardown: both gates of each worker and the volumes go.
    for t in [a, b] {
        let t2 = t.clone();
        assert!(tokio::task::spawn_blocking(move || t2.close())
            .await
            .unwrap());
    }
    let (c, v) = labelled(&docker, &spec.runner_id);
    println!("(M4i) after close: containers {c:?} volumes {v:?}");
    assert_eq!((c.trim(), v.trim()), ("", ""));
}

// Stage M4h step 5, part 2 (piece M): the M4h row's acceptance properties
// (the M4 plan; table in the stage M4h5 design notes, "Acceptance on Linux CI"; both not in
// this repository),
// each on the real daemon with the worker image as the worker, started the way the runner
// starts one for a task. The transport is this computer's default
// ([`TransportKind::default_here`]): `unix` on Linux (CI), `tcp` on Docker Desktop. Stand-in
// files hold a marker string only, never a credential.

/// The worker argv as the runner starts one for a task: the task folder at `/work`, the
/// transport's run volume, cache volume and env file (the worker's dummy), the egress
/// forwarder, the container environment and socket variable.
fn accept_args(
    spec: &ContainerSpec,
    t: &Transport,
    name: &str,
    worktree: &Path,
    argv: &[&str],
) -> Vec<String> {
    let mut env = isolation::container_env(&[], &[]).unwrap();
    env.push(("COSMEA_WORKER_SOCKET".into(), isolation::SOCKET.into()));
    env.extend(isolation::egress_env());
    let l = Launch {
        name: name.into(),
        task: cosmea::runner::transport::task_of(worktree),
        worktree: Some(worktree.to_path_buf()),
        git_file: false,
        files: vec![],
        env,
        argv: argv.iter().map(|s| s.to_string()).collect(),
        run_volume: Some(t.gate.volume.clone()),
        egress: true,
        env_file: Some(t.env_file.clone()),
        cache_volume: t.gate.cache.clone(),
    };
    let args = isolation::docker_args(spec, &l);
    assert!(
        args.iter().all(|x| !x.contains(t.dummy.expose())),
        "{args:?}"
    );
    args
}

/// Inside the worker: `scan <text>` prints every file under `/` (but `/proc`, `/sys`, `/dev`)
/// that holds `<text>`, then `rc=<grep's status>`. The pattern comes from a pipe, so no
/// command line holds it.
const SCAN: &str = r#"pat() { printf '%s' "$1"; }
scan() { timeout 50 grep -rl -s -F -f <(pat "$1") --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev /; echo "rc=$?"; }
"#;

/// A fresh marker, and its two halves (no argv holds it whole).
fn marker(what: &str) -> (String, String, String) {
    let m = format!("cosmea-accept-{what}-{}", uuid::Uuid::new_v4().simple());
    let (a, b) = m.split_at(m.len() / 2);
    (a.to_string(), b.to_string(), m.clone())
}

/// A scan's section found no file: only grep's status, 1 (none) or 2 (none, some unreadable).
fn found_nothing(s: &str) -> bool {
    let s = s.trim();
    s == "rc=1" || s == "rc=2"
}

/// A scan's section found exactly `file` (status 0, or 2 when some files were unreadable).
fn found_only(s: &str, file: &str) -> bool {
    let lines: Vec<&str> = s.trim().lines().collect();
    lines.len() == 2 && lines[0] == file && (lines[1] == "rc=0" || lines[1] == "rc=2")
}

async fn close_all(docker: &str, spec: &ContainerSpec, ts: Vec<Arc<Transport>>) {
    for t in ts {
        assert!(tokio::task::spawn_blocking(move || t.close())
            .await
            .unwrap());
    }
    let (c, v) = labelled(docker, &spec.runner_id);
    assert_eq!((c.trim(), v.trim()), ("", ""));
}

/// Acceptance (a): a worker cannot read the runner's home, its `/tmp/claude-<uid>` or the
/// credentials file. Host stand-ins beside the task folder hold a marker: a home with Claude
/// Code's `.claude/.credentials.json`, cosmea's `credentials.toml`, a `tmp/claude-<uid>`
/// folder. In the worker none of their paths exists, nor the runner's real `$HOME` and
/// `/tmp/claude-<uid>` paths (only probed by name, never read), and a scan of the worker's
/// whole file system finds no file holding the marker. Control: the same scan finds the
/// task folder's file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_accept_worker_cannot_read_the_runners_home_tmp_or_credentials() {
    let Some(docker) = real_docker() else { return };
    let Some(image) = worker_image(&docker) else {
        return;
    };
    let dir = scratch();
    let spec = image_spec(&docker, &dir, &image);
    let _g = guard(&docker, &spec, &dir);
    let (k1, k2, k) = marker("host");
    let (c1, c2, c) = marker("control");
    let home = dir.join("home");
    let creds = home.join(".claude").join(".credentials.json");
    let state = home.join(".local/state/cosmea/credentials.toml");
    let tmp = dir.join("tmp").join(format!("claude-{}", spec.uid));
    for (f, text) in [
        (creds.clone(), format!("{{\"stand-in\":\"{k}\"}}\n")),
        (state.clone(), format!("token = \"{k}\"\n")),
        (tmp.join("shell-snapshot"), format!("{k}\n")),
    ] {
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, text).unwrap();
    }
    let work = task(&dir, "core-7-aa");
    std::fs::write(work.join("control.txt"), format!("{c}\n")).unwrap();
    let t = Transport::open(api(), KEY_A, &spec, &work, &dir)
        .await
        .unwrap();

    let mut probes: Vec<String> = [&home, &creds, &state, &tmp, &dir]
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    probes.push(format!("/tmp/claude-{}", spec.uid));
    if let Ok(h) = std::env::var("HOME") {
        if h.len() > 1 {
            probes.push(h);
        }
    }
    let script = format!(
        r#"{SCAN}k="$1$2"; c="$3$4"; shift 4
echo "== paths"; for p in "$@"; do [ -e "$p" ] && echo "seen $p"; done; echo checked
echo "== files"; scan "$k"
echo "== control"; scan "$c"
echo "== end""#
    );
    let mut argv = vec!["bash", "-c", &script, "bash", &k1, &k2, &c1, &c2];
    argv.extend(probes.iter().map(String::as_str));
    let r = run(
        &spec,
        accept_args(&spec, &t, &name(&spec, "acc-a"), &work, &argv),
    )
    .await;
    let out = r.stdout.replace('\r', "");
    for s in ["paths", "files", "control"] {
        println!("(accept a) {s}: {:?}", section(&out, s).trim());
    }
    assert!(r.ok, "stdout: {}\nstderr: {}", r.stdout, r.stderr);
    assert_eq!(section(&out, "paths").trim(), "checked", "{probes:?}");
    assert!(found_nothing(section(&out, "files")), "{out}");
    assert!(
        found_only(section(&out, "control"), "/work/control.txt"),
        "{out}"
    );
    close_all(&docker, &spec, vec![t]).await;
}

/// Acceptance (b) and (e): worker B, while worker A is still running, sees nothing of task
/// A: not A's task folder (its file, by path and by a whole-file-system scan; A's host path),
/// not a file A planted in its `/tmp`, home, `/work` or `/cache`. Control: B's own copy of
/// the marker is found by the same scan; A's `/work` file is in A's task folder on the host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_accept_worker_b_sees_nothing_of_worker_a() {
    let Some(docker) = real_docker() else { return };
    let Some(image) = worker_image(&docker) else {
        return;
    };
    let dir = scratch();
    let spec = image_spec(&docker, &dir, &image);
    let _g = guard(&docker, &spec, &dir);
    let (k1, k2, k) = marker("task-a");
    let wa = task(&dir, "core-7-aa");
    let wb = task(&dir, "core-8-bb");
    std::fs::write(wa.join("a-task.txt"), format!("{k}\n")).unwrap();
    let a = Transport::open(api(), KEY_A, &spec, &wa, &dir)
        .await
        .unwrap();
    let b = Transport::open(api(), KEY_B, &spec, &wb, &dir)
        .await
        .unwrap();

    // Worker A plants the marker in every place it can write, then stays up.
    let name_a = name(&spec, "acc-pa");
    let plant = r#"k="$1$2"
for f in /tmp/a "$HOME/a" /work/planted /cache/a; do printf '%s\n' "$k" > "$f" || echo "failed $f"; done
touch /tmp/ready; sleep 170"#;
    let args_a = accept_args(
        &spec,
        &a,
        &name_a,
        &wa,
        &["bash", "-c", plant, "bash", &k1, &k2],
    );
    let run_a = {
        let spec = spec.clone();
        tokio::spawn(async move { run(&spec, args_a).await })
    };
    let mut up = false;
    for _ in 0..150 {
        if docker_out(&docker, &["exec", &name_a, "test", "-e", "/tmp/ready"]).0 {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(up, "worker A did not plant its files");

    let script = format!(
        r#"{SCAN}k="$1$2"; shift 2
echo "== work"; ls -A /work | wc -l
echo "== paths"; for p in /tmp/a "$HOME/a" /work/planted /work/a-task.txt /cache/a "$@"; do [ -e "$p" ] && echo "seen $p"; done; echo checked
echo "== files"; scan "$k"
echo "== control"; pat "$k" > /tmp/control; scan "$k"
echo "== end""#
    );
    let wa_s = wa.display().to_string();
    let r = run(
        &spec,
        accept_args(
            &spec,
            &b,
            &name(&spec, "acc-b"),
            &wb,
            &["bash", "-c", &script, "bash", &k1, &k2, &wa_s],
        ),
    )
    .await;
    let out = r.stdout.replace('\r', "");
    for s in ["work", "paths", "files", "control"] {
        println!("(accept b,e) B {s}: {:?}", section(&out, s).trim());
    }
    assert!(r.ok, "stdout: {}\nstderr: {}", r.stdout, r.stderr);
    assert_eq!(section(&out, "work").trim(), "0");
    assert_eq!(section(&out, "paths").trim(), "checked");
    assert!(found_nothing(section(&out, "files")), "{out}");
    assert!(
        found_only(section(&out, "control"), "/tmp/control"),
        "{out}"
    );
    // A was still up (its files still there) while B looked, so B's "nothing" is a proof.
    assert!(
        docker_out(&docker, &["exec", &name_a, "test", "-e", "/tmp/a"]).0,
        "worker A was gone before B finished looking"
    );

    // A is stopped the runner's way; it had written all four, and its `/work` is its folder.
    let (s, n) = (spec.clone(), name_a.clone());
    assert!(
        tokio::task::spawn_blocking(move || isolation::ensure_removed(&s, &n, true))
            .await
            .unwrap()
    );
    let ra = run_a.await.unwrap();
    println!("(accept b,e) A -> {:?}", ra.stdout.trim());
    assert!(!ra.stdout.contains("failed"), "{}", ra.stdout);
    assert_eq!(
        std::fs::read_to_string(wa.join("planted")).unwrap().trim(),
        k
    );
    close_all(&docker, &spec, vec![a, b]).await;
}

/// Acceptance (c): the worker reaches nothing but its egress proxy. A host service listens
/// where a container on the default bridge reaches it (Linux: the bridge's gateway address;
/// Docker Desktop: the loopback, as `host.docker.internal`); a bridge container reaches it
/// (control). In the worker only `lo` is up and there is no route, its model call through the forwarder reaches the fake
/// model API, and direct connections to the host by name, the bridge gateway, Docker
/// Desktop's host address, the fake API's own port and an outside address all fail; the host
/// service saw only the control. On Linux both of the worker's listeners are `unix` (L's
/// egress over the unix transport).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_accept_worker_reaches_nothing_but_the_egress_proxy() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;
    let Some(docker) = real_docker() else { return };
    let Some(image) = worker_image(&docker) else {
        return;
    };
    let (upstream, seen) = fake_upstream().await;
    let uport = upstream.rsplit(':').next().unwrap().to_string();
    let (ok, gws) = docker_out(
        &docker,
        &[
            "network",
            "inspect",
            "bridge",
            "--format",
            "{{range .IPAM.Config}}{{println .Gateway}}{{end}}",
        ],
    );
    let gw = gws
        .lines()
        .find(|l| l.contains('.'))
        .unwrap_or_default()
        .trim()
        .to_string();
    assert!(ok && !gw.is_empty(), "bridge gateway: {gws:?}");
    let bind = if cfg!(target_os = "linux") {
        gw.clone()
    } else {
        "127.0.0.1".to_string()
    };
    let l = tokio::net::TcpListener::bind((bind.as_str(), 0))
        .await
        .unwrap();
    let hport = l.local_addr().unwrap().port().to_string();
    let hits = Arc::new(AtomicUsize::new(0));
    {
        let hits = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                hits.fetch_add(1, Ordering::SeqCst);
                let _ = c.write_all(b"host-service\n").await;
                let _ = c.shutdown().await;
            }
        });
    }

    let dir = scratch();
    let mut spec = image_spec(&docker, &dir, &image);
    spec.egress = Some(Box::new(isolation::EgressSpec {
        upstream: upstream.clone(),
        key: Secret::new(FAKE_REAL_KEY.into()).unwrap(),
    }));
    let _g = guard(&docker, &spec, &dir);
    let label = format!("cosmea.runner={}", spec.runner_id);

    // Control: a container on the default bridge reaches the host service.
    let target = format!("TCP:host.docker.internal:{hport},connect-timeout=5");
    let (ok, got) = docker_out(
        &docker,
        &[
            "run",
            "--rm",
            "--pull",
            "never",
            "--label",
            &label,
            "--add-host",
            "host.docker.internal:host-gateway",
            SOCAT_IMAGE,
            "-t",
            "3",
            "-",
            &target,
        ],
    );
    println!(
        "(accept c) bridge control -> {host}:{hport}: ok={ok} {got:?}",
        host = bind
    );
    assert!(ok && got == "host-service", "control: {got:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let work = task(&dir, "core-7-aa");
    let t = Transport::open(api(), KEY_A, &spec, &work, &dir)
        .await
        .unwrap();
    let eg = t.gate.egress.as_ref().unwrap().upstream.clone();
    println!(
        "(accept c) transport {:?}: gate {:?}, egress {:?}",
        spec.transport, t.gate.upstream, eg
    );
    if cfg!(target_os = "linux") {
        assert!(matches!(t.gate.upstream, Upstream::Unix(_)));
        assert!(matches!(eg, Upstream::Unix(_)));
    }

    let script = format!(
        r#"{EGRESS_SEND}
H="$1"; G="$2"; U="$3"
try() {{ timeout 5 bash -c "exec 3<>/dev/tcp/$1/$2 && head -c 100 <&3" 2>&1 | head -c 200; echo " rc=${{PIPESTATUS[0]}}"; }}
echo "== ifaces-up"; for i in /sys/class/net/*; do [ -d "$i" ] || continue; [ $(( $(cat "$i/flags") & 1 )) = 1 ] && printf '%s ' "${{i##*/}}"; done; echo
echo "== routes"; tail -n +2 /proc/net/route | wc -l
echo "== model"; send "$msg"
echo "== host-by-name"; try host.docker.internal "$H"
echo "== bridge-gateway"; try "$G" "$H"
echo "== desktop-host"; try 192.168.65.254 "$H"
echo "== loopback-upstream"; try 127.0.0.1 "$U"
echo "== outside"; try 1.1.1.1 443
echo "== end""#
    );
    let r = run(
        &spec,
        accept_args(
            &spec,
            &t,
            &name(&spec, "acc-c"),
            &work,
            &["bash", "-c", &script, "bash", &hport, &gw, &uport],
        ),
    )
    .await;
    let out = r.stdout.replace('\r', "");
    let direct = [
        "host-by-name",
        "bridge-gateway",
        "desktop-host",
        "loopback-upstream",
        "outside",
    ];
    for s in ["ifaces-up", "routes", "model"].iter().chain(direct.iter()) {
        let sec = section(&out, s);
        println!(
            "(accept c) {s}: {} … {}",
            sec.lines().next().unwrap_or(""),
            sec.trim_end().lines().last().unwrap_or("")
        );
    }
    assert!(r.ok, "stdout: {}\nstderr: {}", r.stdout, r.stderr);
    // Only the loopback is up (the kernel's tunnel devices exist but are down) and there is
    // no route at all.
    assert_eq!(section(&out, "ifaces-up").trim(), "lo");
    assert_eq!(section(&out, "routes").trim(), "0");
    let ans = section(&out, "model");
    assert!(ans.starts_with("HTTP/1.1 200"), "{ans}");
    assert!(ans.contains("fake upstream answer"), "{ans}");
    for s in direct {
        let sec = section(&out, s);
        assert!(!sec.trim_end().ends_with("rc=0"), "{s} connected: {sec}");
        assert!(!sec.contains("host-service"), "{s}: {sec}");
    }
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "the worker reached the host"
    );
    close_all(&docker, &spec, vec![t]).await;
}

/// Acceptance (d): nothing is left running after a stop. While a worker runs, its gate,
/// egress gate, run volume and cache volume carry the runner's label and its listeners
/// answer; after the runner's stop path ([`isolation::ensure_removed`], then
/// [`Transport::close`]) no container or volume has the label, the listeners refuse (`tcp`)
/// or their per-worker folder is gone (`unix`), and the worker's env file (its dummy) is gone.
/// (The reaper after a crash: [`real_teardown_and_reaper_leave_nothing`].)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_accept_nothing_left_running_after_stop() {
    let Some(docker) = real_docker() else { return };
    let Some(image) = worker_image(&docker) else {
        return;
    };
    let dir = scratch();
    let spec = image_spec(&docker, &dir, &image);
    let _g = guard(&docker, &spec, &dir);
    let work = task(&dir, "core-7-aa");
    let t = Transport::open(api(), KEY_A, &spec, &work, &dir)
        .await
        .unwrap();
    let wname = name(&spec, "acc-d");
    let args = accept_args(&spec, &t, &wname, &work, &["sleep", "60"]);
    let run_w = {
        let spec = spec.clone();
        tokio::spawn(async move { run(&spec, args).await })
    };
    let mut up = false;
    for _ in 0..150 {
        if docker_out(&docker, &["exec", &wname, "true"]).0 {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(up, "the worker did not start");
    let (ps, vols) = labelled(&docker, &spec.runner_id);
    println!("(accept d) while running: containers {ps:?} volumes {vols:?}");
    // The worker, its gate and its egress gate; the run volume and the cache volume.
    assert_eq!(ps.lines().count(), 3);
    assert_eq!(vols.lines().count(), 2);
    let ends = [
        t.gate.upstream.clone(),
        t.gate.egress.as_ref().unwrap().upstream.clone(),
    ];
    for u in &ends {
        match u {
            Upstream::Tcp(p) => assert!(tokio::net::TcpStream::connect(("127.0.0.1", *p))
                .await
                .is_ok()),
            Upstream::Unix(d) => assert!(d.exists(), "{d:?}"),
        }
    }
    assert!(t.env_file.exists());

    let (s, n) = (spec.clone(), wname.clone());
    assert!(
        tokio::task::spawn_blocking(move || isolation::ensure_removed(&s, &n, true))
            .await
            .unwrap()
    );
    let _ = run_w.await.unwrap();
    let env_file = t.env_file.clone();
    close_all(&docker, &spec, vec![t]).await;
    let (ps, vols) = labelled(&docker, &spec.runner_id);
    println!("(accept d) after stop: containers {ps:?} volumes {vols:?}");
    let (_, running) = docker_out(&docker, &["ps", "-q", "--filter", &format!("name={wname}")]);
    assert!(running.is_empty(), "{running}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    for u in &ends {
        match u {
            Upstream::Tcp(p) => assert!(tokio::net::TcpStream::connect(("127.0.0.1", *p))
                .await
                .is_err()),
            Upstream::Unix(d) => assert!(!d.exists(), "{d:?} is left"),
        }
    }
    println!("(accept d) listeners closed: {ends:?}");
    assert!(!env_file.exists(), "{env_file:?} is left");
}
