//! The runner's settings file (`runner.toml` beside `credentials.toml`, or `--config`).
//!
//! ```toml
//! # Which board server (optional when this computer is signed in to one server only).
//! server = "https://board.example.com"
//! # Teams to watch, products this computer offers, task types it takes.
//! teams = ["example-team"]
//! products = ["claude"]
//! types = ["implement", "test"]
//! pool_min = 0
//! pool_max = 1
//! # Seconds between polls of /v1/changes while the change stream is down (5-10).
//! poll_interval_secs = 7
//! # Seconds between presence reports (10-60).
//! presence_interval_secs = 30
//!
//! # Workers: off unless `workers = true` (and pool_max >= 1). Up to pool_max
//! # run at once per product; worktrees go under `work_dir` (default:
//! # `~/.local/state/cosmea/work`; inside the home directory when pool_max > 1).
//! workers = true
//! pool_grow_secs = 30        # between two worker slot openings while tasks wait (1-3600)
//! pool_idle_secs = 600       # an idle slot above pool_min closes after this (10-86400)
//! limit_backoff_secs = 900   # a usage limit the product gave no end for (60-86400)
//! turn_timeout_secs = 1800
//! commit_author_name = "Example Runner"        # the runner's commits (default: the
//! commit_author_email = "runner@example.com"   # repository's configured user)
//! commit_timeout_secs = 300                     # the runner's commit step (10-3600)
//! commit_max_mb = 2048                          # most MiB of new and changed files
//! # Limits per task (optional; a task's own budget, when it has one, and the
//! # smaller limit wins), a worker silent this long is stopped, an optional deadline from the
//! # claim, and how long `runner stop` waits for running tasks to be released.
//! max_tokens_per_task = 2000000      # every kind of token together
//! max_cost_per_task = 5.0            # dollars, from the price table below
//! worker_idle_secs = 900             # no output from the worker for this long (30-86400)
//! task_deadline_secs = 7200          # optional (60-604800)
//! shutdown_timeout_secs = 30         # (1-600)
//! # A worker whose task no lease tick confirmed for this long is stopped and nothing
//! # more is written for it (60-89: below the server's 90 s rescue, at least two 30 s ticks);
//! # tampered worktrees are kept for inspection, at most this many and this many days.
//! self_stop_secs = 60
//! tampered_keep_max = 20             # (0-1000)
//! tampered_keep_days = 7             # (1-365)
//! # How long a worker's question waits for its answer (sent to the board as the
//! # question's timeout; the server's default and range). The worker stays started meanwhile.
//! answer_wait_secs = 3600            # (60-86400)
//! answer_wait_total_secs = 7200      # all questions of one attempt together (default: twice
//!                                    # answer_wait_secs; answer_wait_secs to 604800)
//! # How long a write-only job waits for one `run_checks` result (the
//! # requester's side runs the checks).
//! check_wait_secs = 2100             # (60-86400)
//! # How long the server lets another account's attempt run after its claim. Must match the
//! # server's `foreign_hold_max_secs` (the server does not send it).
//! foreign_hold_secs = 7200           # (600-604800)
//! # Time kept free before that limit to submit: no check wait runs into it, and a check is
//! # refused once less than 5 minutes are left before it. When set, must be at least 300 below
//! # foreign_hold_secs (otherwise every check would be refused; the runner does not start).
//! # Not set: 1200, or foreign_hold_secs - 300 when that is less (min(1200, hold - 300)), so
//! # it is left unset here: copied with a short foreign_hold_secs, it still starts.
//! # check_submit_margin_secs = 1200  # (60-86400)
//! # Approval requests the runner posts for one attempt (a refused low- or
//! # high-risk action; 0: never ask, every refusal stays final). The board allows 5.
//! approval_requests_max = 3          # (0-5)
//! # Where workers run. `host` (default) is the product as a child of the
//! # runner in Claude Code's own sandbox; `container` runs each worker with `docker run`
//! # (network none, read-only root, only the worktree mounted).
//! [isolation]
//! mode = "host"                       # host | container
//! # image = "registry.example/cosmea-worker@sha256:<64 hex digits>"  # container: by digest
//! docker = "docker"                   # the Docker-compatible CLI (name or absolute path)
//! cpus = 2                            # (1-256)
//! memory_mb = 4096                    # memory and memory+swap (256-1048576)
//! pids = 512                          # process count (32-65536)
//! tmp_mb = 1024                       # the container's /tmp (16-65536)
//! home_mb = 512                       # the container's home (16-65536)
//! cache_mb = 1024                     # each worker's own build cache at /cache (16-65536);
//! #                                     a tmpfs volume: its pages count against memory_mb
//! # transport = "tcp"                  # gate -> runner: tcp (macOS default) | unix (elsewhere)
//! # gate_image = "…@sha256:<64 hex>"   # the gate's image (socat), by digest; default: image
//! # Tests and development only: take tasks in container mode with an image that is not a
//! # released worker image. Default false: a container-mode runner takes no work until a
//! # worker image is released.
//! allow_unreleased_image = false
//! # The model credential of container workers, kept on this computer. Each
//! # container worker reaches the model API only through its own proxy on the runner, which
//! # adds the key; the container holds a per-run dummy token. `api_key` is the only kind
//! # container mode runs with; `subscription` (a claude.ai sign-in) and `cloud` are refused
//! # there (host mode ignores this table).
//! [egress]
//! # credential = "api_key"             # api_key | cloud | subscription
//! # api_key_file = "/home/me/.config/cosmea/api-key"  # 0600, this user's, not a link
//! # api_key_env = "COSMEA_MODEL_API_KEY"  # or: a variable of the runner's environment
//! upstream = "https://api.anthropic.com"  # https; http only to a loopback address (tests)
//! [claude]
//! command = "/usr/local/bin/claude"   # default: `claude` from PATH
//! model = "claude-example-1"          # default: the program's own
//! max_tokens_per_task = 1000000       # optional: this product's own limits per task
//! # Prices in dollars per million tokens, per model (the runner computes cost from these,
//! # never from the product). A model is priced by its own entry, or by the entry it
//! # extends with `-` and an 8-digit date (`claude-example-1-20260101` takes `claude-example-1`).
//! [prices."claude-example-1"]
//! input = 1.0
//! output = 5.0
//! cache_read = 0.1
//! cache_write = 1.25
//!
//! # A repository on this computer: what tasks call it (a name and/or a remote URL) and where
//! # it is. Paths are never sent to the server.
//! [[repositories]]
//! name = "example-repo"
//! remote = "https://git.example.com/example-org/example-repo.git"
//! path = "/home/you/src/example-repo"
//! # What a worker may do in it. No `commands`: no shell at all. Each command is a
//! # fixed prefix (one program and its words; no shell syntax, no interpreter, no git), run
//! # inside the sandbox; `network` is what those commands may reach (default: nothing);
//! # `deny_read` adds paths no worker may read (credential places are always denied).
//! commands = ["cargo test", "cargo build"]
//! network = ["index.crates.io", "static.crates.io"]
//! deny_read = ["~/private-notes"]
//! # The shell reads nothing in the home directory but the worktree and `read` (toolchains,
//! # caches; never a credential place or the home directory itself).
//! read = ["~/.cargo", "~/.rustup"]
//!
//! # Remotes a `git` task may name (the allowlist). A `git` task is taken only when
//! # its repository is exactly one of these URLs (https://, ssh:// or user@host:path; never
//! # with a credential). The runner keeps a mirror of it under its work folder (`cache/`),
//! # fetches and pushes with this computer's own git credentials (credential helper or ssh
//! # agent), and pushes only the task's `agent/…` branch. `push = false`: commit only, never
//! # push. `products`: only these products work on it (default: any). Loopback, link-local,
//! # metadata hosts and bare IP addresses need `allow_internal = true`. The same permission
//! # keys as a repository (commands, network, deny_read, read).
//! [[remote]]
//! url = "https://git.example.com/example-org/example-repo.git"
//! name = "example-repo"
//! push = true     # required: true = the runner pushes the agent's commits there by itself
//! commands = ["cargo test"]
//! # With `push_url` the entry serves `fork` tasks instead of `git` tasks: fetched from `url`,
//! # which is never pushed to; the `agent/…` branches go to `push_url`, your own fork. The same
//! # rules as `url` (`allow_internal` covers both); needs `push = true`, not with `bundle`. No
//! # repository may be in two entries, or be both `url` and `push_url`, in any spelling.
//! # push_url = "https://git.example.com/you/example-repo.git"
//! # Relay this account's write-only (`bundle`) tasks whose repository is this
//! # entry's `name`: export their base from the mirror and land each result as a new branch
//! # `agent/<team>-<n>-<hex>` in the mirror (local only: nothing is pushed, nothing runs).
//! # Off by default; needs a `name` and workers on. `land = "push"` is not built yet.
//! # bundle = false
//! # land = "local"
//! # Only these exact branches' files (one commit, no history) are sent; absent: only the
//! # remote's default branch, for tasks that name no base ref.
//! # bundle_refs = ["main"]
//! # The checks the executor's `run_checks` asks for run here, on this
//! # computer, in a throwaway container (no network, read-only root, the checkpoint's folder the
//! # only mount, limits from `[checks]`, the docker CLI from `[isolation] docker` in any mode).
//! # `check`: the command as a list of words (never a shell string; 1-64 words, each 1-4096
//! # bytes without a control character, the program not beginning with -). `check_image`: the
//! # image, pinned by digest. Both or neither; absent: no checks run for this remote.
//! # check = ["cargo", "test", "--offline"]
//! # check_image = "registry.example/rust-ci@sha256:<64 hex digits>"
//! # Outside scanners (gitleaks, OSV-Scanner, GuardDog, Semgrep or Opengrep with
//! # cosmea's own rules) read returned work on this computer before it lands; a finding, or a
//! # scanner that crashes or runs past its limit, holds the work for a person. Only programs
//! # you installed are run (none is downloaded); a missing one is listed as not run. Default:
//! # on, for whatever is installed (`[scanners]` below).
//! # scans = true
//! # Network git calls: at most this long (10-7200 s); a mirror at most this many MiB; a
//! # mirror no task used for this many days is removed (top-level keys).
//! # git_timeout_secs = 600
//! # mirror_max_mb = 4096
//! # mirror_keep_days = 30
//! # checkout_max_mb = 1024
//! # mirror_wait_secs = 600    # a task waiting longer for a mirror another uses is released
//! # checkpoint_every_mins = 10  # at most one pushed checkpoint per this many minutes (0-1440)
//! # checkpoint_max = 20         # most pushed checkpoints per attempt (0-200; 0: none)
//!
//! # The limits of one check container (see `check` above).
//! [checks]
//! cpus = 2          # (1-256)
//! memory_mb = 3072  # memory and memory+swap: no swap (256-1048576); must be above work_mb; unset: work_mb + 1024, at least 3072
//! pids = 256        # process count (32-65536)
//! tmpfs_mb = 512    # each of the container's /tmp and home (16-65536)
//! run_secs = 900    # one check at most this long, then it is stopped (10-3600)
//! work_mb = 2048    # its /work: a tmpfs this big (counts against memory_mb); a bigger checkpoint is not run (64-1048576; below memory_mb, so at most 1048575)
//!
//! # The outside scanners of `scans` above. Each key: a program name (looked up in
//! # PATH) or an absolute path; absent: the usual name in PATH (`semgrep`, then `opengrep`).
//! # They run with no credential in their environment, on a throwaway copy, with no network
//! # where the tool allows it. OSV-Scanner runs only offline, so only with `osv_db` (its
//! # local vulnerability database, an absolute folder you keep up to date yourself).
//! [scanners]
//! # gitleaks = "/usr/local/bin/gitleaks"
//! # osv_scanner = "osv-scanner"
//! # guarddog = "guarddog"
//! # semgrep = "opengrep"
//! # osv_db = "/var/cache/osv-scanner"
//! run_secs = 300    # one scanner at most this long, then it is stopped and the work held (10-3600)
//!
//! # Tasks whose workspace is `none` (no repository) are worked in an empty private
//! # directory under the work folder, with the file tools inside it only and no shell at all;
//! # the result is the submit text. On by default; `false`: never taken here (top-level key).
//! # none_workspace = true
//!
//! # Other accounts' tasks on this server. By default a runner takes only
//! # its own account's tasks (no `[accept]` table, or `scope = "own"`). `scope = "any"` with
//! # `classes` opts in: another account's `read` task is taken only with workspace `none`;
//! # another account's `code` task only in write-only mode (workspace `bundle`, its base
//! # stored); `secrets` never. The
//! # `none_workspace` switch above is for this account's own tasks only: another account's
//! # `none` task needs `read` here. The runner reads its model sign-in with
//! # `claude auth status`: an API key, cloud credentials or a company plan (Team,
//! # Enterprise) may take other accounts' tasks; any other plan (or one it cannot read)
//! # takes none, whatever `same_company` says.
//! #
//! # `same_company = true` narrows such a runner to tasks of accounts of the same company
//! # (the server decides that from verified email domains). This setting is not available
//! # with a personal subscription: on a consumer plan it has no effect (the status and the
//! # log say so).
//! [accept]
//! scope = "own"                   # own | any
//! classes = []                    # with scope = "any": "read" and/or "code"
//! same_company = false            # only accounts of the same company (not on a consumer plan)
//! # daily_max_tokens = 2000000    # optional: most tokens a day (UTC) for other accounts
//! # daily_max_cost_usd = 5.0      # optional: the same in dollars (the server enforces both)
//!
//! # The safe tool list of write-only jobs (other accounts' `code` tasks; needs
//! # scope = "any" and the class "code"). Their worker has no shell; its `check_files` tool
//! # runs one of these programs on files it wrote: by this absolute path (never looked up in
//! # PATH, never through a shell), with fixed options that ignore the repository's own config
//! # files, the file's content on stdin, an empty folder and environment, 30 s, 16 KiB of
//! # output. Absent: not offered. Never a path inside work_dir or a repository checkout. For
//! # rustfmt name the toolchain's own binary, not the rustup proxy in ~/.cargo/bin (it needs
//! # your HOME, which the tool does not get).
//! # [accept.tools]
//! # rustfmt = "/home/me/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/rustfmt"
//! # gofmt = "/usr/local/go/bin/gofmt"
//! # ruff = "/usr/local/bin/ruff"
//! # shellcheck = "/usr/bin/shellcheck"
//! ```
//!
//! The file may hold no secret, so mode 0600 is not required; a file (or its directory) that
//! other users can **write** is refused, since it decides what this computer runs.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;

pub const FILE: &str = "runner.toml";

/// The board server's task types (`server/src/board_meta.rs` `TASK_TYPES`).
pub const TASK_TYPES: [&str; 10] = [
    "requirements",
    "research",
    "design",
    "implement",
    "test",
    "review",
    "question",
    "approval",
    "ops",
    "other",
];

/// The server's limits (`server/src/runners.rs`).
pub const MAX_PRODUCTS: usize = 8;
pub const MAX_REPOSITORIES: usize = 64;
pub const MAX_TEAMS: usize = 32;
pub const POOL_MAX: u32 = 64;
pub const POLL_SECS: std::ops::RangeInclusive<u64> = 5..=10;
pub const PRESENCE_SECS: std::ops::RangeInclusive<u64> = 10..=60;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    server: Option<String>,
    teams: Vec<String>,
    products: Vec<String>,
    types: Vec<String>,
    #[serde(default)]
    pool_min: u32,
    #[serde(default = "one")]
    pool_max: u32,
    #[serde(default = "seven")]
    poll_interval_secs: u64,
    #[serde(default = "thirty")]
    presence_interval_secs: u64,
    #[serde(default)]
    repositories: Vec<RawRepo>,
    #[serde(default)]
    workers: bool,
    work_dir: Option<PathBuf>,
    #[serde(default = "half_hour")]
    turn_timeout_secs: u64,
    #[serde(default = "five_minutes")]
    commit_timeout_secs: u64,
    #[serde(default = "two_gib_in_mib")]
    commit_max_mb: u64,
    #[serde(default = "thirty")]
    pool_grow_secs: u64,
    #[serde(default = "ten_minutes")]
    pool_idle_secs: u64,
    #[serde(default = "fifteen_minutes")]
    limit_backoff_secs: u64,
    claude: Option<RawClaude>,
    isolation: Option<RawIsolation>,
    egress: Option<RawEgress>,
    commit_author_name: Option<String>,
    commit_author_email: Option<String>,
    max_tokens_per_task: Option<u64>,
    max_cost_per_task: Option<f64>,
    #[serde(default = "fifteen_minutes")]
    worker_idle_secs: u64,
    task_deadline_secs: Option<u64>,
    #[serde(default = "thirty")]
    shutdown_timeout_secs: u64,
    #[serde(default = "sixty")]
    self_stop_secs: u64,
    #[serde(default = "twenty")]
    tampered_keep_max: u64,
    #[serde(default = "one_hour")]
    answer_wait_secs: u64,
    answer_wait_total_secs: Option<u64>,
    #[serde(default = "check_wait_default")]
    check_wait_secs: u64,
    #[serde(default = "foreign_hold_default")]
    foreign_hold_secs: u64,
    /// Not set: [`check_submit_margin_for`] the hold.
    #[serde(default)]
    check_submit_margin_secs: Option<u64>,
    #[serde(default = "three")]
    approval_requests_max: u64,
    #[serde(default = "seven")]
    tampered_keep_days: u64,
    #[serde(default)]
    prices: std::collections::BTreeMap<String, RawPrice>,
    #[serde(default)]
    remote: Vec<RawRemote>,
    #[serde(default = "ten_minutes")]
    git_timeout_secs: u64,
    #[serde(default = "four_gib_in_mib")]
    mirror_max_mb: u64,
    #[serde(default = "thirty")]
    mirror_keep_days: u64,
    #[serde(default = "one_gib_in_mib")]
    checkout_max_mb: u64,
    #[serde(default = "ten_minutes")]
    mirror_wait_secs: u64,
    #[serde(default = "ten")]
    checkpoint_every_mins: u64,
    #[serde(default = "twenty")]
    checkpoint_max: u64,
    #[serde(default = "yes")]
    none_workspace: bool,
    accept: Option<RawAccept>,
    review: Option<RawReview>,
    checks: Option<RawChecks>,
    scanners: Option<RawScanners>,
}

/// The `[accept]` table as written.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAccept {
    scope: Option<String>,
    #[serde(default)]
    classes: Vec<String>,
    #[serde(default)]
    same_company: bool,
    daily_max_tokens: Option<i64>,
    daily_max_cost_usd: Option<f64>,
    tools: Option<RawTools>,
}

/// The `[accept.tools]` table as written.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTools {
    rustfmt: Option<PathBuf>,
    gofmt: Option<PathBuf>,
    ruff: Option<PathBuf>,
    shellcheck: Option<PathBuf>,
}

