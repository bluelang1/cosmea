//! Stage M4h step 1: where a worker runs. [`Isolation::Host`] is today's launch (the product
//! as a child of the runner, Claude Code's own sandbox). [`Isolation::Container`] starts it as
//! `docker run -i --rm … <image> claude -p …` so stream-json on stdin and stdout passes through
//! the docker CLI unchanged (design: the container spike research notes Q5 and Q8, not in
//! this repository).
//!
//! ```text
//! docker run -i --rm --init --name cosmea-w-<runner>-<task>-<rand> --log-driver none
//!   --label cosmea.runner=<runner> --label cosmea.task=<task>
//!   --network none --read-only --tmpfs /tmp:… --tmpfs /home/worker:…
//!   --user <uid>:<gid> --cap-drop ALL --security-opt no-new-privileges
//!   --pids-limit <n> --memory <m>m --memory-swap <m>m --cpus <c> --workdir /work
//!   --mount type=bind,source=<worktree>,target=/work
//!   --mount type=bind,source=<worktree>/.git,target=/work/.git,readonly
//!   --mount type=bind,source=<task dir>/<file>,target=/cosmea/<file>,readonly   (each file)
//!   -e NAME=value …   (the allowlist only)
//!   <image@sha256:…> claude <in-container arguments>
//! ```
//!
//! Never `--privileged`, never the docker socket, never the mirror or the user's checkout,
//! never the host's home or its environment (`docker run` passes only the `-e` given).
//!
//! **Not built yet (step 2):** the tool server and the hook inside the container talk to the
//! runner over `COSMEA_WORKER_SOCKET`, which nothing serves inside the container yet. Container
//! mode starts and stops workers correctly, but their tool calls cannot reach the runner.

use std::path::{Path, PathBuf};
use std::process::Stdio;

/// The worktree inside the container.
pub const WORK: &str = "/work";
/// The read-only per-task files (settings, MCP configuration, rules, the worker key).
pub const FILES: &str = "/cosmea";
/// The container's home (a size-capped tmpfs; nothing from the host).
pub const HOME: &str = "/home/worker";
/// Claude Code's configuration directory inside the container.
pub const CLAUDE_CONFIG: &str = "/home/worker/.claude";
/// The worker key file inside the container (the task's `hook.key`, read-only).
pub const KEY_FILE: &str = "/cosmea/hook.key";
/// Where the worker socket will be inside the container (step 2 serves it).
pub const SOCKET: &str = "/run/cosmea/worker.sock";
/// Stage M4h step 5: the worker's build cache inside the container (its own cache volume,
/// read-write; `XDG_CACHE_HOME` points here).
pub const CACHE_DIR: &str = "/cache";
/// The cosmea program inside the image (step 3 builds it in).
pub const COSMEA_IN_IMAGE: &str = "/usr/local/bin/cosmea";
/// The agent program inside the image.
pub const PROGRAM_IN_IMAGE: &str = "claude";
/// Seconds `docker stop` waits before it kills.
pub const STOP_SECS: u32 = 5;

/// Variables the docker CLI itself may get from the runner's environment (to find its
/// daemon and configuration). They never reach the container: `docker run` passes only the
/// `-e NAME=value` pairs given.
pub const DOCKER_CLI_ENV: [&str; 13] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "XDG_RUNTIME_DIR",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS_VERIFY",
];

/// Names a run may add to the container's environment besides the fixed ones (the worker
/// socket and the `none` workspace's switch). Anything else is refused.
pub const RUN_ENV_ALLOW: [&str; 2] = ["COSMEA_WORKER_SOCKET", "CLAUDE_CODE_DISABLE_CLAUDE_MDS"];

/// `[isolation] mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Host,
    Container,
}

/// Limits allowed in the settings.
pub const CPUS: std::ops::RangeInclusive<u64> = 1..=256;
pub const MEMORY_MB: std::ops::RangeInclusive<u64> = 256..=1_048_576;
pub const PIDS: std::ops::RangeInclusive<u64> = 32..=65_536;
pub const TMPFS_MB: std::ops::RangeInclusive<u64> = 16..=65_536;

/// The `[isolation]` table, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolationSettings {
    pub mode: Mode,
    /// Pinned by digest (`…@sha256:<64 hex>`); required in container mode.
    pub image: Option<String>,
    /// The docker-compatible CLI (a name looked up in PATH, or an absolute path).
    pub docker: PathBuf,
    pub cpus: u64,
    pub memory_mb: u64,
    pub pids: u64,
    pub tmp_mb: u64,
    pub home_mb: u64,
    /// Stage M4h step 5: `cache_mb`, the size of each worker's build cache volume
    /// ([`CACHE_DIR`]; a tmpfs, so its pages count against `memory_mb`).
    pub cache_mb: u64,
    /// `allow_unreleased_image` (tests and development only, default false): take work with
    /// an `image` not in [`RELEASED_WORKER_IMAGES`].
    pub allow_unreleased_image: bool,
    /// Stage M4h step 2: `transport` (how the gate reaches the runner's per-worker listener).
    pub transport: TransportKind,
    /// Stage M4h step 2: `gate_image`, pinned like `image`; None: `image` (it holds socat).
    pub gate_image: Option<String>,
}

/// Stage M4h step 2: `[isolation] transport`: how the gate container reaches the runner's
/// per-worker listener. `tcp`: a listener on 127.0.0.1 (random port) that the gate reaches as
/// `host.docker.internal` (Docker Desktop on macOS cannot pass a host unix socket into a
/// container). `unix`: a 0600 socket in a fresh 0700 directory of the runner's state directory,
/// bind-mounted into the gate (which then has no network at all).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Tcp,
    Unix,
}

impl TransportKind {
    /// `tcp` on macOS, `unix` elsewhere.
    pub fn default_here() -> TransportKind {
        if cfg!(target_os = "macos") {
            TransportKind::Tcp
        } else {
            TransportKind::Unix
        }
    }
}

impl Default for IsolationSettings {
    fn default() -> Self {
        IsolationSettings {
            mode: Mode::Host,
            image: None,
            docker: PathBuf::from("docker"),
            cpus: 2,
            memory_mb: 4096,
            pids: 512,
            tmp_mb: 1024,
            home_mb: 512,
            cache_mb: 1024,
            allow_unreleased_image: false,
            transport: TransportKind::default_here(),
            gate_image: None,
        }
    }
}

/// An image reference pinned by digest: `<name>@sha256:<64 lowercase hex>`, no spaces or
/// leading `-` (it is one argument of `docker run`).
pub fn image_ok(image: &str) -> Result<(), String> {
    pinned_image_ok("isolation.image", image)
}

/// [`image_ok`]'s rule, with `what` (the setting's name) in the error.
pub fn pinned_image_ok(what: &str, image: &str) -> Result<(), String> {
    let Some((name, digest)) = image.split_once("@sha256:") else {
        return Err(format!(
            "{what} {image:?} is not pinned by digest: write it as <name>@sha256:<digest> (a tag alone can change under the runner)"
        ));
    };
    if name.is_empty()
        || name.starts_with('-')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b':'))
    {
        return Err(format!("{what} {image:?}: not an image name"));
    }
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(format!(
            "{what} {image:?}: the digest must be 64 lowercase hex digits"
        ));
    }
    Ok(())
}

/// How one runner starts containers (from the settings plus this computer's user).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSpec {
    /// The docker CLI.
    pub docker: PathBuf,
    /// Arguments put before docker's own (tests run a stand-in as `sh <script>`).
    pub docker_launcher_args: Vec<String>,
    pub image: String,
    /// This runner's label value (`cosmea.runner`): the reaper removes what carries it.
    pub runner_id: String,
    pub uid: u32,
    pub gid: u32,
    pub cpus: u64,
    pub memory_mb: u64,
    pub pids: u64,
    pub tmp_mb: u64,
    pub home_mb: u64,
    /// Stage M4h step 5: each worker's build cache volume (MiB; a tmpfs: counts against
    /// `memory_mb`).
    pub cache_mb: u64,
    /// Longest one docker CLI call may take (a stop adds [`STOP_SECS`]); then it is killed.
    pub call_secs: u64,
    /// Tests and development only: take tasks although `image` is not a released worker image
    /// ([`RELEASED_WORKER_IMAGES`]).
    pub allow_unreleased_image: bool,
    /// Stage M4h step 2: how each worker's gate reaches the runner.
    pub transport: TransportKind,
    /// Stage M4h step 2: the gate container's image (pinned; holds socat).
    pub gate_image: String,
    /// Stage M4h step 2: the clean CLI configuration and the daemon resolved at start; None:
    /// the CLI with the runner's own environment (check containers, whose calls stay as they
    /// are, and tests).
    pub clean_cli: Option<Box<CleanCli>>,
    /// Stage M4i phase 2: the model API key and where the egress proxy sends it (loaded once
    /// at start). A worker starts only with it: None (check containers, tests of the plain
    /// arguments) refuses a worker's transport.
    pub egress: Option<Box<EgressSpec>>,
}

/// Stage M4i phase 2: what every worker's egress proxy is made from. The key never goes into
/// a container (its argv, environment or files); each worker gets its own dummy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressSpec {
    /// The model API ([`super::settings::upstream_ok`]).
    pub upstream: String,
    pub key: super::egress::Secret,
}

/// Stage M4h step 2: the worker images a container-mode runner takes work with (`image`, the
/// whole pinned reference). Empty until the owner releases the image stage M4h step 3 builds
/// (`client/worker-image/Dockerfile`: Claude Code pinned, a static Linux `cosmea`, socat; no
/// init, the runner passes `--init`) and fills it in (stage M4h3 design notes, "Release
/// steps", not in this repository); until then only `allow_unreleased_image = true` (tests
/// and development) takes work.
pub const RELEASED_WORKER_IMAGES: &[&str] = &[];

/// Whether a container-mode runner with `spec` takes work: a released image, or the
/// development switch.
pub fn takes_work(spec: &ContainerSpec) -> bool {
    spec.allow_unreleased_image || RELEASED_WORKER_IMAGES.contains(&spec.image.as_str())
}

/// Where a worker runs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Isolation {
    #[default]
    Host,
    /// Boxed: the spec is much larger than `Host`.
    Container(Box<ContainerSpec>),
}

impl Isolation {
    pub fn container(&self) -> Option<&ContainerSpec> {
        match self {
            Isolation::Host => None,
            Isolation::Container(c) => Some(c.as_ref()),
        }
    }
}

/// One container to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// `--name` (already [`container_name`]).
    pub name: String,
    /// `cosmea.task` label value (sanitized).
    pub task: String,
    /// The worktree (mounted read-write at [`WORK`]); None: nothing mounted (version check).
    pub worktree: Option<PathBuf>,
    /// Whether `<worktree>/.git` exists and is mounted again read-only on top.
    pub git_file: bool,
    /// Host files mounted read-only at `/cosmea/<name>`.
    pub files: Vec<(PathBuf, String)>,
    /// `-e NAME=value`, in order (the allowlist only; see [`container_env`]).
    pub env: Vec<(String, String)>,
    /// The product's argv inside the container (program first; in-container paths only).
    pub argv: Vec<String>,
    /// Stage M4h step 2: the worker's run volume (its gate's socket), mounted at [`RUN_DIR`].
    /// None: nothing there (the version check).
    pub run_volume: Option<String>,
    /// Stage M4i phase 2: start the in-container forwarder ([`egress_forwarder`]) before the
    /// product (`--entrypoint /bin/sh`, a fixed script; the product's argv follows unchanged).
    pub egress: bool,
    /// Stage M4i fix round: `--env-file` (the worker's dummy, [`egress_env_file_text`]): the
    /// secret variables go by a private file, never by argv.
    pub env_file: Option<PathBuf>,
    /// Stage M4h step 5: the worker's own build cache volume ([`cache_volume_name`]), mounted
    /// read-write at [`CACHE_DIR`] with `XDG_CACHE_HOME` pointing there. None: no cache (the
    /// version check).
    pub cache_volume: Option<String>,
}