/// The server's limits for the foreign caps (`server/src/budget.rs`).
pub const ACCEPT_MAX_DAILY_TOKENS: i64 = 1_000_000_000_000_000;
pub const ACCEPT_MAX_USD: f64 = 1_000_000.0;

/// Whose tasks this runner takes besides its own account's (`[accept]`,
/// checked). The default takes nothing from other accounts. What is really declared and
/// taken also depends on the plan kind and the platform ([`super::matching::foreign_policy`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Accept {
    /// `scope = "any"`.
    pub any: bool,
    /// `classes` contains `read` / `code`.
    pub read: bool,
    pub code: bool,
    pub same_company: bool,
    /// Caps for other accounts' work, sent in presence (the server enforces them).
    pub daily_max_tokens: Option<i64>,
    /// The dollar cap as whole micro-dollars (the server's rule: never rounded).
    pub daily_max_cost_micros: Option<i64>,
    /// `[isolation] mode = "container"` (write-only jobs do not
    /// run in a container, so the class `code` is not taken or declared then).
    pub container: bool,
    /// `[accept.tools]`, the programs a write-only job's `check_files` runs
    /// (absolute paths, outside `work_dir` and every repository checkout).
    pub tools: super::safe_tools::SafeTools,
}

/// The `[accept]` table, checked: clear errors for every value that would mean something
/// else than written.
fn accept_of(raw: Option<&RawAccept>) -> Result<Accept, String> {
    let Some(r) = raw else {
        return Ok(Accept::default());
    };
    let any = match r.scope.as_deref() {
        None | Some("own") => false,
        Some("any") => true,
        Some(s) => return Err(format!("accept.scope {s:?}: own or any")),
    };
    let (mut read, mut code) = (false, false);
    for c in &r.classes {
        match c.as_str() {
            "read" if !read => read = true,
            "code" if !code => code = true,
            "read" | "code" => return Err(format!("accept.classes: {c} is listed twice")),
            "secrets" => {
                return Err(
                    "accept.classes: secrets is never accepted for another account's tasks".into(),
                )
            }
            _ => return Err(format!("accept.classes {c:?}: read or code")),
        }
    }
    let own_only = |k: &str| {
        format!("accept.{k} is set while accept.scope = \"own\" (it applies to other accounts' tasks only): set scope = \"any\" or remove it")
    };
    if !any {
        if read || code {
            return Err(own_only("classes"));
        }
        if r.same_company {
            return Err(own_only("same_company"));
        }
        if r.daily_max_tokens.is_some() {
            return Err(own_only("daily_max_tokens"));
        }
        if r.daily_max_cost_usd.is_some() {
            return Err(own_only("daily_max_cost_usd"));
        }
        if r.tools.is_some() {
            return Err(own_only("tools"));
        }
    } else if !(read || code) {
        return Err(
            "accept.scope = \"any\" needs accept.classes (\"read\" and/or \"code\"): with none it takes nothing".into(),
        );
    }
    if let Some(t) = r.daily_max_tokens {
        if !(1..=ACCEPT_MAX_DAILY_TOKENS).contains(&t) {
            return Err(format!(
                "accept.daily_max_tokens: 1 to {ACCEPT_MAX_DAILY_TOKENS}"
            ));
        }
    }
    let daily_max_cost_micros = match r.daily_max_cost_usd {
        None => None,
        Some(usd) => {
            if !(usd.is_finite() && usd > 0.0 && usd <= ACCEPT_MAX_USD) {
                return Err(format!(
                    "accept.daily_max_cost_usd: dollars above 0, at most {ACCEPT_MAX_USD}"
                ));
            }
            let micros = (usd * 1e6).round() as i64;
            if micros as f64 / 1e6 != usd {
                return Err("accept.daily_max_cost_usd: whole micro-dollars only".into());
            }
            Some(micros)
        }
    };
    // Only write-only jobs (other accounts' `code` tasks) offer the tools.
    // Where they are is checked against `work_dir` and the checkouts in `Settings::parse`.
    let mut tools = super::safe_tools::SafeTools::default();
    if let Some(t) = &r.tools {
        if !code {
            return Err("accept.tools is set without the class \"code\" (only write-only jobs, other accounts' code tasks, run them): add \"code\" to accept.classes or remove it".into());
        }
        tools = super::safe_tools::SafeTools {
            rustfmt: t.rustfmt.clone(),
            gofmt: t.gofmt.clone(),
            ruff: t.ruff.clone(),
            shellcheck: t.shellcheck.clone(),
        };
        for (k, p) in tools.configured() {
            super::safe_tools::tool_path_ok(&format!("accept.tools.{k}"), p, &[])?;
        }
    }
    Ok(Accept {
        any,
        read,
        code,
        same_company: r.same_company,
        daily_max_tokens: r.daily_max_tokens,
        daily_max_cost_micros,
        container: false,
        tools,
    })
}

fn yes() -> bool {
    true
}

fn one_gib_in_mib() -> u64 {
    1024
}

/// A `[[remote]]` entry as written.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRemote {
    url: String,
    /// Where the work of `fork` tasks is pushed; with it the entry serves no `git` task.
    push_url: Option<String>,
    name: Option<String>,
    /// No default: every entry says whether the runner's commits leave this computer.
    push: Option<bool>,
    #[serde(default)]
    products: Vec<String>,
    #[serde(default)]
    allow_internal: bool,
    #[serde(default)]
    commands: Vec<String>,
    #[serde(default)]
    network: Vec<String>,
    #[serde(default)]
    deny_read: Vec<String>,
    #[serde(default)]
    read: Vec<String>,
    /// This runner relays its own account's `bundle` tasks naming this
    /// remote (exports their base, lands their results locally). Off by default.
    #[serde(default)]
    bundle: bool,
    /// Where a relayed result lands: `local` (a branch in the mirror; the
    /// default with `bundle = true`). `push` is not built yet and refused.
    land: Option<String>,
    /// The exact branch names a bundle task's base may come from
    /// (absent: only the remote's default branch, for tasks naming no base ref).
    bundle_refs: Option<Vec<String>>,
    /// The command this account's checks run (argv, never a shell) and the
    /// image (pinned by digest) its throwaway container starts from. Both or neither.
    check: Option<Vec<String>>,
    check_image: Option<String>,
    /// The outside scanners run on this remote's returned work before it lands
    /// (default true: every scanner installed here).
    #[serde(default = "yes")]
    scans: bool,
}

/// The `[scanners]` table as written.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawScanners {
    gitleaks: Option<PathBuf>,
    osv_scanner: Option<PathBuf>,
    guarddog: Option<PathBuf>,
    semgrep: Option<PathBuf>,
    osv_db: Option<PathBuf>,
    run_secs: Option<u64>,
}

/// One scanner's time limit, in seconds (`[scanners] run_secs`).
pub const SCAN_RUN_SECS: std::ops::RangeInclusive<u64> = 10..=3600;

/// `[scanners]`, checked: where the outside scanners are (None: looked up in PATH
/// by their usual names) and how long each may run. Used with a `[[remote]]` whose `scans`
/// is on ([`super::scanners`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannerSettings {
    pub gitleaks: Option<PathBuf>,
    pub osv_scanner: Option<PathBuf>,
    pub guarddog: Option<PathBuf>,
    /// Semgrep or Opengrep (absent: `semgrep`, then `opengrep`, in PATH).
    pub semgrep: Option<PathBuf>,
    /// OSV-Scanner's local vulnerability database (an absolute folder). Absent: OSV-Scanner
    /// is not run (it would need the network).
    pub osv_db: Option<PathBuf>,
    /// One scanner at most this long. Default 300 s.
    pub run_secs: u64,
}

impl Default for ScannerSettings {
    fn default() -> ScannerSettings {
        ScannerSettings {
            gitleaks: None,
            osv_scanner: None,
            guarddog: None,
            semgrep: None,
            osv_db: None,
            run_secs: 300,
        }
    }
}

/// A program setting: a plain name (looked up in PATH) or an absolute path.
fn program_ok(key: &str, p: &Path) -> Result<(), String> {
    let s = p.to_string_lossy();
    let plain = !s.contains('/') && !s.is_empty() && !s.starts_with('-');
    if p.is_absolute() || plain {
        return Ok(());
    }
    Err(format!(
        "{key} {}: a program name (looked up in PATH) or an absolute path",
        crate::login::clean(&s)
    ))
}

/// The `[scanners]` table, checked.
fn scanners_of(raw: Option<&RawScanners>) -> Result<ScannerSettings, String> {
    let mut out = ScannerSettings::default();
    let Some(r) = raw else { return Ok(out) };
    for (key, v, slot) in [
        ("scanners.gitleaks", &r.gitleaks, &mut out.gitleaks),
        ("scanners.osv_scanner", &r.osv_scanner, &mut out.osv_scanner),
        ("scanners.guarddog", &r.guarddog, &mut out.guarddog),
        ("scanners.semgrep", &r.semgrep, &mut out.semgrep),
    ] {
        if let Some(p) = v {
            program_ok(key, p)?;
            *slot = Some(p.clone());
        }
    }
    if let Some(d) = &r.osv_db {
        if !d.is_absolute() {
            return Err(format!(
                "scanners.osv_db {}: an absolute folder",
                crate::login::clean(&d.to_string_lossy())
            ));
        }
        out.osv_db = Some(d.clone());
    }
    if let Some(s) = r.run_secs {
        if !SCAN_RUN_SECS.contains(&s) {
            return Err(format!(
                "scanners.run_secs must be {} to {}",
                SCAN_RUN_SECS.start(),
                SCAN_RUN_SECS.end()
            ));
        }
        out.run_secs = s;
    }
    Ok(out)
}

/// The `[checks]` table as written.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawChecks {
    cpus: Option<u64>,
    memory_mb: Option<u64>,
    pids: Option<u64>,
    tmpfs_mb: Option<u64>,
    run_secs: Option<u64>,
    work_mb: Option<u64>,
}

/// The `[checks]` table, checked: every limit in its range (the `[isolation]` ranges,
/// [`super::isolation::CHECK_RUN_SECS`] and [`super::isolation::CHECK_WORK_MB`]).
fn checks_of(raw: Option<&RawChecks>) -> Result<super::isolation::CheckLimits, String> {
    use super::isolation as i;
    let mut out = i::CheckLimits::default();
    let Some(r) = raw else {
        return Ok(out);
    };
    for (k, v, range, slot) in [
        ("checks.cpus", r.cpus, i::CPUS, &mut out.cpus),
        (
            "checks.memory_mb",
            r.memory_mb,
            i::MEMORY_MB,
            &mut out.memory_mb,
        ),
        ("checks.pids", r.pids, i::PIDS, &mut out.pids),
        (
            "checks.tmpfs_mb",
            r.tmpfs_mb,
            i::TMPFS_MB,
            &mut out.tmpfs_mb,
        ),
        (
            "checks.run_secs",
            r.run_secs,
            i::CHECK_RUN_SECS,
            &mut out.run_secs,
        ),
        (
            "checks.work_mb",
            r.work_mb,
            i::CHECK_WORK_MB,
            &mut out.work_mb,
        ),
    ] {
        if let Some(v) = v {
            if !range.contains(&v) {
                return Err(format!("{k}: {} to {}", range.start(), range.end()));
            }
            *slot = v;
        }
    }
    if r.memory_mb.is_none() {
        out.memory_mb = check_memory_for(out.work_mb);
    }
    check_memory_room(out.memory_mb, out.work_mb)?;
    Ok(out)
}

/// Room the check keeps for itself beside a full `/work` when `memory_mb` is not set.
pub const CHECK_MEMORY_ROOM_MB: u64 = 1024;

/// `[checks] memory_mb` when it is not set: `work_mb` + [`CHECK_MEMORY_ROOM_MB`], at
/// least the default (3072), at most the range's top. `/work`'s tmpfs pages count against
/// `memory_mb`, so a default equal to `work_mb` left a check that fills `/work` no memory.
pub fn check_memory_for(work_mb: u64) -> u64 {
    let d = super::isolation::CheckLimits::default().memory_mb;
    (work_mb + CHECK_MEMORY_ROOM_MB)
        .max(d)
        .min(*super::isolation::MEMORY_MB.end())
}

/// `memory_mb` must be above `work_mb` (set or derived): otherwise a check that fills
/// `/work` is killed for memory (exit 137), so the settings are refused at start instead.
pub fn check_memory_room(memory_mb: u64, work_mb: u64) -> Result<(), String> {
    if memory_mb <= work_mb {
        return Err(format!(
            "checks.memory_mb ({memory_mb}) must be above checks.work_mb ({work_mb}): /work's files count against the check's memory, so a check that fills /work would have none left; set memory_mb higher or leave it unset (it becomes work_mb + {CHECK_MEMORY_ROOM_MB}, at most {}), and keep work_mb below that top", super::isolation::MEMORY_MB.end()
        ));
    }
    Ok(())
}

fn four_gib_in_mib() -> u64 {
    4096
}

/// Most `[[remote]]` entries.
pub const MAX_REMOTES: usize = 32;

/// A model's price: dollars per million tokens of each kind.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPrice {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}

/// The limits per task (seconds).
pub const WORKER_IDLE_SECS: std::ops::RangeInclusive<u64> = 30..=86_400;
pub const TASK_DEADLINE_SECS: std::ops::RangeInclusive<u64> = 60..=7 * 86_400;
pub const SHUTDOWN_SECS: std::ops::RangeInclusive<u64> = 1..=600;
/// A question's wait for its answer (the server's `timeoutSecs` range; its default
/// is one hour).
pub const ANSWER_WAIT_SECS: std::ops::RangeInclusive<u64> = 60..=86_400;
pub const ANSWER_WAIT_DEFAULT_SECS: u64 = 3600;
/// The longest `answer_wait_total_secs` (a week, like the task deadline).
pub const ANSWER_WAIT_TOTAL_MAX: u64 = 7 * 86_400;
/// How long a write-only job waits for one `run_checks` result
/// (`check_wait_secs`): the server's request wait plus run time, with slack, by default.
pub const CHECK_WAIT_SECS: std::ops::RangeInclusive<u64> = 60..=86_400;
pub const CHECK_WAIT_DEFAULT_SECS: u64 = 2100;
/// How long the server lets another account's attempt run after its claim
/// (`foreign_hold_secs`; must match the server's `foreign_hold_max_secs`, two hours by default).
pub const FOREIGN_HOLD_SECS: std::ops::RangeInclusive<u64> = 600..=7 * 86_400;
pub const FOREIGN_HOLD_DEFAULT_SECS: u64 = 7200;
/// Time kept free before that hold limit to submit
/// (`check_submit_margin_secs`): check waits end before it.
pub const CHECK_SUBMIT_MARGIN_SECS: std::ops::RangeInclusive<u64> = 60..=86_400;
pub const CHECK_SUBMIT_MARGIN_DEFAULT_SECS: u64 = 1200;
/// Approval requests per attempt (the board's own cap is 5).
pub const APPROVAL_REQUESTS_MAX: std::ops::RangeInclusive<u64> = 0..=5;
pub const APPROVAL_REQUESTS_DEFAULT: u64 = 3;
/// Tampered worktrees kept (count, days).
pub const TAMPERED_KEEP_MAX: std::ops::RangeInclusive<u64> = 0..=1000;
pub const TAMPERED_KEEP_DAYS: std::ops::RangeInclusive<u64> = 1..=365;
/// The lease the runner asks for (`cosmea runner`).
pub const LEASE_SECS: u64 = 120;

/// The server's rescue: a task whose heartbeat and runner signs of life are this old is given
/// back (`server/src/config.rs` `rescue_after_secs`, at least 60, 90 by default).
pub const SERVER_RESCUE_SECS: u64 = 90;
/// The runner stops a task's worker after this long without a confirmed tick.
pub const SELF_STOP_SECS: u64 = 60;
/// The runner-wide tick interval the runner uses (`cosmea runner`).
pub const TICK_SECS: u64 = 30;

/// The timing invariant: the self-stop comes before the server's rescue and
/// before the lease runs out, and leaves room for one missed tick (two ticks fit in it).
pub fn check_timing(
    self_stop: std::time::Duration,
    tick: std::time::Duration,
    lease: std::time::Duration,
) -> Result<(), String> {
    if self_stop >= std::time::Duration::from_secs(SERVER_RESCUE_SECS) {
        return Err(format!(
            "self_stop_secs must be below the server's rescue after {SERVER_RESCUE_SECS} s (a runner cut off from the server must stop before its task is given to someone else)"
        ));
    }
    if self_stop >= lease {
        return Err(format!(
            "the self-stop ({} s) must be below the lease ({} s)",
            self_stop.as_secs_f64(),
            lease.as_secs_f64()
        ));
    }
    if tick.is_zero() || tick.saturating_mul(2) > self_stop {
        return Err(format!(
            "self_stop_secs ({} s) must be at least two lease ticks ({} s each): otherwise one late tick stops every worker",
            self_stop.as_secs_f64(),
            tick.as_secs_f64()
        ));
    }
    Ok(())
}

/// The check deadline (claim + `foreign_hold_secs` − `check_submit_margin_secs`)
/// must leave at least the time a check needs ([`super::job::CHECK_MIN_LEFT`], 5 minutes)
/// right after the claim. Otherwise every `run_checks` request of every job is refused
/// ("not enough time is left"), so the settings are refused at start instead.
pub fn check_deadline_room(
    foreign_hold_secs: u64,
    check_submit_margin_secs: u64,
) -> Result<(), String> {
    let min = super::job::CHECK_MIN_LEFT.as_secs();
    if foreign_hold_secs.saturating_sub(check_submit_margin_secs) < min {
        return Err(format!(
            "check_submit_margin_secs ({check_submit_margin_secs} s) must be at least {min} s below foreign_hold_secs ({foreign_hold_secs} s): a check needs {min} s left before the check deadline (claim + foreign_hold_secs - check_submit_margin_secs), so otherwise every check is refused"
        ));
    }
    Ok(())
}

/// `check_submit_margin_secs` when it is not set: the default
/// ([`CHECK_SUBMIT_MARGIN_DEFAULT_SECS`]), but no more than leaves a check its 5 minutes
/// ([`check_deadline_room`]) under `foreign_hold_secs`. A short hold (600 to 1499 s) without a
/// margin starts as before, with a shorter margin; the hold's minimum (600) keeps it at least
/// 300 s, within the margin's range.
pub fn check_submit_margin_for(foreign_hold_secs: u64) -> u64 {
    let room = foreign_hold_secs.saturating_sub(super::job::CHECK_MIN_LEFT.as_secs());
    CHECK_SUBMIT_MARGIN_DEFAULT_SECS.min(room)
}

/// Most entries in `[prices]`.
pub const MAX_PRICES: usize = 64;