/// `s` with every character outside `[A-Za-z0-9_.-]` replaced by `-`, at most `max` long.
pub fn sanitize(s: &str, max: usize) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(max)
        .collect();
    if out.is_empty() {
        "x".into()
    } else {
        out
    }
}

/// `cosmea-w-<runner>-<task>-<suffix>`: docker's name rule `[a-zA-Z0-9][a-zA-Z0-9_.-]+`,
/// at most 128 characters.
pub fn container_name(runner_id: &str, task: &str, suffix: &str) -> String {
    format!(
        "cosmea-w-{}-{}-{}",
        sanitize(runner_id, 16),
        sanitize(task, 80),
        sanitize(suffix, 16)
    )
}

/// A runner id for labels: FNV-1a of `key` (the runner's worker socket path: one runner per
/// path, held by the runner's lock), 16 hex digits.
pub fn runner_id(key: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// A host path that can be written into `--mount type=bind,source=<p>`: absolute, and none of
/// `,` `"` `=` or a control character (docker reads the value as CSV).
pub fn mount_source_ok(p: &Path) -> Result<String, String> {
    let s = p
        .to_str()
        .ok_or_else(|| format!("{} is not UTF-8: cannot mount it", p.display()))?;
    if !p.is_absolute()
        || s.chars()
            .any(|c| matches!(c, ',' | '"' | '=') || c.is_control())
    {
        return Err(format!(
            "{s:?} cannot be mounted into a container (it must be absolute without , \" = or control characters)"
        ));
    }
    Ok(s.to_string())
}

/// The container's whole environment: HOME and Claude's configuration directory on the
/// container's tmpfs, the fixed settings (`ENV_SET`), then `extra` (only [`RUN_ENV_ALLOW`]
/// names; anything else is an error). Nothing from the runner's environment.
pub fn container_env(
    fixed: &[(&str, &str)],
    extra: &[(String, String)],
) -> Result<Vec<(String, String)>, String> {
    let mut out = vec![
        ("HOME".to_string(), HOME.to_string()),
        ("CLAUDE_CONFIG_DIR".to_string(), CLAUDE_CONFIG.to_string()),
    ];
    out.extend(fixed.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    for (k, v) in extra {
        if !RUN_ENV_ALLOW.contains(&k.as_str()) {
            return Err(format!(
                "{k} is not passed into a worker container (allowed: {})",
                RUN_ENV_ALLOW.join(", ")
            ));
        }
        out.push((k.clone(), v.clone()));
    }
    for (k, v) in &out {
        if k.is_empty() || k.contains('=') || v.chars().any(|c| c.is_control()) {
            return Err(format!("{k:?}: not a variable that can be passed with -e"));
        }
    }
    Ok(out)
}

/// The `docker run` arguments (pure; snapshot-tested).
pub fn docker_args(spec: &ContainerSpec, l: &Launch) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    let mut push = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
    // `--pull never`: a missing image is a plain error, never a download.
    push(&[
        "run", "-i", "--rm", "--init", "--pull", "never", "--name", &l.name,
    ]);
    // The stream-json transcript is not kept by docker's log driver.
    push(&["--log-driver", "none"]);
    push(&[
        "--label",
        &format!("cosmea.runner={}", spec.runner_id),
        "--label",
        &format!("cosmea.task={}", l.task),
    ]);
    push(&["--network", "none", "--read-only"]);
    push(&[
        "--tmpfs",
        &format!("/tmp:rw,nosuid,nodev,size={}m", spec.tmp_mb),
        "--tmpfs",
        &format!(
            "{HOME}:rw,nosuid,nodev,size={}m,uid={},gid={},mode=0700",
            spec.home_mb, spec.uid, spec.gid
        ),
    ]);
    push(&["--user", &format!("{}:{}", spec.uid, spec.gid)]);
    push(&[
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--pids-limit",
        &spec.pids.to_string(),
        "--memory",
        &format!("{}m", spec.memory_mb),
        "--memory-swap",
        &format!("{}m", spec.memory_mb),
        "--cpus",
        &spec.cpus.to_string(),
    ]);
    if let Some(tree) = &l.worktree {
        let tree = tree.display().to_string();
        let tree = tree.trim_end_matches('/');
        push(&["--workdir", WORK]);
        push(&["--mount", &format!("type=bind,source={tree},target={WORK}")]);
        if l.git_file {
            push(&[
                "--mount",
                &format!("type=bind,source={tree}/.git,target={WORK}/.git,readonly"),
            ]);
        }
    }
    for (src, name) in &l.files {
        push(&[
            "--mount",
            &format!(
                "type=bind,source={},target={FILES}/{name},readonly",
                src.display()
            ),
        ]);
    }
    if let Some(v) = &l.run_volume {
        // Read-only in the worker: code in it can connect to the gate's socket but can not
        // unlink it and bind its own (a fake gate answering its hook). The gate mounts it rw.
        push(&[
            "--mount",
            &format!("type=volume,source={v},target={RUN_DIR},readonly"),
        ]);
    }
    if let Some(v) = &l.cache_volume {
        // Stage M4h step 5: this worker's own cache (read-write; nothing else mounts it).
        push(&[
            "--mount",
            &format!("type=volume,source={v},target={CACHE_DIR}"),
        ]);
    }
    for (k, v) in &l.env {
        push(&["-e", &format!("{k}={v}")]);
    }
    if l.cache_volume.is_some() {
        push(&["-e", &format!("XDG_CACHE_HOME={CACHE_DIR}")]);
    }
    if let Some(f) = &l.env_file {
        push(&["--env-file", &f.display().to_string()]);
    }
    if l.egress {
        push(&["--entrypoint", "/bin/sh", &spec.image]);
        push(&["-c", &egress_forwarder(), "sh"]);
    } else {
        push(&[&spec.image]);
    }
    a.extend(l.argv.iter().cloned());
    a
}

/// Stage M4i phase 2: the worker's model API socket in its run volume (the egress gate
/// listens there and forwards to the runner's per-worker egress listener).
pub const EGRESS_SOCKET: &str = "/run/cosmea/egress.sock";
/// The egress listener's socket name in the per-worker directory (`unix` transport).
pub const EGRESS_UP_SOCKET: &str = "egress.sock";
/// The in-container forwarder's port on the container's own loopback.
pub const EGRESS_PORT: u16 = 8787;
/// How long the forwarder waits for [`EGRESS_SOCKET`] (tries of 50 ms).
pub const EGRESS_WAIT_TRIES: u32 = 100;

/// Stage M4i phase 2: the fixed script the worker container starts with (`/bin/sh -c`, the
/// product's argv as `"$@"`): wait for [`EGRESS_SOCKET`], start socat on
/// `127.0.0.1:`[`EGRESS_PORT`] forwarding to it (no stdin; it never reads the product's), then
/// `exec` the product. Nothing in it comes from a task or the settings.
pub fn egress_forwarder() -> String {
    format!(
        "i=0; while [ ! -S {EGRESS_SOCKET} ]; do i=$((i+1)); if [ \"$i\" -gt {EGRESS_WAIT_TRIES} ]; then echo 'cosmea: the egress socket did not appear' >&2; exit 125; fi; sleep 0.05; done; \
socat TCP-LISTEN:{EGRESS_PORT},bind=127.0.0.1,fork,reuseaddr,max-children={GATE_MAX_CHILDREN} UNIX-CONNECT:{EGRESS_SOCKET} </dev/null >/dev/null 2>&1 & \
exec \"$@\""
    )
}

/// Stage M4i phase 2: the variable that sends the product's model calls through the
/// forwarder. The worker's dummy is not here: it goes by [`egress_env_file_text`] (fix round:
/// never in docker's argv, where any local user could read it with `ps`).
pub fn egress_env() -> Vec<(String, String)> {
    vec![(
        "ANTHROPIC_BASE_URL".to_string(),
        format!("http://127.0.0.1:{EGRESS_PORT}"),
    )]
}

/// Stage M4i fix round: the env file's name in the worker's private env directory (0700,
/// made by the runner, never mounted anywhere, removed at the teardown).
pub const EGRESS_ENV_FILE: &str = "egress.env";

/// The text of the worker's env file (docker's `--env-file`: `NAME=value` lines, taken
/// literally): the dummy the worker sends to its egress proxy (never the key).
pub fn egress_env_file_text(dummy: &str) -> String {
    format!("ANTHROPIC_AUTH_TOKEN={dummy}\n")
}

/// Stage M4h step 2: where the worker's socket lives inside the worker and gate containers
/// (the run volume's mount point; [`SOCKET`] is in it).
pub const RUN_DIR: &str = "/run/cosmea";
/// Stage M4h step 2 (`unix` transport): where the per-worker directory is mounted in the gate.
pub const UP_DIR: &str = "/up";
/// The socket's file name in the per-worker directory.
pub const UP_SOCKET: &str = "worker.sock";
/// The run volume's size (MiB): it holds one socket.
pub const RUN_VOLUME_MB: u64 = 1;
/// Connections the gate relays at once.
pub const GATE_MAX_CHILDREN: u32 = 16;
/// The gate's limits.
pub const GATE_MEMORY_MB: u64 = 64;
pub const GATE_PIDS: u64 = 64;
pub const GATE_CPUS: &str = "0.5";

/// Where the gate forwards to (the runner's per-worker listener).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Upstream {
    /// `127.0.0.1:<port>` on the host, reached as `host.docker.internal`.
    Tcp(u16),
    /// The per-worker directory holding [`UP_SOCKET`] (bind-mounted at [`UP_DIR`]).
    Unix(PathBuf),
}

/// One worker's gate container and run volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateLaunch {
    /// `--name` ([`gate_name`]).
    pub name: String,
    /// The run volume ([`volume_name`]).
    pub volume: String,
    /// `cosmea.task` label value (sanitized).
    pub task: String,
    pub upstream: Upstream,
    /// Stage M4i phase 2: the worker's egress gate (None: none, as in stage M4h step 2).
    pub egress: Option<EgressGate>,
    /// Stage M4h step 5: the worker's build cache volume ([`cache_volume_name`]): created
    /// with the run volume, removed after it. None: none.
    pub cache: Option<String>,
}

/// Stage M4i phase 2: a second gate on the same run volume, relaying [`EGRESS_SOCKET`] to the
/// runner's per-worker egress listener (`cosmea.role=egress-gate`; same flags as the gate).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressGate {
    /// `--name` ([`egress_gate_name`]).
    pub name: String,
    /// `Tcp`: the egress listener's port; `Unix`: the per-worker directory, which holds
    /// [`EGRESS_UP_SOCKET`] beside [`UP_SOCKET`].
    pub upstream: Upstream,
}

/// `cosmea-e-<runner>-<task>-<suffix>`: the egress gate of worker [`container_name`].
pub fn egress_gate_name(runner_id: &str, task: &str, suffix: &str) -> String {
    format!(
        "cosmea-e-{}",
        &container_name(runner_id, task, suffix)["cosmea-w-".len()..]
    )
}

/// `cosmea-g-<runner>-<task>-<suffix>`: the gate of worker [`container_name`] (same parts).
pub fn gate_name(runner_id: &str, task: &str, suffix: &str) -> String {
    format!(
        "cosmea-g-{}",
        &container_name(runner_id, task, suffix)["cosmea-w-".len()..]
    )
}

/// `cosmea-v-<runner>-<task>-<suffix>`: the run volume of worker [`container_name`].
pub fn volume_name(runner_id: &str, task: &str, suffix: &str) -> String {
    format!(
        "cosmea-v-{}",
        &container_name(runner_id, task, suffix)["cosmea-w-".len()..]
    )
}

/// `docker volume create` for the run volume (pure; tested): a small tmpfs owned by the
/// runner's ids, mode 0700, labelled for the reaper.
pub fn volume_create_args(spec: &ContainerSpec, g: &GateLaunch) -> Vec<String> {
    [
        "volume".to_string(),
        "create".into(),
        "--driver".into(),
        "local".into(),
        "--opt".into(),
        "type=tmpfs".into(),
        "--opt".into(),
        "device=tmpfs".into(),
        "--opt".into(),
        format!(
            "o=size={RUN_VOLUME_MB}m,uid={},gid={},mode=0700",
            spec.uid, spec.gid
        ),
        "--label".into(),
        format!("cosmea.runner={}", spec.runner_id),
        "--label".into(),
        format!("cosmea.task={}", g.task),
        g.volume.clone(),
    ]
    .to_vec()
}

/// `cosmea-c-<runner>-<id>`: a worker's build cache volume. `id` is fresh random hex made for
/// this one worker (never task text), so no two tasks, runs or accounts share a cache.
pub fn cache_volume_name(runner_id: &str, id: &str) -> String {
    format!("cosmea-c-{}-{}", sanitize(runner_id, 16), sanitize(id, 32))
}

/// Stage M4h step 5: `docker volume create` for the worker's cache volume (pure; tested): a
/// tmpfs of `cache_mb` (its pages count against the worker's `memory_mb`), owned by the
/// runner's ids, mode 0700, no device files or set-id programs, labelled for the reaper like
/// the run volume (plus `cosmea.role=cache`). None when `g` has no cache.
pub fn cache_volume_create_args(spec: &ContainerSpec, g: &GateLaunch) -> Option<Vec<String>> {
    let name = g.cache.as_ref()?;
    Some(vec![
        "volume".to_string(),
        "create".into(),
        "--driver".into(),
        "local".into(),
        "--opt".into(),
        "type=tmpfs".into(),
        "--opt".into(),
        "device=tmpfs".into(),
        "--opt".into(),
        format!(
            "o=size={}m,uid={},gid={},mode=0700,nosuid,nodev",
            spec.cache_mb, spec.uid, spec.gid
        ),
        "--label".into(),
        format!("cosmea.runner={}", spec.runner_id),
        "--label".into(),
        format!("cosmea.task={}", g.task),
        "--label".into(),
        "cosmea.role=cache".into(),
        name.clone(),
    ])
}

/// The gate's `docker run -d` arguments (pure; snapshot-tested). Fixed argv only: socat
/// listens on [`SOCKET`] in the run volume and forwards each connection to the runner's
/// per-worker listener. `add_host`: `--add-host host.docker.internal:host-gateway` (Linux,
/// `tcp` only; Docker Desktop names the host by itself).
pub fn gate_args(spec: &ContainerSpec, g: &GateLaunch, add_host: bool) -> Vec<String> {
    relay_args(
        spec,
        g,
        Relay {
            name: &g.name,
            role: "gate",
            listen: SOCKET,
            upstream: &g.upstream,
            up_socket: UP_SOCKET,
        },
        add_host,
    )
}

/// Stage M4i phase 2: the egress gate's `docker run -d` arguments (pure; snapshot-tested):
/// [`gate_args`] with its own name, role, socket ([`EGRESS_SOCKET`]) and upstream. None when
/// `g` has no egress gate.
pub fn egress_gate_args(
    spec: &ContainerSpec,
    g: &GateLaunch,
    add_host: bool,
) -> Option<Vec<String>> {
    let e = g.egress.as_ref()?;
    Some(relay_args(
        spec,
        g,
        Relay {
            name: &e.name,
            role: "egress-gate",
            listen: EGRESS_SOCKET,
            upstream: &e.upstream,
            up_socket: EGRESS_UP_SOCKET,
        },
        add_host,
    ))
}

/// One socat relay container on a worker's run volume.
struct Relay<'a> {
    name: &'a str,
    role: &'a str,
    listen: &'a str,
    upstream: &'a Upstream,
    up_socket: &'a str,
}

fn relay_args(spec: &ContainerSpec, g: &GateLaunch, r: Relay, add_host: bool) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    let mut push = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
    push(&[
        "run",
        "-d",
        "--pull",
        "never",
        "--name",
        r.name,
        "--log-driver",
        "none",
    ]);
    push(&[
        "--label",
        &format!("cosmea.runner={}", spec.runner_id),
        "--label",
        &format!("cosmea.task={}", g.task),
        "--label",
        &format!("cosmea.role={}", r.role),
    ]);
    match r.upstream {
        Upstream::Tcp(_) if add_host => {
            push(&["--add-host", "host.docker.internal:host-gateway"]);
        }
        Upstream::Tcp(_) => {}
        Upstream::Unix(_) => push(&["--network", "none"]),
    }
    push(&[
        "--read-only",
        "--user",
        &format!("{}:{}", spec.uid, spec.gid),
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--pids-limit",
        &GATE_PIDS.to_string(),
        "--memory",
        &format!("{GATE_MEMORY_MB}m"),
        "--memory-swap",
        &format!("{GATE_MEMORY_MB}m"),
        "--cpus",
        GATE_CPUS,
    ]);
    push(&[
        "--mount",
        &format!("type=volume,source={},target={RUN_DIR}", g.volume),
    ]);
    let connect = match r.upstream {
        Upstream::Tcp(port) => format!("TCP:host.docker.internal:{port},connect-timeout=5"),
        Upstream::Unix(dir) => {
            let dir = dir.display().to_string();
            push(&[
                "--mount",
                &format!(
                    "type=bind,source={},target={UP_DIR}",
                    dir.trim_end_matches('/')
                ),
            ]);
            format!("UNIX-CONNECT:{UP_DIR}/{}", r.up_socket)
        }
    };
    push(&["--entrypoint", "socat", &spec.gate_image]);
    push(&[
        &format!(
            "UNIX-LISTEN:{},fork,mode=600,unlink-early,max-children={GATE_MAX_CHILDREN}",
            r.listen
        ),
        &connect,
    ]);
    a
}

/// Stage M4l C-R2: the limits of one check container (`[checks]`).
pub const CHECK_RUN_SECS: std::ops::RangeInclusive<u64> = 10..=3600;
/// The most a check's `/work` folder may hold (MB).
pub const CHECK_WORK_MB: std::ops::RangeInclusive<u64> = 64..=1_048_576;
/// Most elements of a `[[remote]] check` command, and most bytes of one element.
pub const CHECK_ARGV_MAX: usize = 64;
pub const CHECK_ARG_MAX_BYTES: usize = 4096;

/// Stage M4l C-R2: `[checks]`, checked. `cpus`, `memory_mb` (memory and memory+swap: no
/// swap), `pids` and `tmpfs_mb` (each of the container's `/tmp` and home) use the
/// `[isolation]` ranges ([`CPUS`], [`MEMORY_MB`], [`PIDS`], [`TMPFS_MB`]); `run_secs` is the
/// longest one check may run ([`CHECK_RUN_SECS`]); `work_mb` the most its `/work` folder may
/// hold ([`CHECK_WORK_MB`]): the checkpoint must fit before it runs, and while it runs `/work`
/// is a tmpfs of exactly that size (a write past it fails inside the check). Its pages count
/// against `memory_mb`, like those of `/tmp` and the home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckLimits {
    pub cpus: u64,
    pub memory_mb: u64,
    pub pids: u64,
    pub tmpfs_mb: u64,
    pub run_secs: u64,
    pub work_mb: u64,
}

impl Default for CheckLimits {
    fn default() -> Self {
        CheckLimits {
            cpus: 2,
            memory_mb: 3072,
            pids: 256,
            tmpfs_mb: 512,
            run_secs: 900,
            work_mb: 2048,
        }
    }
}

/// Stage M4l C-R2: a `[[remote]]` entry's `check` and `check_image`, checked: the command
/// runs as `argv` (never through a shell) inside `image` (pinned by digest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckCommand {
    pub image: String,
    pub argv: Vec<String>,
}

/// A check command: 1 to [`CHECK_ARGV_MAX`] elements, each 1 to [`CHECK_ARG_MAX_BYTES`] bytes
/// without a control character (no NUL, no line break); the program does not begin with `-`.
pub fn check_argv_ok(argv: &[String]) -> Result<(), String> {
    if argv.is_empty() || argv.len() > CHECK_ARGV_MAX {
        return Err(format!(
            "check lists 1 to {CHECK_ARGV_MAX} words (the program, then its arguments)"
        ));
    }
    for (i, x) in argv.iter().enumerate() {
        if x.is_empty() || x.len() > CHECK_ARG_MAX_BYTES || x.chars().any(|c| c.is_control()) {
            return Err(format!(
                "check word {} must be 1 to {CHECK_ARG_MAX_BYTES} bytes without a control character (no NUL, no line break)",
                i + 1
            ));
        }
    }
    if argv[0].starts_with('-') {
        return Err("check: the first word is the program and cannot begin with -".into());
    }
    Ok(())
}

/// How one runner starts check containers: the docker CLI is `[isolation] docker` (read in
/// every mode, so checks need no `mode = "container"`), the limits are `[checks]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckSpec {
    /// The docker CLI.
    pub docker: PathBuf,
    /// Arguments put before docker's own (tests run a stand-in as `sh <script>`).
    pub docker_launcher_args: Vec<String>,
    /// This runner's label value (`cosmea.runner`): [`reap`] with the same id removes check
    /// containers too.
    pub runner_id: String,
    pub uid: u32,
    pub gid: u32,
    pub limits: CheckLimits,
}

impl CheckSpec {
    /// The spec from the settings and this computer's user ([`current_ids`]).
    pub fn new(
        isolation: &IsolationSettings,
        limits: CheckLimits,
        runner_id: String,
        (uid, gid): (u32, u32),
    ) -> CheckSpec {
        CheckSpec {
            docker: isolation.docker.clone(),
            docker_launcher_args: Vec::new(),
            runner_id,
            uid,
            gid,
            limits,
        }
    }
}

/// One check container to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckLaunch {
    /// `--name` (already [`check_container_name`]).
    pub name: String,
    /// `cosmea.task` label value (sanitized).
    pub task: String,
    pub command: CheckCommand,
}

impl CheckLaunch {
    /// The launch for `task`'s check: the command must pass [`pinned_image_ok`] and
    /// [`check_argv_ok`] again (the settings checked them already; this keeps a hand-built
    /// command from reaching `docker run` unchecked).
    pub fn new(
        runner_id: &str,
        task: &str,
        suffix: &str,
        command: CheckCommand,
    ) -> Result<CheckLaunch, String> {
        pinned_image_ok("check_image", &command.image)?;
        check_argv_ok(&command.argv)?;
        Ok(CheckLaunch {
            name: check_container_name(runner_id, task, suffix),
            task: sanitize(task, 80),
            command,
        })
    }
}

/// `cosmea-c-<runner>-<task>-<suffix>`: as [`container_name`], with `c` for check instead of
/// `w` for worker (both carry the runner's label, which is what [`reap`] selects by).
pub fn check_container_name(runner_id: &str, task: &str, suffix: &str) -> String {
    check_object_name('c', runner_id, task, suffix)
}

fn check_object_name(kind: char, runner_id: &str, task: &str, suffix: &str) -> String {
    format!(
        "cosmea-{kind}-{}-{}-{}",
        sanitize(runner_id, 16),
        sanitize(task, 80),
        sanitize(suffix, 16)
    )
}

/// The fixed first program of every check container (piece D fix round): the image's
/// `/bin/sh` unpacks the checkpoint's archive from stdin into [`WORK`] with the image's `tar`,
/// then replaces itself with the check's command, whose words come after it as separate
/// arguments (`"$@"`; never put into this string), with stdin from `/dev/null`: the archive is
/// all stdin ever carries. An unpack that fails (e.g. many small files whose archive fits
/// `work_mb` but whose tmpfs pages do not) exits 126, so it is posted as `error` `NOT_STARTED`,
/// not as a `failed` check that blames the checkpoint. A constant: nothing of the check, the
/// task or this computer is in it.
pub const CHECK_PRELUDE: &str = "tar -x -f - -C /work || exit 126; exec \"$@\" </dev/null";