/// A limit pair as written: tokens 1 to 10^12, dollars above 0 up to 10^6.
fn budget(
    tokens: Option<u64>,
    cost: Option<f64>,
    source: super::usage::Source,
    at: &str,
) -> Result<super::usage::Budget, String> {
    use super::usage::{MAX_COST, MAX_TOTAL};
    if let Some(t) = tokens {
        if !(1..=MAX_TOTAL as u64).contains(&t) {
            return Err(format!("{at}max_tokens_per_task: 1 to {MAX_TOTAL}"));
        }
    }
    if let Some(c) = cost {
        if !(c.is_finite() && c > 0.0 && c <= MAX_COST) {
            return Err(format!(
                "{at}max_cost_per_task: dollars above 0, at most {MAX_COST}"
            ));
        }
    }
    Ok(super::usage::Budget {
        max_tokens: tokens.map(|t| (t, source)),
        max_cost_micros: cost.map(|c| ((c * 1e6).round().max(1.0) as u64, source)),
    })
}

fn ten_minutes() -> u64 {
    600
}

fn ten() -> u64 {
    10
}

fn one_hour() -> u64 {
    ANSWER_WAIT_DEFAULT_SECS
}
fn check_wait_default() -> u64 {
    CHECK_WAIT_DEFAULT_SECS
}
fn foreign_hold_default() -> u64 {
    FOREIGN_HOLD_DEFAULT_SECS
}
fn sixty() -> u64 {
    60
}
fn twenty() -> u64 {
    20
}
fn fifteen_minutes() -> u64 {
    900
}

/// The pool's timings allowed (seconds): between two openings, idle before closing, and a
/// usage limit without a stated end.
pub const POOL_GROW_SECS: std::ops::RangeInclusive<u64> = 1..=3600;
pub const POOL_IDLE_SECS: std::ops::RangeInclusive<u64> = 10..=86_400;
pub const LIMIT_BACKOFF_SECS: std::ops::RangeInclusive<u64> = 60..=86_400;

fn five_minutes() -> u64 {
    300
}

fn two_gib_in_mib() -> u64 {
    2048
}

/// Commit time limits allowed (seconds) and size caps (MiB).
pub const COMMIT_SECS: std::ops::RangeInclusive<u64> = 10..=3600;
pub const COMMIT_MB: std::ops::RangeInclusive<u64> = 1..=1_048_576;

fn half_hour() -> u64 {
    1800
}

/// The `[isolation]` table as written.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIsolation {
    mode: Option<String>,
    image: Option<String>,
    docker: Option<PathBuf>,
    cpus: Option<u64>,
    memory_mb: Option<u64>,
    pids: Option<u64>,
    tmp_mb: Option<u64>,
    home_mb: Option<u64>,
    /// Each container worker's build cache volume (MiB).
    cache_mb: Option<u64>,
    /// Renamed from `allow_without_transport`, which is now an unknown
    /// field: take work with an image that is not a released worker image.
    #[serde(default)]
    allow_unreleased_image: bool,
    /// `tcp` or `unix` (default: tcp on macOS, unix elsewhere).
    transport: Option<String>,
    /// The gate's image, pinned by digest (default: `image`).
    gate_image: Option<String>,
}

/// The `[isolation]` table, checked: an unknown mode is refused, container mode needs an image
/// pinned by digest, limits stay in their ranges.
/// `[isolation] transport` (`macos`: whether this is macOS). `tcp` is
/// refused elsewhere: the gate reaches the runner's 127.0.0.1 listener only through Docker
/// Desktop's forwarding of `host.docker.internal` to the host's loopback.
fn transport_of(raw: Option<&str>, macos: bool) -> Result<super::isolation::TransportKind, String> {
    use super::isolation::TransportKind;
    Ok(match raw.map(str::trim) {
        None => TransportKind::default_here(),
        Some("tcp") if macos => TransportKind::Tcp,
        Some("tcp") => {
            return Err("isolation.transport \"tcp\" works on macOS only: it needs Docker Desktop's forwarding of host.docker.internal to this computer's loopback; on Linux use transport = \"unix\"".into())
        }
        Some("unix") => TransportKind::Unix,
        Some(t) => {
            return Err(format!(
                "isolation.transport {:?}: tcp or unix",
                t.chars().take(32).collect::<String>()
            ))
        }
    })
}

fn isolation_of(raw: Option<&RawIsolation>) -> Result<super::isolation::IsolationSettings, String> {
    use super::isolation::{image_ok, IsolationSettings, Mode};
    let mut out = IsolationSettings::default();
    let Some(r) = raw else {
        return Ok(out);
    };
    out.mode = match r.mode.as_deref().map(str::trim) {
        None | Some("host") => Mode::Host,
        Some("container") => Mode::Container,
        Some(m) => {
            return Err(format!(
                "isolation.mode {:?}: host or container",
                m.chars().take(32).collect::<String>()
            ))
        }
    };
    out.allow_unreleased_image = r.allow_unreleased_image;
    out.transport = transport_of(r.transport.as_deref(), cfg!(target_os = "macos"))?;
    if let Some(g) = &r.gate_image {
        super::isolation::pinned_image_ok("isolation.gate_image", g)?;
        out.gate_image = Some(g.clone());
    }
    if let Some(i) = &r.image {
        image_ok(i)?;
        out.image = Some(i.clone());
    }
    if out.mode == Mode::Container && out.image.is_none() {
        return Err(
            "isolation.mode container needs isolation.image (pinned: <name>@sha256:<digest>)"
                .into(),
        );
    }
    if let Some(d) = &r.docker {
        let s = d.to_string_lossy();
        let plain = !s.contains('/') && !s.is_empty() && !s.starts_with('-');
        if !(d.is_absolute() || plain) {
            return Err(format!(
                "isolation.docker {}: a program name (looked up in PATH) or an absolute path",
                d.display()
            ));
        }
        out.docker = d.clone();
    }
    for (k, v, range, slot) in [
        (
            "isolation.cpus",
            r.cpus,
            super::isolation::CPUS,
            &mut out.cpus,
        ),
        (
            "isolation.memory_mb",
            r.memory_mb,
            super::isolation::MEMORY_MB,
            &mut out.memory_mb,
        ),
        (
            "isolation.pids",
            r.pids,
            super::isolation::PIDS,
            &mut out.pids,
        ),
        (
            "isolation.tmp_mb",
            r.tmp_mb,
            super::isolation::TMPFS_MB,
            &mut out.tmp_mb,
        ),
        (
            "isolation.home_mb",
            r.home_mb,
            super::isolation::TMPFS_MB,
            &mut out.home_mb,
        ),
        (
            "isolation.cache_mb",
            r.cache_mb,
            super::isolation::TMPFS_MB,
            &mut out.cache_mb,
        ),
    ] {
        if let Some(v) = v {
            if !range.contains(&v) {
                return Err(format!("{k}: {} to {}", range.start(), range.end()));
            }
            *slot = v;
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClaude {
    command: Option<PathBuf>,
    model: Option<String>,
    max_tokens_per_task: Option<u64>,
    max_cost_per_task: Option<f64>,
}

/// Turn timeouts allowed (seconds).
pub const TURN_SECS: std::ops::RangeInclusive<u64> = 60..=6 * 3600;

/// A model name as passed to `--model`: 1-64 of `A-Z a-z 0-9 . _ - [ ]` (never an option).
pub fn model_ok(m: &str) -> bool {
    !m.is_empty()
        && m.len() <= 64
        && !m.starts_with('-')
        && m.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'[' | b']'))
}

/// How workers run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Workers {
    pub enabled: bool,
    pub work_dir: Option<PathBuf>,
    pub turn_timeout_secs: u64,
    pub claude_command: Option<PathBuf>,
    pub claude_model: Option<String>,
    /// The runner's commits: this name and email (both or neither); else the repository's
    /// configured user.
    pub commit_identity: Option<(String, String)>,
    /// The runner's commit step: at most this many seconds and MiB of new and changed files.
    pub commit_timeout_secs: u64,
    pub commit_max_mb: u64,
    /// The pool: seconds between two slot openings while tasks wait, before an
    /// idle slot above `pool_min` closes, and of a usage limit the product gave no end for.
    pub pool_grow_secs: u64,
    pub pool_idle_secs: u64,
    pub limit_backoff_secs: u64,
    /// The runner's limits per task, Claude Code's own, the price overrides
    /// (micro-dollars per million tokens), a silent worker's limit, the optional deadline
    /// from the claim and how long a stop waits for the running tasks.
    pub budget: super::usage::Budget,
    pub claude_budget: super::usage::Budget,
    pub prices: std::collections::BTreeMap<String, super::usage::Price>,
    pub worker_idle_secs: u64,
    pub task_deadline_secs: Option<u64>,
    pub shutdown_timeout_secs: u64,
    /// The self-stop (below the server's rescue) and the tampered worktrees' cap.
    pub self_stop_secs: u64,
    pub tampered_keep_max: u64,
    pub tampered_keep_days: u64,
    /// How long a question waits for its answer (its timeout on the board).
    pub answer_wait_secs: u64,
    /// All of one attempt's waits together.
    pub answer_wait_total_secs: u64,
    /// How long a write-only job waits for one `run_checks` result.
    pub check_wait_secs: u64,
    /// How long the server lets another account's attempt run after its
    /// claim (must match the server's `foreign_hold_max_secs`).
    pub foreign_hold_secs: u64,
    /// Time kept free before that limit to submit.
    pub check_submit_margin_secs: u64,
    /// Approval requests the runner posts per attempt (0: never).
    pub approval_requests_max: u64,
    /// Network git calls and mirrors.
    pub net: super::remote::NetLimits,
    /// Where workers run (`[isolation]`).
    pub isolation: super::isolation::IsolationSettings,
    /// The model credential of container workers (`[egress]`).
    pub egress: EgressSettings,
}

/// The `[egress]` table as written.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEgress {
    credential: Option<String>,
    api_key_file: Option<PathBuf>,
    api_key_env: Option<String>,
    upstream: Option<String>,
}

/// The kind of model credential the runner's product uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    /// An API key: kept on this computer, added by the egress proxy.
    ApiKey,
    /// Cloud provider credentials (Bedrock, Vertex, Foundry): parsed, not built yet for
    /// container mode (the proxy would sign per provider).
    Cloud,
    /// A claude.ai sign-in: cannot be kept outside the container.
    Subscription,
}

/// Where the real API key is read from when the runner starts
/// (`super::egress::load_api_key`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// A file: absolute path, 0600, this user's, not a link.
    File(PathBuf),
    /// The name of an environment variable of the runner.
    Env(String),
}

/// The `[egress]` table, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressSettings {
    /// Not set: no `[egress] credential`.
    pub credential: Option<CredentialKind>,
    /// Set exactly when `credential` is `api_key`.
    pub key: Option<KeySource>,
    /// The only host the proxy forwards to ([`upstream_ok`]).
    pub upstream: String,
}

/// The model API the egress proxy forwards to by default.
pub const DEFAULT_UPSTREAM: &str = "https://api.anthropic.com";
pub const SUBSCRIPTION_IN_CONTAINER: &str = "container mode needs an API key or cloud credential; a subscription sign-in cannot be kept outside the container";
/// Container mode always runs its workers through the egress proxy, which
/// needs the key it adds (kept on this computer, never in a container).
pub const API_KEY_NEEDED_IN_CONTAINER: &str = "container mode needs [egress] credential = \"api_key\" with api_key_file or api_key_env: the model key stays on this computer and the egress proxy adds it outside the container";
pub const CLOUD_IN_CONTAINER: &str =
    "cloud credentials in container mode are not built yet (needs per-provider signing)";

impl Default for EgressSettings {
    fn default() -> EgressSettings {
        EgressSettings {
            credential: None,
            key: None,
            upstream: DEFAULT_UPSTREAM.to_string(),
        }
    }
}

/// The egress proxy's upstream: `scheme://host[:port]` with no user, path, query or
/// fragment. `https` to any host; `http` only to a loopback IP address (`127.0.0.1`, `[::1]`;
/// a fake upstream in tests), never to a name (not even `localhost`).
pub fn upstream_ok(s: &str) -> Result<url::Url, String> {
    let short: String = s.chars().take(64).collect();
    let u =
        url::Url::parse(s.trim()).map_err(|_| format!("egress.upstream {short:?}: not a URL"))?;
    if !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || !matches!(u.path(), "" | "/")
        || u.host().is_none()
    {
        return Err(format!(
            "egress.upstream {short:?}: scheme://host[:port] only (no user, path or query)"
        ));
    }
    match (u.scheme(), u.host()) {
        ("https", _) => Ok(u),
        ("http", Some(url::Host::Ipv4(a))) if a.is_loopback() => Ok(u),
        ("http", Some(url::Host::Ipv6(a))) if a.is_loopback() => Ok(u),
        _ => Err(format!(
            "egress.upstream {short:?}: https (http only to a loopback address, for tests)"
        )),
    }
}

/// An environment variable name: 1-128 of `A-Z 0-9 _`, not starting with a digit.
fn env_name_ok(n: &str) -> bool {
    (1..=128).contains(&n.len())
        && !n.as_bytes()[0].is_ascii_digit()
        && n.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// The `[egress]` table, checked (`container`: `[isolation] mode = "container"`).
fn egress_of(raw: Option<&RawEgress>, container: bool) -> Result<EgressSettings, String> {
    let mut out = EgressSettings::default();
    let Some(r) = raw else {
        if container {
            return Err(API_KEY_NEEDED_IN_CONTAINER.into());
        }
        return Ok(out);
    };
    if let Some(u) = &r.upstream {
        upstream_ok(u)?;
        out.upstream = u.trim().to_string();
    }
    out.credential = match r.credential.as_deref().map(str::trim) {
        None => None,
        Some("api_key") => Some(CredentialKind::ApiKey),
        Some("cloud") => Some(CredentialKind::Cloud),
        Some("subscription") => Some(CredentialKind::Subscription),
        Some(c) => {
            return Err(format!(
                "egress.credential {:?}: api_key, cloud or subscription",
                c.chars().take(32).collect::<String>()
            ))
        }
    };
    let key = match (&r.api_key_file, &r.api_key_env) {
        (Some(_), Some(_)) => {
            return Err("egress: api_key_file or api_key_env, not both".into());
        }
        (Some(p), None) if p.is_absolute() => Some(KeySource::File(p.clone())),
        (Some(p), None) => {
            return Err(format!(
                "egress.api_key_file {}: an absolute path",
                p.display()
            ))
        }
        (None, Some(n)) if env_name_ok(n) => Some(KeySource::Env(n.clone())),
        (None, Some(n)) => {
            return Err(format!(
                "egress.api_key_env {:?}: a variable name (A-Z, 0-9, _)",
                n.chars().take(32).collect::<String>()
            ))
        }
        (None, None) => None,
    };
    match (out.credential, key.is_some()) {
        (Some(CredentialKind::ApiKey), false) => {
            return Err(
                "egress.credential api_key needs egress.api_key_file or egress.api_key_env".into(),
            )
        }
        (Some(CredentialKind::ApiKey), true) => {}
        (_, true) => {
            return Err(
                "egress.api_key_file and egress.api_key_env go with credential = \"api_key\""
                    .into(),
            )
        }
        _ => {}
    }
    out.key = key;
    if container {
        match out.credential {
            Some(CredentialKind::Subscription) => return Err(SUBSCRIPTION_IN_CONTAINER.into()),
            Some(CredentialKind::Cloud) => return Err(CLOUD_IN_CONTAINER.into()),
            Some(CredentialKind::ApiKey) => {}
            None => return Err(API_KEY_NEEDED_IN_CONTAINER.into()),
        }
    }
    Ok(out)
}

fn one() -> u32 {
    1
}
fn seven() -> u64 {
    7
}

fn three() -> u64 {
    APPROVAL_REQUESTS_DEFAULT
}
fn thirty() -> u64 {
    30
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepo {
    name: Option<String>,
    remote: Option<String>,
    path: PathBuf,
    #[serde(default)]
    commands: Vec<String>,
    #[serde(default)]
    network: Vec<String>,
    #[serde(default)]
    deny_read: Vec<String>,
    #[serde(default)]
    read: Vec<String>,
}

/// A repository on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    /// What tasks may call it (a name and/or a remote), as written.
    pub names: Vec<String>,
    /// Where it is (never sent anywhere).
    pub path: PathBuf,
    /// Whether `path` is a directory holding `.git` now.
    pub available: bool,
    /// What a worker may run and reach in it (empty: no shell, no network).
    pub policy: super::profile::Policy,
}

/// `[review]` as written.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawReview {
    enabled: Option<bool>,
    max_diff_bytes: Option<u64>,
    timeout_secs: Option<u64>,
}

/// `[review]`, the issuer's security review of returned bundle work (used only
/// with a `[[remote]]` that has `bundle = true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewSettings {
    /// Default true. Off: every result is treated as verdict `doubt` (held for a person),
    /// never as pass.
    pub enabled: bool,
    /// A diff longer than this is not reviewed automatically (verdict `doubt`). Default 400 KiB.
    pub max_diff_bytes: u64,
    /// The review worker's time limit (then it is stopped and the verdict is `doubt`).
    /// Default 10 minutes.
    pub timeout: std::time::Duration,
}

impl Default for ReviewSettings {
    fn default() -> ReviewSettings {
        ReviewSettings {
            enabled: true,
            max_diff_bytes: 400 * 1024,
            timeout: std::time::Duration::from_secs(600),
        }
    }
}

impl ReviewSettings {
    fn from_raw(r: Option<RawReview>) -> Result<ReviewSettings, String> {
        let d = ReviewSettings::default();
        let Some(r) = r else { return Ok(d) };
        let max = r.max_diff_bytes.unwrap_or(d.max_diff_bytes);
        if max == 0 || max > 64 * 1024 * 1024 {
            return Err("review: max_diff_bytes must be 1 to 67108864".into());
        }
        let secs = r.timeout_secs.unwrap_or(d.timeout.as_secs());
        if secs == 0 || secs > 24 * 3600 {
            return Err("review: timeout_secs must be 1 to 86400".into());
        }
        Ok(ReviewSettings {
            enabled: r.enabled.unwrap_or(true),
            max_diff_bytes: max,
            timeout: std::time::Duration::from_secs(secs),
        })
    }
}

/// Checked settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// `[review]`.
    pub review: ReviewSettings,
    /// `[checks]`, the limits of one check container.
    pub checks: super::isolation::CheckLimits,
    /// `[scanners]`, the outside scanners run on returned work.
    pub scanners: ScannerSettings,
    pub server: Option<String>,
    pub teams: Vec<String>,
    pub products: BTreeSet<String>,
    pub types: BTreeSet<String>,
    pub pool_min: u32,
    pub pool_max: u32,
    pub poll_interval_secs: u64,
    pub presence_interval_secs: u64,
    pub repositories: Vec<Repo>,
    /// The remotes `git` tasks may name (the allowlist).
    pub remotes: Vec<super::remote::RemoteEntry>,
    /// Whether tasks whose workspace is `none` are taken (default true).
    pub none_workspace: bool,
    /// `[accept]` (default: other accounts' tasks are not taken).
    pub accept: Accept,
    pub workers: Workers,
}