/// Stage M4l C-R2: the `docker run` arguments of one check (pure; snapshot-tested). As
/// [`docker_args`] (`--rm --init --pull never`, no network, read-only root, no capability,
/// the runner's label so [`reap`] removes a leftover), no mount at all (piece D fix round):
/// [`WORK`] is a tmpfs of `[checks] work_mb` (exec, nosuid, nodev, the check's user, mode
/// 0700) that [`CHECK_PRELUDE`] fills from stdin (`-i` carries the archive only), and a fixed
/// environment (`HOME` on the tmpfs, `CI=1`; nothing from the runner's). The image needs
/// `/bin/sh` and `tar`. The checkpoint is hostile code: the container is the boundary. The
/// image, the prelude and then the command come last, each word its own argument (never a
/// shell string): docker reads nothing after the image as its own option.
pub fn check_args(spec: &CheckSpec, l: &CheckLaunch) -> Vec<String> {
    let lim = &spec.limits;
    let mut a: Vec<String> = Vec::new();
    let mut push = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
    push(&[
        "run", "-i", "--rm", "--init", "--pull", "never", "--name", &l.name,
    ]);
    push(&["--log-driver", "none"]);
    push(&[
        "--label",
        &format!("cosmea.runner={}", spec.runner_id),
        "--label",
        &format!("cosmea.task={}", l.task),
        "--label",
        "cosmea.kind=check",
    ]);
    push(&["--network", "none", "--read-only"]);
    // Docker adds `noexec` to /tmp and the home itself (seen in mountinfo); /work says `exec`:
    // build tools and test runners run what they build there.
    push(&[
        "--tmpfs",
        &format!(
            "{WORK}:rw,exec,nosuid,nodev,size={}m,uid={},gid={},mode=0700",
            lim.work_mb, spec.uid, spec.gid
        ),
        "--tmpfs",
        &format!("/tmp:rw,nosuid,nodev,size={}m", lim.tmpfs_mb),
        "--tmpfs",
        &format!(
            "{HOME}:rw,nosuid,nodev,size={}m,uid={},gid={},mode=0700",
            lim.tmpfs_mb, spec.uid, spec.gid
        ),
    ]);
    push(&["--user", &format!("{}:{}", spec.uid, spec.gid)]);
    push(&[
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--pids-limit",
        &lim.pids.to_string(),
        "--memory",
        &format!("{}m", lim.memory_mb),
        "--memory-swap",
        &format!("{}m", lim.memory_mb),
        "--cpus",
        &lim.cpus.to_string(),
    ]);
    push(&["--workdir", WORK, "--entrypoint", "/bin/sh"]);
    push(&["-e", &format!("HOME={HOME}"), "-e", "CI=1"]);
    push(&[&l.command.image, "-c", CHECK_PRELUDE, "sh"]);
    a.extend(l.command.argv.iter().cloned());
    a
}

/// A docker CLI command with only [`DOCKER_CLI_ENV`] from the runner's environment (and the
/// spec's [`CleanCli`] when it has one: [`spec_cli_env`]).
pub fn docker_command(spec: &ContainerSpec) -> std::process::Command {
    let mut c = std::process::Command::new(&spec.docker);
    c.args(&spec.docker_launcher_args)
        .env_clear()
        .envs(spec_cli_env(spec, std::env::vars()))
        .stdin(Stdio::null());
    c
}

/// The docker CLI's environment (pure; tested).
pub fn docker_cli_env(parent: impl IntoIterator<Item = (String, String)>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = parent
        .into_iter()
        .filter(|(k, _)| DOCKER_CLI_ENV.contains(&k.as_str()))
        .collect();
    out.sort();
    out
}

/// Stage M4h step 2: how the worker side's docker calls (the worker, its gate and run volume,
/// the version check, the reaper) run the CLI. `~/.docker/config.json` `proxies` makes the CLI
/// add proxy variables to every container it starts (the `-e` allowlist cannot stop that), so
/// these calls get a configuration of their own; the daemon they would have found through the
/// user's configuration (its current context) is resolved once at start and given directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanCli {
    /// `DOCKER_CONFIG`: a runner-owned 0700 directory holding only `config.json` = `{}`
    /// ([`clean_config_dir`]).
    pub config: PathBuf,
    /// `DOCKER_HOST`: the daemon, `unix://…` only ([`daemon_host`]).
    pub host: String,
}

/// The CLI environment of `spec`'s calls: [`docker_cli_env`], and with a [`CleanCli`] its
/// `DOCKER_CONFIG` and `DOCKER_HOST` instead of the runner's (and no `DOCKER_CONTEXT`, which
/// would name a context of the user's configuration). Pure; tested.
pub fn spec_cli_env(
    spec: &ContainerSpec,
    parent: impl IntoIterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    let mut out = docker_cli_env(parent);
    if let Some(c) = &spec.clean_cli {
        out.retain(|(k, _)| {
            !matches!(
                k.as_str(),
                "DOCKER_CONFIG" | "DOCKER_HOST" | "DOCKER_CONTEXT"
            )
        });
        out.push(("DOCKER_CONFIG".into(), c.config.display().to_string()));
        out.push(("DOCKER_HOST".into(), c.host.clone()));
        out.sort();
    }
    out
}

/// The clean configuration file's whole text.
pub const CLEAN_CONFIG: &str = "{}";

/// Stage M4h step 2: make `dir` the clean CLI configuration: removed if it exists (the CLI
/// may have written into it), made again 0700 with only `config.json` = [`CLEAN_CONFIG`]
/// (0600). Called at the runner's start; `dir` is the runner's own (beside its worker socket).
pub fn clean_config_dir(dir: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let fail = |e: std::io::Error| format!("docker configuration {}: {e}", dir.display());
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(dir).map_err(fail)?,
        Ok(_) => std::fs::remove_file(dir).map_err(fail)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(fail(e)),
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(fail)?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join("config.json"))
        .map_err(fail)?;
    std::io::Write::write_all(&mut f, CLEAN_CONFIG.as_bytes()).map_err(fail)?;
    Ok(dir.to_path_buf())
}

/// Stage M4h step 2: the daemon endpoint as the user's own configuration names it, accepted
/// only as a local unix socket (`unix:///…`): bind mounts resolve on the daemon's computer and
/// the runner id is a hash of a local path, so a remote daemon (`tcp://`, `ssh://`, `npipe://`)
/// is refused. Pure; tested.
pub fn daemon_host_ok(host: &str) -> Result<String, String> {
    let host = host.trim();
    match host.strip_prefix("unix://") {
        Some(path)
            if path.starts_with('/')
                && path.len() > 1
                && !path.chars().any(|c| c.is_control() || c.is_whitespace()) =>
        {
            Ok(host.to_string())
        }
        _ => Err(format!(
            "[isolation] mode = \"container\": the docker daemon is at {host:?}; only a local daemon (unix:///…) is supported, remote daemons are not (bind mounts would resolve on the other computer)"
        )),
    }
}

/// Stage M4h step 2: the daemon the user's docker configuration reaches: `DOCKER_HOST` from
/// the CLI environment when set, else `docker context inspect` of the current context
/// (bounded by `call_secs`); then [`daemon_host_ok`]. Blocking; at start only.
pub fn daemon_host(
    docker: &Path,
    launcher_args: &[String],
    parent: impl IntoIterator<Item = (String, String)>,
    call_secs: u64,
) -> Result<String, String> {
    let env = docker_cli_env(parent);
    if let Some((_, h)) = env
        .iter()
        .find(|(k, v)| k == "DOCKER_HOST" && !v.is_empty())
    {
        return daemon_host_ok(h);
    }
    let mut c = std::process::Command::new(docker);
    c.args(launcher_args)
        .args([
            "context",
            "inspect",
            "--format",
            "{{.Endpoints.docker.Host}}",
        ])
        .env_clear()
        .envs(env)
        .stdin(Stdio::null());
    let out = output_bounded(c, std::time::Duration::from_secs(call_secs)).map_err(|e| {
        format!(
            "{} context inspect (to find the docker daemon): {e}",
            docker.display()
        )
    })?;
    if !out.status.success() {
        return Err(format!(
            "{} context inspect failed (to find the docker daemon): {}",
            docker.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    daemon_host_ok(String::from_utf8_lossy(&out.stdout).trim())
}

/// Default longest docker CLI call (seconds).
pub const CALL_SECS: u64 = 20;

/// Run `c` with stdout and stderr captured, killing it after `limit`. None: it could not be
/// started, or it was killed at the limit. Blocking.
pub fn output_bounded(
    mut c: std::process::Command,
    limit: std::time::Duration,
) -> Result<std::process::Output, String> {
    use std::io::Read;
    let mut child = c
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    // Read both pipes on their own threads so a chatty child never blocks on a full pipe.
    let pipe = |r: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            if let Some(mut r) = r {
                let _ = r.by_ref().take(1024 * 1024).read_to_end(&mut b);
            }
            b
        })
    };
    let out_t = pipe(
        child
            .stdout
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
    );
    let err_t = pipe(
        child
            .stderr
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
    );
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("no answer within {} s", limit.as_secs()));
            }
        }
    };
    Ok(std::process::Output {
        status,
        stdout: out_t.join().unwrap_or_default(),
        stderr: err_t.join().unwrap_or_default(),
    })
}

fn limit_of(spec: &ContainerSpec) -> std::time::Duration {
    std::time::Duration::from_secs(spec.call_secs.max(1))
}

/// `docker version`: the CLI runs and its daemon answers (bounded). Blocking.
pub fn check_docker(spec: &ContainerSpec) -> Result<String, String> {
    let mut c = docker_command(spec);
    c.args(["version", "--format", "{{.Server.Version}}"]);
    let out = output_bounded(c, limit_of(spec)).map_err(|e| {
        format!(
            "isolation mode container: cannot run {} version: {e} (install a Docker-compatible runtime or set mode = \"host\")",
            spec.docker.display()
        )
    })?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || text.is_empty() {
        let err = crate::login::clean(String::from_utf8_lossy(&out.stderr).trim());
        return Err(format!(
            "isolation mode container: {} version did not answer (is the daemon running?): {}",
            spec.docker.display(),
            err.chars().take(300).collect::<String>()
        ));
    }
    Ok(crate::login::clean(&text).chars().take(64).collect())
}

/// Run `args` quietly within the limit; whether it succeeded. Blocking.
fn quiet(spec: &ContainerSpec, args: &[&str], limit: std::time::Duration) -> bool {
    let mut c = docker_command(spec);
    c.args(args);
    output_bounded(c, limit).is_ok_and(|o| o.status.success())
}