/// What the first settings file `cosmea init` writes says. Workers are on in it:
/// without them `init` writes no file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstFile {
    /// An origin from [`crate::server::origin`].
    pub server: String,
    pub teams: Vec<String>,
    pub products: Vec<String>,
    pub types: Vec<String>,
    pub pool_max: u32,
    pub repository: Option<RepoEntry>,
}

/// A `[[repositories]]` entry `cosmea init` writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoEntry {
    pub name: String,
    pub path: PathBuf,
    /// What a worker may run in it (empty: nothing).
    pub commands: Vec<String>,
}

impl RepoEntry {
    /// The entry as the settings loader reads it, or the loader's refusal.
    pub fn check(&self) -> Result<Repo, String> {
        repo_of(&RawRepo {
            name: Some(self.name.clone()),
            remote: None,
            path: self.path.clone(),
            commands: self.commands.clone(),
            network: Vec::new(),
            deny_read: Vec::new(),
            read: Vec::new(),
        })
    }

    /// What to put after the settings text `old` to add this entry. Both texts are parsed here
    /// before anybody gets it: the new one must say what `old` says and this entry, no more.
    pub fn added_to(&self, old: &str) -> Result<String, String> {
        let path = self
            .path
            .to_str()
            .ok_or("repositories: the path is not UTF-8 text")?;
        let mut want = Settings::parse(old)?;
        want.repositories.push(self.check()?);
        let added = format!(
            "{}\n[[repositories]]\nname = {}\npath = {}\ncommands = {}\n",
            if old.is_empty() || old.ends_with('\n') {
                ""
            } else {
                "\n"
            },
            toml::Value::from(self.name.as_str()),
            toml::Value::from(path),
            toml::Value::from(self.commands.clone()),
        );
        if Settings::parse(&format!("{old}{added}"))? != want {
            return Err("the settings would not say what was asked for".into());
        }
        Ok(added)
    }
}

impl FirstFile {
    /// The file's text. It is parsed here before anybody gets it: a text [`Settings::parse`]
    /// refuses, or reads as something else than was asked for, is an error.
    pub fn text(&self) -> Result<String, String> {
        // As TOML values, so nothing in a name can end its string.
        let list = |v: &[String]| toml::Value::from(v.to_vec()).to_string();
        let mut text = format!(
            "# Written by `cosmea init`, which later only adds a repository at the end, after a yes:\n\
             # edit the rest by hand.\n\
             # Every setting: client/README.md, \"The runner\".\n\
             server = {}\n\
             # Teams to watch, products this computer offers, task types it takes.\n\
             teams = {}\n\
             products = {}\n\
             types = {}\n\
             # Agent workers: at most pool_max at once per product.\n\
             workers = true\n\
             pool_max = {}\n\
             # A worker changes code only in repositories named in [[repositories]] or [[remote]].\n",
            toml::Value::from(self.server.as_str()),
            list(&self.teams),
            list(&self.products),
            list(&self.types),
            self.pool_max,
        );
        let s = Settings::parse(&text)?;
        let same = |got: &BTreeSet<String>, asked: &[String]| {
            got.iter().eq(asked.iter().collect::<BTreeSet<_>>())
        };
        if s.server.as_deref() != Some(self.server.as_str())
            || s.teams != self.teams
            || !same(&s.products, &self.products)
            || !same(&s.types, &self.types)
            || s.pool_max != self.pool_max
            || !s.workers.enabled
        {
            return Err("the settings would not say what was asked for".into());
        }
        if let Some(r) = &self.repository {
            text += &r.added_to(&text)?;
        }
        Ok(text)
    }
}

/// The rule for a repository's `path`.
pub fn repository_path_ok(p: &Path) -> Result<(), String> {
    if p.is_absolute() {
        Ok(())
    } else {
        Err("must be absolute".into())
    }
}

/// A `[[repositories]]` entry, checked (its path is looked at, not opened).
fn repo_of(r: &RawRepo) -> Result<Repo, String> {
    let names: Vec<String> = [&r.name, &r.remote]
        .into_iter()
        .flatten()
        .map(|n| n.trim().to_string())
        .collect();
    if names.is_empty() {
        return Err(format!(
            "repositories: {} needs a name or a remote",
            r.path.display()
        ));
    }
    for n in &names {
        repository_ok(n).map_err(|e| format!("repositories: {n:?}: {e}"))?;
    }
    repository_path_ok(&r.path)
        .map_err(|e| format!("repositories: path {} {e}", r.path.display()))?;
    let policy = policy_of(
        &format!("repositories: {}", r.path.display()),
        (&r.commands, &r.network, &r.deny_read, &r.read),
    )?;
    Ok(Repo {
        names,
        path: r.path.clone(),
        available: is_available(&r.path),
        policy,
    })
}

/// The store's team id rule: 1-128 of `A-Z a-z 0-9 _ -` (also what makes a name safe in a
/// URL path).
pub fn team_ok(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 128
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The server's product rule (`check_product`).
pub fn product_ok(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 32
        && p.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && p.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// A repository name or remote as the server accepts it: 1-512 characters, one word, no
/// control or invisible direction characters, no password or token in it.
pub fn repository_ok(r: &str) -> Result<(), String> {
    if r.is_empty() || r.chars().count() > 512 {
        return Err("1 to 512 characters".into());
    }
    if r.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("one word, without spaces or control characters".into());
    }
    if r.chars().any(|c| {
        matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{E0000}'..='\u{E007F}')
    }) {
        return Err("no invisible direction or tag characters".into());
    }
    check_remote(r)
}

/// The server's credential rules for a remote (`check_remote` in
/// `server/src/board_meta.rs`), so a remote with a credential is refused here and never sent:
/// a known token prefix anywhere (also percent-encoded), a credential-like key in the query or
/// fragment, `user:password@`, or a user part that looks like a token.
pub fn check_remote(remote: &str) -> Result<(), String> {
    let lower = percent_decode(remote).to_ascii_lowercase();
    if TOKEN_PREFIXES.iter().any(|p| lower.contains(p)) {
        return Err("it contains what looks like an access token".into());
    }
    let (rest, fragment) = match remote.split_once('#') {
        Some((r, f)) => (r, Some(f)),
        None => (remote, None),
    };
    let (rest, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    for part in [query, fragment].into_iter().flatten() {
        for pair in part.split(['&', ';']) {
            if let Some(key) = secret_key(pair.split('=').next().unwrap_or("")) {
                return Err(format!("a credential in the query or fragment ({key}=…)"));
            }
        }
    }
    let head = match rest.split_once("://") {
        Some((_, after)) => after.split('/').next().unwrap_or(""),
        None => rest.split('/').next().unwrap_or(""),
    };
    if let Some((user, _)) = head.rsplit_once('@') {
        let user = percent_decode(user);
        if user.contains(':') {
            return Err("no user:password@ in a remote (credentials never go to the board)".into());
        }
        if token_like_user(&user) {
            return Err("what looks like a token before @".into());
        }
    }
    Ok(())
}

pub(crate) const TOKEN_PREFIXES: [&str; 9] = [
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
];

const SECRET_KEYS: [&str; 14] = [
    "token",
    "access_token",
    "private_token",
    "auth",
    "authorization",
    "key",
    "api_key",
    "apikey",
    "secret",
    "password",
    "pass",
    "pwd",
    "sig",
    "signature",
];

/// `%XX` decoded on bytes (invalid escapes stay as they are; never splits a character).
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 3 <= b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            if let Some(v) = hex {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn token_like_user(user: &str) -> bool {
    let lower = user.to_ascii_lowercase();
    user.is_empty()
        || user.len() > 16
        || TOKEN_PREFIXES.iter().any(|p| lower.starts_with(p))
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

fn secret_key(raw: &str) -> Option<String> {
    let key = percent_decode(raw).trim().to_ascii_lowercase();
    (SECRET_KEYS.contains(&key.as_str()) || key.ends_with("token") || key.ends_with("secret"))
        .then_some(key)
}

#[cfg(test)]
mod remote_tests {
    use super::*;

    #[test]
    fn remotes_with_credentials_are_refused_like_the_server_does() {
        for ok in [
            "example-repo",
            "https://git.example.com/org/repo.git",
            "git@git.example.com:org/repo.git",
            "ssh://git@git.example.com/org/repo",
            "https://git.example.com/org/repo?ref=main",
        ] {
            assert!(repository_ok(ok).is_ok(), "{ok}");
        }
        for bad in [
            "https://user:pw@git.example.com/org/repo.git",
            "https://user%3Apw@git.example.com/org/repo.git",
            "https://ghp_abcdef@git.example.com/org/repo.git",
            "https://git.example.com/org/repo.git?access_token=abc",
            "https://git.example.com/org/repo.git#private%5Ftoken=abc",
            "https://git.example.com/%67hp_abc/repo",
            "https://averyveryverylonguser@git.example.com/org/repo",
            "git.example.com/org/repo?x=1&Api_Key=2",
        ] {
            assert!(repository_ok(bad).is_err(), "{bad}");
        }
        // A multibyte character right after % does not panic.
        assert!(repository_ok("repo%a\u{e9}").is_ok());
    }
}

fn writable_by_others(p: &Path) -> Result<bool, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(p)
            .map_err(|e| format!("cannot inspect {}: {e}", p.display()))?
            .permissions()
            .mode();
        Ok(m & 0o022 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = p;
        Ok(false)
    }
}

impl Settings {
    /// Read and check the file at `path`.
    pub fn load(path: &Path) -> Result<Settings, String> {
        let meta = std::fs::symlink_metadata(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!(
                    "no runner settings at {}: write one (see `cosmea runner --help` and client/README.md)",
                    path.display()
                )
            } else {
                format!("cannot read {}: {e}", path.display())
            }
        })?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "{} is a symbolic link; refusing it (use a plain file)",
                path.display()
            ));
        }
        if writable_by_others(path)? {
            return Err(format!(
                "{} can be written by other users; run `chmod go-w {}` and try again",
                path.display(),
                path.display()
            ));
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            if writable_by_others(dir)? {
                return Err(format!(
                    "the directory {} can be written by other users; refusing the settings in it",
                    dir.display()
                ));
            }
        }
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Settings::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Check settings text (the repository paths are looked at, not opened).
    pub fn parse(text: &str) -> Result<Settings, String> {
        let raw: Raw = toml::from_str(text)
            .map_err(|e| format!("not valid settings: {}", parse_error(text, &e)))?;
        let server = raw
            .server
            .as_deref()
            .map(crate::server::origin)
            .transpose()?;
        if raw.teams.is_empty() || raw.teams.len() > MAX_TEAMS {
            return Err(format!("teams: 1 to {MAX_TEAMS} team names"));
        }
        let mut teams: Vec<String> = Vec::new();
        for t in &raw.teams {
            if !team_ok(t) {
                return Err(format!(
                    "teams: {:?} is not a team name (1-128 of A-Z a-z 0-9 _ -)",
                    t
                ));
            }
            if !teams.contains(t) {
                teams.push(t.clone());
            }
        }
        if raw.products.is_empty() || raw.products.len() > MAX_PRODUCTS {
            return Err(format!("products: 1 to {MAX_PRODUCTS} products"));
        }
        let mut products = BTreeSet::new();
        for p in &raw.products {
            if !product_ok(p) {
                return Err(format!(
                    "products: {p:?} is not a product name (a-z 0-9 _ -, like claude)"
                ));
            }
            products.insert(p.clone());
        }
        if raw.types.is_empty() {
            return Err("types: at least one task type".into());
        }
        let mut types = BTreeSet::new();
        for t in &raw.types {
            let t = t.trim().to_ascii_lowercase();
            if !TASK_TYPES.contains(&t.as_str()) {
                return Err(format!(
                    "types: {t:?} is not one of {}",
                    TASK_TYPES.join(", ")
                ));
            }
            types.insert(t);
        }
        if raw.pool_max > POOL_MAX || raw.pool_min > raw.pool_max {
            return Err(format!(
                "pool_min and pool_max: 0 <= pool_min <= pool_max <= {POOL_MAX}"
            ));
        }
        if !POLL_SECS.contains(&raw.poll_interval_secs) {
            return Err(format!(
                "poll_interval_secs: {} to {}",
                POLL_SECS.start(),
                POLL_SECS.end()
            ));
        }
        if !PRESENCE_SECS.contains(&raw.presence_interval_secs) {
            return Err(format!(
                "presence_interval_secs: {} to {}",
                PRESENCE_SECS.start(),
                PRESENCE_SECS.end()
            ));
        }
        if raw.repositories.len() > MAX_REPOSITORIES / 2 {
            return Err(format!("repositories: at most {}", MAX_REPOSITORIES / 2));
        }
        let repositories = raw
            .repositories
            .iter()
            .map(repo_of)
            .collect::<Result<Vec<Repo>, String>>()?;
        if !TURN_SECS.contains(&raw.turn_timeout_secs) {
            return Err(format!(
                "turn_timeout_secs: {} to {}",
                TURN_SECS.start(),
                TURN_SECS.end()
            ));
        }
        if let Some(d) = &raw.work_dir {
            if !d.is_absolute() {
                return Err(format!("work_dir {} must be absolute", d.display()));
            }
        }
        let claude = raw.claude.clone().unwrap_or(RawClaude {
            command: None,
            model: None,
            max_tokens_per_task: None,
            max_cost_per_task: None,
        });
        if let Some(c) = &claude.command {
            if !c.is_absolute() {
                return Err(format!("claude.command {} must be absolute", c.display()));
            }
        }
        if let Some(m) = &claude.model {
            if !model_ok(m) {
                return Err(format!("claude.model {m:?} is not a model name"));
            }
        }
        if raw.workers && raw.pool_max == 0 {
            return Err("workers = true needs pool_max >= 1".into());
        }
        let commit_identity = match (&raw.commit_author_name, &raw.commit_author_email) {
            (None, None) => None,
            (Some(n), Some(e)) => {
                let n = n.trim();
                let e = e.trim();
                if n.is_empty()
                    || n.chars().count() > 100
                    || n.chars().any(|c| c.is_control() || matches!(c, '<' | '>'))
                {
                    return Err(
                        "commit_author_name: 1-100 characters, no < > or control characters".into(),
                    );
                }
                if e.len() > 200
                    || e.chars()
                        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>'))
                    || e.split('@').count() != 2
                {
                    return Err("commit_author_email: an address like runner@example.com".into());
                }
                Some((n.to_string(), e.to_string()))
            }
            _ => return Err("commit_author_name and commit_author_email go together".into()),
        };
        if !COMMIT_SECS.contains(&raw.commit_timeout_secs) {
            return Err(format!(
                "commit_timeout_secs: {} to {}",
                COMMIT_SECS.start(),
                COMMIT_SECS.end()
            ));
        }
        if !COMMIT_MB.contains(&raw.commit_max_mb) {
            return Err(format!(
                "commit_max_mb: {} to {}",
                COMMIT_MB.start(),
                COMMIT_MB.end()
            ));
        }
        for (k, v, r) in [
            ("pool_grow_secs", raw.pool_grow_secs, POOL_GROW_SECS),
            ("pool_idle_secs", raw.pool_idle_secs, POOL_IDLE_SECS),
            (
                "limit_backoff_secs",
                raw.limit_backoff_secs,
                LIMIT_BACKOFF_SECS,
            ),
        ] {
            if !r.contains(&v) {
                return Err(format!("{k}: {} to {}", r.start(), r.end()));
            }
        }
        let margin = raw
            .check_submit_margin_secs
            .unwrap_or_else(|| check_submit_margin_for(raw.foreign_hold_secs));
        for (k, v, r) in [
            ("worker_idle_secs", raw.worker_idle_secs, WORKER_IDLE_SECS),
            ("answer_wait_secs", raw.answer_wait_secs, ANSWER_WAIT_SECS),
            ("check_wait_secs", raw.check_wait_secs, CHECK_WAIT_SECS),
            (
                "foreign_hold_secs",
                raw.foreign_hold_secs,
                FOREIGN_HOLD_SECS,
            ),
            ("check_submit_margin_secs", margin, CHECK_SUBMIT_MARGIN_SECS),
            (
                "approval_requests_max",
                raw.approval_requests_max,
                APPROVAL_REQUESTS_MAX,
            ),
            (
                "answer_wait_total_secs",
                raw.answer_wait_total_secs.unwrap_or(raw.answer_wait_secs),
                raw.answer_wait_secs..=ANSWER_WAIT_TOTAL_MAX,
            ),
            (
                "shutdown_timeout_secs",
                raw.shutdown_timeout_secs,
                SHUTDOWN_SECS,
            ),
            (
                "task_deadline_secs",
                raw.task_deadline_secs
                    .unwrap_or(*TASK_DEADLINE_SECS.start()),
                TASK_DEADLINE_SECS,
            ),
        ] {
            if !r.contains(&v) {
                return Err(format!("{k}: {} to {}", r.start(), r.end()));
            }
        }
        // Only a margin written in the settings is refused for leaving no
        // room; an unset one is fitted to the hold.
        if raw.check_submit_margin_secs.is_some() {
            check_deadline_room(raw.foreign_hold_secs, margin)?;
        }
        for (k, v, r) in [
            (
                "tampered_keep_max",
                raw.tampered_keep_max,
                TAMPERED_KEEP_MAX,
            ),
            (
                "tampered_keep_days",
                raw.tampered_keep_days,
                TAMPERED_KEEP_DAYS,
            ),
        ] {
            if !r.contains(&v) {
                return Err(format!("{k}: {} to {}", r.start(), r.end()));
            }
        }
        // The timing invariant: the self-stop before the server's rescue.
        check_timing(
            std::time::Duration::from_secs(raw.self_stop_secs),
            std::time::Duration::from_secs(TICK_SECS),
            std::time::Duration::from_secs(LEASE_SECS),
        )
        .map_err(|e| format!("self_stop_secs = {}: {e}", raw.self_stop_secs))?;
        let runner_budget = budget(
            raw.max_tokens_per_task,
            raw.max_cost_per_task,
            super::usage::Source::Runner,
            "",
        )?;
        let claude_budget = budget(
            claude.max_tokens_per_task,
            claude.max_cost_per_task,
            super::usage::Source::Product,
            "claude.",
        )?;
        if raw.prices.len() > MAX_PRICES {
            return Err(format!("prices: at most {MAX_PRICES} models"));
        }
        let mut prices = std::collections::BTreeMap::new();
        for (m, p) in &raw.prices {
            if super::usage::model_name(m) != *m
                || m == super::usage::UNKNOWN
                || m == super::usage::OTHER
            {
                return Err(format!(
                    "prices: {m:?} is not a model name (1-128 of A-Z a-z 0-9 . _ - : / @ [ ])"
                ));
            }
            let price =
                super::usage::Price::dollars(p.input, p.output, p.cache_read, p.cache_write)
                    .map_err(|e| format!("prices.{m}: {e}"))?;
            prices.insert(m.clone(), price);
        }
        let remotes = remotes_of(&raw.remote, &products)?;
        for (k, v, r) in [
            (
                "git_timeout_secs",
                raw.git_timeout_secs,
                super::remote::GIT_NET_SECS,
            ),
            ("mirror_max_mb", raw.mirror_max_mb, super::remote::MIRROR_MB),
            (
                "mirror_keep_days",
                raw.mirror_keep_days,
                super::remote::MIRROR_KEEP_DAYS,
            ),
            (
                "checkout_max_mb",
                raw.checkout_max_mb,
                super::remote::CHECKOUT_MB,
            ),
            (
                "mirror_wait_secs",
                raw.mirror_wait_secs,
                super::remote::GIT_NET_SECS,
            ),
            (
                "checkpoint_every_mins",
                raw.checkpoint_every_mins,
                super::remote::CHECKPOINT_EVERY_MINS,
            ),
            (
                "checkpoint_max",
                raw.checkpoint_max,
                super::remote::CHECKPOINT_MAX,
            ),
        ] {
            if !r.contains(&v) {
                return Err(format!("{k}: {} to {}", r.start(), r.end()));
            }
        }
        let isolation = isolation_of(raw.isolation.as_ref())?;
        let egress = egress_of(
            raw.egress.as_ref(),
            isolation.mode == super::isolation::Mode::Container,
        )?;
        let mut accept = accept_of(raw.accept.as_ref())?;
        accept.container = isolation.mode == super::isolation::Mode::Container;
        // No safe tool inside the work folder (worktrees, mirrors) or a
        // checkout, where a task could change it. The default work folder is only known when
        // the runner starts: each `check_files` call checks again against the real one.
        let mut tool_dirs: Vec<PathBuf> = raw.work_dir.iter().cloned().collect();
        tool_dirs.extend(repositories.iter().map(|r| r.path.clone()));
        for (k, p) in accept.tools.configured() {
            super::safe_tools::tool_path_ok(&format!("accept.tools.{k}"), p, &tool_dirs)?;
        }
        let workers = Workers {
            isolation,
            egress,
            net: super::remote::NetLimits {
                timeout: std::time::Duration::from_secs(raw.git_timeout_secs),
                mirror_max_bytes: raw.mirror_max_mb.saturating_mul(1024 * 1024),
                mirror_keep: std::time::Duration::from_secs(raw.mirror_keep_days * 86_400),
                checkout_max_bytes: raw.checkout_max_mb.saturating_mul(1024 * 1024),
                lock_wait: std::time::Duration::from_secs(raw.mirror_wait_secs),
                checkpoint_every: std::time::Duration::from_secs(raw.checkpoint_every_mins * 60),
                checkpoint_max: raw.checkpoint_max as u32,
            },
            budget: runner_budget,
            claude_budget,
            prices,
            worker_idle_secs: raw.worker_idle_secs,
            task_deadline_secs: raw.task_deadline_secs,
            shutdown_timeout_secs: raw.shutdown_timeout_secs,
            self_stop_secs: raw.self_stop_secs,
            tampered_keep_max: raw.tampered_keep_max,
            tampered_keep_days: raw.tampered_keep_days,
            answer_wait_secs: raw.answer_wait_secs,
            answer_wait_total_secs: raw
                .answer_wait_total_secs
                .unwrap_or(raw.answer_wait_secs * 2),
            check_wait_secs: raw.check_wait_secs,
            foreign_hold_secs: raw.foreign_hold_secs,
            check_submit_margin_secs: margin,
            approval_requests_max: raw.approval_requests_max,
            pool_grow_secs: raw.pool_grow_secs,
            pool_idle_secs: raw.pool_idle_secs,
            limit_backoff_secs: raw.limit_backoff_secs,
            commit_timeout_secs: raw.commit_timeout_secs,
            commit_max_mb: raw.commit_max_mb,
            commit_identity,
            enabled: raw.workers,
            work_dir: raw.work_dir.clone(),
            turn_timeout_secs: raw.turn_timeout_secs,
            claude_command: claude.command,
            claude_model: claude.model,
        };
        Ok(Settings {
            review: ReviewSettings::from_raw(raw.review)?,
            checks: checks_of(raw.checks.as_ref())?,
            scanners: scanners_of(raw.scanners.as_ref())?,
            workers,
            server,
            teams,
            products,
            types,
            pool_min: raw.pool_min,
            pool_max: raw.pool_max,
            poll_interval_secs: raw.poll_interval_secs,
            presence_interval_secs: raw.presence_interval_secs,
            repositories,
            remotes,
            none_workspace: raw.none_workspace,
            accept,
        })
    }

    /// The repository names and remotes this computer has now (what presence reports).
    pub fn served_repositories(&self) -> Vec<String> {
        served_names(&self.repositories)
    }
}