/// Whether container `name` exists (bounded `docker ps -a --filter name=^<name>$`). None: the
/// check itself failed or timed out. Blocking.
pub fn container_exists(spec: &ContainerSpec, name: &str) -> Option<bool> {
    let mut c = docker_command(spec);
    c.args(["ps", "-a", "-q", "--filter", &format!("name=^{name}$")]);
    let out = output_bounded(c, limit_of(spec)).ok()?;
    if !out.status.success() {
        return None;
    }
    Some(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

/// Remove container `name` and confirm it is gone: with `stop_first`, `docker stop -t 5`
/// (bounded), then `docker rm -f` (bounded), then [`container_exists`]. True only when the
/// check says it no longer exists. Killing the docker CLI does not stop a container.
/// Blocking.
pub fn ensure_removed(spec: &ContainerSpec, name: &str, stop_first: bool) -> bool {
    if stop_first {
        let t = STOP_SECS.to_string();
        quiet(
            spec,
            &["stop", "-t", &t, name],
            limit_of(spec) + std::time::Duration::from_secs(u64::from(STOP_SECS)),
        );
    }
    quiet(spec, &["rm", "-f", name], limit_of(spec));
    // A `--rm` container that just stopped may still be listed while the daemon's own removal
    // runs (`rm -f` then answers "removal already in progress"): look again for up to ~2 s
    // before reporting it not gone (seen on Linux CI). Still true only when the check says gone.
    for _ in 0..10 {
        match container_exists(spec, name) {
            Some(false) => return true,
            None => return false,
            Some(true) => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    container_exists(spec, name) == Some(false)
}

/// Stage M4h step 2: whether volume `name` exists (bounded `docker volume ls`, exact name
/// match). None: the check failed or timed out. Blocking.
pub fn volume_exists(spec: &ContainerSpec, name: &str) -> Option<bool> {
    let mut c = docker_command(spec);
    c.args(["volume", "ls", "-q", "--filter", &format!("name={name}")]);
    let out = output_bounded(c, limit_of(spec)).ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .any(|v| v == name),
    )
}

/// Whether container `name` is running (bounded `docker inspect`). Blocking.
fn container_running(spec: &ContainerSpec, name: &str) -> bool {
    let mut c = docker_command(spec);
    c.args(["inspect", "--format", "{{.State.Running}}", name]);
    output_bounded(c, limit_of(spec))
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
}

/// Stage M4h step 2: remove a worker's gate, then its run volume, each confirmed gone (call
/// only after the worker container is confirmed removed: it mounts the volume). Blocking.
pub fn remove_gate(spec: &ContainerSpec, gate: &str, volume: &str) -> bool {
    if !ensure_removed(spec, gate, false) {
        return false;
    }
    quiet(spec, &["volume", "rm", "-f", volume], limit_of(spec));
    volume_exists(spec, volume) == Some(false)
}

/// Stage M4h step 2: create the run volume, start the gate (`docker run -d`), and confirm it
/// is running, each bounded. Any failure removes what was made (best effort) and is an error:
/// the worker does not start (never a fall back to the host). Blocking.
pub fn start_gate(spec: &ContainerSpec, g: &GateLaunch) -> Result<(), String> {
    let fail = |what: &str, made_gate: bool| -> String {
        if made_gate {
            if let Some(e) = &g.egress {
                ensure_removed(spec, &e.name, false);
            }
            ensure_removed(spec, &g.name, false);
        }
        quiet(spec, &["volume", "rm", "-f", &g.volume], limit_of(spec));
        if let Some(cache) = &g.cache {
            quiet(spec, &["volume", "rm", "-f", cache], limit_of(spec));
        }
        format!("the worker's gate container: {what}")
    };
    let mut c = docker_command(spec);
    c.args(volume_create_args(spec, g));
    match output_bounded(c, limit_of(spec)) {
        Ok(o) if o.status.success() => {}
        _ => return Err(fail("the run volume was not created", false)),
    }
    // Stage M4h step 5: the worker's own cache volume, before the gate (and the worker).
    if let Some(args) = cache_volume_create_args(spec, g) {
        let mut c = docker_command(spec);
        c.args(args);
        match output_bounded(c, limit_of(spec)) {
            Ok(o) if o.status.success() => {}
            _ => return Err(fail("the cache volume was not created", false)),
        }
    }
    let mut c = docker_command(spec);
    c.args(gate_args(spec, g, cfg!(target_os = "linux")));
    match output_bounded(c, limit_of(spec)) {
        Ok(o) if o.status.success() => {}
        _ => return Err(fail("docker run did not start it", true)),
    }
    if !container_running(spec, &g.name) {
        return Err(fail("it is not running", true));
    }
    // Stage M4i phase 2: the egress gate, on the same volume, the same way.
    if let Some(args) = egress_gate_args(spec, g, cfg!(target_os = "linux")) {
        let mut c = docker_command(spec);
        c.args(args);
        match output_bounded(c, limit_of(spec)) {
            Ok(o) if o.status.success() => {}
            _ => return Err(fail("docker run did not start the egress gate", true)),
        }
        let name = g.egress.as_ref().map(|e| e.name.as_str()).unwrap_or("");
        if !container_running(spec, name) {
            return Err(fail("the egress gate is not running", true));
        }
    }
    Ok(())
}

/// Stage M4i phase 2: [`remove_gate`] after the egress gate (confirmed gone) when there is
/// one. Stage M4h step 5: then the cache volume (confirmed gone). Call only after the worker
/// container is confirmed removed (it mounts both volumes). Blocking.
pub fn remove_gates(spec: &ContainerSpec, g: &GateLaunch) -> bool {
    if let Some(e) = &g.egress {
        if !ensure_removed(spec, &e.name, false) {
            return false;
        }
    }
    if !remove_gate(spec, &g.name, &g.volume) {
        return false;
    }
    match &g.cache {
        Some(cache) => {
            quiet(spec, &["volume", "rm", "-f", cache], limit_of(spec));
            volume_exists(spec, cache) == Some(false)
        }
        None => true,
    }
}

/// Removal attempts in the background after a failed one, and the pause between them.
pub const RETRY_ATTEMPTS: u32 = 60;
pub const RETRY_PAUSE: std::time::Duration = std::time::Duration::from_secs(10);

/// Remove container `name` on a thread of its own (never the runner's runtime), first
/// stopping it when `stop_first`; `done` gets the result (`Some(true)`: confirmed gone). After
/// a failure it keeps trying in the background ([`RETRY_ATTEMPTS`]) and sends `Some(true)`
/// once it is gone; the reaper at the next start catches whatever is left. Stage M4h step 2:
/// `after` (the worker's gate, run volume and listener) runs only once the container is
/// confirmed gone, and the removal counts as confirmed only when it also succeeds.
pub fn remove_in_background(
    spec: ContainerSpec,
    name: String,
    stop_first: bool,
    done: std::sync::Arc<tokio::sync::watch::Sender<Option<bool>>>,
    after: Option<After>,
) {
    std::thread::spawn(move || {
        let then = || after.as_ref().is_none_or(|f| f());
        if ensure_removed(&spec, &name, stop_first) && then() {
            done.send_replace(Some(true));
            return;
        }
        // Only the first answer decides; a later success is still recorded.
        done.send_if_modified(|v| {
            if v.is_none() {
                *v = Some(false);
                true
            } else {
                false
            }
        });
        for _ in 0..RETRY_ATTEMPTS {
            std::thread::sleep(RETRY_PAUSE);
            if ensure_removed(&spec, &name, false) && then() {
                done.send_replace(Some(true));
                return;
            }
        }
    });
}

/// Stage M4h step 2: what [`remove_in_background`] runs once the container is gone (true:
/// done; it may run again after a false).
pub type After = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

/// Remove every container labelled with this runner's id (left by an earlier run of this
/// runner that died: workers and their gates), then (stage M4h step 2) its run volumes.
/// Blocking and bounded; the count removed.
pub fn reap(spec: &ContainerSpec) -> Result<usize, String> {
    // The volumes are tried even when container removal failed (a volume still in use by a
    // container left behind just fails again); the first error is returned after both.
    let containers = reap_where(spec, &[]);
    let volumes = reap_volumes(spec);
    Ok(containers? + volumes?)
}

/// This runner's run volumes (`docker volume ls -q --filter label=…`, then `docker volume rm`).
fn reap_volumes(spec: &ContainerSpec) -> Result<usize, String> {
    let mut c = docker_command(spec);
    c.args([
        "volume",
        "ls",
        "-q",
        "--filter",
        &format!("label=cosmea.runner={}", spec.runner_id),
    ]);
    let out = output_bounded(c, limit_of(spec))
        .map_err(|e| format!("{} volume ls: {e}", spec.docker.display()))?;
    if !out.status.success() {
        return Err(format!("{} volume ls failed", spec.docker.display()));
    }
    let names: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter(|v| {
            v.len() <= 255
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
                && !v.starts_with('-')
        })
        .map(String::from)
        .collect();
    if names.is_empty() {
        return Ok(0);
    }
    let mut rm = docker_command(spec);
    rm.args(["volume", "rm", "-f"]).args(&names);
    let out = output_bounded(rm, limit_of(spec))
        .map_err(|e| format!("{} volume rm: {e}", spec.docker.display()))?;
    if !out.status.success() {
        return Err(format!("{} volume rm failed", spec.docker.display()));
    }
    Ok(names.len())
}

/// Stage M4l C-R2: [`reap`] for this runner's check containers only (`cosmea.kind=check`): run
/// at the relay's start in every isolation mode, never touching a worker container. A check
/// has no volume or other docker object of its own (its `/work` is a tmpfs).
pub fn reap_checks(spec: &ContainerSpec) -> Result<usize, String> {
    reap_where(spec, &["--filter", "label=cosmea.kind=check"])
}

fn reap_where(spec: &ContainerSpec, more: &[&str]) -> Result<usize, String> {
    let mut c = docker_command(spec);
    c.args([
        "ps",
        "-a",
        "-q",
        "--filter",
        &format!("label=cosmea.runner={}", spec.runner_id),
    ]);
    c.args(more);
    let out = output_bounded(c, limit_of(spec))
        .map_err(|e| format!("{} ps: {e}", spec.docker.display()))?;
    if !out.status.success() {
        return Err(format!("{} ps failed", spec.docker.display()));
    }
    let ids: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter(|id| id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(String::from)
        .collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let mut rm = docker_command(spec);
    rm.arg("rm").arg("-f").args(&ids);
    let out = output_bounded(rm, limit_of(spec))
        .map_err(|e| format!("{} rm: {e}", spec.docker.display()))?;
    if !out.status.success() {
        return Err(format!("{} rm -f failed", spec.docker.display()));
    }
    Ok(ids.len())
}

/// This computer's user and group ids (`id -u`, `id -g`; no unsafe code here). Blocking.
pub fn current_ids() -> Result<(u32, u32), String> {
    let id = |flag: &str| -> Result<u32, String> {
        let out = std::process::Command::new("id")
            .arg(flag)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run id {flag}: {e}"))?;
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u32>()
            .map_err(|_| format!("id {flag} did not print a number"))
    };
    Ok((id("-u")?, id("-g")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn spec() -> ContainerSpec {
        ContainerSpec {
            docker: "docker".into(),
            docker_launcher_args: vec![],
            image: format!("ghcr.io/example/worker@sha256:{DIGEST}"),
            runner_id: "00aa11bb22cc33dd".into(),
            uid: 501,
            gid: 20,
            cpus: 2,
            memory_mb: 4096,
            pids: 512,
            tmp_mb: 1024,
            home_mb: 512,
            cache_mb: 1024,
            call_secs: CALL_SECS,
            allow_unreleased_image: false,
            transport: TransportKind::Tcp,
            gate_image: format!("example.test/gate@sha256:{}", "c".repeat(64)),
            clean_cli: None,
            egress: None,
        }
    }

    fn launch() -> Launch {
        Launch {
            name: container_name("00aa11bb22cc33dd", "core-7-2", "ab12"),
            task: sanitize("core-7-2", 80),
            worktree: Some("/home/u/.local/state/cosmea/work/core-7-ab/tree".into()),
            git_file: true,
            files: vec![
                (
                    "/home/u/.local/state/cosmea/work/core-7-ab/settings.json".into(),
                    "settings.json".into(),
                ),
                (
                    "/home/u/.local/state/cosmea/work/core-7-ab/hook.key".into(),
                    "hook.key".into(),
                ),
            ],
            env: container_env(
                &[("DISABLE_AUTOUPDATER", "1")],
                &[("COSMEA_WORKER_SOCKET".into(), SOCKET.into())],
            )
            .unwrap(),
            argv: vec![
                "claude".into(),
                "-p".into(),
                "--settings".into(),
                "/cosmea/settings.json".into(),
            ],
            run_volume: None,
            cache_volume: None,
            egress: false,
            env_file: None,
        }
    }

    #[test]
    fn the_docker_arguments_are_the_planned_ones() {
        let a = docker_args(&spec(), &launch());
        let image = spec().image;
        let want: Vec<&str> = vec![
            "run",
            "-i",
            "--rm",
            "--init",
            "--pull",
            "never",
            "--name",
            "cosmea-w-00aa11bb22cc33dd-core-7-2-ab12",
            "--log-driver",
            "none",
            "--label",
            "cosmea.runner=00aa11bb22cc33dd",
            "--label",
            "cosmea.task=core-7-2",
            "--network",
            "none",
            "--read-only",
            "--tmpfs",
            "/tmp:rw,nosuid,nodev,size=1024m",
            "--tmpfs",
            "/home/worker:rw,nosuid,nodev,size=512m,uid=501,gid=20,mode=0700",
            "--user",
            "501:20",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--pids-limit",
            "512",
            "--memory",
            "4096m",
            "--memory-swap",
            "4096m",
            "--cpus",
            "2",
            "--workdir",
            "/work",
            "--mount",
            "type=bind,source=/home/u/.local/state/cosmea/work/core-7-ab/tree,target=/work",
            "--mount",
            "type=bind,source=/home/u/.local/state/cosmea/work/core-7-ab/tree/.git,target=/work/.git,readonly",
            "--mount",
            "type=bind,source=/home/u/.local/state/cosmea/work/core-7-ab/settings.json,target=/cosmea/settings.json,readonly",
            "--mount",
            "type=bind,source=/home/u/.local/state/cosmea/work/core-7-ab/hook.key,target=/cosmea/hook.key,readonly",
            "-e",
            "HOME=/home/worker",
            "-e",
            "CLAUDE_CONFIG_DIR=/home/worker/.claude",
            "-e",
            "DISABLE_AUTOUPDATER=1",
            "-e",
            "COSMEA_WORKER_SOCKET=/run/cosmea/worker.sock",
            &image,
            "claude",
            "-p",
            "--settings",
            "/cosmea/settings.json",
        ];
        assert_eq!(a, want);
    }

    #[test]
    fn nothing_dangerous_and_no_host_path_after_the_image() {
        let a = docker_args(&spec(), &launch());
        for bad in [
            "--privileged",
            "docker.sock",
            "--network=host",
            "host",
            "--pid",
        ] {
            assert!(
                !a.iter().any(|x| x == bad || x.contains("docker.sock")),
                "{bad}"
            );
        }
        let at = a.iter().position(|x| x == &spec().image).unwrap();
        for x in &a[at + 1..] {
            assert!(!x.contains("/home/u"), "host path in the product argv: {x}");
        }
        // The mirror (`cache/*.git`) and the user's checkout are never mounted.
        assert!(!a.iter().any(|x| x.contains("cache/")));
        // Every -e has a value: docker never copies a variable from the runner's environment.
        for (i, x) in a.iter().enumerate() {
            if x == "-e" {
                assert!(a[i + 1].contains('='), "{}", a[i + 1]);
            }
        }
    }

    #[test]
    fn only_the_allowlist_reaches_the_container() {
        let e = container_env(&[("A", "1")], &[]).unwrap();
        assert_eq!(
            e.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["HOME", "CLAUDE_CONFIG_DIR", "A"]
        );
        let err = container_env(&[], &[("PATH".into(), "/usr/bin".into())]).unwrap_err();
        assert!(err.contains("PATH is not passed"), "{err}");
        assert!(container_env(&[], &[("ANTHROPIC_API_KEY".into(), "x".into())]).is_err());
        assert!(container_env(
            &[],
            &[("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "1".into())]
        )
        .is_ok());
    }

    #[test]
    fn odd_names_are_sanitized() {
        let n = container_name("r/1 x", "te am#7\n$(rm)", "z");
        assert_eq!(n, "cosmea-w-r-1-x-te-am-7---rm--z");
        assert!(n
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')));
        assert!(container_name(&"a".repeat(500), &"b".repeat(500), "c").len() <= 128);
        assert_eq!(sanitize("", 5), "x");
    }

    #[test]
    fn a_mount_source_must_be_plain() {
        assert!(mount_source_ok(Path::new("/w/tree")).is_ok());
        assert!(mount_source_ok(Path::new("w/tree")).is_err());
        assert!(mount_source_ok(Path::new("/w/a,readonly=false")).is_err());
        assert!(mount_source_ok(Path::new("/w/a\"b")).is_err());
        assert!(mount_source_ok(Path::new("/w/a\nb")).is_err());
    }

    #[test]
    fn an_image_must_be_pinned_by_digest() {
        assert!(image_ok(&format!("ghcr.io/x/y@sha256:{DIGEST}")).is_ok());
        assert!(image_ok(&format!("localhost:5000/y:1.2@sha256:{DIGEST}")).is_ok());
        let e = image_ok("ghcr.io/x/y:latest").unwrap_err();
        assert!(e.contains("not pinned by digest"), "{e}");
        assert!(image_ok("ghcr.io/x/y@sha256:abc").is_err());
        assert!(image_ok(&format!("-x@sha256:{DIGEST}")).is_err());
        assert!(image_ok(&format!("a b@sha256:{DIGEST}")).is_err());
        assert!(image_ok(&format!("x@sha256:{}", DIGEST.to_uppercase())).is_err());
    }

    #[test]
    fn the_docker_cli_gets_only_its_own_variables() {
        let env = docker_cli_env(
            [
                ("PATH", "/usr/bin"),
                ("DOCKER_HOST", "unix:///x"),
                ("ANTHROPIC_API_KEY", "placeholder"),
                ("CLAUDE_CONFIG_DIR", "/home/u/.claude"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string())),
        );
        assert_eq!(
            env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["DOCKER_HOST", "PATH"]
        );
    }

    /// Stage M4h step 2: with a clean CLI the worker side's calls get its `DOCKER_CONFIG` and
    /// `DOCKER_HOST`, never the runner's nor a `DOCKER_CONTEXT`; without one (checks) the
    /// environment is the plain allowlist.
    #[test]
    fn a_clean_cli_replaces_the_users_docker_configuration() {
        let parent = [
            ("PATH", "/usr/bin"),
            ("DOCKER_HOST", "tcp://elsewhere:2375"),
            ("DOCKER_CONTEXT", "remote"),
            ("DOCKER_CONFIG", "/home/u/.docker"),
            ("HTTPS_PROXY", "http://proxy:3128"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        let mut s = spec();
        assert_eq!(
            spec_cli_env(&s, parent.clone()),
            docker_cli_env(parent.clone())
        );
        s.clean_cli = Some(Box::new(CleanCli {
            config: "/state/r.dockercfg".into(),
            host: "unix:///var/run/docker.sock".into(),
        }));
        let env = spec_cli_env(&s, parent);
        assert_eq!(
            env,
            [
                ("DOCKER_CONFIG", "/state/r.dockercfg"),
                ("DOCKER_HOST", "unix:///var/run/docker.sock"),
                ("PATH", "/usr/bin"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
    }

    /// Stage M4h step 2: only a local unix socket is a daemon a runner uses.
    #[test]
    fn only_a_unix_daemon_is_accepted() {
        assert_eq!(
            daemon_host_ok("unix:///Users/u/.docker/run/docker.sock\n").unwrap(),
            "unix:///Users/u/.docker/run/docker.sock"
        );
        for bad in [
            "tcp://127.0.0.1:2375",
            "ssh://u@host",
            "npipe:////./pipe/docker_engine",
            "unix://",
            "unix://relative.sock",
            "unix:///a b",
            "",
            "/var/run/docker.sock",
        ] {
            let e = daemon_host_ok(bad).unwrap_err();
            assert!(e.contains("remote daemons are not"), "{bad}: {e}");
        }
        // `DOCKER_HOST` set: used as it is, no CLI call (the program does not exist).
        let env = |h: &str| [("DOCKER_HOST".to_string(), h.to_string())];
        let none = Path::new("/nonexistent/docker");
        assert_eq!(
            daemon_host(none, &[], env("unix:///run/d.sock"), 1).unwrap(),
            "unix:///run/d.sock"
        );
        assert!(daemon_host(none, &[], env("tcp://h:2376"), 1)
            .unwrap_err()
            .contains("remote daemons are not"));
    }

    /// Stage M4h step 2: unset `DOCKER_HOST`: the current context's endpoint, asked of the CLI
    /// with the user's own configuration (`DOCKER_CONTEXT` kept).
    #[cfg(unix)]
    #[test]
    fn the_daemon_comes_from_the_current_context() {
        let d = std::env::temp_dir().join(format!("iso-ctx-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        let script = d.join("docker.sh");
        let answer = |endpoint: &str| {
            std::fs::write(
                &script,
                format!(
                    "printf '%s|%s\\n' \"$*\" \"${{DOCKER_CONTEXT-}}\" > '{}/call'\necho '{endpoint}'\n",
                    d.display()
                ),
            )
            .unwrap();
        };
        let args = [script.display().to_string()];
        let parent = [("DOCKER_CONTEXT".to_string(), "desktop-linux".to_string())];
        answer("unix:///Users/u/.docker/run/docker.sock");
        assert_eq!(
            daemon_host(Path::new("/bin/sh"), &args, parent.clone(), 5).unwrap(),
            "unix:///Users/u/.docker/run/docker.sock"
        );
        assert_eq!(
            std::fs::read_to_string(d.join("call")).unwrap(),
            "context inspect --format {{.Endpoints.docker.Host}}|desktop-linux\n"
        );
        answer("tcp://10.0.0.5:2376");
        assert!(daemon_host(Path::new("/bin/sh"), &args, parent, 5)
            .unwrap_err()
            .contains("remote daemons are not"));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Stage M4h step 2: the clean configuration directory is 0700 with exactly `config.json`
    /// = `{}` (0600), made again from nothing at each start.
    #[cfg(unix)]
    #[test]
    fn the_clean_config_dir_holds_only_an_empty_config() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("iso-cfg-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&base).unwrap();
        let dir = base.join("r.dockercfg");
        std::fs::create_dir_all(dir.join("contexts/meta")).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"proxies":{"default":{"httpProxy":"http://p"}}}"#,
        )
        .unwrap();
        assert_eq!(clean_config_dir(&dir).unwrap(), dir);
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["config.json"]);
        assert_eq!(
            std::fs::read_to_string(dir.join("config.json")).unwrap(),
            "{}"
        );
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("config.json")), 0o600);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Stage M4h step 2: container mode takes work only with a released worker image (none
    /// yet: step 3) or the development switch.
    #[test]
    fn only_a_released_image_or_the_switch_takes_work() {
        assert!(RELEASED_WORKER_IMAGES.is_empty());
        let mut s = spec();
        assert!(!takes_work(&s));
        s.allow_unreleased_image = true;
        assert!(takes_work(&s));
    }

    #[test]
    fn the_runner_id_is_stable_hex() {
        assert_eq!(runner_id("/a"), runner_id("/a"));
        assert_ne!(runner_id("/a"), runner_id("/b"));
        assert_eq!(runner_id("/a").len(), 16);
    }

    fn check_spec() -> CheckSpec {
        CheckSpec::new(
            &IsolationSettings {
                docker: "/usr/local/bin/podman".into(),
                ..IsolationSettings::default()
            },
            CheckLimits::default(),
            "00aa11bb22cc33dd".into(),
            (501, 20),
        )
    }

    fn check_image() -> String {
        format!("registry.example/rust-ci@sha256:{DIGEST}")
    }

    fn check_launch(argv: &[&str]) -> CheckLaunch {
        CheckLaunch::new(
            "00aa11bb22cc33dd",
            "core-7-2",
            "ab12",
            CheckCommand {
                image: check_image(),
                argv: argv.iter().map(|s| s.to_string()).collect(),
            },
        )
        .unwrap()
    }

    /// Stage M4l C-R2: the docker CLI comes from `[isolation] docker` also in host mode.
    #[test]
    fn a_check_spec_takes_the_isolation_docker_in_any_mode() {
        let s = check_spec();
        assert_eq!(s.docker, PathBuf::from("/usr/local/bin/podman"));
        assert_eq!(s.limits, CheckLimits::default());
        assert!(s.docker_launcher_args.is_empty());
    }

    #[test]
    fn the_check_arguments_are_the_planned_ones() {
        let a = check_args(
            &check_spec(),
            &check_launch(&["cargo", "test", "--offline"]),
        );
        let image = check_image();
        let want: Vec<&str> = vec![
            "run",
            "-i",
            "--rm",
            "--init",
            "--pull",
            "never",
            "--name",
            "cosmea-c-00aa11bb22cc33dd-core-7-2-ab12",
            "--log-driver",
            "none",
            "--label",
            "cosmea.runner=00aa11bb22cc33dd",
            "--label",
            "cosmea.task=core-7-2",
            "--label",
            "cosmea.kind=check",
            "--network",
            "none",
            "--read-only",
            "--tmpfs",
            "/work:rw,exec,nosuid,nodev,size=2048m,uid=501,gid=20,mode=0700",
            "--tmpfs",
            "/tmp:rw,nosuid,nodev,size=512m",
            "--tmpfs",
            "/home/worker:rw,nosuid,nodev,size=512m,uid=501,gid=20,mode=0700",
            "--user",
            "501:20",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--pids-limit",
            "256",
            "--memory",
            "3072m",
            "--memory-swap",
            "3072m",
            "--cpus",
            "2",
            "--workdir",
            "/work",
            "--entrypoint",
            "/bin/sh",
            "-e",
            "HOME=/home/worker",
            "-e",
            "CI=1",
            &image,
            "-c",
            "tar -x -f - -C /work || exit 126; exec \"$@\" </dev/null",
            "sh",
            "cargo",
            "test",
            "--offline",
        ];
        assert_eq!(a, want);
    }

    /// Piece D fix round: the prelude is a constant that unpacks into /work only, then runs
    /// the check's words as given ("$@"), with stdin from /dev/null.
    #[test]
    fn the_check_prelude_is_fixed_and_takes_the_words_as_arguments() {
        assert!(CHECK_PRELUDE.contains(&format!("-C {WORK} ")));
        assert!(CHECK_PRELUDE.ends_with("exec \"$@\" </dev/null"));
        let (s, l) = (check_spec(), check_launch(&["make", "test"]));
        let a = check_args(&s, &l);
        // No host path anywhere, no mount and no docker object of the check's own.
        assert!(!a.iter().any(|x| x.contains("type=bind")
            || x.contains("type=volume")
            || x.contains("/home/u")
            || x.contains("cosmea-v-")
            || x.contains("cosmea-f-")));
    }

    #[test]
    fn a_check_container_has_nothing_it_should_not() {
        let a = check_args(&check_spec(), &check_launch(&["make", "test"]));
        let at = a.iter().position(|x| x == &check_image()).unwrap();
        let opts = &a[..at];
        for bad in [
            "--privileged",
            "--device",
            "--add-host",
            "-p",
            "--publish",
            "-P",
            "-t",
            "--interactive",
            "--tty",
            "-v",
            "--volume",
            "--volumes-from",
            "--mount",
            "--env-file",
            "--pid",
            "--ipc",
            "--uts",
            "--userns",
            "--cap-add",
            "--security-opt=seccomp=unconfined",
            "--network=host",
            "host",
        ] {
            assert!(!opts.iter().any(|x| x == bad), "{bad}");
        }
        // No mount at all: /work, /tmp and the home are tmpfs; no folder of this computer.
        // `-i` (the archive on stdin) and the fixed entrypoint only once each.
        assert!(!opts.iter().any(|x| x.starts_with("--mount")));
        assert_eq!(opts.iter().filter(|x| *x == "-i").count(), 1);
        let at_entry = opts.iter().position(|x| x == "--entrypoint").unwrap();
        assert_eq!(opts[at_entry + 1], "/bin/sh");
        assert_eq!(opts.iter().filter(|x| *x == "--entrypoint").count(), 1);
        let tmpfs: Vec<&String> = opts
            .iter()
            .enumerate()
            .filter(|(i, _)| *i > 0 && opts[i - 1] == "--tmpfs")
            .map(|(_, x)| x)
            .collect();
        assert_eq!(tmpfs.len(), 3);
        assert!(tmpfs[0].starts_with("/work:rw,exec,nosuid,nodev,size="));
        // Nothing else of the runner's: no socket, key, Claude configuration, cosmea program,
        // mirror, host folder; nothing read-only mounted on top.
        for x in opts {
            for no in [
                "docker.sock",
                ".sock",
                "hook.key",
                ".claude",
                "/cosmea",
                "/usr/local/bin",
                "readonly",
                "cache/",
            ] {
                assert!(!x.contains(no), "{no} in {x}");
            }
        }
        // The environment: fixed values only, each -e with its value; never pass-through.
        let env: Vec<&String> = opts
            .iter()
            .enumerate()
            .filter(|(i, _)| *i > 0 && opts[i - 1] == "-e")
            .map(|(_, x)| x)
            .collect();
        assert_eq!(env, ["HOME=/home/worker", "CI=1"]);
        assert_eq!(opts.iter().filter(|x| *x == "-e").count(), 2);
        assert!(!opts
            .iter()
            .any(|x| x.starts_with("--env") || x.starts_with("-e=")));
        for x in opts {
            for k in [
                "PATH",
                "ANTHROPIC",
                "DOCKER_",
                "SSH_AUTH_SOCK",
                "AWS_",
                "TOKEN",
            ] {
                assert!(!x.contains(k), "{k} in {x}");
            }
        }
        // `--rm` and `--init` as for a worker; no stdin.
        assert!(opts.iter().any(|x| x == "--rm"));
        assert!(opts.iter().any(|x| x == "--init"));
    }

    #[test]
    fn hostile_command_words_land_after_the_image() {
        let hostile = [
            "sh",
            "--privileged",
            "-v/:/host",
            "--mount=type=bind,source=/,target=/host",
            "-e",
            "ANTHROPIC_API_KEY",
            "--network=host",
            "; rm -rf / #",
            "$(id)",
        ];
        let a = check_args(&check_spec(), &check_launch(&hostile));
        let at = a.iter().position(|x| x == &check_image()).unwrap();
        // Every word, unjoined and in order, after the image and the fixed prelude
        // (`-c <prelude> sh`): arguments of the container's command ("$@"), which docker never
        // reads as its own options and the prelude never puts into its own string.
        assert_eq!(&a[at + 1..at + 4], ["-c", CHECK_PRELUDE, "sh"]);
        assert_eq!(&a[at + 4..], &hostile.map(String::from)[..]);
        // None of them reached the options (`-e` is there twice, for the fixed values only).
        for h in &hostile[1..] {
            let before = a[..at].iter().filter(|x| x == h).count();
            assert_eq!(before, if *h == "-e" { 2 } else { 0 }, "{h}");
        }
        assert!(!a[..at]
            .iter()
            .any(|x| x.contains("ANTHROPIC") || x.contains("/host")));
        // No word was joined into a shell string.
        assert!(!a.iter().any(|x| x.contains("sh --privileged")));
    }

    #[test]
    fn a_check_launch_refuses_what_it_cannot_run_safely() {
        let cmd = |image: &str, argv: &[&str]| CheckCommand {
            image: image.into(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
        };
        let launch = |c: CheckCommand| CheckLaunch::new("r", "t", "s", c);
        let ok = cmd(&check_image(), &["make"]);
        assert!(launch(ok.clone()).is_ok());
        // The image: pinned by digest, named check_image in the error.
        let e = launch(cmd("rust:1.80", &["make"])).unwrap_err();
        assert!(
            e.contains("check_image") && e.contains("not pinned by digest"),
            "{e}"
        );
        assert!(launch(cmd(&format!("-x@sha256:{DIGEST}"), &["make"])).is_err());
        // The command.
        for bad in [
            &[][..],
            &[""][..],
            &["make", ""][..],
            &["make", "a\0b"][..],
            &["make", "a\nb"][..],
            &["--privileged"][..],
            &["-v/:/host"][..],
        ] {
            assert!(launch(cmd(&check_image(), bad)).is_err(), "{bad:?}");
        }
        // The name: distinct from a worker's, docker's rule, at most 128 characters.
        let n = check_container_name(&"a".repeat(500), &"b".repeat(500), &"c".repeat(500));
        assert!(n.starts_with("cosmea-c-") && n.len() <= 128, "{n}");
        let l = CheckLaunch::new(
            &"a".repeat(500),
            &"b".repeat(500),
            &"c".repeat(500),
            ok.clone(),
        )
        .unwrap();
        assert_eq!(l.name, n);
        assert_ne!(
            check_container_name("r", "t", "s"),
            container_name("r", "t", "s")
        );
    }

    #[test]
    fn the_check_limits_reach_the_arguments() {
        let mut s = check_spec();
        s.limits = CheckLimits {
            cpus: 3,
            memory_mb: 1024,
            pids: 64,
            tmpfs_mb: 32,
            run_secs: 60,
            work_mb: 64,
        };
        let a = check_args(&s, &check_launch(&["make"]));
        let after = |k: &str| a[a.iter().position(|x| x == k).unwrap() + 1].clone();
        assert_eq!(after("--cpus"), "3");
        assert_eq!(after("--memory"), "1024m");
        assert_eq!(after("--memory-swap"), "1024m");
        assert_eq!(after("--pids-limit"), "64");
        assert_eq!(
            after("--tmpfs"),
            "/work:rw,exec,nosuid,nodev,size=64m,uid=501,gid=20,mode=0700"
        );
        assert!(a.iter().any(|x| x == "/tmp:rw,nosuid,nodev,size=32m"));
        assert!(a
            .iter()
            .any(|x| x.starts_with("/home/worker:rw,nosuid,nodev,size=32m,")));
    }

    fn gate(upstream: Upstream) -> GateLaunch {
        GateLaunch {
            name: gate_name("00aa11bb22cc33dd", "core-7-2", "ab12"),
            volume: volume_name("00aa11bb22cc33dd", "core-7-2", "ab12"),
            task: sanitize("core-7-2", 80),
            upstream,
            egress: None,
            cache: None,
        }
    }

    /// Stage M4h step 5: the cache volume's name is fresh randomness under the runner's id
    /// (no task text), its size is `cache_mb`, it is private to the worker's user, carries the
    /// reaper's labels and is only made when the gate has one.
    #[test]
    fn the_cache_volume_is_a_private_tmpfs_named_by_randomness_with_labels() {
        assert_eq!(
            cache_volume_name("00aa11bb22cc33dd", "0123456789abcdef"),
            "cosmea-c-00aa11bb22cc33dd-0123456789abcdef"
        );
        assert!(cache_volume_create_args(&spec(), &gate(Upstream::Tcp(4242))).is_none());
        let mut g = gate(Upstream::Tcp(4242));
        g.cache = Some(cache_volume_name("00aa11bb22cc33dd", "0123456789abcdef"));
        let mut s = spec();
        s.cache_mb = 256;
        let a = cache_volume_create_args(&s, &g).unwrap();
        assert_eq!(
            a.join(" "),
            "volume create --driver local --opt type=tmpfs --opt device=tmpfs \
             --opt o=size=256m,uid=501,gid=20,mode=0700,nosuid,nodev \
             --label cosmea.runner=00aa11bb22cc33dd --label cosmea.task=core-7-2 \
             --label cosmea.role=cache \
             cosmea-c-00aa11bb22cc33dd-0123456789abcdef"
        );
        assert!(!a.last().unwrap().contains("core-7-2"));
    }

    /// Stage M4h step 5: a worker with a cache volume gains exactly its read-write mount at
    /// `/cache` and `XDG_CACHE_HOME=/cache`; nothing else changes.
    #[test]
    fn the_worker_gains_only_the_cache_mount_and_its_variable() {
        let plain = docker_args(&spec(), &launch());
        let mut l = launch();
        l.cache_volume = Some(cache_volume_name("00aa11bb22cc33dd", "0123456789abcdef"));
        let a = docker_args(&spec(), &l);
        assert_eq!(a.len(), plain.len() + 4);
        assert!(a.windows(2).any(|w| w
            == [
                "--mount",
                "type=volume,source=cosmea-c-00aa11bb22cc33dd-0123456789abcdef,target=/cache"
            ]));
        assert!(a.windows(2).any(|w| w == ["-e", "XDG_CACHE_HOME=/cache"]));
        assert!(!plain.iter().any(|x| x.contains("/cache")));
        // The image and the product's argv stay last, unchanged.
        assert_eq!(a[a.len() - 4..], plain[plain.len() - 4..]);
    }

    #[test]
    fn the_gate_and_volume_share_the_workers_name_parts() {
        let w = container_name("00aa11bb22cc33dd", "core-7-2", "ab12");
        assert_eq!(w, "cosmea-w-00aa11bb22cc33dd-core-7-2-ab12");
        assert_eq!(
            gate_name("00aa11bb22cc33dd", "core-7-2", "ab12"),
            "cosmea-g-00aa11bb22cc33dd-core-7-2-ab12"
        );
        assert_eq!(
            volume_name("00aa11bb22cc33dd", "core-7-2", "ab12"),
            "cosmea-v-00aa11bb22cc33dd-core-7-2-ab12"
        );
    }

    #[test]
    fn the_volume_is_a_small_private_tmpfs_with_labels() {
        let a = volume_create_args(&spec(), &gate(Upstream::Tcp(4242)));
        assert_eq!(
            a.join(" "),
            "volume create --driver local --opt type=tmpfs --opt device=tmpfs \
             --opt o=size=1m,uid=501,gid=20,mode=0700 \
             --label cosmea.runner=00aa11bb22cc33dd --label cosmea.task=core-7-2 \
             cosmea-v-00aa11bb22cc33dd-core-7-2-ab12"
        );
    }

    #[test]
    fn the_tcp_gate_arguments_are_the_planned_ones() {
        let s = spec();
        let a = gate_args(&s, &gate(Upstream::Tcp(4242)), false);
        let want = format!(
            "run -d --pull never --name cosmea-g-00aa11bb22cc33dd-core-7-2-ab12 --log-driver none \
             --label cosmea.runner=00aa11bb22cc33dd --label cosmea.task=core-7-2 --label cosmea.role=gate \
             --read-only --user 501:20 --cap-drop ALL --security-opt no-new-privileges \
             --pids-limit 64 --memory 64m --memory-swap 64m --cpus 0.5 \
             --mount type=volume,source=cosmea-v-00aa11bb22cc33dd-core-7-2-ab12,target=/run/cosmea \
             --entrypoint socat {} \
             UNIX-LISTEN:/run/cosmea/worker.sock,fork,mode=600,unlink-early,max-children=16 \
             TCP:host.docker.internal:4242,connect-timeout=5",
            s.gate_image
        );
        assert_eq!(a.join(" "), want);
        // Linux: the host name is added in tcp mode only.
        let l = gate_args(&s, &gate(Upstream::Tcp(4242)), true);
        assert_eq!(l.len(), a.len() + 2);
        assert!(l
            .windows(2)
            .any(|w| w == ["--add-host", "host.docker.internal:host-gateway"]));
    }

    #[test]
    fn the_unix_gate_has_no_network_and_only_its_own_directory() {
        let s = spec();
        let dir = PathBuf::from("/home/u/.local/state/cosmea/g-ab12");
        for add_host in [false, true] {
            let a = gate_args(&s, &gate(Upstream::Unix(dir.clone())), add_host);
            assert!(a.windows(2).any(|w| w == ["--network", "none"]));
            assert!(!a.iter().any(|x| x == "--add-host"));
            assert!(a
                .iter()
                .any(|x| x == "type=bind,source=/home/u/.local/state/cosmea/g-ab12,target=/up"));
            assert_eq!(a.last().unwrap(), "UNIX-CONNECT:/up/worker.sock");
        }
    }

    #[test]
    fn a_gate_has_nothing_dangerous() {
        let s = spec();
        for up in [
            Upstream::Tcp(1),
            Upstream::Unix("/home/u/.local/state/cosmea/g-ab12".into()),
        ] {
            let unix = matches!(up, Upstream::Unix(_));
            let a = gate_args(&s, &gate(up), true);
            for bad in [
                "--privileged",
                "-v",
                "--volume",
                "--pid",
                "--ipc",
                "--cap-add",
                "--device",
                "-p",
                "--publish",
                "--env",
                "-e",
            ] {
                assert!(!a.iter().any(|x| x == bad), "{bad} in {a:?}");
            }
            assert!(!a.iter().any(|x| x.contains("docker.sock")));
            assert!(!a.iter().any(|x| x.contains(".workers.sock")));
            assert!(!a.iter().any(|x| x.contains("--network=host")));
            // The only host path: the per-worker directory, in unix mode.
            let binds: Vec<&String> = a.iter().filter(|x| x.contains("type=bind")).collect();
            assert_eq!(binds.len(), usize::from(unix), "{binds:?}");
            // After the image: the two fixed socat addresses only.
            let at = a.iter().position(|x| *x == s.gate_image).unwrap();
            assert_eq!(a.len() - at - 1, 2);
            assert_eq!(a[at - 2], "--entrypoint");
            assert_eq!(a[at - 1], "socat");
        }
    }

    #[test]
    fn the_worker_gains_only_the_run_volume_mount() {
        let s = spec();
        let before = docker_args(&s, &launch());
        let mut l = launch();
        l.run_volume = Some(volume_name("00aa11bb22cc33dd", "core-7-2", "ab12"));
        let after = docker_args(&s, &l);
        assert_eq!(after.len(), before.len() + 2);
        let at = after
            .iter()
            .position(|x| {
                x == "type=volume,source=cosmea-v-00aa11bb22cc33dd-core-7-2-ab12,target=/run/cosmea,readonly"
            })
            .unwrap();
        assert_eq!(after[at - 1], "--mount");
        let mut rest = after.clone();
        rest.drain(at - 1..=at);
        assert_eq!(rest, before);
    }

    const FAKE_KEY: &str = "sk-ant-test-key-not-real-0123456789";

    fn egress_gate(upstream: Upstream) -> GateLaunch {
        let mut g = gate(upstream.clone());
        g.egress = Some(EgressGate {
            name: egress_gate_name("00aa11bb22cc33dd", "core-7-2", "ab12"),
            upstream,
        });
        g
    }

    /// Stage M4i phase 2.
    #[test]
    fn the_egress_gate_arguments_are_the_gates_with_their_own_socket() {
        let s = spec();
        assert_eq!(
            egress_gate_args(&s, &gate(Upstream::Tcp(4242)), false),
            None
        );
        let mut g = egress_gate(Upstream::Tcp(4242));
        g.egress.as_mut().unwrap().upstream = Upstream::Tcp(5353);
        // The worker's gate is unchanged by an egress gate.
        assert_eq!(
            gate_args(&s, &g, false),
            gate_args(&s, &gate(Upstream::Tcp(4242)), false)
        );
        let a = egress_gate_args(&s, &g, false).unwrap();
        let want = format!(
            "run -d --pull never --name cosmea-e-00aa11bb22cc33dd-core-7-2-ab12 --log-driver none \
             --label cosmea.runner=00aa11bb22cc33dd --label cosmea.task=core-7-2 --label cosmea.role=egress-gate \
             --read-only --user 501:20 --cap-drop ALL --security-opt no-new-privileges \
             --pids-limit 64 --memory 64m --memory-swap 64m --cpus 0.5 \
             --mount type=volume,source=cosmea-v-00aa11bb22cc33dd-core-7-2-ab12,target=/run/cosmea \
             --entrypoint socat {} \
             UNIX-LISTEN:/run/cosmea/egress.sock,fork,mode=600,unlink-early,max-children=16 \
             TCP:host.docker.internal:5353,connect-timeout=5",
            s.gate_image
        );
        assert_eq!(a.join(" "), want);
        let l = egress_gate_args(&s, &g, true).unwrap();
        assert_eq!(l.len(), a.len() + 2);
        // unix: no network, the per-worker directory, its own socket there.
        let u = egress_gate_args(
            &s,
            &egress_gate(Upstream::Unix("/st/g-0a0b0c0d".into())),
            false,
        )
        .unwrap();
        let j = u.join(" ");
        assert!(j.contains("--network none"), "{j}");
        assert!(
            j.contains("--mount type=bind,source=/st/g-0a0b0c0d,target=/up"),
            "{j}"
        );
        assert!(j.ends_with(
            "UNIX-LISTEN:/run/cosmea/egress.sock,fork,mode=600,unlink-early,max-children=16 UNIX-CONNECT:/up/egress.sock"
        ), "{j}");
    }

    /// Stage M4i phase 2: the worker starts through the fixed forwarder script, with the
    /// dummy and the local base URL; the product's argv follows unchanged.
    #[test]
    fn the_worker_starts_the_forwarder_then_the_product() {
        let s = spec();
        let before = docker_args(&s, &launch());
        let mut l = launch();
        l.egress = true;
        let dummy = "cosmea-egress-".to_string() + &"d".repeat(64);
        l.env.extend(egress_env());
        l.env_file = Some(PathBuf::from("/state/e-0123abcd/egress.env"));
        let a = docker_args(&s, &l);
        assert_eq!(
            egress_env_file_text(&dummy),
            format!("ANTHROPIC_AUTH_TOKEN={dummy}\n")
        );
        let img = a.iter().position(|x| *x == s.image).unwrap();
        assert_eq!(a[img - 2..img], ["--entrypoint", "/bin/sh"]);
        assert_eq!(a[img + 1], "-c");
        assert_eq!(a[img + 2], egress_forwarder());
        assert_eq!(a[img + 3], "sh");
        assert_eq!(a[img + 4..], launch().argv[..]);
        let before_img = before.iter().position(|x| *x == s.image).unwrap();
        assert_eq!(before[before_img + 1..], launch().argv[..]);
        assert!(a
            .windows(2)
            .any(|w| w == ["-e", "ANTHROPIC_BASE_URL=http://127.0.0.1:8787"]));
        // Fix round: the dummy goes by the private env file, never in the argv.
        assert!(a
            .windows(2)
            .any(|w| w == ["--env-file", "/state/e-0123abcd/egress.env"]));
        assert!(
            a.iter()
                .all(|x| !x.contains(&dummy) && !x.contains("ANTHROPIC_AUTH_TOKEN")),
            "{a:?}"
        );
        // The script is fixed: the socket, the loopback port, then `exec "$@"`.
        let f = egress_forwarder();
        assert!(f.contains("[ ! -S /run/cosmea/egress.sock ]"), "{f}");
        assert!(f.contains(
            "socat TCP-LISTEN:8787,bind=127.0.0.1,fork,reuseaddr,max-children=16 UNIX-CONNECT:/run/cosmea/egress.sock </dev/null"
        ), "{f}");
        assert!(f.ends_with("& exec \"$@\""), "{f}");
        // Never a key variable, the real key, nor a network.
        for x in &a {
            assert!(!x.contains(FAKE_KEY));
            assert!(
                !x.starts_with("ANTHROPIC_API_KEY") && !x.starts_with("CLAUDE_CODE_OAUTH_TOKEN")
            );
        }
        assert!(a.windows(2).any(|w| w == ["--network", "none"]));
        // The key variables stay refused as extras.
        for k in [
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_AUTH_TOKEN",
        ] {
            assert!(
                container_env(&[], &[(k.into(), FAKE_KEY.into())]).is_err(),
                "{k}"
            );
        }
    }

    /// Stage M4i phase 2: the key held in the spec never reaches any argv (worker, gate,
    /// egress gate, volume), and its Debug form is redacted.
    #[test]
    fn the_key_never_reaches_a_docker_argument() {
        let mut s = spec();
        s.egress = Some(Box::new(EgressSpec {
            upstream: "https://api.anthropic.com".into(),
            key: super::super::egress::Secret::new(FAKE_KEY.into()).unwrap(),
        }));
        assert!(!format!("{s:?}").contains(FAKE_KEY));
        let mut l = launch();
        l.egress = true;
        l.env.extend(egress_env());
        let g = egress_gate(Upstream::Tcp(1));
        let mut all = docker_args(&s, &l);
        all.extend(gate_args(&s, &g, true));
        all.extend(egress_gate_args(&s, &g, true).unwrap());
        all.extend(volume_create_args(&s, &g));
        assert!(all.iter().all(|x| !x.contains(FAKE_KEY)));
    }
}