/// The parser's message and where it stopped, without the line it stopped at (toml's own text
/// quotes that): the line can hold a password. A wrong value inside the message
/// (`invalid type: string "…"`) is left out too.
fn parse_error(text: &str, e: &toml::de::Error) -> String {
    let m = e.message();
    let said = match (m.find('"'), m.rfind('"')) {
        (Some(a), Some(b)) if a < b => format!("{}\"…\"{}", &m[..a], &m[b + 1..]),
        _ => m.to_string(),
    };
    match e.span().and_then(|s| text.get(..s.start)) {
        Some(before) => format!(
            "TOML parse error at line {}, column {}\n{said}",
            before.matches('\n').count() + 1,
            before.rsplit('\n').next().unwrap_or("").chars().count() + 1
        ),
        None => said,
    }
}

/// The `[[remote]]` entries, checked: the strict remote rule and the internal-host
/// rule ([`super::remote::check_entry_url`]; the credential rules are part of it) for `url` and
/// `push_url`, no repository in two places ([`super::remote::same_remote`]), products among
/// those offered, the permission keys as for a repository.
fn remotes_of(
    raw: &[RawRemote],
    offered: &BTreeSet<String>,
) -> Result<Vec<super::remote::RemoteEntry>, String> {
    use super::remote::same_remote;
    if raw.len() > MAX_REMOTES {
        return Err(format!("remote: at most {MAX_REMOTES} entries"));
    }
    let mut out: Vec<super::remote::RemoteEntry> = Vec::new();
    for r in raw {
        let url = super::remote::check_entry_url(&r.url, r.allow_internal)
            .map_err(|e| format!("remote: {:?}: {e}", r.url))?;
        if out
            .iter()
            .any(|o| o.url == url || o.mirror_name() == super::remote::mirror_name(&url))
        {
            return Err(format!("remote: {url} is listed twice"));
        }
        // The message never repeats the value: it could hold a credential.
        let push_url = match &r.push_url {
            None => None,
            Some(p) => Some(
                super::remote::check_entry_url(p, r.allow_internal)
                    .map_err(|e| format!("remote: {url}: push_url: {e}"))?,
            ),
        };
        if push_url.as_deref().is_some_and(|p| same_remote(p, &url)) {
            return Err(format!(
                "remote: {url}: push_url is the same repository as url: name your own fork, or leave push_url out"
            ));
        }
        // No repository is in two entries, as `url` or `push_url`, in any spelling: one place
        // would be both what is only read and what is pushed to.
        for o in &out {
            for (mine, address) in [("url", Some(&url)), ("push_url", push_url.as_ref())] {
                for (theirs, other) in [("url", Some(&o.url)), ("push_url", o.push_url.as_ref())] {
                    if let (Some(a), Some(b)) = (address, other) {
                        if same_remote(a, b) {
                            return Err(format!(
                                "remote: {url}: {mine} is the same repository as the {theirs} of another entry"
                            ));
                        }
                    }
                }
            }
        }
        if let Some(n) = &r.name {
            if !team_ok(n) || n.len() > 64 {
                return Err(format!(
                    "remote: {url}: name {n:?} is 1-64 of A-Z a-z 0-9 _ -"
                ));
            }
        }
        let mut products = BTreeSet::new();
        for p in &r.products {
            if !offered.contains(p) {
                return Err(format!(
                    "remote: {url}: product {p:?} is not one of this runner's products"
                ));
            }
            products.insert(p.clone());
        }
        let policy = policy_of(
            &format!("remote: {url}"),
            (&r.commands, &r.network, &r.deny_read, &r.read),
        )?;
        let Some(push) = r.push else {
            return Err(format!(
                "remote: {url}: say push = true (the runner pushes its commits there by itself, before any person looks) or push = false (commits stay on this computer)"
            ));
        };
        if push_url.is_some() && !push {
            return Err(format!("remote: {url}: push_url goes with push = true"));
        }
        if push_url.is_some() && r.bundle {
            return Err(format!(
                "remote: {url}: push_url and bundle = true do not go together"
            ));
        }
        // The relay of this account's bundle tasks (opt-in, local landing).
        match r.land.as_deref() {
            None | Some("local") => {}
            Some("push") => {
                return Err(format!(
                    "remote: {url}: land = \"push\" is not built yet (only \"local\": a branch in this runner's mirror)"
                ))
            }
            Some(other) => {
                return Err(format!(
                    "remote: {url}: land = {other:?} is not known (only \"local\")"
                ))
            }
        }
        if r.land.is_some() && !r.bundle {
            return Err(format!("remote: {url}: land goes with bundle = true"));
        }
        if let Some(list) = &r.bundle_refs {
            if !r.bundle {
                return Err(format!(
                    "remote: {url}: bundle_refs goes with bundle = true"
                ));
            }
            if list.is_empty() || list.len() > 100 {
                return Err(format!(
                    "remote: {url}: bundle_refs lists 1 to 100 branch names"
                ));
            }
            for b in list {
                // A plain branch name only: never `refs/...`, a tag or `HEAD`.
                let ok = !b.starts_with("refs/")
                    && super::remote::base_refspec(Some(b))
                        .is_ok_and(|f| f == format!("refs/heads/{b}"));
                if !ok {
                    return Err(format!(
                        "remote: {url}: bundle_refs entry {:?} is not a plain branch name",
                        crate::login::clean(b)
                    ));
                }
            }
        }
        if r.bundle {
            let Some(n) = &r.name else {
                return Err(format!(
                    "remote: {url}: bundle = true needs a name (a bundle task names its remote by it)"
                ));
            };
            if out.iter().any(|o| o.bundle && o.name.as_deref() == Some(n)) {
                return Err(format!(
                    "remote: {url}: another bundle = true entry is also named {n:?}"
                ));
            }
        }
        // The checks' command and image, both or neither.
        let check = match (&r.check, &r.check_image) {
            (None, None) => None,
            (Some(argv), Some(image)) => {
                super::isolation::check_argv_ok(argv)
                    .map_err(|e| format!("remote: {url}: {e}"))?;
                super::isolation::pinned_image_ok("check_image", image)
                    .map_err(|e| format!("remote: {url}: {e}"))?;
                Some(super::isolation::CheckCommand {
                    image: image.clone(),
                    argv: argv.clone(),
                })
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(format!(
                    "remote: {url}: check and check_image go together (the command and the image it runs in, pinned: <name>@sha256:<digest>)"
                ))
            }
        };
        out.push(super::remote::RemoteEntry {
            url,
            name: r.name.clone(),
            push,
            products,
            allow_internal: r.allow_internal,
            policy,
            bundle: r.bundle,
            bundle_refs: r.bundle_refs.clone(),
            check,
            scans: r.scans,
            test_path: None,
            push_url,
            test_push_path: None,
        });
    }
    Ok(out)
}

/// The permission lists of a repository or remote: (commands, network, deny_read, read).
type PolicyLists<'a> = (&'a [String], &'a [String], &'a [String], &'a [String]);

/// A repository's (or remote's) permission entry, checked: every command, domain and path on
/// its own, named in the error (a too broad entry refuses the whole file).
fn policy_of(at: &str, lists: PolicyLists) -> Result<super::profile::Policy, String> {
    use super::profile::{check_command, check_deny_path, check_domain};
    use super::profile::{MAX_COMMANDS, MAX_DENY_PATHS, MAX_DOMAINS};
    struct L<'a> {
        commands: &'a [String],
        network: &'a [String],
        deny_read: &'a [String],
        read: &'a [String],
    }
    let r = L {
        commands: lists.0,
        network: lists.1,
        deny_read: lists.2,
        read: lists.3,
    };
    if r.commands.len() > MAX_COMMANDS
        || r.network.len() > MAX_DOMAINS
        || r.deny_read.len() > MAX_DENY_PATHS
        || r.read.len() > MAX_DENY_PATHS
    {
        return Err(format!(
            "{at}: at most {MAX_COMMANDS} commands, {MAX_DOMAINS} network domains and {MAX_DENY_PATHS} deny_read paths"
        ));
    }
    let mut p = super::profile::Policy::default();
    for c in r.commands {
        let words =
            check_command(c).map_err(|e| format!("{at}: commands: {c:?} is refused: {e}"))?;
        if !p.commands.contains(&words) {
            p.commands.push(words);
        }
    }
    for d in r.network {
        let d = check_domain(d).map_err(|e| format!("{at}: network: {d:?} is refused: {e}"))?;
        if !p.domains.contains(&d) {
            p.domains.push(d);
        }
    }
    for x in r.deny_read {
        let x =
            check_deny_path(x).map_err(|e| format!("{at}: deny_read: {x:?} is refused: {e}"))?;
        p.deny_read.push(x);
    }
    for x in r.read {
        let x = super::profile::check_read_path(x)
            .map_err(|e| format!("{at}: read: {x:?} is refused: {e}"))?;
        p.read.push(x);
    }
    Ok(p)
}

/// Whether a repository's path is a git checkout now (a directory holding `.git`). Touches the
/// file system: call it off the async runtime's thread.
pub fn is_available(path: &Path) -> bool {
    path.is_dir() && path.join(".git").exists()
}

/// `repos` with `available` looked up again (blocking; see [`is_available`]).
pub fn check_available(mut repos: Vec<Repo>) -> Vec<Repo> {
    for r in repos.iter_mut() {
        r.available = is_available(&r.path);
    }
    repos
}

/// The names and remotes of the available repositories, sorted, without duplicates.
pub fn served_names(repos: &[Repo]) -> Vec<String> {
    let mut v: Vec<String> = repos
        .iter()
        .filter(|r| r.available)
        .flat_map(|r| r.names.iter().cloned())
        .collect();
    v.sort();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
teams = ["example-team"]
products = ["claude"]
types = ["implement", "Test"]
pool_max = 2

[[repositories]]
name = "example-repo"
remote = "https://git.example.com/example-org/example-repo.git"
path = "/nonexistent/example-repo"
"#;

    #[test]
    fn the_documented_example_parses_with_defaults() {
        let s = Settings::parse(GOOD).unwrap();
        assert_eq!(s.teams, vec!["example-team"]);
        assert!(s.types.contains("test"));
        assert_eq!((s.pool_min, s.pool_max), (0, 2));
        assert_eq!(s.poll_interval_secs, 7);
        assert_eq!(s.presence_interval_secs, 30);
        assert_eq!(s.repositories[0].names.len(), 2);
        // A path that is not there is not served.
        assert!(!s.repositories[0].available);
        assert!(s.served_repositories().is_empty());
        // The module's own example parses too.
        let doc = include_str!("settings.rs")
            .split("//! ```toml\n")
            .nth(1)
            .unwrap()
            .split("//! ```")
            .next()
            .unwrap()
            .lines()
            .map(|l| {
                l.strip_prefix("//! ")
                    .or(l.strip_prefix("//!"))
                    .unwrap_or(l)
            })
            .collect::<Vec<_>>()
            .join("\n");
        Settings::parse(&doc).unwrap();
    }

    #[test]
    fn bad_settings_are_refused_with_the_field_named() {
        for (bad, field) in [
            (GOOD.replace("example-team", "../admin"), "teams"),
            (GOOD.replace("\"claude\"", "\"Claude Code\""), "products"),
            (GOOD.replace("\"implement\"", "\"dance\""), "types"),
            (
                GOOD.replace("pool_max = 2", "pool_max = 2\npool_min = 3"),
                "pool_min",
            ),
            (
                GOOD.replace("pool_max = 2", "pool_max = 2\npoll_interval_secs = 1"),
                "poll_interval_secs",
            ),
            (
                GOOD.replace("https://git", "https://user:secret@git"),
                "repositories",
            ),
            (GOOD.replace("/nonexistent", "relative"), "absolute"),
            (GOOD.replace("teams", "teamz"), "unknown field"),
            (
                format!("server = \"http://board.example.com\"\n{GOOD}"),
                "https",
            ),
        ] {
            let e = Settings::parse(&bad).unwrap_err();
            assert!(e.contains(field), "{field}: {e}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_others_can_write_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "cosmea-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let f = dir.join(FILE);
        std::fs::write(&f, GOOD).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Settings::load(&f).is_ok());
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert!(Settings::load(&f)
            .unwrap_err()
            .contains("written by other users"));
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o646)).unwrap();
        assert!(Settings::load(&f).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod first_file_tests {
    use super::*;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    fn first() -> FirstFile {
        FirstFile {
            server: "https://board.example.com".into(),
            teams: v(&["b", "a"]),
            products: v(&["claude"]),
            types: v(&["test", "implement"]),
            pool_max: 3,
            repository: None,
        }
    }

    fn entry(name: &str, commands: &[&str]) -> RepoEntry {
        RepoEntry {
            name: name.into(),
            path: "/nowhere/a \"b\"".into(),
            commands: v(commands),
        }
    }

    #[test]
    fn an_added_repository_is_the_only_difference() {
        let old = first().text().unwrap();
        // With and without a last line end, and after an entry or a table.
        for old in [
            old.clone(),
            old.trim_end().to_string(),
            format!("{old}[review]\n"),
            format!("{old}[[repositories]]\nname = \"x\"\npath = \"/x\""),
        ] {
            let e = entry("app", &["cargo test", "npm run lint"]);
            let new = format!("{old}{}", e.added_to(&old).unwrap());
            let (was, mut is) = (
                Settings::parse(&old).unwrap(),
                Settings::parse(&new).unwrap(),
            );
            assert_eq!(is.repositories.pop(), Some(e.check().unwrap()));
            assert_eq!(was, is);
        }
    }

    #[test]
    fn an_entry_or_a_file_the_loader_refuses_is_not_added_to() {
        let old = first().text().unwrap();
        for bad in [entry("a b", &[]), entry("app", &["npm ci"]), entry("", &[])] {
            assert!(bad.added_to(&old).is_err(), "{bad:?}");
        }
        let app = entry("app", &[]);
        assert!(app.added_to(&format!("{old}nonsense = 1\n")).is_err());
        // TOML has no way to add a table to a list written in one piece.
        let inline = format!("{old}repositories = [{{ name = \"x\", path = \"/x\" }}]\n");
        assert!(Settings::parse(&inline).is_ok());
        assert!(app.added_to(&inline).is_err());
        let full: String = (0..MAX_REPOSITORIES / 2)
            .map(|n| format!("[[repositories]]\nname = \"r{n}\"\npath = \"/r{n}\"\n"))
            .collect();
        let why = app.added_to(&format!("{old}{full}")).unwrap_err();
        assert!(why.contains("at most"), "{why}");
    }

    #[test]
    fn the_first_file_says_what_was_asked_for_and_nothing_else() {
        let s = Settings::parse(&first().text().unwrap()).unwrap();
        let by_hand = "server = \"https://board.example.com\"\nteams = [\"b\", \"a\"]\nproducts = [\"claude\"]\ntypes = [\"implement\", \"test\"]\nworkers = true\npool_max = 3\n";
        assert_eq!(s, Settings::parse(by_hand).unwrap());
    }

    #[test]
    fn a_first_file_the_runner_would_refuse_or_misread_is_an_error() {
        let bad = |change: fn(&mut FirstFile)| {
            let mut f = first();
            change(&mut f);
            assert!(f.text().is_err(), "{f:?}");
        };
        bad(|f| f.teams.clear());
        bad(|f| f.types.clear());
        bad(|f| f.products.clear());
        bad(|f| f.pool_max = 0);
        bad(|f| f.pool_max = POOL_MAX + 1);
        bad(|f| f.teams = v(&["a\"]\nworkers = false\nx = [\""]));
        bad(|f| f.types = v(&["cook"]));
        bad(|f| f.products = v(&["Claude"]));
        bad(|f| f.server = "http://board.example.com".into());
        // Parsed as another server or list than was asked for.
        bad(|f| f.server = "https://board.example.com/".into());
        bad(|f| f.teams = v(&["a", "a"]));
    }
}

#[cfg(test)]
mod worker_settings_tests {
    use super::*;

    const BASE: &str = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";

    #[test]
    fn workers_are_off_by_default_and_checked_when_on() {
        let s = Settings::parse(BASE).unwrap();
        assert!(!s.workers.enabled);
        assert_eq!(s.workers.turn_timeout_secs, 1800);
        let on = Settings::parse(&format!(
            "{BASE}workers = true\nwork_dir = \"/tmp/w\"\n[claude]\nmodel = \"haiku\"\ncommand = \"/usr/bin/claude\"\n"
        ))
        .unwrap();
        assert!(on.workers.enabled);
        assert_eq!(on.workers.claude_model.as_deref(), Some("haiku"));
        // The pool's timings: defaults, and set.
        assert_eq!(
            (
                on.workers.pool_grow_secs,
                on.workers.pool_idle_secs,
                on.workers.limit_backoff_secs
            ),
            (30, 600, 900)
        );
        let p = Settings::parse(&format!(
            "{BASE}workers = true\npool_min = 1\npool_max = 3\npool_grow_secs = 5\npool_idle_secs = 60\nlimit_backoff_secs = 120\n"
        ))
        .unwrap();
        assert_eq!((p.pool_min, p.pool_max), (1, 3));
        assert_eq!(
            (
                p.workers.pool_grow_secs,
                p.workers.pool_idle_secs,
                p.workers.limit_backoff_secs
            ),
            (5, 60, 120)
        );
        let r = Settings::parse(&format!(
            "{BASE}[[repositories]]\nname = \"r\"\npath = \"/r\"\ncommands = [\"cargo test\", \"cargo  test\", \"ls\"]\nnetwork = [\"Crates.io\"]\ndeny_read = [\"~/notes\"]\n"
        ))
        .unwrap();
        let p = &r.repositories[0].policy;
        assert_eq!(p.commands, [vec!["cargo", "test"], vec!["ls"]]);
        assert_eq!(p.domains, ["crates.io"]);
        assert_eq!(p.deny_read, ["~/notes"]);
        assert_eq!(
            Settings::parse(&format!(
                "{BASE}[[repositories]]\nname = \"r\"\npath = \"/r\"\n"
            ))
            .unwrap()
            .repositories[0]
                .policy,
            Default::default()
        );
        for bad in [
            "workers = true\npool_max = 0\n",
            "pool_grow_secs = 0\n",
            "pool_idle_secs = 5\n",
            "limit_backoff_secs = 10\n",
            "max_tasks = 3\n",
            "max_lifetime_secs = 7200\n",
            "work_dir = \"rel\"\n",
            "turn_timeout_secs = 5\n",
            "commit_timeout_secs = 1\n",
            "commit_max_mb = 0\n",
            "[claude]\nmodel = \"--dangerously-skip-permissions\"\n",
            "[claude]\ncommand = \"claude\"\n",
            "[claude]\nbypass = true\n",
            "commit_author_name = \"x\"\n",
            "commit_author_name = \"a <b>\"\ncommit_author_email = \"r@example.com\"\n",
            "commit_author_name = \"a\"\ncommit_author_email = \"not an address\"\n",
            "[[repositories]]\nname = \"r\"\npath = \"/r\"\ncommands = [\"sh -c make\"]\n",
            "[[repositories]]\nname = \"r\"\npath = \"/r\"\ncommands = [\"*\"]\n",
            "[[repositories]]\nname = \"r\"\npath = \"/r\"\ncommands = [\"git status\"]\n",
            "[[repositories]]\nname = \"r\"\npath = \"/r\"\nnetwork = [\"*\"]\n",
            "[[repositories]]\nname = \"r\"\npath = \"/r\"\ndeny_read = [\"rel\"]\n",
            "[[repositories]]\nname = \"r\"\npath = \"/r\"\nread = [\"~/.ssh\"]\n",
            "[[repositories]]\nname = \"r\"\npath = \"/r\"\nread = [\"~\"]\n",
            "[[repositories]]\nname = \"r\"\npath = \"/r\"\nbypass = true\n",
            "allow_temp_work_dir = true\n",
            "max_tokens_per_task = 0\n",
            "max_cost_per_task = 0.0\n",
            "max_cost_per_task = -1.0\n",
            "max_cost_per_task = nan\n",
            "worker_idle_secs = 5\n",
            "task_deadline_secs = 10\n",
            "shutdown_timeout_secs = 0\n",
            "[claude]\nmax_cost_per_task = 1e9\n",
            "[prices.m]\ninput = 1.0\noutput = 1.0\ncache_read = 1.0\n",
            "[prices.m]\ninput = -1.0\noutput = 1.0\ncache_read = 1.0\ncache_write = 1.0\n",
            "[prices.\"a b\"]\ninput = 1.0\noutput = 1.0\ncache_read = 1.0\ncache_write = 1.0\n",
            "[prices.m]\ninput = 1.0\noutput = 1.0\ncache_read = 1.0\ncache_write = 1.0\ncost_usd = 1.0\n",
        ] {
            assert!(Settings::parse(&format!("{BASE}{bad}")).is_err(), "{bad}");
        }
    }
}

#[cfg(test)]
mod budget_settings_tests {
    use super::*;
    use crate::runner::usage::Source;

    const BASE: &str = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";

    #[test]
    fn the_answer_wait_defaults_to_the_servers_hour_and_keeps_to_its_range() {
        assert_eq!(
            Settings::parse(BASE).unwrap().workers.answer_wait_secs,
            3600
        );
        let s = Settings::parse(&format!("{BASE}answer_wait_secs = 600\n")).unwrap();
        assert_eq!(s.workers.answer_wait_secs, 600);
        for ok in ["60", "86400"] {
            assert!(Settings::parse(&format!("{BASE}answer_wait_secs = {ok}\n")).is_ok());
        }
        for bad in ["59", "86401", "0"] {
            let e = Settings::parse(&format!("{BASE}answer_wait_secs = {bad}\n")).unwrap_err();
            assert!(e.contains("answer_wait_secs: 60 to 86400"), "{e}");
        }
        // The total: twice the wait by default, at least one wait, at most a week.
        assert_eq!(
            Settings::parse(BASE)
                .unwrap()
                .workers
                .answer_wait_total_secs,
            7200
        );
        assert_eq!(s.workers.answer_wait_total_secs, 1200);
        let t = Settings::parse(&format!(
            "{BASE}answer_wait_secs = 600\nanswer_wait_total_secs = 600\n"
        ))
        .unwrap();
        assert_eq!(t.workers.answer_wait_total_secs, 600);
        for bad in ["599", "604801"] {
            let e = Settings::parse(&format!(
                "{BASE}answer_wait_secs = 600\nanswer_wait_total_secs = {bad}\n"
            ))
            .unwrap_err();
            assert!(e.contains("answer_wait_total_secs: 600 to 604800"), "{e}");
        }
    }

    #[test]
    fn the_check_deadline_settings_default_to_two_hours_and_twenty_minutes_and_keep_to_their_ranges(
    ) {
        let w = Settings::parse(BASE).unwrap().workers;
        assert_eq!(
            (w.foreign_hold_secs, w.check_submit_margin_secs),
            (7200, 1200)
        );
        let s = Settings::parse(&format!(
            "{BASE}foreign_hold_secs = 3600\ncheck_submit_margin_secs = 300\n"
        ))
        .unwrap();
        assert_eq!(
            (
                s.workers.foreign_hold_secs,
                s.workers.check_submit_margin_secs
            ),
            (3600, 300)
        );
        // A short hold needs a short margin (the default 1200 leaves no room for a check).
        for ok in ["600", "604800"] {
            assert!(Settings::parse(&format!(
                "{BASE}foreign_hold_secs = {ok}\ncheck_submit_margin_secs = 60\n"
            ))
            .is_ok());
        }
        for bad in ["599", "604801", "0"] {
            let e = Settings::parse(&format!("{BASE}foreign_hold_secs = {bad}\n")).unwrap_err();
            assert!(e.contains("foreign_hold_secs: 600 to 604800"), "{e}");
        }
        // A long margin needs a long hold (see the next test).
        for ok in ["60", "86400"] {
            assert!(Settings::parse(&format!(
                "{BASE}foreign_hold_secs = 604800\ncheck_submit_margin_secs = {ok}\n"
            ))
            .is_ok());
        }
        for bad in ["59", "86401", "0"] {
            let e =
                Settings::parse(&format!("{BASE}check_submit_margin_secs = {bad}\n")).unwrap_err();
            assert!(e.contains("check_submit_margin_secs: 60 to 86400"), "{e}");
        }
    }

    #[test]
    fn a_submit_margin_that_leaves_no_room_for_a_check_is_refused() {
        // The defaults (7200 / 1200) and a margin exactly 5 minutes below the hold pass.
        assert!(Settings::parse(BASE).is_ok());
        for (hold, margin) in [
            ("7200", "1200"),
            ("600", "300"),
            ("3600", "3300"),
            ("600", "60"),
        ] {
            assert!(
                Settings::parse(&format!(
                    "{BASE}foreign_hold_secs = {hold}\ncheck_submit_margin_secs = {margin}\n"
                ))
                .is_ok(),
                "{hold}/{margin}"
            );
        }
        // Margin at or above the hold, or less than 5 minutes below it: refused.
        for (hold, margin) in [
            ("7200", "7200"),
            ("7200", "86400"),
            ("600", "1200"),
            ("3600", "3301"),
            ("600", "301"),
        ] {
            let e = Settings::parse(&format!(
                "{BASE}foreign_hold_secs = {hold}\ncheck_submit_margin_secs = {margin}\n"
            ))
            .unwrap_err();
            assert!(
                e.contains(&format!(
                    "check_submit_margin_secs ({margin} s) must be at least 300 s below foreign_hold_secs ({hold} s)"
                )),
                "{e}"
            );
            assert!(e.contains("every check is refused"), "{e}");
        }
        assert!(check_deadline_room(7200, 1200).is_ok());
        assert!(check_deadline_room(1200, 7200).is_err());
    }

    #[test]
    fn an_unset_submit_margin_fits_a_short_hold_and_the_defaults_are_unchanged() {
        // Defaults unchanged: 7200 / 1200.
        let w = Settings::parse(BASE).unwrap().workers;
        assert_eq!(
            (w.foreign_hold_secs, w.check_submit_margin_secs),
            (7200, 1200)
        );
        // A short hold without a margin starts (it did before the room rule) with a margin
        // that leaves a check its 5 minutes.
        for (hold, margin) in [
            (900, 600),
            (600, 300),
            (1499, 1199),
            (1500, 1200),
            (3600, 1200),
        ] {
            let s = Settings::parse(&format!("{BASE}foreign_hold_secs = {hold}\n"))
                .unwrap_or_else(|e| panic!("{hold}: {e}"));
            assert_eq!(s.workers.check_submit_margin_secs, margin, "{hold}");
            assert!(check_deadline_room(hold, margin).is_ok(), "{hold}");
        }
        assert_eq!(check_submit_margin_for(900), 600);
        // A margin written in the settings is still refused when it leaves no room.
        let e = Settings::parse(&format!(
            "{BASE}foreign_hold_secs = 900\ncheck_submit_margin_secs = 1200\n"
        ))
        .unwrap_err();
        assert!(e.contains("must be at least 300 s below"), "{e}");
    }

    #[test]
    fn approval_requests_max_defaults_to_three_and_stays_within_the_boards_cap() {
        assert_eq!(
            Settings::parse(BASE).unwrap().workers.approval_requests_max,
            APPROVAL_REQUESTS_DEFAULT
        );
        for ok in ["0", "5"] {
            let s = Settings::parse(&format!("{BASE}approval_requests_max = {ok}\n")).unwrap();
            assert_eq!(s.workers.approval_requests_max.to_string(), ok);
        }
        let e = Settings::parse(&format!("{BASE}approval_requests_max = 6\n")).unwrap_err();
        assert!(e.contains("approval_requests_max: 0 to 5"), "{e}");
    }

    #[test]
    fn limits_timings_and_prices_are_read_with_their_defaults() {
        let s = Settings::parse(BASE).unwrap();
        let w = &s.workers;
        assert!(w.budget.is_none() && w.claude_budget.is_none() && w.prices.is_empty());
        assert_eq!(
            (
                w.worker_idle_secs,
                w.task_deadline_secs,
                w.shutdown_timeout_secs
            ),
            (900, None, 30)
        );
        let s = Settings::parse(&format!(
            "{BASE}max_tokens_per_task = 5000\nmax_cost_per_task = 2.5\nworker_idle_secs = 60\ntask_deadline_secs = 3600\nshutdown_timeout_secs = 5\n[claude]\nmax_tokens_per_task = 100\n[prices.\"claude-test-1\"]\ninput = 1.0\noutput = 2.0\ncache_read = 0.25\ncache_write = 1.5\n"
        ))
        .unwrap();
        let w = &s.workers;
        assert_eq!(w.budget.max_tokens, Some((5000, Source::Runner)));
        assert_eq!(w.budget.max_cost_micros, Some((2_500_000, Source::Runner)));
        assert_eq!(w.claude_budget.max_tokens, Some((100, Source::Product)));
        assert_eq!(
            (
                w.worker_idle_secs,
                w.task_deadline_secs,
                w.shutdown_timeout_secs
            ),
            (60, Some(3600), 5)
        );
        assert_eq!(
            w.prices["claude-test-1"],
            crate::runner::usage::Price {
                input: 1_000_000,
                output: 2_000_000,
                cache_read: 250_000,
                cache_write: 1_500_000
            }
        );
    }
}

#[cfg(test)]
mod remote_allowlist_tests {
    use super::*;

    const BASE: &str = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";

    fn with(entry: &str) -> Result<Settings, String> {
        Settings::parse(&format!("{BASE}[[remote]]\n{entry}\n"))
    }

    /// `bundle` is off by default; `land` is `local` only and goes with it.
    #[test]
    fn the_bundle_relay_is_opt_in_and_lands_locally_only() {
        let u = "url = \"https://git.example.com/org/repo.git\"\npush = false";
        // bundle_refs: plain branch names only, with bundle = true.
        let s = with(&format!(
            "{u}\nname = \"repo\"\nbundle = true\nbundle_refs = [\"main\", \"release/1\"]"
        ))
        .unwrap();
        let e = &s.remotes[0];
        assert!(e.bundle_ref_allowed(Some("main")));
        assert!(e.bundle_ref_allowed(Some("refs/heads/release/1")));
        assert!(!e.bundle_ref_allowed(Some("private")));
        assert!(!e.bundle_ref_allowed(Some("refs/tags/main")));
        assert!(!e.bundle_ref_allowed(None));
        let s = with(&format!("{u}\nname = \"repo\"\nbundle = true")).unwrap();
        assert!(s.remotes[0].bundle_ref_allowed(None));
        assert!(!s.remotes[0].bundle_ref_allowed(Some("main")));
        for bad in ["refs/heads/main", "refs/tags/v1", "HEAD", "-x", ""] {
            let e = with(&format!(
                "{u}\nname = \"repo\"\nbundle = true\nbundle_refs = [{bad:?}]"
            ))
            .unwrap_err();
            assert!(e.contains("bundle_refs"), "{bad}: {e}");
        }
        let e = with(&format!("{u}\nname = \"repo\"\nbundle_refs = [\"main\"]")).unwrap_err();
        assert!(e.contains("goes with bundle = true"), "{e}");
        let s = with(&format!("{u}\nname = \"repo\"")).unwrap();
        assert!(!s.remotes[0].bundle);
        let s = with(&format!("{u}\nname = \"repo\"\nbundle = true")).unwrap();
        assert!(s.remotes[0].bundle);
        let s = with(&format!(
            "{u}\nname = \"repo\"\nbundle = true\nland = \"local\""
        ))
        .unwrap();
        assert!(s.remotes[0].bundle);
        let e = with(&format!(
            "{u}\nname = \"repo\"\nbundle = true\nland = \"push\""
        ))
        .unwrap_err();
        assert!(e.contains("not built yet"), "{e}");
        let e = with(&format!(
            "{u}\nname = \"repo\"\nbundle = true\nland = \"x\""
        ))
        .unwrap_err();
        assert!(e.contains("not known"), "{e}");
        let e = with(&format!("{u}\nname = \"repo\"\nland = \"local\"")).unwrap_err();
        assert!(e.contains("goes with bundle = true"), "{e}");
        let e = with(&format!("{u}\nbundle = true")).unwrap_err();
        assert!(e.contains("needs a name"), "{e}");
        let e = Settings::parse(&format!(
            "{BASE}[[remote]]\n{u}\nname = \"repo\"\nbundle = true\n[[remote]]\nurl = \"https://git.example.com/org/other.git\"\npush = false\nname = \"repo\"\nbundle = true\n"
        ))
        .unwrap_err();
        assert!(e.contains("also named"), "{e}");
    }

    #[test]
    fn remotes_are_read_with_their_defaults() {
        let e = with("url = \"https://git.example.com/org/repo.git\"").unwrap_err();
        assert!(e.contains("push = true"), "{e}");
        let s = with("url = \"https://git.example.com/org/repo.git\"\nname = \"repo\"\npush = true\ncommands = [\"cargo test\"]").unwrap();
        assert_eq!(s.remotes.len(), 1);
        let r = &s.remotes[0];
        assert_eq!(r.url, "https://git.example.com/org/repo.git");
        assert!(r.push && !r.allow_internal && r.products.is_empty());
        assert_eq!(r.test_path, None);
        assert_eq!(r.policy.commands.len(), 1);
        assert_eq!(s.workers.net, crate::runner::remote::NetLimits::default());
        let s = Settings::parse(&format!(
            "{BASE}git_timeout_secs = 30\nmirror_max_mb = 10\nmirror_keep_days = 2\n[[remote]]\nurl = \"git@git.example.com:org/repo.git\"\npush = false\nproducts = [\"claude\"]\n"
        ))
        .unwrap();
        assert!(!s.remotes[0].push);
        assert_eq!(s.workers.net.timeout.as_secs(), 30);
        assert_eq!(s.workers.net.mirror_max_bytes, 10 * 1024 * 1024);
        assert_eq!(s.workers.net.mirror_keep.as_secs(), 2 * 86_400);
        assert!(
            with("url = \"https://localhost/org/r.git\"\npush = true\nallow_internal = true")
                .is_ok()
        );
        let s = Settings::parse(&format!("{BASE}checkout_max_mb = 5\n")).unwrap();
        assert_eq!(s.workers.net.checkout_max_bytes, 5 * 1024 * 1024);
        assert!(Settings::parse(&format!("{BASE}checkout_max_mb = 0\n")).is_err());
        // At least one minute between checkpoints.
        assert!(Settings::parse(&format!("{BASE}checkpoint_every_mins = 0\n")).is_err());
        let s = Settings::parse(&format!(
            "{BASE}checkpoint_every_mins = 1\ncheckpoint_max = 0\n"
        ))
        .unwrap();
        assert_eq!(s.workers.net.checkpoint_every.as_secs(), 60);
        assert_eq!(s.workers.net.checkpoint_max, 0);
    }

    #[test]
    fn production_settings_refuse_local_paths_helpers_credentials_and_internal_hosts() {
        let pass = concat!("https://bob:", "hunter2", "@git.example.com/org/repo.git");
        let tok = concat!(
            "https://",
            "gh",
            "p_abcdefghij0123456789",
            "@h.example/r.git"
        );
        for bad in [
            "file:///srv/git/repo.git",
            "file://localhost/srv/git/repo.git",
            "/srv/git/repo.git",
            "./repo.git",
            "../repo.git",
            "repo",
            "ext::sh -c touch% /tmp/x",
            "fd::3",
            "git://git.example.com/org/repo.git",
            "http://git.example.com/org/repo.git",
            "--upload-pack=touch",
            pass,
            tok,
            "https://git.example.com/org/repo.git?private_token=x",
            "https://127.0.0.1/org/r.git",
            "https://0x7f.1/org/r.git",
            "https://2130706433/org/r.git",
            "https://[::1]/org/r.git",
            "https://169.254.169.254/org/r.git",
            "https://metadata.google.internal/org/r.git",
            "https://localhost/org/r.git",
        ] {
            let e = with(&format!("url = {bad:?}\npush = false")).err();
            assert!(
                e.as_deref().is_some_and(|e| e.starts_with("remote: ")),
                "{bad}: {e:?}"
            );
        }
        for bad in [
            "url = \"https://h.example/o/r.git\"\nproducts = [\"codex\"]",
            "url = \"https://h.example/o/r.git\"\nname = \"a b\"",
            "url = \"https://h.example/o/r.git\"\ncommands = [\"git push\"]",
            "url = \"https://h.example/o/r.git\"\npath = \"/srv/r\"",
            "url = \"https://h.example/o/r.git\"\n[[remote]]\nurl = \"https://h.example/o/r.git\"",
        ] {
            assert!(with(bad).is_err(), "{bad}");
        }
        assert!(Settings::parse(&format!("{BASE}git_timeout_secs = 1\n")).is_err());
        assert!(Settings::parse(&format!("{BASE}mirror_max_mb = 0\n")).is_err());
        assert!(Settings::parse(&format!("{BASE}mirror_keep_days = 0\n")).is_err());
    }

    const UP: &str = "url = \"https://git.example.com/org/repo.git\"\npush = true";

    #[test]
    fn a_settings_error_never_quotes_the_file() {
        for (entry, said) in [
            (
                "pushurl = \"https://bob:hunter2@host/x\"".to_string(),
                "unknown field `pushurl`",
            ),
            (
                "bundle = \"https://bob:hunter2@host/x\"".to_string(),
                "invalid type: string",
            ),
            (
                "push_url = \"https://bob:hunter2@host/x".to_string(),
                "TOML parse error",
            ),
        ] {
            let text = format!("{BASE}[[remote]]\n{UP}\n{entry}\n");
            let line = text.lines().position(|l| l == entry).unwrap() + 1;
            let e = Settings::parse(&text).unwrap_err();
            assert!(!e.contains("hunter2"), "{e}");
            assert!(e.contains(said), "{e}");
            let at = format!("not valid settings: TOML parse error at line {line}, column ");
            assert!(e.starts_with(&at), "{e}");
        }
    }

    /// One repository behind two hosts, or at two paths of one host.
    #[test]
    fn a_push_url_that_is_the_url_at_a_known_second_address_is_refused() {
        for (url, push_url) in [
            (
                "https://github.com/org/repo.git",
                "ssh://git@ssh.github.com:443/org/repo.git",
            ),
            (
                "https://git.example.com/scm/proj/repo.git",
                "ssh://git@git.example.com:7999/proj/repo.git",
            ),
        ] {
            for (a, b) in [(url, push_url), (push_url, url)] {
                let e = with(&format!("url = {a:?}\npush = true\npush_url = {b:?}")).unwrap_err();
                assert!(e.contains("push_url is the same repository as url"), "{e}");
            }
        }
    }

    #[test]
    fn a_push_url_is_read_and_absent_by_default() {
        let s = with(&format!(
            "{UP}\npush_url = \"git@git.example.com:me/repo.git\""
        ))
        .unwrap();
        let r = &s.remotes[0];
        assert_eq!(
            r.push_url.as_deref(),
            Some("git@git.example.com:me/repo.git")
        );
        assert!(r.is_fork());
        assert_eq!(r.test_push_path, None);
        let s = with(UP).unwrap();
        assert_eq!(s.remotes[0].push_url, None);
        // `allow_internal` covers both addresses.
        assert!(with(
            "url = \"https://git.example.com/org/repo.git\"\npush = true\nallow_internal = true\npush_url = \"https://localhost/me/repo.git\""
        )
        .is_ok());
    }

    #[test]
    fn a_push_url_that_is_the_url_in_any_spelling_is_refused() {
        for same in [
            "https://git.example.com/org/repo.git",
            "https://git.example.com/org/repo",
            "https://git.example.com/org/repo.GIT",
            "https://Git.Example.COM/org/repo.git",
            "https://git.example.com./org/repo.git",
            "https://git.example.com:443/org/repo.git",
            "https://me@git.example.com/org/repo.git",
            "ssh://git@git.example.com/org/repo.git",
            "ssh://git@git.example.com:22/org/repo",
            "ssh://git@git.example.com:2222/org/repo.git",
            "git@git.example.com:org/repo.git",
            "git@git.example.com:Org/Repo",
        ] {
            let e = with(&format!("{UP}\npush_url = {same:?}")).unwrap_err();
            assert_eq!(
                e,
                "remote: https://git.example.com/org/repo.git: push_url is the same repository as url: name your own fork, or leave push_url out",
                "{same}"
            );
        }
        // A trailing slash is refused by the remote rule itself.
        let e = with(&format!(
            "{UP}\npush_url = \"https://git.example.com/org/repo.git/\""
        ))
        .unwrap_err();
        assert!(e.contains(": push_url: "), "{e}");
    }

    #[test]
    fn a_push_url_follows_the_rules_of_url() {
        let pass = concat!("https://bob:", "hunter2", "@git.example.com/me/repo.git");
        for bad in [
            pass,
            "file:///srv/git/repo.git",
            "/srv/git/repo.git",
            "--upload-pack=touch",
            "",
            "http://git.example.com/me/repo.git",
            "https://localhost/me/repo.git",
            "https://10.0.0.8/me/repo.git",
        ] {
            let e = with(&format!("{UP}\npush_url = {bad:?}")).unwrap_err();
            assert!(
                e.starts_with("remote: https://git.example.com/org/repo.git: push_url: "),
                "{bad}: {e}"
            );
            assert!(!e.contains("hunter2"), "{e}");
        }
    }

    #[test]
    fn a_push_url_needs_push_and_no_bundle() {
        let e = with("url = \"https://git.example.com/org/repo.git\"\npush = false\npush_url = \"https://git.example.com/me/repo.git\"").unwrap_err();
        assert_eq!(
            e,
            "remote: https://git.example.com/org/repo.git: push_url goes with push = true"
        );
        let e = with(&format!(
            "{UP}\nname = \"repo\"\nbundle = true\npush_url = \"https://git.example.com/me/repo.git\""
        ))
        .unwrap_err();
        assert_eq!(
            e,
            "remote: https://git.example.com/org/repo.git: push_url and bundle = true do not go together"
        );
    }

    #[test]
    fn no_address_is_in_two_entries_in_any_spelling() {
        let two = |a: &str, b: &str| {
            Settings::parse(&format!(
                "{BASE}[[remote]]\npush = true\n{a}\n[[remote]]\npush = true\n{b}\n"
            ))
        };
        let up = "url = \"https://git.example.com/org/repo.git\"";
        let up_fork = "url = \"https://git.example.com/org/repo.git\"\npush_url = \"https://git.example.com/me/repo.git\"";
        // Two entries of one URL in two spellings.
        for b in [
            "url = \"https://git.example.com/org/repo\"",
            "url = \"git@git.example.com:org/repo.git\"",
            "url = \"https://GIT.example.com/org/repo.git\"\npush_url = \"https://git.example.com/me/repo.git\"",
        ] {
            let e = two(up, b).unwrap_err();
            assert!(
                e.ends_with(": url is the same repository as the url of another entry"),
                "{b}: {e}"
            );
        }
        assert!(two(up, up).unwrap_err().ends_with("is listed twice"));
        // A push_url that is another entry's url (either order) or push_url.
        let mine = "url = \"git@git.example.com:me/repo\"";
        let e = two(mine, up_fork).unwrap_err();
        assert_eq!(
            e,
            "remote: https://git.example.com/org/repo.git: push_url is the same repository as the url of another entry"
        );
        let e = two(up_fork, mine).unwrap_err();
        assert_eq!(
            e,
            "remote: git@git.example.com:me/repo: url is the same repository as the push_url of another entry"
        );
        let other = "url = \"https://git.example.com/other/repo.git\"\npush_url = \"ssh://git@git.example.com/me/repo\"";
        let e = two(up_fork, other).unwrap_err();
        assert_eq!(
            e,
            "remote: https://git.example.com/other/repo.git: push_url is the same repository as the push_url of another entry"
        );
        // Different repositories, and two servers on two ports of one host, stay allowed.
        assert!(two(up_fork, "url = \"https://git.example.com/org/two.git\"").is_ok());
        assert!(two(
            "url = \"https://git.example.com:8443/org/repo.git\"",
            "url = \"https://git.example.com:9443/org/repo.git\""
        )
        .is_ok());
    }

    /// `[review] timeout_secs`: 10 minutes by default, 1 to 86400 seconds.
    #[test]
    fn the_review_time_limit_defaults_to_ten_minutes_and_is_bounded() {
        let d = Settings::parse(BASE).unwrap();
        assert_eq!(d.review.timeout, std::time::Duration::from_secs(600));
        assert!(d.review.enabled);
        let s = Settings::parse(&format!("{BASE}[review]\ntimeout_secs = 3\n")).unwrap();
        assert_eq!(s.review.timeout, std::time::Duration::from_secs(3));
        // `[checks]` next to `[review]`.
        let s = Settings::parse(&format!(
            "{BASE}[review]\ntimeout_secs = 3\n[checks]\nrun_secs = 60\n"
        ))
        .unwrap();
        assert_eq!(s.checks.run_secs, 60);
        for bad in ["timeout_secs = 0", "timeout_secs = 86401"] {
            assert!(
                Settings::parse(&format!("{BASE}[review]\n{bad}\n")).is_err(),
                "{bad}"
            );
        }
    }
}

/// `[[remote]] scans` and `[scanners]`.
#[cfg(test)]
mod scanner_settings_tests {
    use super::*;

    const BASE: &str = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";
    const U: &str = "url = \"https://git.example.com/org/repo.git\"\npush = false";

    #[test]
    fn scans_default_on_and_can_be_turned_off() {
        let s = Settings::parse(&format!("{BASE}[[remote]]\n{U}\n")).unwrap();
        assert!(s.remotes[0].scans);
        assert_eq!(s.scanners, ScannerSettings::default());
        let s = Settings::parse(&format!("{BASE}[[remote]]\n{U}\nscans = false\n")).unwrap();
        assert!(!s.remotes[0].scans);
    }

    #[test]
    fn scanner_paths_names_db_and_time_limit() {
        let s = Settings::parse(&format!(
            "{BASE}[scanners]\ngitleaks = \"/opt/bin/gitleaks\"\nosv_scanner = \"osv-scanner\"\nguarddog = \"guarddog\"\nsemgrep = \"opengrep\"\nosv_db = \"/var/cache/osv\"\nrun_secs = 60\n"
        ))
        .unwrap();
        let k = &s.scanners;
        assert_eq!(k.gitleaks.as_deref(), Some(Path::new("/opt/bin/gitleaks")));
        assert_eq!(k.osv_scanner.as_deref(), Some(Path::new("osv-scanner")));
        assert_eq!(k.guarddog.as_deref(), Some(Path::new("guarddog")));
        assert_eq!(k.semgrep.as_deref(), Some(Path::new("opengrep")));
        assert_eq!(k.osv_db.as_deref(), Some(Path::new("/var/cache/osv")));
        assert_eq!(k.run_secs, 60);
        for (bad, want) in [
            ("gitleaks = \"bin/gitleaks\"", "scanners.gitleaks"),
            ("semgrep = \"-x\"", "scanners.semgrep"),
            ("guarddog = \"\"", "scanners.guarddog"),
            ("osv_scanner = \"./osv\"", "scanners.osv_scanner"),
            ("osv_db = \"cache/osv\"", "scanners.osv_db"),
            ("run_secs = 9", "scanners.run_secs"),
            ("run_secs = 3601", "scanners.run_secs"),
            ("trufflehog = \"trufflehog\"", "trufflehog"),
        ] {
            let e = Settings::parse(&format!("{BASE}[scanners]\n{bad}\n")).unwrap_err();
            assert!(e.contains(want), "{bad}: {e}");
        }
    }
}

/// `[[remote]] check` / `check_image` and `[checks]`.
#[cfg(test)]
mod check_settings_tests {
    use super::*;

    const BASE: &str = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";
    const U: &str = "url = \"https://git.example.com/org/repo.git\"\npush = false";
    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn with(entry: &str) -> Result<Settings, String> {
        Settings::parse(&format!("{BASE}[[remote]]\n{U}\n{entry}\n"))
    }

    fn image() -> String {
        format!("registry.example/rust-ci@sha256:{DIGEST}")
    }

    #[test]
    fn a_check_is_a_word_list_with_a_pinned_image() {
        let s = with(&format!(
            "check = [\"cargo\", \"test\", \"--offline\"]\ncheck_image = {:?}",
            image()
        ))
        .unwrap();
        assert_eq!(
            s.remotes[0].check,
            Some(super::super::isolation::CheckCommand {
                image: image(),
                argv: vec!["cargo".into(), "test".into(), "--offline".into()],
            })
        );
        // Absent: no checks run for this remote.
        assert_eq!(with("").unwrap().remotes[0].check, None);
    }

    #[test]
    fn check_and_check_image_go_together() {
        let e = with("check = [\"cargo\", \"test\"]").unwrap_err();
        assert!(e.contains("check and check_image go together"), "{e}");
        assert!(
            e.contains("git.example.com/org/repo.git"),
            "names the remote: {e}"
        );
        let e = with(&format!("check_image = {:?}", image())).unwrap_err();
        assert!(e.contains("check and check_image go together"), "{e}");
    }

    #[test]
    fn the_check_image_must_be_pinned_by_digest() {
        let check = "check = [\"make\", \"test\"]";
        let tag = with(&format!("{check}\ncheck_image = \"rust:1.80\"")).unwrap_err();
        assert!(tag.contains("check_image"), "{tag}");
        assert!(tag.contains("not pinned by digest"), "{tag}");
        assert!(tag.contains("git.example.com/org/repo.git"), "{tag}");
        for bad in [
            "rust@sha256:abc".to_string(),
            format!("rust@sha256:{}", DIGEST.to_uppercase()),
            format!("rust@sha256:{DIGEST}0"),
            format!("-rust@sha256:{DIGEST}"),
            format!("rust x@sha256:{DIGEST}"),
            format!("rust@sha512:{DIGEST}"),
            String::new(),
        ] {
            let e = with(&format!("{check}\ncheck_image = {bad:?}")).unwrap_err();
            assert!(e.contains("check_image"), "{bad}: {e}");
        }
        // A tag together with the digest is what `[isolation] image` accepts too (docker uses
        // the digest; the tag is only a reminder).
        assert!(with(&format!(
            "{check}\ncheck_image = \"rust:1.80@sha256:{DIGEST}\""
        ))
        .is_ok());
    }

    #[test]
    fn a_bad_command_list_is_refused() {
        let img = format!("check_image = {:?}", image());
        for bad in [
            "[]",
            "[\"\"]",
            "[\"cargo\", \"\"]",
            "[\"cargo\", \"te\\u0000st\"]",
            "[\"cargo\", \"test\\nrm\"]",
            "[\"cargo\", \"test\\r\"]",
            "[\"--privileged\"]",
            "[\"-v/:/host\", \"x\"]",
            "\"cargo test\"",
        ] {
            assert!(with(&format!("check = {bad}\n{img}")).is_err(), "{bad}");
        }
        let long = format!("[{:?}]", "x".repeat(4097));
        assert!(with(&format!("check = {long}\n{img}")).is_err());
        let many = format!("[{}]", vec!["\"a\""; 65].join(", "));
        assert!(with(&format!("check = {many}\n{img}")).is_err());
        let most = format!("[{}]", vec!["\"a\""; 64].join(", "));
        assert!(with(&format!("check = {most}\n{img}")).is_ok());
        // Option-looking words after the program are the program's own arguments.
        assert!(with(&format!("check = [\"cargo\", \"--privileged\"]\n{img}")).is_ok());
    }

    #[test]
    fn the_check_limits_default_and_stay_in_their_ranges() {
        let d = Settings::parse(BASE).unwrap().checks;
        assert_eq!(
            d,
            super::super::isolation::CheckLimits {
                cpus: 2,
                memory_mb: 3072,
                pids: 256,
                tmpfs_mb: 512,
                run_secs: 900,
                work_mb: 2048,
            }
        );
        // Unset, `memory_mb` leaves a check room beside a full `/work`.
        let m = |t: &str| Settings::parse(&format!("{BASE}[checks]\n{t}\n")).map(|s| s.checks);
        assert_eq!(m("work_mb = 64").unwrap().memory_mb, 3072);
        assert_eq!(m("work_mb = 8192").unwrap().memory_mb, 9216);
        assert_eq!(m("work_mb = 1047552").unwrap().memory_mb, 1_048_576);
        // Set or derived, `memory_mb` at or below `work_mb` is refused at start.
        for bad in [
            "work_mb = 1048576",
            "memory_mb = 2048",
            "memory_mb = 4096\nwork_mb = 4096",
            "memory_mb = 1024\nwork_mb = 2048",
        ] {
            let e = m(bad).unwrap_err();
            assert!(
                e.contains("checks.memory_mb") && e.contains("must be above checks.work_mb"),
                "{bad}: {e}"
            );
        }
        assert_eq!(m("memory_mb = 2049").unwrap().memory_mb, 2049);
        let s = Settings::parse(&format!(
            "{BASE}[checks]\ncpus = 4\nmemory_mb = 512\npids = 64\ntmpfs_mb = 16\nrun_secs = 3600\nwork_mb = 64\n"
        ))
        .unwrap()
        .checks;
        assert_eq!(
            (
                s.cpus,
                s.memory_mb,
                s.pids,
                s.tmpfs_mb,
                s.run_secs,
                s.work_mb
            ),
            (4, 512, 64, 16, 3600, 64)
        );
        assert!(Settings::parse(&format!(
            "{BASE}[checks]\nmemory_mb = 1048576\nwork_mb = 1048575\n"
        ))
        .is_ok());
        for (bad, key) in [
            ("cpus = 0", "checks.cpus"),
            ("cpus = 257", "checks.cpus"),
            ("memory_mb = 255", "checks.memory_mb"),
            ("pids = 31", "checks.pids"),
            ("tmpfs_mb = 15", "checks.tmpfs_mb"),
            ("tmpfs_mb = 65537", "checks.tmpfs_mb"),
            ("run_secs = 9", "checks.run_secs"),
            ("run_secs = 3601", "checks.run_secs"),
            ("work_mb = 63", "checks.work_mb"),
            ("work_mb = 1048577", "checks.work_mb"),
        ] {
            let e = Settings::parse(&format!("{BASE}[checks]\n{bad}\n")).unwrap_err();
            assert!(e.contains(key), "{bad}: {e}");
        }
        assert!(Settings::parse(&format!("{BASE}[checks]\nrun_secs = 10\n")).is_ok());
        // Unknown keys are refused, as in every table.
        for bad in ["network = \"host\"", "image = \"x\"", "home_mb = 64"] {
            assert!(
                Settings::parse(&format!("{BASE}[checks]\n{bad}\n")).is_err(),
                "{bad}"
            );
        }
    }
}

#[cfg(test)]
mod isolation_settings_tests {
    use super::*;

    const BASE: &str = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";

    /// `transport` and `gate_image`.
    #[test]
    fn the_transport_and_gate_image_are_checked() {
        use crate::runner::isolation::TransportKind;
        let digest = "0123456789abcdef".repeat(4);
        let with = |t: &str| Settings::parse(&format!("{BASE}\n[isolation]\n{t}\n"));
        let d = Settings::parse(BASE).unwrap().workers.isolation;
        let here = if cfg!(target_os = "macos") {
            TransportKind::Tcp
        } else {
            TransportKind::Unix
        };
        assert_eq!(d.transport, here);
        assert_eq!(d.gate_image, None);
        // `tcp` needs Docker Desktop's loopback forwarding: macOS only.
        if cfg!(target_os = "macos") {
            assert_eq!(
                with("transport = \"tcp\"")
                    .unwrap()
                    .workers
                    .isolation
                    .transport,
                TransportKind::Tcp
            );
        } else {
            let e = with("transport = \"tcp\"").unwrap_err();
            assert!(e.contains("macOS only") && e.contains("\"unix\""), "{e}");
        }
        // Both platforms' answers, on any platform.
        assert_eq!(transport_of(Some("tcp"), true), Ok(TransportKind::Tcp));
        let e = transport_of(Some(" tcp "), false).unwrap_err();
        assert!(
            e.contains("macOS only") && e.contains("host.docker.internal"),
            "{e}"
        );
        assert_eq!(transport_of(Some("unix"), false), Ok(TransportKind::Unix));
        assert_eq!(transport_of(Some("unix"), true), Ok(TransportKind::Unix));
        assert_eq!(
            with("transport = \"unix\"")
                .unwrap()
                .workers
                .isolation
                .transport,
            TransportKind::Unix
        );
        let e = with("transport = \"host\"").unwrap_err();
        assert!(e.contains("isolation.transport"), "{e}");
        let g = with(&format!("gate_image = \"alpine/socat@sha256:{digest}\""))
            .unwrap()
            .workers
            .isolation;
        assert_eq!(
            g.gate_image.as_deref(),
            Some(format!("alpine/socat@sha256:{digest}").as_str())
        );
        let e = with("gate_image = \"alpine/socat:latest\"").unwrap_err();
        assert!(
            e.contains("isolation.gate_image") && e.contains("pinned"),
            "{e}"
        );
    }

    /// `[isolation]`.
    #[test]
    fn isolation_defaults_to_host_and_container_mode_needs_a_pinned_image() {
        use crate::runner::isolation::{IsolationSettings, Mode};
        let s = Settings::parse(BASE).unwrap();
        assert_eq!(s.workers.isolation, IsolationSettings::default());
        assert_eq!(s.workers.isolation.mode, Mode::Host);
        let digest = "0123456789abcdef".repeat(4);
        // Container mode needs the egress key (a fake variable name).
        let with = |t: &str| {
            Settings::parse(&format!(
                "{BASE}\n[isolation]\n{t}\n[egress]\ncredential = \"api_key\"\napi_key_env = \"COSMEA_TEST_FAKE_KEY\"\n"
            ))
        };
        let c = with(&format!(
            "mode = \"container\"\nimage = \"ghcr.io/x/w@sha256:{digest}\"\ncpus = 4\nmemory_mb = 2048\npids = 128\ndocker = \"/usr/local/bin/podman\""
        ))
        .unwrap();
        let i = &c.workers.isolation;
        assert_eq!(i.mode, Mode::Container);
        assert_eq!((i.cpus, i.memory_mb, i.pids), (4, 2048, 128));
        assert_eq!(i.docker, PathBuf::from("/usr/local/bin/podman"));
        assert_eq!((i.tmp_mb, i.home_mb, i.cache_mb), (1024, 512, 1024));
        assert!(!i.allow_unreleased_image);
        // The cache volume's size, set or refused at parse.
        let set = with(&format!(
            "mode = \"container\"\nimage = \"ghcr.io/x/w@sha256:{digest}\"\ncache_mb = 256"
        ))
        .unwrap();
        assert_eq!(set.workers.isolation.cache_mb, 256);
        for (bad, said) in [
            ("cache_mb = 0", "cache_mb"),
            ("cache_mb = 15", "cache_mb"),
            ("cache_mb = 65537", "cache_mb"),
            // Refused by the TOML parser, which says the line.
            ("cache_mb = -1", "at line 7, column 12\n"),
        ] {
            let e = with(&format!("mode = \"host\"\n{bad}")).unwrap_err();
            assert!(e.contains(said), "{bad}: {e}");
        }
        let dev = with(&format!(
            "mode = \"container\"\nimage = \"ghcr.io/x/w@sha256:{digest}\"\nallow_unreleased_image = true"
        ))
        .unwrap();
        assert!(dev.workers.isolation.allow_unreleased_image);
        // The old switch's name is an unknown field now.
        let e = with(&format!(
            "mode = \"container\"\nimage = \"ghcr.io/x/w@sha256:{digest}\"\nallow_without_transport = true"
        ))
        .unwrap_err();
        assert!(
            e.contains("unknown field") && e.contains("allow_without_transport"),
            "{e}"
        );
        let e = with("mode = \"container\"").unwrap_err();
        assert!(e.contains("needs isolation.image"), "{e}");
        let e = with("mode = \"container\"\nimage = \"ghcr.io/x/w:latest\"").unwrap_err();
        assert!(e.contains("not pinned by digest"), "{e}");
        let e = with("mode = \"vm\"").unwrap_err();
        assert!(e.contains("host or container"), "{e}");
        let e = with("mode = \"host\"\ncpus = 0").unwrap_err();
        assert!(e.contains("isolation.cpus: 1 to 256"), "{e}");
        let e = with("docker = \"bin/docker\"").unwrap_err();
        assert!(e.contains("isolation.docker"), "{e}");
        assert!(with("network = \"host\"").is_err());
        assert_eq!(
            with("mode = \"host\"").unwrap().workers.isolation.mode,
            Mode::Host
        );
    }

    #[test]
    fn accept_defaults_to_own_tasks_only_and_refuses_unclear_values() {
        const B: &str = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";
        let with = |t: &str| Settings::parse(&format!("{B}[accept]\n{t}\n"));
        // No table and an empty one: nothing foreign.
        assert_eq!(Settings::parse(B).unwrap().accept, Accept::default());
        assert_eq!(with("").unwrap().accept, Accept::default());
        assert_eq!(with("scope = \"own\"").unwrap().accept, Accept::default());
        let a = with(
            "scope = \"any\"\nclasses = [\"read\", \"code\"]\nsame_company = true\ndaily_max_tokens = 5000\ndaily_max_cost_usd = 2.5",
        )
        .unwrap()
        .accept;
        assert_eq!(
            a,
            Accept {
                any: true,
                read: true,
                code: true,
                same_company: true,
                daily_max_tokens: Some(5000),
                daily_max_cost_micros: Some(2_500_000),
                container: false,
                tools: Default::default(),
            }
        );
        for (t, want) in [
            ("scope = \"all\"", "accept.scope \"all\": own or any"),
            ("scope = \"group:x\"", "own or any"),
            (
                "classes = [\"read\"]",
                "accept.classes is set while accept.scope = \"own\"",
            ),
            ("same_company = true", "accept.same_company is set while"),
            (
                "daily_max_tokens = 5",
                "accept.daily_max_tokens is set while",
            ),
            (
                "daily_max_cost_usd = 1.0",
                "accept.daily_max_cost_usd is set while",
            ),
            ("scope = \"any\"", "needs accept.classes"),
            ("scope = \"any\"\nclasses = []", "needs accept.classes"),
            (
                "scope = \"any\"\nclasses = [\"secrets\"]",
                "secrets is never accepted",
            ),
            ("scope = \"any\"\nclasses = [\"write\"]", "read or code"),
            (
                "scope = \"any\"\nclasses = [\"read\", \"read\"]",
                "listed twice",
            ),
            (
                "scope = \"any\"\nclasses = [\"read\"]\ndaily_max_tokens = 0",
                "daily_max_tokens: 1 to",
            ),
            (
                "scope = \"any\"\nclasses = [\"read\"]\ndaily_max_cost_usd = 0.0",
                "dollars above 0",
            ),
            (
                "scope = \"any\"\nclasses = [\"read\"]\ndaily_max_cost_usd = nan",
                "dollars above 0",
            ),
            (
                "scope = \"any\"\nclasses = [\"read\"]\ndaily_max_cost_usd = 1e7",
                "dollars above 0",
            ),
            (
                "scope = \"any\"\nclasses = [\"read\"]\ndaily_max_cost_usd = 0.0000001",
                "whole micro-dollars",
            ),
            (
                "scope = \"any\"\nclasses = [\"read\"]\nplan = \"team\"",
                "unknown field",
            ),
        ] {
            let e = with(t).unwrap_err();
            assert!(e.contains(want), "{t}: {e}");
        }
    }

    /// `[accept.tools]`: absolute paths, known keys, only with the class
    /// `code`, never inside `work_dir` or a repository checkout.
    #[test]
    fn accept_tools_are_absolute_known_and_outside_work_and_checkouts() {
        const B: &str = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\nwork_dir = \"/srv/cosmea/work\"\n[[repositories]]\nname = \"r\"\npath = \"/home/u/src/r\"\n";
        const ANY: &str = "[accept]\nscope = \"any\"\nclasses = [\"code\"]\n";
        let with = |t: &str| Settings::parse(&format!("{B}{ANY}[accept.tools]\n{t}\n"));
        let a = with("rustfmt = \"/opt/rust/bin/rustfmt\"\nruff = \"/usr/bin/ruff\"\ngofmt = \"/usr/local/go/bin/gofmt\"\nshellcheck = \"/usr/bin/shellcheck\"")
            .unwrap()
            .accept;
        assert_eq!(
            a.tools,
            crate::runner::safe_tools::SafeTools {
                rustfmt: Some("/opt/rust/bin/rustfmt".into()),
                gofmt: Some("/usr/local/go/bin/gofmt".into()),
                ruff: Some("/usr/bin/ruff".into()),
                shellcheck: Some("/usr/bin/shellcheck".into()),
            }
        );
        // An empty table offers nothing; no table neither.
        assert_eq!(with("").unwrap().accept.tools, Default::default());
        for (t, want) in [
            (
                "ruff = \"ruff\"",
                "accept.tools.ruff ruff: an absolute path",
            ),
            ("ruff = \"./bin/ruff\"", "an absolute path"),
            ("rustfmt = \"/usr/../srv/rustfmt\"", "an absolute path"),
            (
                "rustfmt = \"/srv/cosmea/work/rustfmt\"",
                "inside the work folder",
            ),
            (
                "shellcheck = \"/srv/cosmea/work/cache/x/shellcheck\"",
                "inside the work folder",
            ),
            (
                "ruff = \"/home/u/src/r/.venv/bin/ruff\"",
                "inside the work folder or a repository checkout",
            ),
            ("clang_format = \"/usr/bin/clang-format\"", "unknown field"),
            ("ruff = 5", "invalid type"),
        ] {
            let e = with(t).unwrap_err();
            assert!(e.contains(want), "{t}: {e}");
        }
        // Only for write-only jobs: scope any with the class code.
        let e = Settings::parse(&format!(
            "{B}[accept]\n[accept.tools]\nruff = \"/usr/bin/ruff\"\n"
        ))
        .unwrap_err();
        assert!(
            e.contains("accept.tools is set while accept.scope = \"own\""),
            "{e}"
        );
        let e = Settings::parse(&format!("{B}[accept]\nscope = \"any\"\nclasses = [\"read\"]\n[accept.tools]\nruff = \"/usr/bin/ruff\"\n"))
            .unwrap_err();
        assert!(e.contains("without the class \"code\""), "{e}");
    }
}

#[cfg(test)]
mod egress_settings_tests {
    use super::*;

    const BASE: &str = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";

    fn container() -> String {
        let digest = "0123456789abcdef".repeat(4);
        format!("[isolation]\nmode = \"container\"\nimage = \"ghcr.io/x/w@sha256:{digest}\"\n")
    }

    fn egress(text: &str, container_mode: bool) -> Result<EgressSettings, String> {
        let iso = if container_mode {
            container()
        } else {
            String::new()
        };
        Settings::parse(&format!("{BASE}{iso}[egress]\n{text}\n")).map(|s| s.workers.egress)
    }

    #[test]
    fn no_table_is_no_credential_and_the_default_upstream() {
        let e = Settings::parse(BASE).unwrap().workers.egress;
        assert_eq!(e, EgressSettings::default());
        assert_eq!(e.upstream, "https://api.anthropic.com");
        assert_eq!(e.credential, None);
        // Container mode needs an API key (no table, or a table without a
        // credential, is refused with the plain text).
        assert_eq!(
            Settings::parse(&format!("{BASE}{}", container())).unwrap_err(),
            API_KEY_NEEDED_IN_CONTAINER
        );
        assert_eq!(
            egress("upstream = \"https://api.anthropic.com\"", true).unwrap_err(),
            API_KEY_NEEDED_IN_CONTAINER
        );
        assert!(egress("upstream = \"https://api.anthropic.com\"", false).is_ok());
    }

    #[test]
    fn an_api_key_from_a_file_or_a_variable() {
        for mode in [false, true] {
            let e = egress(
                "credential = \"api_key\"\napi_key_file = \"/home/me/key\"",
                mode,
            )
            .unwrap();
            assert_eq!(e.credential, Some(CredentialKind::ApiKey));
            assert_eq!(e.key, Some(KeySource::File("/home/me/key".into())));
            let e = egress(
                "credential = \"api_key\"\napi_key_env = \"COSMEA_MODEL_API_KEY\"\nupstream = \"http://127.0.0.1:8080\"",
                mode,
            )
            .unwrap();
            assert_eq!(e.key, Some(KeySource::Env("COSMEA_MODEL_API_KEY".into())));
            assert_eq!(e.upstream, "http://127.0.0.1:8080");
        }
        for (bad, want) in [
            ("credential = \"api_key\"", "needs egress.api_key_file"),
            (
                "credential = \"api_key\"\napi_key_file = \"/k\"\napi_key_env = \"K\"",
                "not both",
            ),
            (
                "credential = \"api_key\"\napi_key_file = \"key.txt\"",
                "absolute path",
            ),
            (
                "credential = \"api_key\"\napi_key_env = \"lower-case\"",
                "variable name",
            ),
            ("api_key_file = \"/k\"", "go with credential"),
            ("credential = \"token\"", "api_key, cloud or subscription"),
            (
                "credential = \"api_key\"\napi_key = \"test-key-not-real\"",
                "unknown field",
            ),
            ("upstream = \"http://api.anthropic.com\"", "loopback"),
            ("upstream = \"http://localhost:8080\"", "loopback"),
            (
                "upstream = \"https://api.anthropic.com/v1\"",
                "no user, path",
            ),
            (
                "upstream = \"https://u:p@api.anthropic.com\"",
                "no user, path",
            ),
            (
                "upstream = \"https://api.anthropic.com/?x=1\"",
                "no user, path",
            ),
            ("upstream = \"ftp://api.anthropic.com\"", "https"),
            ("upstream = \"not a url\"", "not a URL"),
        ] {
            let e = egress(bad, false).unwrap_err();
            assert!(e.contains(want), "{bad}: {e}");
        }
    }

    #[test]
    fn subscription_and_cloud_are_refused_in_container_mode_only() {
        assert_eq!(
            egress("credential = \"subscription\"", false)
                .unwrap()
                .credential,
            Some(CredentialKind::Subscription)
        );
        assert_eq!(
            egress("credential = \"cloud\"", false).unwrap().credential,
            Some(CredentialKind::Cloud)
        );
        assert_eq!(
            egress("credential = \"subscription\"", true).unwrap_err(),
            "container mode needs an API key or cloud credential; a subscription sign-in cannot be kept outside the container"
        );
        assert_eq!(
            egress("credential = \"cloud\"", true).unwrap_err(),
            "cloud credentials in container mode are not built yet (needs per-provider signing)"
        );
    }
}
