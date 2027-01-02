//! `cosmea runner`: the program that watches the board for this computer. It decides which
//! tasks it would take and, with workers on ([`Runner::enable_work`]),
//! runs agent workers on them, up to `pool_max` at once per product: [`job`],
//! [`worker`], [`worker_api`], [`brief`], [`pool`], [`lease`].
//!
//! - [`settings`]: `runner.toml`; [`matching`]: the pure decision; [`presence`]: the reports
//!   to the server; [`sse`]: the change stream's frames; [`log`]: the log lines.
//! - [`Runner::run`] follows the board: it reads the change head, lists the open tasks of the
//!   watched teams, then follows `/v1/stream` with `Last-Event-ID` resume. A `reset` event
//!   re-lists. No bytes for [`Timing::stream_idle`] (the server sends a heartbeat every 20 s)
//!   reconnects. While the stream is down it polls `/v1/changes` every
//!   `poll_interval_secs` (5-10 s) and tries the stream again after a backoff with jitter.
//! - `control` (Unix only): one runner per credentials directory and server (a lock file),
//!   `status` and `stop` through a Unix socket only this user can open.
//!
//! The access token is used only in the `Authorization` header; it is never logged (the log
//! also redacts it if a server echoes it back), printed, put in argv or the environment of
//! anything, or written anywhere but the credentials file (which this module only reads).

#[cfg(unix)]
pub mod answers;
#[cfg(unix)]
pub mod approvals;
pub mod brief;
// The issuer's runner runs checks of checkpoints in containers.
#[cfg(unix)]
pub mod checks;
// Used by the executor's job and the issuer's relay.
#[cfg(unix)]
pub mod bundle;
pub mod isolation;
#[cfg(unix)]
pub mod job;
#[cfg(unix)]
pub mod lease;
#[cfg(unix)]
pub mod local;
pub mod log;
pub mod marks;
pub mod matching;
pub mod plan;
#[cfg(unix)]
pub mod pool;
pub mod presence;
pub mod profile;
// The issuer's relay of its own write-only tasks.
#[cfg(unix)]
pub mod relay;
// The issuer's security review of returned work.
pub mod remote;
#[cfg(unix)]
pub mod review;
// Outside scanners read returned work before it lands.
#[cfg(unix)]
pub mod scanners;
// `cosmea runner service` (a launchd agent or a systemd user unit).
#[cfg(unix)]
pub mod service;
// The executor's safe tool list (`check_files` of a write-only job).
pub mod safe_tools;
pub mod settings;
pub mod sse;
pub mod task_path;
// A container worker's egress proxy that holds the model key.
#[cfg(unix)]
pub mod egress;
// A container worker's listener, gate container and run volume.
#[cfg(unix)]
pub mod transport;
pub mod usage;
#[cfg(unix)]
pub mod worker;
#[cfg(unix)]
pub mod worker_api;

#[cfg(unix)]
pub mod control;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::sync::watch;

use crate::api::{explain, Api, Reply};
use crate::Token;
use log::Log;
use matching::{Decision, Serves, TaskView};
use settings::Settings;

/// Most tasks read per team listing (the store's page size).
pub const LIST_LIMIT: u32 = 500;
/// Most change pages read in one poll (500 rows each).
pub const MAX_PAGES_PER_POLL: usize = 20;
/// Change kinds after which other tasks of the team may have become ready (a dependency was
/// met) or gone: the team is listed again.
pub const RELIST_KINDS: [&str; 5] = [
    "task.done",
    "task.approve",
    "task.cancel",
    "task.dep_remove",
    "task.reopen",
];

/// How often things happen.
#[derive(Debug, Clone)]
pub struct Timing {
    pub poll: Duration,
    pub presence: Duration,
    /// No byte from the stream for this long: reconnect (server heartbeat: 20 s).
    pub stream_idle: Duration,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// A stream that stayed up this long resets the backoff.
    pub stream_healthy_after: Duration,
}

impl Timing {
    pub fn from_settings(s: &Settings) -> Timing {
        Timing {
            poll: Duration::from_secs(s.poll_interval_secs),
            presence: Duration::from_secs(s.presence_interval_secs),
            stream_idle: Duration::from_secs(45),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            stream_healthy_after: Duration::from_secs(10),
        }
    }
}

/// Whether git here is new enough for `git` workspaces; logged when not.
fn git_serves_remotes(log: &Log) -> bool {
    match remote::git_version() {
        Some(v) if v >= remote::MIN_GIT => true,
        v => {
            log.error(format!(
                "git {} is older than {}.{} (or did not run): tasks with a git or fork workspace are not taken",
                v.map(|(a, b)| format!("{a}.{b}")).unwrap_or_else(|| "?".into()),
                remote::MIN_GIT.0,
                remote::MIN_GIT.1
            ));
            false
        }
    }
}

/// What `cosmea runner status` shows.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub pid: u32,
    pub server: String,
    pub runner: String,
    pub account: String,
    pub started_at: String,
    /// `starting`, `stream` (following the change stream) or `polling`.
    pub mode: String,
    pub cursor: i64,
    pub teams: Vec<String>,
    /// `team#n` of every task it would take now.
    pub would_take: Vec<String>,
    /// The open tasks it does not take and why, by team and number: the first
    /// [`MAX_NOT_TAKING`]. Older runners do not send it.
    pub not_taking: Vec<NotTaking>,
    /// How many open tasks it does not take, those left out of `not_taking` too.
    pub not_taking_count: usize,
    pub last_change_at: Option<String>,
    pub presence_at: Option<String>,
    /// The pool (None while workers are off).
    pub pool: Option<PoolStatus>,
    /// One entry per open pool slot, by id: idle, or its worker and task.
    pub workers: Vec<WorkerStatus>,
    /// Tokens, cost and tasks since the runner started (every slot together).
    pub totals: usage::Totals,
    /// The same per pool slot (shown on each worker's entry; not sent as such).
    #[serde(skip)]
    pub slot_totals: std::collections::BTreeMap<u32, usage::Totals>,
    /// `team#n` of the tasks the runner before this one held, released at start
    /// with `runner restarted`, and of those dropped locally (no longer held by this runner).
    pub handed_back: Vec<String>,
    pub dropped_at_start: Vec<String>,
    /// `team#n` of lease files of teams no longer in the settings (not handed back).
    pub lease_files_other_teams: Vec<String>,
    /// `container` once the docker CLI answered at start for a product whose
    /// workers run in containers (presence declares it); None: on the host.
    #[serde(skip)]
    pub isolation: Option<String>,
    /// Workers were set up but this runner takes no work (container
    /// mode without a released worker image): presence reports a pool of 0.
    #[serde(skip)]
    pub work_refused: bool,
    /// What the cleanup of finished work did, and the tampered worktrees kept.
    pub cleanup: CleanupStatus,
    /// The remotes served (the settings' allowlist), their mirrors' sizes and the
    /// last fetch and push of each (fixed words only; there is no credential in a URL).
    pub remotes: Vec<RemoteStatus>,
    pub mirrors_removed: u64,
    /// The plan kind, what is taken from other accounts and why not.
    pub accepts: AcceptStatus,
    /// What is taken from other accounts now (presence and matching follow).
    #[serde(skip)]
    pub foreign: matching::Foreign,
    #[serde(skip)]
    pub plan: Option<plan::PlanKind>,
    /// The `accepts` value of the last presence report the server
    /// acknowledged (None: none acknowledged yet; `Some(None)`: one without `accepts`).
    #[serde(skip)]
    pub accepts_acked: Option<Option<serde_json::Value>>,
    /// The bundle relay's last export and landing per task (fixed words).
    pub relay: Vec<RelayStatus>,
    /// Results held for a person of this account (from the relay's state
    /// file, so a restart still counts them).
    pub relay_held: usize,
    /// Why the bundle relay stopped at start (its state file cannot be
    /// read); None while it runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_off: Option<String>,
    /// Whether the server refuses this client as too old, read when asked for.
    pub client_version: ClientVersion,
}

/// The most entries of [`Status::not_taking`]: the whole answer must stay below what
/// [`control::ask`] reads.
pub const MAX_NOT_TAKING: usize = 500;

/// An open task this runner does not take. It holds no title and no body: those are
/// other accounts' words.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NotTaking {
    /// `team#n`.
    pub task: String,
    /// [`matching::SkipCode::name`].
    pub reason: &'static str,
    /// What the reason is about ([`matching::Skip::value`]): a type, a product, a repository, …
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// The numbers of the tasks it waits on (reason `waiting_on` only).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting_on: Vec<i64>,
}

/// The skipped tasks of `decisions` for the status, by team and number: the first
/// [`MAX_NOT_TAKING`], and how many there are.
fn not_taking(decisions: &HashMap<(String, i64), Decision>) -> (Vec<NotTaking>, usize) {
    let mut skipped: Vec<(&(String, i64), &matching::Skip)> = decisions
        .iter()
        .filter_map(|(k, d)| d.as_ref().err().map(|why| (k, why)))
        .collect();
    skipped.sort_by_key(|(k, _)| *k);
    let count = skipped.len();
    let list = skipped
        .into_iter()
        .take(MAX_NOT_TAKING)
        .map(|((team, seq), why)| NotTaking {
            task: format!("{team}#{seq}"),
            reason: why.code().name(),
            value: why.value(),
            waiting_on: why.waiting_on(),
        })
        .collect();
    (list, count)
}

/// `clientVersion` of the status: `{"state": "ok" | "too_old", "version",
/// "minimum", "since"}` (the last two null unless too old). It looks at the runner's request
/// gate, so it is never out of date.
#[derive(Debug, Clone, Default)]
pub struct ClientVersion(crate::api::Gate);

impl Serialize for ClientVersion {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let old = self.0.too_old();
        let since = old.as_ref().map(|o| {
            let d = o
                .since
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            log::utc(d.as_secs() as i64, d.subsec_millis())
        });
        serde_json::json!({
            "state": if old.is_some() { "too_old" } else { "ok" },
            "version": crate::api::VERSION,
            "minimum": old.and_then(|o| o.minimum),
            "since": since,
        })
        .serialize(s)
    }
}

/// One task's last relay step in the status.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RelayStatus {
    /// `team#n`.
    pub task: String,
    /// `export` or `landing`.
    pub step: String,
    /// `exported`, `refused` or `landed`; also `held`, `dropped`, and for the step
    /// `review` the verdict (`pass`, `doubt`, `fail`).
    pub result: String,
    pub at: String,
    /// The review's tokens (every model together), when it reported any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<i64>,
}

/// Other accounts' tasks in the status (fixed words only: never the output of
/// `claude auth status`).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AcceptStatus {
    /// `api_key`, `cloud`, `company`, `consumer`; None: not read (`[accept]` takes no other
    /// account's task, so it is not needed).
    pub plan_kind: Option<String>,
    /// How the plan kind was read.
    pub plan_read: Option<String>,
    /// What is taken from other accounts, in words.
    pub takes: String,
    /// What the settings ask for and is not taken, with why.
    pub not_taken: Vec<String>,
}

impl AcceptStatus {
    /// From the settings and the policy (pure).
    pub fn of(
        a: &settings::Accept,
        f: &matching::Foreign,
        read: Option<plan::PlanRead>,
    ) -> AcceptStatus {
        let takes = if !a.any {
            "own account's tasks only ([accept] scope = \"own\")".to_string()
        } else if !f.any() {
            "own account's tasks only".to_string()
        } else {
            let mut c = Vec::new();
            if f.read {
                c.push("read (workspace none)");
            }
            if f.code {
                c.push("code (write-only, workspace bundle)");
            }
            format!(
                "other accounts' {}{}",
                c.join(" and "),
                if f.company_only {
                    ", same company only"
                } else {
                    ""
                }
            )
        };
        let mut not_taken: Vec<String> = f.refused.iter().cloned().collect();
        not_taken.extend(f.notes.iter().cloned());
        AcceptStatus {
            plan_kind: read.map(|r| r.kind.name().to_string()),
            plan_read: read.map(|r| r.how.to_string()),
            takes,
            not_taken,
        }
    }
}

/// The program asked for the sign-in: `[claude] command`, else `claude`
/// looked up in the allow-listed `PATH` (as for the worker).
fn plan_command(settings: &Settings) -> std::path::PathBuf {
    settings
        .workers
        .claude_command
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("claude"))
}

/// The `accepts` presence sends for the policy in the status now.
fn expected_accepts(status: &SharedStatus) -> Option<serde_json::Value> {
    let st = status.lock().unwrap_or_else(|e| e.into_inner());
    presence::accepts_of(&st.foreign, st.plan, presence::SERVER_HAS_COMPANY_FIELDS).0
}

/// Wait (polling) until the server acknowledged a presence report
/// carrying `want` as `accepts`; false after `limit`.
async fn wait_acked(
    status: &SharedStatus,
    want: &Option<serde_json::Value>,
    limit: std::time::Duration,
) -> bool {
    let end = tokio::time::Instant::now() + limit;
    loop {
        let acked = status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accepts_acked
            .clone();
        if want.is_some() && acked.as_ref() == Some(want) {
            return true;
        }
        if tokio::time::Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Read the sign-in off the runtime thread and apply it ([`apply_plan`]);
/// the policy now in the status.
async fn read_plan(
    accept: &settings::Accept,
    cmd: std::path::PathBuf,
    status: &SharedStatus,
    log: &Log,
) -> matching::Foreign {
    let read = tokio::task::spawn_blocking(move || plan::read(&cmd))
        .await
        .unwrap_or(plan::PlanRead {
            kind: plan::PlanKind::Consumer,
            how: "it could not be run",
        });
    apply_plan(accept, read, status, log);
    status
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .foreign
        .clone()
}

/// A new plan read: the policy and the status from it; logged when what is
/// taken changes (never the program's output). True when the policy changed.
fn apply_plan(
    accept: &settings::Accept,
    read: plan::PlanRead,
    status: &SharedStatus,
    log: &Log,
) -> bool {
    let f = matching::foreign_policy(
        accept,
        Some(read.kind),
        presence::SERVER_HAS_COMPANY_FIELDS,
        matching::BUNDLE_JOBS_BUILT,
        cfg!(windows),
    );
    let a = AcceptStatus::of(accept, &f, Some(read));
    let mut st = status.lock().unwrap_or_else(|e| e.into_inner());
    let changed = st.foreign != f || st.plan != Some(read.kind);
    if changed {
        log.info(format!(
            "model sign-in kind: {} (claude auth status: {}); takes {}",
            read.kind.name(),
            read.how,
            a.takes
        ));
        for n in &a.not_taken {
            log.info(format!("other accounts' tasks: {n}"));
        }
    }
    st.foreign = f;
    st.plan = Some(read.kind);
    st.accepts = a;
    changed
}

/// One allowlisted remote in the status.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteStatus {
    pub url: String,
    /// Where `fork` tasks of `url` are pushed (left out for an entry that serves `git` tasks).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_url: Option<String>,
    pub name: Option<String>,
    pub push: bool,
    /// This runner relays its account's bundle tasks for this remote
    /// (`bundle = true`; landing is local).
    pub bundle: bool,
    /// Bytes of its mirror (None: no mirror yet).
    pub mirror_bytes: Option<u64>,
    pub last_fetch: Option<NetResult>,
    pub last_push: Option<NetResult>,
}

/// When a network git call ended and how: `ok`, `ref missing`, `timed out`, `too large`,
/// `failed`, or `failed at pushUrl` (a fetch of a checkpoint from the row's `push_url`).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NetResult {
    pub at: String,
    pub result: String,
}

/// What the cleanup of finished work did since the start.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CleanupStatus {
    pub worktrees_removed: u64,
    pub branches_deleted: u64,
    /// Branches kept because they are the only copy of the work (not merged, not pushed).
    pub branches_kept: u64,
    pub tampered_removed: u64,
    /// Tampered worktrees kept for inspection, oldest first.
    pub tampered: Vec<TamperedStatus>,
    /// Branches of finished tasks kept as the only copy of their work (worktree removed),
    /// oldest first: a person deletes them when no longer wanted.
    pub kept_branches: Vec<KeptStatus>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct KeptStatus {
    pub task: String,
    pub branch: String,
    pub age_secs: u64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TamperedStatus {
    pub task: String,
    pub age_secs: u64,
}

/// The pool's numbers.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PoolStatus {
    pub min: u32,
    pub max: u32,
    pub idle: u32,
    pub busy: u32,
    /// The suggested `pool_max` from cores and free memory (never applied by itself).
    pub suggested_max: u32,
    pub suggestion: String,
    /// Products at their usage limit: no tasks are taken for them until `until`.
    pub limited: Vec<LimitedStatus>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LimitedStatus {
    pub product: String,
    /// UTC time and the same in Unix seconds.
    pub until: String,
    pub until_unix: i64,
}

/// What `cosmea runner status` shows about one worker (one pool slot).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkerStatus {
    /// The slot's number (stable while it is open).
    pub id: u32,
    /// `idle`, `claiming`, `preparing`, `working`, `submitting`, `stopping`, and
    /// `waiting_answer` (the worker asked a question and waits, still started, for its answer).
    pub state: String,
    /// `team#n` while it has a task.
    pub task: Option<String>,
    /// Since when it is idle, or since when it has its task.
    pub since: String,
    pub product: String,
    pub branch: Option<String>,
    pub worktree: Option<String>,
    /// The task's workspace kind (`local`, `git`, `none`) once its run prepares it
    /// (absent before, so the key list of an idle worker is as it was).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The worker's permission profile.
    pub profile: Option<profile::ProfileSummary>,
    /// Automatic refusals and allowed calls so far.
    pub refused: u64,
    pub allowed: u64,
    /// What the current task has used so far and its limits (null while idle or
    /// before its worker started).
    pub usage: Option<usage::TaskUsage>,
    /// Everything this slot did since the runner started.
    pub totals: usage::Totals,
    /// The current attempt's checkpoints (null before the first).
    pub checkpoints: Option<CheckpointStatus>,
    /// The attempt number whose checkpoint this attempt continues (its worktree
    /// started at that commit).
    pub continued_from: Option<i64>,
    /// The question the worker waits on (null when it waits on none).
    pub question: Option<QuestionStatus>,
    /// The approval request the worker waits on (null when it waits on none).
    pub approval: Option<ApprovalStatus>,
}

/// What `cosmea runner status` shows about a worker waiting for an answer.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuestionStatus {
    /// The board's question id.
    pub id: i64,
    /// Since when the worker waits (RFC 3339, UTC).
    pub waiting_since: String,
    /// The runner's answer wait (`answer_wait_secs`), the question's timeout on the board.
    pub wait_secs: u64,
}

/// What `cosmea runner status` shows about a worker waiting for an approval.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalStatus {
    /// The board's request id.
    pub id: i64,
    /// `low` or `high` (the server's class of the rule).
    pub risk: String,
    /// The rule that refused the action.
    pub rule: String,
    /// Since when the worker waits (RFC 3339, UTC).
    pub waiting_since: String,
    /// The request's timeout on the board (`answer_wait_secs`).
    pub wait_secs: u64,
}

/// What `cosmea runner status` shows about a worker's checkpoints.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointStatus {
    /// Checkpoints committed in this attempt (pushed or not).
    pub count: u32,
    /// When the last one was made (RFC 3339, UTC).
    pub last_at: String,
    /// Whether the last one reached the task's repository (false: on this computer only).
    pub last_pushed: bool,
}

impl WorkerStatus {
    pub fn idle(id: u32, product: &str) -> WorkerStatus {
        WorkerStatus {
            id,
            state: "idle".into(),
            since: log::utc_now(),
            product: product.to_string(),
            ..WorkerStatus::default()
        }
    }
}

/// A finished run: the task, and when it (or its repository) may be taken again (a task
/// that crashes its worker is not retried in a loop).
#[cfg(unix)]
pub type Done = ((String, i64), job::Retry);
#[cfg(not(unix))]
pub type Done = ((String, i64), ());

/// The next item of `rx`, or never when there is none.
async fn recv_opt<T>(rx: &mut Option<tokio::sync::mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

pub type SharedStatus = Arc<Mutex<Status>>;

/// Why following the board ended.
enum End {
    Shutdown,
    Reconnect,
}

pub struct Runner {
    api: Api,
    token: Token,
    settings: Settings,
    timing: Timing,
    log: Log,
    status: SharedStatus,
    serves: Serves,
    /// What is taken from other accounts (follows `status.foreign`).
    foreign: matching::Foreign,
    cursor: i64,
    decisions: HashMap<(String, i64), Decision>,
    /// The last view of every open task decided (decided again when repositories change).
    views: HashMap<(String, i64), TaskView>,
    /// Repository availability: the presence task looks and sends, matching follows.
    repos_tx: Option<watch::Sender<Vec<settings::Repo>>>,
    repos_rx: Option<watch::Receiver<Vec<settings::Repo>>>,
    /// Reads that changes asked for and that have not succeeded yet.
    pending: Pending,
    /// Runs parked on a question, woken by its `question.*` change rows.
    #[cfg(unix)]
    wakes: answers::Wakes,
    /// The `Read first` refusals already noted on the tasks' threads.
    #[cfg(unix)]
    read_first_notes: job::ReadFirstNotes,
    /// When a failed pending read is tried again.
    retry_at: tokio::time::Instant,
    /// Workers (off unless [`Runner::enable_work`] was called).
    #[cfg(unix)]
    work: Option<pool::Work>,
    done_tx: tokio::sync::mpsc::UnboundedSender<Done>,
    done_rx: Option<tokio::sync::mpsc::UnboundedReceiver<Done>>,
    /// This runner's uid (`/v1/me`): its open attempts are its held tasks.
    runner_uid: String,
    /// Tasks with a directory under the work directory (the cleanup looks at their changes).
    records: HashSet<(String, i64)>,
    /// When the tampered worktrees' age cap is looked at next.
    tampered_check_at: tokio::time::Instant,
    /// Cleanup reads that failed: when to try again, and how many failed so far.
    cleanup_retry: HashMap<(String, i64), (tokio::time::Instant, u32)>,
    /// The configured work directory (each runner works in its own folder of it).
    top_work_dir: Option<std::path::PathBuf>,
    /// The bundle relay's task list (tasks a change row names).
    #[cfg(unix)]
    relay_tx: Option<tokio::sync::mpsc::UnboundedSender<(String, i64)>>,
}

/// Work the change stream asked for, kept until it succeeds: the cursor moves past a change as
/// soon as it is here, so a failed read (429, 5xx, a timeout) is never lost.
#[derive(Debug, Default)]
struct Pending {
    /// List every watched team (start, `reset`).
    all: bool,
    teams: BTreeSet<String>,
    tasks: BTreeSet<(String, i64)>,
    /// Tasks worked here whose state is read for the cleanup.
    cleanup: BTreeSet<(String, i64)>,
}

impl Pending {
    fn is_empty(&self) -> bool {
        !self.all && self.teams.is_empty() && self.tasks.is_empty() && self.cleanup.is_empty()
    }
}

/// A failure that ends the runner (the token is refused) or only this step.
enum Fail {
    Fatal(String),
    Soft(String),
}

fn soft(e: String) -> Fail {
    Fail::Soft(e)
}

/// `0.5 … 1.5` times `d` (spreads reconnects of many runners after a server restart).
pub fn jitter(d: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    let f = 0.5 + (h.finish() % 1000) as f64 / 1000.0;
    d.mul_f64(f)
}

/// The backoff before stream attempt `n` (0-based): `min * 2^n`, at most `max`, with jitter.
pub fn backoff(t: &Timing, n: u32) -> Duration {
    let base = t
        .backoff_min
        .saturating_mul(2u32.saturating_pow(n.min(16)))
        .min(t.backoff_max);
    jitter(base)
}

impl Runner {
    /// Check the token (`GET /v1/me`) and set up. `server` is an origin.
    pub async fn new(
        server: &str,
        token: Token,
        settings: Settings,
        timing: Timing,
        log: Log,
    ) -> Result<Runner, String> {
        log.redact(token.expose());
        worker::claude::warn_without_kill(&log);
        let secret = token.expose().to_string();
        // What `main` prints on failure: control characters removed, the token never in it
        // (a server could echo it back in its error).
        Runner::start_up(server, token, settings, timing, log)
            .await
            .map_err(|e| redacted(&e, &secret))
    }

    async fn start_up(
        server: &str,
        token: Token,
        settings: Settings,
        timing: Timing,
        log: Log,
    ) -> Result<Runner, String> {
        let api = Api::new(server)?;
        let me = api.get_authed("/v1/me", &token).await?;
        if me.status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(format!(
                "{server} no longer accepts this computer's token: run `cosmea login --server {server}`"
            ));
        }
        if !me.status.is_success() {
            return Err(format!("{server}: {}", explain(&me)));
        }
        let account = me.body["account"]["uid"]
            .as_str()
            .filter(|u| crate::login::is_uuid(u))
            .ok_or("the server's /v1/me has no account uid")?
            .to_string();
        let runner = me.body["runner"]["name"]
            .as_str()
            .map(crate::login::clean)
            .ok_or("this token is not a computer's token (no runner in /v1/me)")?;
        let nickname = crate::login::clean(me.body["account"]["nickname"].as_str().unwrap_or("?"));
        let runner_uid = me.body["runner"]["uid"]
            .as_str()
            .filter(|u| crate::login::is_uuid(u))
            .unwrap_or("")
            .to_string();
        let serves = Serves {
            account: account.clone(),
            types: settings.types.clone(),
            products: settings.products.clone(),
            limited: BTreeSet::new(),
            repositories: settings.repositories.clone(),
            remotes: settings.remotes.clone(),
            git_ok: settings.remotes.is_empty() || git_serves_remotes(&log),
            none_ok: settings.none_workspace,
        };
        let (repos_tx, repos_rx) = watch::channel(settings.repositories.clone());
        let (done_tx, done_rx) = tokio::sync::mpsc::unbounded_channel();
        let status = Arc::new(Mutex::new(Status {
            pid: std::process::id(),
            server: server.to_string(),
            runner,
            account: nickname,
            started_at: log::utc_now(),
            mode: "starting".into(),
            teams: settings.teams.clone(),
            remotes: settings
                .remotes
                .iter()
                .map(|r| RemoteStatus {
                    url: r.url.clone(),
                    push_url: r.push_url.clone(),
                    name: r.name.clone(),
                    push: r.push,
                    bundle: r.bundle,
                    ..RemoteStatus::default()
                })
                .collect(),
            accepts: AcceptStatus::of(&settings.accept, &matching::Foreign::default(), None),
            client_version: ClientVersion(api.gate().clone()),
            ..Status::default()
        }));
        Ok(Runner {
            api,
            token,
            settings,
            timing,
            log,
            status,
            serves,
            foreign: matching::Foreign::default(),
            cursor: 0,
            decisions: HashMap::new(),
            views: HashMap::new(),
            repos_tx: Some(repos_tx),
            repos_rx: Some(repos_rx),
            pending: Pending::default(),
            #[cfg(unix)]
            wakes: answers::Wakes::default(),
            #[cfg(unix)]
            read_first_notes: Default::default(),
            retry_at: tokio::time::Instant::now(),
            #[cfg(unix)]
            work: None,
            done_tx,
            done_rx: Some(done_rx),
            runner_uid,
            records: HashSet::new(),
            tampered_check_at: tokio::time::Instant::now(),
            cleanup_retry: HashMap::new(),
            top_work_dir: None,
            #[cfg(unix)]
            relay_tx: None,
        })
    }

    /// Run workers for the tasks it decides to take. Without
    /// this the runner only logs what it would take.
    #[cfg(unix)]
    pub fn enable_work(&mut self, mut setup: job::WorkSetup) {
        // Each runner (server and account) in its own folder of the work directory.
        self.top_work_dir = Some(setup.work_dir.clone());
        setup.work_dir = setup
            .work_dir
            .join(local::scope_name(&self.api.server, &self.serves.account));
        self.work = Some(pool::Work::new(setup));
    }

    /// Tests only: the runner's lease ticker state (to make it "forget" a task).
    #[cfg(unix)]
    #[doc(hidden)]
    pub fn leases(&self) -> Option<lease::Leases> {
        self.work.as_ref().map(|w| w.leases.clone())
    }

    #[cfg(unix)]
    fn numbers(&self, w: &pool::Work) -> pool::Numbers {
        pool::Numbers {
            min: self.settings.pool_min,
            max: self.settings.pool_max,
            grow_cooldown: w.setup.grow_cooldown,
            idle_timeout: w.setup.pool_idle,
        }
    }

    /// Fill the pool: open slots up to `pool_min`, start a worker in an idle slot for each task
    /// it would take, and open one more slot per cool-down while tasks wait, up to `pool_max`.
    fn maybe_start(&mut self) {
        self.refresh_foreign();
        #[cfg(unix)]
        {
            let Some(w) = self.work.as_ref() else {
                return;
            };
            let n = self.numbers(w);
            let Some(w) = self.work.as_mut() else {
                return;
            };
            let now = tokio::time::Instant::now();
            w.cooldown.retain(|_, t| *t > now);
            let limited = w.limits.current();
            // No claim while the server refuses this client (a claim refused here
            // would also keep its task from being tried for `retry_after`).
            let refused = self.api.too_old().is_some();
            let running: HashSet<(String, i64)> =
                w.slots.iter().filter_map(|s| s.task.clone()).collect();
            let mut cands: Vec<((String, i64), matching::Take)> = self
                .decisions
                .iter()
                .filter_map(|(k, d)| d.as_ref().ok().map(|t| (k.clone(), t.clone())))
                .filter(|(k, t)| {
                    !refused
                        && !w.cooldown.contains_key(k)
                        && !w.blocked.contains(&t.path)
                        && !w.blocked_tasks.contains(k)
                        && !running.contains(k)
                        && w.products.contains_key(&t.product)
                        && !limited.contains_key(&t.product)
                })
                .collect();
            cands.sort_by(|a, b| a.0.cmp(&b.0));
            let products: Vec<String> = w.products.keys().cloned().collect();
            let mut starts: Vec<(usize, (String, i64), matching::Take)> = Vec::new();
            for p in products {
                let mut queue: std::collections::VecDeque<((String, i64), matching::Take)> = cands
                    .iter()
                    .filter(|(_, t)| t.product == p)
                    .cloned()
                    .collect();
                loop {
                    let open = w.slots.iter().filter(|s| s.product == p).count() as u32;
                    let idle = w
                        .slots
                        .iter()
                        .filter(|s| s.product == p && s.is_idle())
                        .count() as u32;
                    let k = pool::to_open(
                        open,
                        idle,
                        queue.len() as u32,
                        &n,
                        w.last_grow.get(&p).copied(),
                        now,
                    );
                    if k > 0 {
                        let for_backlog = open >= n.min;
                        for _ in 0..k {
                            let id = w.open(&p);
                            self.log.info(if for_backlog {
                                format!(
                                    "pool: opened worker slot {id} for {p} ({} task(s) waiting; {} of at most {} open)",
                                    queue.len(),
                                    open + 1,
                                    n.max
                                )
                            } else {
                                format!("pool: opened worker slot {id} for {p} (pool_min {})", n.min)
                            });
                        }
                        if for_backlog {
                            w.last_grow.insert(p.clone(), now);
                        }
                        continue;
                    }
                    let Some(i) = w.slots.iter().position(|s| s.product == p && s.is_idle()) else {
                        break;
                    };
                    let Some((key, take)) = queue.pop_front() else {
                        break;
                    };
                    w.slots[i].task = Some(key.clone());
                    starts.push((i, key, take));
                }
            }
            let owner = local::Owner {
                server: self.api.server.clone(),
                account: self.serves.account.clone(),
                runner: self.runner_uid.clone(),
            };
            let runner_name = self
                .status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .runner
                .clone();
            for (i, key, take) in starts {
                let slot = &mut w.slots[i];
                self.log.info(format!(
                    "taking {}#{} (worker slot {})",
                    key.0, key.1, slot.id
                ));
                let ctx = job::JobCtx {
                    api: self.api.clone(),
                    token: self.token.clone(),
                    account: self.serves.account.clone(),
                    runner_name: runner_name.clone(),
                    log: self.log.clone(),
                    status: self.status.clone(),
                    grants: w.grants.clone(),
                    setup: w.setup.clone(),
                    leases: w.leases.clone(),
                    slot: slot.id,
                    product: w.products[&take.product].clone(),
                    limits: w.limits.clone(),
                    claimed: Default::default(),
                    owner: owner.clone(),
                    wakes: self.wakes.clone(),
                    read_first_notes: self.read_first_notes.clone(),
                };
                let (stop_tx, stop_rx) = watch::channel(false);
                let done = self.done_tx.clone();
                let k = key.clone();
                // Another account's task is claimed only after a fresh
                // read of the sign-in still allows it (own tasks never pay for this read).
                let fresh = take.foreign.then(|| {
                    (
                        self.settings.accept.clone(),
                        plan_command(&self.settings),
                        self.foreign.clone(),
                    )
                });
                let ack_wait = self.timing.presence * 3 + std::time::Duration::from_secs(10);
                let foreign_take = take.foreign;
                slot.handle = Some(tokio::spawn(async move {
                    let mut expected = None;
                    if let Some((accept, cmd, decided)) = fresh {
                        let now = read_plan(&accept, cmd, &ctx.status, &ctx.log).await;
                        if !now.any() || now != decided {
                            ctx.log.info(format!(
                                "not taking {}#{}: the sign-in read just before the claim no longer allows this other account's task",
                                k.0, k.1
                            ));
                            // Soon: the next pass decides again with the new policy.
                            let _ = done.send((k, job::Retry::Soon));
                            return;
                        }
                        // Claim only once the server acknowledged a presence report
                        // that carries these `accepts` (own tasks never wait for this).
                        let want = expected_accepts(&ctx.status);
                        if !wait_acked(&ctx.status, &want, ack_wait).await {
                            ctx.log.info(format!(
                                "not taking {}#{} yet: the server has not acknowledged a presence report that accepts other accounts' tasks",
                                k.0, k.1
                            ));
                            let _ = done.send((k, job::Retry::Later));
                            return;
                        }
                        expected = Some(want);
                    }
                    // The run in its own task: if it panics, its slot is still freed and a
                    // claimed task released.
                    let run = tokio::spawn(job::run(ctx.clone(), k.0.clone(), k.1, take, stop_rx));
                    let retry = match run.await {
                        // A scope refusal of another account's task is tried again
                        // (once per change) when the acknowledged presence changed since the
                        // claim began; one that persists stays skipped as before.
                        Ok((job::Outcome::NotClaimed(e), retry))
                            if foreign_take && e.contains("not_in_scope") =>
                        {
                            let acked = ctx
                                .status
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .accepts_acked
                                .clone();
                            if expected.is_some() && acked != expected.clone() {
                                job::Retry::Soon
                            } else {
                                ctx.log.info(format!(
                                    "{}#{}: the server refuses this other account's task although it acknowledged what this runner accepts: skipped for now",
                                    k.0, k.1
                                ));
                                retry
                            }
                        }
                        Ok((_, retry)) => retry,
                        Err(e) => {
                            ctx.log.error(format!(
                                "the run of {}#{} ended unexpectedly ({}); its slot is free again",
                                k.0,
                                k.1,
                                if e.is_panic() { "a panic" } else { "cancelled" }
                            ));
                            if let Some(epoch) = ctx.claimed.get().copied() {
                                job::release_after_failure(&ctx, &k.0, k.1, epoch).await;
                            }
                            job::Retry::Later
                        }
                    };
                    let _ = done.send((k, retry));
                }));
                slot.stop = Some(stop_tx);
            }
            self.sync_pool();
        }
    }

    /// A run ended: its slot is idle again; look for the next task.
    fn job_ended(&mut self, d: Done) {
        #[cfg(unix)]
        if let Some(w) = self.work.as_mut() {
            if let Some(s) = w.slots.iter_mut().find(|s| s.task.as_ref() == Some(&d.0)) {
                s.task = None;
                s.stop = None;
                s.handle = None;
                s.idle_since = tokio::time::Instant::now();
                s.idle_text = log::utc_now();
            }
            // Its directory is new or changed: the cleanup looks at the task now (a task done
            // without review is final at once), and the tampered cap at the directories.
            let key = d.0.clone();
            match d.1 {
                job::Retry::Soon => {}
                job::Retry::Later => {
                    w.cooldown
                        .insert(d.0, tokio::time::Instant::now() + w.setup.retry_after);
                }
                job::Retry::BlockRepository(p) => {
                    w.blocked.insert(p);
                }
                job::Retry::BlockTask => {
                    w.blocked_tasks.insert(d.0);
                }
            }
            self.refresh_records();
            self.pending.cleanup.insert(key);
            self.retry_at = tokio::time::Instant::now();
            self.cap_tampered();
        }
        #[cfg(not(unix))]
        let _ = d;
        // A usage limit the run saw stops claims for its product before anything else starts.
        self.look();
    }

    /// When the pool is looked at next (None: workers are off).
    fn look_at(&self) -> Option<tokio::time::Instant> {
        #[cfg(unix)]
        return self.work.as_ref().map(|w| w.next_look);
        #[cfg(not(unix))]
        None
    }

    /// Look at the pool: usage limits that began or ended change the decisions; idle slots
    /// above `pool_min` close after the idle time; then fill it again.
    fn look(&mut self) {
        #[cfg(unix)]
        {
            let Some(w) = self.work.as_ref() else {
                return;
            };
            let n = self.numbers(w);
            let Some(w) = self.work.as_mut() else {
                return;
            };
            let now = tokio::time::Instant::now();
            w.next_look = now + w.look_every();
            if now >= self.tampered_check_at {
                self.cap_tampered();
            }
            self.cleanup_due();
            let Some(w) = self.work.as_mut() else {
                return;
            };
            let limits = w.limits.current();
            let products: Vec<String> = w.products.keys().cloned().collect();
            for p in products {
                let open = w.slots.iter().filter(|s| s.product == p).count() as u32;
                let idle: Vec<(u32, tokio::time::Instant)> = w
                    .slots
                    .iter()
                    .filter(|s| s.product == p && s.is_idle())
                    .map(|s| (s.id, s.idle_since))
                    .collect();
                for id in pool::to_close(open, &idle, &n, now) {
                    w.slots.retain(|s| s.id != id);
                    self.log.info(format!(
                        "pool: closed worker slot {id} for {p} (idle for {} s)",
                        n.idle_timeout.as_secs()
                    ));
                }
            }
            let limited: BTreeSet<String> = limits.keys().cloned().collect();
            if limited != self.serves.limited {
                for (p, until) in &limits {
                    if !self.serves.limited.contains(p) {
                        self.log.warn(format!(
                            "{p} is at its usage limit: no tasks are taken for it until {}",
                            log::utc(*until, 0)
                        ));
                    }
                }
                for p in self.serves.limited.difference(&limited) {
                    self.log
                        .info(format!("{p}: the usage limit is over; taking tasks again"));
                }
                self.serves.limited = limited;
                let mut views: Vec<TaskView> = self.views.values().cloned().collect();
                views.sort_by(|a, b| (&a.team, a.seq).cmp(&(&b.team, b.seq)));
                for v in views {
                    self.evaluate(v);
                }
                self.publish();
            }
        }
        self.maybe_start();
    }

    /// The pool's entries in the status: one per open slot (idle ones from here, busy ones
    /// from their run), and the numbers.
    #[cfg(unix)]
    fn sync_pool(&self) {
        let Some(w) = self.work.as_ref() else {
            return;
        };
        let limits = w.limits.current();
        let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        st.workers.retain(|e| w.slots.iter().any(|s| s.id == e.id));
        st.slot_totals
            .retain(|id, _| w.slots.iter().any(|s| s.id == *id));
        for s in &w.slots {
            let i = st.workers.iter().position(|e| e.id == s.id);
            let totals = st.slot_totals.get(&s.id).cloned().unwrap_or_default();
            if s.is_idle() {
                let e = WorkerStatus {
                    since: s.idle_text.clone(),
                    totals,
                    ..WorkerStatus::idle(s.id, &s.product)
                };
                match i {
                    Some(i) => st.workers[i] = e,
                    None => st.workers.push(e),
                }
            } else if i.is_none() {
                st.workers.push(WorkerStatus {
                    id: s.id,
                    state: "claiming".into(),
                    task: s.task.as_ref().map(|(t, n)| format!("{t}#{n}")),
                    since: log::utc_now(),
                    product: s.product.clone(),
                    totals,
                    ..WorkerStatus::default()
                });
            }
        }
        st.workers.sort_by_key(|e| e.id);
        let idle = w.slots.iter().filter(|s| s.is_idle()).count() as u32;
        st.pool = Some(PoolStatus {
            min: self.settings.pool_min,
            max: self.settings.pool_max,
            idle,
            busy: w.slots.len() as u32 - idle,
            suggested_max: w.suggestion.0,
            suggestion: w.suggestion.1.clone(),
            limited: limits
                .iter()
                .map(|(p, t)| LimitedStatus {
                    product: p.clone(),
                    until: log::utc(*t, 0),
                    until_unix: *t,
                })
                .collect(),
        });
    }

    /// Check the products and open the worker socket (before following the board).
    #[cfg(unix)]
    async fn start_work(&mut self) -> Result<(), String> {
        let pool_max = self.settings.pool_max;
        let pool_min = self.settings.pool_min;
        let Some(w) = self.work.as_mut() else {
            return Ok(());
        };
        // The transport exists, the worker image does not yet: with
        // an image that is not a released worker image every task would fail and count against
        // the task and this runner. Such a runner takes no work, like a runner with workers
        // off, unless the development switch is set.
        let blocked: Vec<String> = w
            .products
            .iter()
            .filter(|(_, p)| p.container().is_some_and(|c| !isolation::takes_work(c)))
            .map(|(n, _)| n.clone())
            .collect();
        if !blocked.is_empty() {
            // Still remove what an earlier run of this runner left (it may have run with the
            // development switch), when docker answers; when it does not, skip it (still
            // blocked).
            for c in w.products.values().filter_map(|p| p.container().cloned()) {
                let reaped = tokio::task::spawn_blocking(move || {
                    isolation::check_docker(&c).map(|_| isolation::reap(&c))
                })
                .await;
                match reaped {
                    Ok(Ok(Ok(n))) if n > 0 => self.log.warn(format!(
                        "removed {n} worker container(s) an earlier run of this runner left"
                    )),
                    Ok(Ok(Err(e))) => self.log.warn(format!("worker containers not reaped: {e}")),
                    _ => {}
                }
            }
            self.log.error(format!(
                "{}: [isolation] mode = \"container\" needs a released worker image, and this build lists none yet; this runner takes no work. Set mode = \"host\" to work (allow_unreleased_image = true is for tests and development only)",
                blocked.join(", ")
            ));
            self.work = None;
            self.status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .work_refused = true;
            return Ok(());
        }
        // Never under a temporary directory (the sandbox can write there).
        if !w.setup.allow_temp_work_dir {
            job::check_placement(&w.setup.work_dir, |k| std::env::var(k).ok())?;
            // Several workers at once: each shell is kept out of the others' worktrees by the
            // sandbox hiding the home directory (all but its own worktree). A worktree made
            // after a worker started is not in that worker's own deny list, so outside the
            // home directory later tasks would be readable to earlier ones.
            if pool_max > 1 {
                let home = w.setup.home.as_deref().map(profile::resolved);
                let wd = profile::resolved(&w.setup.work_dir);
                if !home.is_some_and(|h| wd.starts_with(&h) && wd != h) {
                    return Err(format!(
                        "pool_max above 1 needs work_dir inside the home directory ({} is not)",
                        w.setup.work_dir.display()
                    ));
                }
            }
        }
        // A repository's `read` entry may not reach into the work directory (it would open the
        // other workers' worktrees, keys and settings to every worker), whatever the pool size.
        for r in &self.settings.repositories {
            let bad = profile::reads_into_work_dir(
                &r.policy.read,
                w.setup.home.as_deref(),
                self.top_work_dir.as_deref().unwrap_or(&w.setup.work_dir),
            );
            if let Some(b) = bad.first() {
                return Err(format!(
                    "repository {}: read entry {b} holds or is inside the work directory {}",
                    r.names.join(" / "),
                    w.setup.work_dir.display()
                ));
            }
        }
        // A cost limit with no price for a product's model: its tasks are not started (each
        // is logged when it would be); say so once now.
        for (name, product) in &w.products {
            let b = w.setup.budget.and(
                w.setup
                    .product_budgets
                    .get(name)
                    .copied()
                    .unwrap_or_default(),
            );
            if let Err(m) = job::price_ready(&b, &w.setup.prices, product.model().as_deref()) {
                self.log.error(format!(
                    "{name}: a cost limit is set but there is no price for model {m}: its tasks are not started ({})",
                    usage::add_price_hint(&m)
                ));
            }
        }
        // Workers an earlier runner left running (it died) are ended first.
        job::reap_leftovers(&w.setup.work_dir, &self.log);
        // Task directories an earlier build left at the top level are not this runner's to
        // touch (another runner may own them): said once.
        if let Some(top) = &self.top_work_dir {
            let old: Vec<String> = std::fs::read_dir(top)
                .map(|rd| {
                    rd.flatten()
                        .filter_map(|e| e.file_name().to_str().map(String::from))
                        .filter(|n| local::parse_name(n).is_some())
                        .collect()
                })
                .unwrap_or_default();
            if !old.is_empty() {
                self.log.warn(format!(
                    "{} task director(ies) at the top of {} from an earlier version are left alone (this runner works in {}); remove them by hand when no longer needed",
                    old.len(),
                    top.display(),
                    w.setup.work_dir.display()
                ));
            }
        }
        // The timing invariant: refused before anything is claimed.
        lease::check_timing(
            w.setup.self_stop,
            w.setup.tick,
            Duration::from_millis(w.setup.lease_ms.max(0) as u64),
        )?;
        // Then what it held goes back to the board, and finished work is cleaned.
        self.hand_back().await;
        self.refresh_records();
        self.pending.cleanup.extend(self.records.iter().cloned());
        self.cap_tampered();
        self.publish_kept();
        let Some(w) = self.work.as_mut() else {
            return Ok(());
        };
        // A product that runs its workers in containers needs the docker
        // CLI and its daemon now (never a silent fall back to the host); containers an earlier
        // run of this runner left are removed.
        let mut contained = false;
        for (name, product) in w.products.clone() {
            let Some(c) = product.container().cloned() else {
                continue;
            };
            contained = true;
            let released = isolation::RELEASED_WORKER_IMAGES.contains(&c.image.as_str());
            let c2 = c.clone();
            let server = tokio::task::spawn_blocking(move || isolation::check_docker(&c2))
                .await
                .map_err(|_| "the docker check did not finish".to_string())??;
            match tokio::task::spawn_blocking(move || isolation::reap(&c)).await {
                Ok(Ok(0)) => {}
                Ok(Ok(n)) => self.log.warn(format!(
                    "removed {n} worker container(s) an earlier run of this runner left"
                )),
                Ok(Err(e)) => self.log.warn(format!("worker containers not reaped: {e}")),
                Err(_) => self.log.warn("worker containers not reaped"),
            }
            // Then the per-worker directories (`unix` transport) a dead run left beside the
            // worker socket, where the jobs make them.
            let state = w
                .setup
                .socket
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| w.setup.work_dir.clone());
            match tokio::task::spawn_blocking(move || transport::sweep_leftover_dirs(&state)).await
            {
                Ok(0) | Err(_) => {}
                Ok(n) => self.log.warn(format!(
                    "removed {n} per-worker director(ies) an earlier run left"
                )),
            }
            // Here only with a released image or the development switch (see above).
            if released {
                self.log.info(format!(
                    "{name}: workers run in containers (docker server {server})"
                ));
            } else {
                self.log.warn(format!(
                    "{name}: workers run in containers (docker server {server}) with an image that is not a released worker image (allow_unreleased_image: tests and development only)"
                ));
            }
        }
        if contained {
            self.status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .isolation = Some("container".into());
        }
        let mut versions = Vec::new();
        for (name, product) in w.products.clone() {
            let version = tokio::task::spawn_blocking(move || product.check())
                .await
                .map_err(|_| "the product check did not finish".to_string())??;
            versions.push(format!(
                "{name} {version}{}",
                w.products[&name]
                    .model()
                    .map(|m| format!(", model {m}"))
                    .unwrap_or_default()
            ));
        }
        let sock = w.setup.socket.clone();
        if std::fs::symlink_metadata(&sock).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!(
                "{} is a symbolic link; refusing it",
                sock.display()
            ));
        }
        let _ = std::fs::remove_file(&sock);
        let listener = tokio::net::UnixListener::bind(&sock).map_err(|e| {
            format!(
                "cannot open the worker socket {}: {e} (a socket path is limited to about 100 bytes)",
                sock.display()
            )
        })?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("cannot set permissions of {}: {e}", sock.display()))?;
        }
        let svc = worker_api::WorkerApi {
            api: self.api.clone(),
            token: self.token.clone(),
            grants: w.grants.clone(),
            log: self.log.clone(),
            status: Some(self.status.clone()),
            // Each worker's own share, every product's slots, plus spares.
            max_connections: worker_api::MAX_CONNECTIONS
                * (pool_max as usize).max(1)
                * w.products.len().max(1)
                + worker_api::SPARE_CONNECTIONS,
        };
        tokio::spawn(svc.serve(listener));
        w.ticker = Some(tokio::spawn(lease::run(
            self.api.clone(),
            self.token.clone(),
            self.serves.account.clone(),
            w.setup.lease_ms,
            w.setup.tick,
            w.leases.clone(),
            self.log.clone(),
        )));
        let mem = tokio::task::spawn_blocking(presence::memory)
            .await
            .unwrap_or((None, None));
        let cores = std::thread::available_parallelism().ok().map(|n| n.get());
        w.suggestion = pool::suggested_max(cores, mem.1, pool::PER_WORKER_BYTES);
        self.log.info(format!(
            "workers on: pool_min {pool_min}, pool_max {pool_max} per product ({}); worktrees under {}",
            versions.join("; "),
            w.setup.work_dir.display()
        ));
        self.log.info(format!(
            "suggested pool_max: {} ({}); the setting is not changed",
            w.suggestion.0, w.suggestion.1
        ));
        w.next_look = tokio::time::Instant::now();
        self.sync_pool();
        Ok(())
    }

    /// Stop every running worker (their tasks are released) and wait for them.
    #[cfg(unix)]
    async fn stop_work(&mut self) {
        let Some(w) = self.work.as_mut() else {
            return;
        };
        let mut handles = Vec::new();
        for s in w.slots.iter_mut() {
            if let (Some(stop), Some(h)) = (s.stop.take(), s.handle.take()) {
                let name = match &s.task {
                    Some((t, n)) => format!("{t}#{n}"),
                    None => format!("slot {}", s.id),
                };
                self.log
                    .info(format!("stopping the worker on {name} (slot {})", s.id));
                let _ = stop.send(true);
                handles.push((name, h));
            }
        }
        // Every run gets the same `shutdown_timeout`: one still busy then (a
        // release that does not answer, a step that does not look at the stop) is left, and
        // said so; the runner ends anyway and the server's lease expiry frees its task.
        let wait = w.setup.shutdown_timeout;
        let deadline = tokio::time::Instant::now() + wait;
        let mut left = Vec::new();
        for (name, mut h) in handles {
            if tokio::time::timeout_at(deadline, &mut h).await.is_err() {
                h.abort();
                left.push(name);
            }
        }
        if !left.is_empty() {
            self.log.error(format!(
                "stopped without releasing {}: not done within {} s; their leases run out by themselves and their worktrees are kept",
                left.join(", "),
                wait.as_secs()
            ));
        }
        if let Some(t) = w.ticker.take() {
            t.abort();
        }
        let _ = std::fs::remove_file(&w.setup.socket);
    }

    pub fn status(&self) -> SharedStatus {
        self.status.clone()
    }

    /// Other waits between probes of a server that refuses this client (tests).
    #[doc(hidden)]
    pub fn set_probe_waits(&self, first: Duration, max: Duration) {
        self.api.gate().set_waits(first, max);
    }

    fn set_status(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn works(&self) -> bool {
        #[cfg(unix)]
        return self.work.is_some();
        #[cfg(not(unix))]
        false
    }

    fn teams_query(&self) -> String {
        self.settings.teams.join(",")
    }

    /// Run until `shutdown` turns true (or the token is refused: an error).
    pub async fn run(mut self, mut shutdown: watch::Receiver<bool>) -> Result<(), String> {
        let st = self
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.log.info(format!(
            "runner {} of {} on {}: watching {}; serves {} with {}{}",
            st.runner,
            st.account,
            st.server,
            self.settings.teams.join(", "),
            self.settings
                .types
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            self.settings
                .products
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            if self.works() {
                ""
            } else {
                "; would take tasks only, starts nothing"
            },
        ));
        for r in &self.settings.repositories {
            if !r.available {
                self.log.warn(format!(
                    "repository {} is not a git checkout at {}: tasks for it are not taken",
                    r.names.join(" / "),
                    r.path.display()
                ));
            }
        }
        #[cfg(unix)]
        self.start_work().await?;
        #[cfg(unix)]
        let relay = self.start_relay(&shutdown);
        self.start_plan(&shutdown).await;
        // Presence in its own task; it can stop the runner when the token is refused.
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let repos_tx = self
            .repos_tx
            .take()
            .unwrap_or_else(|| watch::channel(self.settings.repositories.clone()).0);
        let presence = tokio::spawn(presence::run(
            self.api.clone(),
            self.token.clone(),
            self.settings.clone(),
            self.timing.presence,
            self.log.clone(),
            self.status.clone(),
            shutdown.clone(),
            stop_tx,
            repos_tx,
        ));
        let out = tokio::select! {
            r = self.follow(&mut shutdown) => r,
            _ = async {
                // Presence also ends on shutdown (its sender goes away): only a true counts.
                loop {
                    if stop_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                    if *stop_rx.borrow() {
                        break;
                    }
                }
            } => {
                Err("the server no longer accepts this computer's token".to_string())
            }
        };
        #[cfg(unix)]
        self.stop_work().await;
        #[cfg(unix)]
        if let Some(h) = relay {
            self.relay_tx = None;
            // The relay ends on shutdown itself; a git step still running on its blocking
            // thread is not waited for (it changes nothing a restart does not look at again).
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
        presence.abort();
        let _ = presence.await;
        self.log.info("runner stopped");
        out
    }

    async fn follow(&mut self, shutdown: &mut watch::Receiver<bool>) -> Result<(), String> {
        let mut repos = self
            .repos_rx
            .take()
            .unwrap_or_else(|| watch::channel(self.settings.repositories.clone()).1);
        let mut repos_alive = true;
        let mut done_rx = self.done_rx.take();
        // The head first, then the listing: a change between the two is seen twice, never
        // missed.
        loop {
            let r = tokio::select! {
                r = self.start() => r,
                _ = wait_true(shutdown) => return Ok(()),
            };
            match r {
                Ok(()) => break,
                Err(Fail::Fatal(e)) => return Err(e),
                Err(Fail::Soft(e)) => {
                    self.log.warn(format!("cannot read the board yet: {e}"));
                    tokio::select! {
                        _ = tokio::time::sleep(self.timing.poll) => {}
                        _ = wait_true(shutdown) => return Ok(()),
                    }
                }
            }
        }
        let mut attempt: u32 = 0;
        loop {
            let started = tokio::time::Instant::now();
            match self
                .stream_once(shutdown, &mut repos, &mut repos_alive, &mut done_rx)
                .await
            {
                Ok(End::Shutdown) => return Ok(()),
                Ok(End::Reconnect) => {}
                Err(Fail::Fatal(e)) => return Err(e),
                Err(Fail::Soft(e)) => self.log.warn(format!("change stream: {e}")),
            }
            if started.elapsed() >= self.timing.stream_healthy_after {
                attempt = 0;
            }
            let delay = backoff(&self.timing, attempt);
            attempt = attempt.saturating_add(1);
            self.set_status(|s| s.mode = "polling".into());
            self.log.info(format!(
                "change stream down: polling every {} s, next stream attempt in {} ms",
                self.timing.poll.as_secs_f64(),
                delay.as_millis()
            ));
            // Catch up at once, then poll until the next stream attempt.
            // The poll times are fixed: other wake-ups (the pool, a finished run) do not poll.
            let until = tokio::time::Instant::now() + delay;
            let mut next_poll = tokio::time::Instant::now();
            loop {
                if tokio::time::Instant::now() >= next_poll {
                    match self.poll().await {
                        Ok(()) => {}
                        Err(Fail::Fatal(e)) => return Err(e),
                        Err(Fail::Soft(e)) => self.log.warn(format!("poll: {e}")),
                    }
                    next_poll = tokio::time::Instant::now() + self.timing.poll;
                }
                let now = tokio::time::Instant::now();
                if now >= until {
                    break;
                }
                let next = next_poll.min(until);
                let look = self.look_at();
                tokio::select! {
                    _ = tokio::time::sleep_until(next) => {}
                    _ = tokio::time::sleep_until(look.unwrap_or(next)), if look.is_some() => self.look(),
                    _ = wait_true(shutdown) => return Ok(()),
                    d = recv_opt(&mut done_rx) => if let Some(d) = d { self.job_ended(d) },
                    r = repos.changed(), if repos_alive => match r {
                        Ok(()) => {
                            let list = repos.borrow_and_update().clone();
                            self.reconsider(list);
                        }
                        Err(_) => repos_alive = false,
                    },
                }
                if tokio::time::Instant::now() >= until {
                    break;
                }
            }
        }
    }

    /// Read the change head and list every watched team.
    async fn start(&mut self) -> Result<(), Fail> {
        let path = format!("/v1/changes?cursor=0&limit=1&teams={}", self.teams_query());
        let r = self.get(&path).await?;
        let head = r.body["head"]
            .as_i64()
            .filter(|h| *h >= 0)
            .ok_or_else(|| soft("the change page has no head".into()))?;
        self.cursor = head;
        self.set_status(|s| s.cursor = head);
        self.pending.all = true;
        self.drain().await
    }

    /// Do the pending reads; each is removed only when it succeeded. Listing every team comes
    /// first and covers the single teams; a task whose team was just listed and that is known
    /// open needs no read of its own.
    async fn drain(&mut self) -> Result<(), Fail> {
        let mut listed: BTreeSet<String> = BTreeSet::new();
        if self.pending.all {
            self.relist_all().await?;
            self.pending.all = false;
            listed.extend(self.settings.teams.iter().cloned());
            self.pending.teams.clear();
        }
        while let Some(team) = self.pending.teams.first().cloned() {
            self.relist(&team).await?;
            self.pending.teams.remove(&team);
            listed.insert(team);
        }
        while let Some(key) = self.pending.tasks.first().cloned() {
            if !(listed.contains(&key.0) && self.decisions.contains_key(&key)) {
                self.refresh(&key.0, key.1).await?;
            }
            self.pending.tasks.remove(&key);
        }
        #[cfg(unix)]
        self.clean_pending().await?;
        self.publish();
        self.maybe_start();
        Ok(())
    }

    /// [`Runner::drain`] where a soft failure only waits for the next try (`poll` later).
    async fn drain_or_wait(&mut self) -> Result<(), Fail> {
        if self.pending.is_empty() {
            return Ok(());
        }
        match self.drain().await {
            Err(Fail::Soft(e)) => {
                self.retry_at = tokio::time::Instant::now() + self.timing.poll;
                self.log.warn(format!(
                    "a board read failed: {e}; trying again in {} s",
                    self.timing.poll.as_secs_f64()
                ));
                Ok(())
            }
            other => other,
        }
    }

    async fn get(&self, path: &str) -> Result<Reply, Fail> {
        let r = self
            .api
            .get_authed(path, &self.token)
            .await
            .map_err(Fail::Soft)?;
        if r.status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(Fail::Fatal(format!(
                "{} no longer accepts this computer's token: run `cosmea login`",
                self.api.server
            )));
        }
        if !r.status.is_success() {
            return Err(Fail::Soft(format!("{path}: {}", explain(&r))));
        }
        Ok(r)
    }

    async fn relist_all(&mut self) -> Result<(), Fail> {
        // Every re-list (the start after reading the change head, and every
        // reset of the change stream) also makes the relay sweep: rows lost in between never
        // reach it, and its own first sweep runs before the head is read (a task made in that
        // window otherwise waited for its 5-minute sweep).
        #[cfg(unix)]
        if let Some(tx) = &self.relay_tx {
            for t in &self.settings.teams {
                let _ = tx.send((t.clone(), 0));
            }
        }
        for team in self.settings.teams.clone() {
            self.relist(&team).await?;
        }
        Ok(())
    }

    /// List the open tasks of `team` and decide each; tasks known before and not listed now
    /// are no longer open.
    async fn relist(&mut self, team: &str) -> Result<(), Fail> {
        let path = format!("/v1/teams/{team}/tasks?state=open&limit={LIST_LIMIT}");
        let r = self.get(&path).await?;
        let tasks = r.body["tasks"]
            .as_array()
            .ok_or_else(|| soft(format!("{path}: no task list in the answer")))?;
        let mut seen = HashSet::new();
        let views: Vec<TaskView> = tasks
            .iter()
            .take(LIST_LIMIT as usize)
            .filter_map(|t| TaskView::from_json(team, t))
            .collect();
        self.log
            .debug(format!("{team}: {} open tasks", views.len()));
        // The list API has no paging: a full page (or `more` > 0) may leave open tasks out, so
        // tasks known before are not taken as gone then (a change of theirs still updates them).
        let full =
            tasks.len() >= LIST_LIMIT as usize || r.body["more"].as_i64().is_some_and(|m| m > 0);
        if full {
            self.log.warn(format!(
                "{team} has more than {LIST_LIMIT} open tasks: only the first {LIST_LIMIT} were read; tasks not listed are kept as they were"
            ));
        }
        for v in views {
            seen.insert(v.seq);
            self.evaluate(v);
        }
        if full {
            self.publish();
            return Ok(());
        }
        let gone: Vec<(String, i64)> = self
            .decisions
            .keys()
            .filter(|(t, n)| t == team && !seen.contains(n))
            .cloned()
            .collect();
        for k in gone {
            self.forget(&k, "no longer open");
        }
        self.publish();
        Ok(())
    }

    /// Read one task and decide it.
    async fn refresh(&mut self, team: &str, seq: i64) -> Result<(), Fail> {
        let path = format!("/v1/teams/{team}/tasks/{seq}");
        let r = self
            .api
            .get_authed(&path, &self.token)
            .await
            .map_err(Fail::Soft)?;
        if r.status == reqwest::StatusCode::NOT_FOUND {
            self.forget(&(team.to_string(), seq), "gone");
            self.publish();
            return Ok(());
        }
        if r.status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(Fail::Fatal(format!(
                "{} no longer accepts this computer's token: run `cosmea login`",
                self.api.server
            )));
        }
        if !r.status.is_success() {
            return Err(Fail::Soft(format!("{path}: {}", explain(&r))));
        }
        match TaskView::from_json(team, &r.body["task"]) {
            Some(v) if v.seq == seq => self.evaluate(v),
            _ => return Err(soft(format!("{path}: no such task in the answer"))),
        }
        self.publish();
        Ok(())
    }

    fn forget(&mut self, key: &(String, i64), why: &str) {
        if let Some(prev) = self.decisions.remove(key) {
            if prev.is_ok() {
                self.log
                    .info(format!("no longer would take {}#{}: {why}", key.0, key.1));
            }
        }
        self.views.remove(key);
    }

    /// Follow a new policy for other accounts' tasks (a plan read changed it):
    /// decide every known open task again before anything is claimed.
    fn refresh_foreign(&mut self) {
        let f = self
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .foreign
            .clone();
        if f == self.foreign {
            return;
        }
        self.foreign = f;
        let mut views: Vec<TaskView> = self.views.values().cloned().collect();
        views.sort_by(|a, b| (&a.team, a.seq).cmp(&(&b.team, b.seq)));
        for v in views {
            self.evaluate(v);
        }
        self.publish();
    }

    /// Read the plan kind (only when `[accept]` opts in: otherwise it decides
    /// nothing and `claude` is not run), then again every [`plan::REREAD`] in the background.
    async fn start_plan(&mut self, shutdown: &watch::Receiver<bool>) {
        let accept = self.settings.accept.clone();
        if !accept.any {
            return;
        }
        // A runner whose workers are off takes nothing, so it neither reads the
        // sign-in nor declares `accepts`.
        if !self.works() {
            self.set_status(|s| {
                s.accepts
                    .not_taken
                    .push("workers are off: no other account's task is taken".into())
            });
            return;
        }
        let cmd = plan_command(&self.settings);
        read_plan(&accept, cmd.clone(), &self.status, &self.log).await;
        self.refresh_foreign();
        let (status, log, mut shutdown) = (self.status.clone(), self.log.clone(), shutdown.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(plan::REREAD) => {}
                    r = shutdown.changed() => if r.is_err() || *shutdown.borrow() { return },
                }
                read_plan(&accept, cmd.clone(), &status, &log).await;
            }
        });
    }

    /// Start the bundle relay when a `[[remote]]` has `bundle = true` and workers
    /// are on (the mirrors and the relay's folder live in the runner's work folder). It runs in
    /// its own task: its git runs on blocking threads, never in this loop.
    #[cfg(unix)]
    fn start_relay(
        &mut self,
        shutdown: &watch::Receiver<bool>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let remotes: Vec<remote::RemoteEntry> = self
            .settings
            .remotes
            .iter()
            .filter(|r| r.bundle)
            .cloned()
            .collect();
        if remotes.is_empty() {
            return None;
        }
        let remotes_have_check = remotes.iter().any(|r| r.check.is_some());
        let Some(w) = self.work.as_ref() else {
            self.log.warn(
                "bundle relay off: [[remote]] bundle = true needs workers on (its mirrors live in the work folder)",
            );
            return None;
        };
        if !self.serves.git_ok {
            self.log
                .warn("bundle relay off: git here is too old for remotes");
            return None;
        }
        let r = relay::Relay {
            api: self.api.clone(),
            token: self.token.clone(),
            account: self.serves.account.clone(),
            teams: self.settings.teams.clone(),
            remotes,
            work_dir: w.setup.work_dir.clone(),
            net: w.setup.net.clone(),
            result_max: w.setup.commit_max_bytes.saturating_add(1 << 20),
            log: self.log.clone(),
            status: self.status.clone(),
            product: Some(w.setup.product.clone()),
            program: w.setup.worker_mcp.iter().take(1).cloned().collect(),
            review: self.settings.review.clone(),
            // The review worker asks this runner's hook like any worker.
            hook: Some(review::HookCtx {
                grants: w.grants.clone(),
                socket: w.setup.socket.clone(),
                hook: w.setup.hook.clone(),
                home: w.setup.home.clone(),
                deny_dirs: w.setup.deny_dirs.clone(),
                checkouts: w.setup.checkouts.clone(),
            }),
            // Check containers when a relayed remote names a `check` (the
            // user and group ids are read at the relay's start).
            checks: remotes_have_check.then(|| {
                isolation::CheckSpec::new(
                    &self.settings.workers.isolation,
                    self.settings.checks,
                    isolation::runner_id(&w.setup.socket.display().to_string()),
                    (0, 0),
                )
            }),
            runner_uid: self.runner_uid.clone(),
            scanners: self.settings.scanners.clone(),
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.relay_tx = Some(tx);
        Some(tokio::spawn(relay::run(r, rx, shutdown.clone())))
    }

    /// The repositories here changed: decide every known open task again.
    fn reconsider(&mut self, repos: Vec<settings::Repo>) {
        if repos == self.serves.repositories {
            return;
        }
        self.log
            .info("the repositories on this computer changed: deciding the open tasks again");
        self.serves.repositories = repos;
        let mut views: Vec<TaskView> = self.views.values().cloned().collect();
        views.sort_by(|a, b| (&a.team, a.seq).cmp(&(&b.team, b.seq)));
        for v in views {
            self.evaluate(v);
        }
        self.publish();
        self.maybe_start();
    }

    /// Decide one task; log when the decision changed.
    fn evaluate(&mut self, v: TaskView) {
        let key = (v.team.clone(), v.seq);
        let d = matching::decide_with(&v, &self.serves, &self.foreign, matching::BUNDLE_JOBS_BUILT);
        let prev = self.decisions.get(&key);
        if prev == Some(&d) {
            if v.state == "open" {
                self.views.insert(key, v);
            }
            return;
        }
        match &d {
            Ok(take) => self.log.info(format!(
                "would take {}#{}: {}",
                v.team,
                v.seq,
                take.reason(&v.kind)
            )),
            Err(why) => {
                if prev.is_some_and(|p| p.is_ok()) {
                    self.log
                        .info(format!("no longer would take {}#{}: {why}", v.team, v.seq));
                } else {
                    self.log
                        .debug(format!("not taking {}#{}: {why}", v.team, v.seq));
                }
            }
        }
        if v.state == "open" {
            self.decisions.insert(key.clone(), d);
            self.views.insert(key, v);
        } else {
            self.decisions.remove(&key);
            self.views.remove(&key);
        }
    }

    fn publish(&self) {
        let mut take: Vec<String> = self
            .decisions
            .iter()
            .filter(|(_, d)| d.is_ok())
            .map(|((t, n), _)| format!("{t}#{n}"))
            .collect();
        take.sort();
        let (skipped, count) = not_taking(&self.decisions);
        let cursor = self.cursor;
        self.set_status(|s| {
            s.would_take = take;
            s.not_taking = skipped;
            s.not_taking_count = count;
            s.cursor = cursor;
        });
    }

    /// Note what a batch of change rows asks for: teams to list again and tasks to read again
    /// (done by [`Runner::drain`]).
    fn queue(&mut self, changes: &[Value]) {
        for c in changes {
            let Some(team) = c["team"].as_str() else {
                continue;
            };
            // Only watched teams, by exact name (a server's text never becomes a path).
            let Some(team) = self.settings.teams.iter().find(|t| *t == team).cloned() else {
                continue;
            };
            let kind = c["kind"].as_str().unwrap_or("");
            // A parked run reads its question at once.
            #[cfg(unix)]
            // And a run parked on a check (`check.running`, `check.done`).
            if kind.starts_with("question.")
                || kind.starts_with("approval.")
                || kind.starts_with("check.")
            {
                if let Some(seq) = c["task"].as_i64() {
                    self.wakes.wake(&team, seq);
                }
            }
            // A check requested of this account's task reaches the relay.
            // And a check that ended (`check.done`: a result, closed, expired):
            // a check of that task running here reads its state at once.
            #[cfg(unix)]
            if kind == "check.requested" || kind == "check.done" {
                if let (Some(tx), Some(seq)) =
                    (&self.relay_tx, c["task"].as_i64().filter(|n| *n > 0))
                {
                    let _ = tx.send((team.clone(), seq));
                }
            }
            // A stored artifact (a bundle task's base) changes the task's
            // `baseReady`: the task is read again.
            // A landing record changed (a person confirmed or rejected a held
            // result): only the relay looks.
            #[cfg(unix)]
            if kind.starts_with("landing.") {
                if let (Some(tx), Some(seq)) =
                    (&self.relay_tx, c["task"].as_i64().filter(|n| *n > 0))
                {
                    let _ = tx.send((team.clone(), seq));
                }
                continue;
            }
            if !(kind.starts_with("task.") || kind == "attempt" || kind == "artifact.stored") {
                continue;
            }
            if RELIST_KINDS.contains(&kind) {
                self.pending.teams.insert(team.clone());
            }
            // The relay looks at a task a task or artifact row names.
            #[cfg(unix)]
            if kind.starts_with("task.") || kind == "artifact.stored" {
                if let (Some(tx), Some(seq)) =
                    (&self.relay_tx, c["task"].as_i64().filter(|n| *n > 0))
                {
                    let _ = tx.send((team.clone(), seq));
                }
            }
            if let Some(seq) = c["task"].as_i64().filter(|n| *n > 0) {
                if self.records.contains(&(team.clone(), seq)) {
                    self.pending.cleanup.insert((team.clone(), seq));
                }
                self.pending.tasks.insert((team, seq));
            }
        }
        if !changes.is_empty() {
            self.set_status(|s| s.last_change_at = Some(log::utc_now()));
        }
    }

    /// One pass over `/v1/changes` from the cursor (several pages when there are more).
    async fn poll(&mut self) -> Result<(), Fail> {
        // What failed before goes first.
        self.drain().await?;
        for _ in 0..MAX_PAGES_PER_POLL {
            let path = format!(
                "/v1/changes?cursor={}&limit=500&teams={}",
                self.cursor,
                self.teams_query()
            );
            let r = self.get(&path).await?;
            let b = &r.body;
            let next = b["cursor"]
                .as_i64()
                .filter(|c| *c >= 0)
                .ok_or_else(|| soft("the change page has no cursor".into()))?;
            if b["reset"].as_bool() == Some(true) {
                self.log
                    .info("the server no longer has the changes since our cursor: listing again");
                self.cursor = next;
                self.pending.all = true;
                return self.drain().await;
            }
            let changes: Vec<Value> = b["changes"].as_array().cloned().unwrap_or_default();
            self.queue(&changes);
            self.cursor = next.max(self.cursor);
            self.drain().await?;
            if b["more"].as_bool() != Some(true) {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Connect the stream with `Last-Event-ID` = the cursor and follow it until it ends.
    async fn stream_once(
        &mut self,
        shutdown: &mut watch::Receiver<bool>,
        repos: &mut watch::Receiver<Vec<settings::Repo>>,
        repos_alive: &mut bool,
        done_rx: &mut Option<tokio::sync::mpsc::UnboundedReceiver<Done>>,
    ) -> Result<End, Fail> {
        let path = format!("/v1/stream?teams={}", self.teams_query());
        // A server that accepts and never sends the answer's headers must not hold the runner:
        // the open is bounded like a silent stream, then polling starts.
        let open = tokio::time::timeout(
            self.timing.stream_idle,
            self.api.open_stream(&path, &self.token, Some(self.cursor)),
        );
        let opened = tokio::select! {
            r = open => match r {
                Ok(r) => r.map_err(Fail::Soft)?,
                Err(_) => {
                    return Err(soft(format!(
                        "cannot open: no answer within {} s",
                        self.timing.stream_idle.as_secs_f64()
                    )))
                }
            },
            _ = wait_true(shutdown) => return Ok(End::Shutdown),
        };
        let mut res = match opened {
            Ok(res) => res,
            Err(reply) if reply.status == reqwest::StatusCode::UNAUTHORIZED => {
                return Err(Fail::Fatal(format!(
                    "{} no longer accepts this computer's token: run `cosmea login`",
                    self.api.server
                )))
            }
            Err(reply) => return Err(soft(format!("cannot open: {}", explain(&reply)))),
        };
        self.set_status(|s| s.mode = "stream".into());
        self.log
            .info(format!("following the change stream from {}", self.cursor));
        let mut parser = sse::Parser::new();
        // One deadline per received chunk: other wake-ups (the pool, a finished run, a retry)
        // never push it back.
        let mut last_chunk = tokio::time::Instant::now();
        loop {
            let silent_at = last_chunk + self.timing.stream_idle;
            let retry = !self.pending.is_empty();
            let retry_at = self.retry_at;
            let look = self.look_at();
            let chunk = tokio::select! {
                _ = tokio::time::sleep_until(look.unwrap_or(retry_at)), if look.is_some() => {
                    self.look();
                    continue;
                }
                c = res.chunk() => Ok(c),
                _ = tokio::time::sleep_until(silent_at) => Err(()),
                _ = wait_true(shutdown) => return Ok(End::Shutdown),
                d = recv_opt(done_rx) => {
                    if let Some(d) = d {
                        self.job_ended(d);
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(retry_at), if retry => {
                    self.drain_or_wait().await?;
                    continue;
                }
                r = repos.changed(), if *repos_alive => {
                    match r {
                        Ok(()) => {
                            let list = repos.borrow_and_update().clone();
                            self.reconsider(list);
                        }
                        Err(_) => *repos_alive = false,
                    }
                    continue;
                }
            };
            let bytes = match chunk {
                Err(_) => {
                    self.log.warn(format!(
                        "no heartbeat from the change stream for {} s: reconnecting",
                        self.timing.stream_idle.as_secs_f64()
                    ));
                    return Ok(End::Reconnect);
                }
                Ok(Err(_)) => return Err(soft("the connection broke".into())),
                Ok(Ok(None)) => return Err(soft("the server closed it".into())),
                Ok(Ok(Some(b))) => {
                    last_chunk = tokio::time::Instant::now();
                    b
                }
            };
            let items = parser.push(&bytes).map_err(Fail::Soft)?;
            for item in items {
                match item {
                    sse::Item::Comment => {}
                    sse::Item::Id(id) => {
                        if let Ok(id) = id.trim().parse::<i64>() {
                            self.cursor = self.cursor.max(id);
                        }
                    }
                    sse::Item::Event { id, event, data } => {
                        let id = id.and_then(|i| i.trim().parse::<i64>().ok());
                        if event == "reset" {
                            self.log.info(
                                "the change stream says our cursor is out of its window: listing again",
                            );
                            if let Some(id) = id.filter(|i| *i >= 0) {
                                self.cursor = id;
                            }
                            // Kept until a listing of every team succeeds.
                            self.pending.all = true;
                            self.drain_or_wait().await?;
                            continue;
                        }
                        let Some(id) = id else { continue };
                        if id <= self.cursor {
                            continue;
                        }
                        let change: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
                        self.log
                            .debug(format!("change {id}: {}", crate::login::clean(&event)));
                        // The change is noted as pending work before the cursor moves past it;
                        // a read that fails stays pending and is tried again later on this
                        // stream (or first thing in the next poll).
                        self.queue(std::slice::from_ref(&change));
                        self.cursor = id;
                        self.drain_or_wait().await?;
                    }
                }
            }
        }
    }
}

/// The hand-back after a restart and the cleanup of finished work ([`local`]).
impl Runner {
    /// The checkouts of the settings and the mirrors of the allowlisted remotes:
    /// the only repositories the cleanup touches.
    fn repo_paths(&self) -> Vec<std::path::PathBuf> {
        let mut v: Vec<std::path::PathBuf> = self
            .settings
            .repositories
            .iter()
            .map(|r| r.path.clone())
            .collect();
        #[cfg(unix)]
        if let Some(w) = self.work.as_ref() {
            let cache = w.setup.work_dir.join(job::CACHE_DIR);
            v.extend(
                self.settings
                    .remotes
                    .iter()
                    .map(|r| cache.join(r.mirror_name())),
            );
        }
        v
    }

    /// Mirrors unused for `mirror_keep` that no task directory names and no run
    /// holds are removed; the sizes of the rest go to the status.
    #[cfg(unix)]
    fn tend_mirrors(&mut self) {
        let Some(w) = self.work.as_ref() else {
            return;
        };
        let cache = w.setup.work_dir.join(job::CACHE_DIR);
        if !cache.is_dir() {
            return;
        }
        let in_use: Vec<std::path::PathBuf> = local::task_dirs(&w.setup.work_dir, &self.owner())
            .into_iter()
            .map(|d| d.record.repository)
            .filter(|p| p.parent() == Some(cache.as_path()))
            .collect();
        let (removed, errors) = remote::remove_unused(
            &cache,
            w.setup.net.mirror_keep,
            &in_use,
            std::time::SystemTime::now(),
        );
        for m in &removed {
            self.log.info(format!(
                "mirror {m} was not used for {} days: removed",
                w.setup.net.mirror_keep.as_secs() / 86_400
            ));
        }
        for e in errors {
            self.log.warn(format!("a mirror was not removed: {e}"));
        }
        let sizes: Vec<(String, Option<u64>)> = self
            .settings
            .remotes
            .iter()
            .map(|r| {
                let p = cache.join(r.mirror_name());
                (r.url.clone(), p.is_dir().then(|| remote::dir_bytes(&p)))
            })
            .collect();
        self.set_status(|s| {
            s.mirrors_removed += removed.len() as u64;
            for r in s.remotes.iter_mut() {
                if let Some((_, b)) = sizes.iter().find(|(u, _)| *u == r.url) {
                    r.mirror_bytes = *b;
                }
            }
        });
    }

    /// The task directories under the work directory, as keys.
    fn refresh_records(&mut self) {
        #[cfg(unix)]
        if let Some(w) = self.work.as_ref() {
            self.records = local::task_dirs(&w.setup.work_dir, &self.owner())
                .iter()
                .map(|d| d.key())
                .collect();
        }
    }

    /// The tasks of `team` this runner holds by the server's word: the account's claimed and
    /// blocked tasks (`mine=true`, the only filter the list offers), each kept when its open
    /// attempt is this runner's; with that attempt's lease epoch.
    #[cfg(unix)]
    async fn held_here(&self, team: &str) -> Result<Vec<(i64, i64)>, String> {
        let err = |f: Fail| match f {
            Fail::Fatal(e) | Fail::Soft(e) => e,
        };
        let r = self
            .get(&format!(
                "/v1/teams/{team}/tasks?state=claimed,blocked&mine=true&limit={LIST_LIMIT}"
            ))
            .await
            .map_err(err)?;
        let tasks = r.body["tasks"]
            .as_array()
            .ok_or("no task list in the answer")?;
        let mut out = Vec::new();
        for t in tasks {
            let Some(seq) = t["seq"].as_i64().filter(|n| *n > 0) else {
                continue;
            };
            let a = self
                .get(&format!("/v1/teams/{team}/tasks/{seq}/attempts"))
                .await
                .map_err(err)?;
            let open = a.body["attempts"].as_array().and_then(|v| {
                v.iter().find(|x| {
                    x["endedAt"].is_null()
                        && !self.runner_uid.is_empty()
                        && x["runner"]["uid"].as_str() == Some(self.runner_uid.as_str())
                })
            });
            if let Some(epoch) = open.and_then(|x| x["leaseEpoch"].as_i64()) {
                out.push((seq, epoch));
            }
        }
        Ok(out)
    }

    /// The allowlisted remote whose mirror is `repo` (a `git` or `fork` task's repository). It
    /// says nothing about where the task's work may go: [`remote::push_allowed`] does.
    #[cfg(unix)]
    fn remote_of_mirror(&self, repo: &std::path::Path) -> Option<remote::RemoteEntry> {
        let w = self.work.as_ref()?;
        let cache = w.setup.work_dir.join(job::CACHE_DIR);
        self.settings
            .remotes
            .iter()
            .find(|e| cache.join(e.mirror_name()) == repo)
            .cloned()
    }

    /// At a restart hand-back, push the runner's own last commit of a `git` task
    /// (recorded in the lease file, still the branch's head) when it is not on the remote yet:
    /// the push scan from the task's start (its `refs/cosmea/task/<dir>` ref; none: no push),
    /// the same push (a fast-forward of the runner's own branch), then the location on the
    /// attempt, fenced by the epoch the server says this runner still holds. Only to the push
    /// target recorded at the claim, while `entry` still gives it ([`remote::push_allowed`]).
    #[cfg(unix)]
    async fn push_at_restart(
        &self,
        d: &local::TaskDir,
        epoch: i64,
        mirror: &std::path::Path,
        entry: &remote::RemoteEntry,
        commit: &str,
    ) {
        let Some(w) = self.work.as_ref() else { return };
        // Pushed before the restart: nothing is left to push, wherever the entry points now.
        let (m, b) = (mirror.to_path_buf(), remote::pushed_ref(&d.branch));
        let pushed = tokio::task::spawn_blocking(move || {
            job::git(&m, &["rev-parse", "--verify", "--quiet", &b]).ok()
        })
        .await
        .ok()
        .flatten()
        .map(|s| s.trim().to_string());
        if pushed.as_deref() == Some(commit) {
            return;
        }
        let claimed = d.record.push_target.as_ref();
        let Some(to) = remote::push_allowed(claimed, Some(entry)) else {
            // `push = false` with the same target is no change: nothing was to be pushed.
            if entry.push || claimed.is_some_and(|t| *t != entry.push_target()) {
                self.log
                    .warn(format!("{}: {}", d.task(), remote::PUSH_TARGET_CHANGED));
            }
            return;
        };
        let (m, b, h) = (mirror.to_path_buf(), d.branch.clone(), commit.to_string());
        let dir_name = d
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let mut limits = w.setup.net.clone();
        limits.timeout = limits.timeout.min(Duration::from_secs(120));
        let scan_limit = w.setup.commit_timeout;
        let res = tokio::task::spawn_blocking(move || -> Result<bool, String> {
            if local::branch_head(&m, &b).as_deref() != Some(h.as_str()) {
                return Ok(false);
            }
            let start_ref = remote::task_ref(&dir_name)?;
            let start = job::git(
                &m,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &format!("{start_ref}^{{commit}}"),
                ],
            )
            .map_err(|_| "the task's start is not known".to_string())?;
            // Every commit that would go, each with its own message:
            // nothing from before the restart is trusted.
            let from = pushed.clone().unwrap_or_else(|| start.trim().to_string());
            let deadline = std::time::Instant::now() + scan_limit;
            if let Some((file, pattern)) = remote::scan_range(&m, &from, &h, deadline)? {
                return Err(format!(
                    "withheld: {} ({pattern})",
                    file.chars().take(200).collect::<String>()
                ));
            }
            remote::push_branch_after(&m, &to, &b, &h, pushed.as_deref(), &limits)
                .map_err(|x| format!("{x:?}").chars().take(300).collect::<String>())?;
            Ok(true)
        })
        .await
        .unwrap_or_else(|_| Err("the push did not finish".into()));
        match res {
            Ok(false) => {}
            Ok(true) => {
                self.log.info(format!(
                    "{}: pushed the runner's commit {} on {} before handing it back",
                    d.task(),
                    &commit[..commit.len().min(12)],
                    d.branch
                ));
                let body = serde_json::json!({
                    "leaseEpoch": epoch,
                    "checkpoint": { "remote": entry.push_address(), "branch": d.branch, "commit": commit },
                });
                let path = format!("/v1/teams/{}/tasks/{}/attempt", d.team, d.seq);
                match self.api.post_json_authed(&path, &self.token, &body).await {
                    Ok(r) if r.status.is_success() => {}
                    _ => self.log.warn(format!(
                        "{}: the pushed commit's location was not recorded on the attempt",
                        d.task()
                    )),
                }
            }
            Err(e) => self.log.warn(format!(
                "{}: the runner's commit was not pushed at the restart: {e}",
                d.task()
            )),
        }
    }

    /// At start (after the leftover workers were killed): every task directory with a lease
    /// file is handed back when the server says this runner still holds it at that epoch
    /// (`runner restarted`, fenced by the epoch); otherwise it is dropped locally with nothing
    /// written. The runner never commits here: only a commit the runner made before (recorded
    /// in the lease file and still the branch's head) is named in the note.
    #[cfg(unix)]
    async fn hand_back(&mut self) {
        let Some(w) = self.work.as_ref() else {
            return;
        };
        let work_dir = w.setup.work_dir.clone();
        let repos = self.repo_paths();
        let with_lease: Vec<local::TaskDir> = local::task_dirs(&work_dir, &self.owner())
            .into_iter()
            .filter(|d| d.lease.is_some())
            .collect();
        let mut held: HashMap<(String, i64), i64> = HashMap::new();
        let mut known: HashSet<String> = HashSet::new();
        for team in self.settings.teams.clone() {
            match self.held_here(&team).await {
                Ok(v) => {
                    known.insert(team.clone());
                    for (seq, epoch) in v {
                        held.insert((team.clone(), seq), epoch);
                    }
                }
                Err(e) => self.log.warn(format!(
                    "cannot read the tasks this runner holds in {team} ({e}): what it held there is handed back at the next start or freed by the server"
                )),
            }
        }
        let (mut handed, mut dropped) = (Vec::new(), Vec::new());
        for d in &with_lease {
            let Some(l) = d.lease.as_ref() else { continue };
            if !known.contains(&d.team) {
                continue;
            }
            match held.remove(&d.key()) {
                Some(epoch) if epoch == l.epoch => {
                    let extra = match (l.commit.clone(), local::known_repo(&d.record, &repos)) {
                        (Some(c), Some(r)) => {
                            // The runner's own commit, already made, goes to the task's
                            // push target before the release (never a new commit).
                            if let Some(e) = self.remote_of_mirror(r) {
                                self.push_at_restart(d, l.epoch, r, &e, &c).await;
                            }
                            let (r, b) = (r.clone(), d.branch.clone());
                            let (head, pushed) = tokio::task::spawn_blocking(move || {
                                let head = local::branch_head(&r, &b);
                                // A mirror notes what was pushed.
                                let pushed = local::is_mirror(&r)
                                    && head.is_some()
                                    && job::git(
                                        &r,
                                        &[
                                            "rev-parse",
                                            "--verify",
                                            "--quiet",
                                            &remote::pushed_ref(&b),
                                        ],
                                    )
                                    .ok()
                                        == head;
                                (head, pushed)
                            })
                            .await
                            .unwrap_or((None, false));
                            let place = match &d.record.push_target {
                                _ if !pushed => "not pushed".to_string(),
                                Some(t) if t.workspace == remote::PushKind::Fork => {
                                    format!("and was pushed to the fork {}", t.address)
                                }
                                _ => "and was pushed to the task's repository".to_string(),
                            };
                            (head.as_deref() == Some(c.as_str())).then(|| {
                                format!(
                                    "The runner's commit {} made before the restart is kept on branch {} on its computer ({place}).",
                                    &c[..c.len().min(12)],
                                    d.branch,
                                )
                            })
                        }
                        // The entry is gone from the settings: no push, and no git there.
                        (Some(_), None) if d.record.push_target.is_some() => {
                            self.log
                                .warn(format!("{}: {}", d.task(), remote::PUSH_TARGET_CHANGED));
                            None
                        }
                        _ => None,
                    };
                    match job::release_restarted(
                        &self.api,
                        &self.token,
                        &self.log,
                        (&d.team, d.seq, l.epoch),
                        extra.as_deref(),
                    )
                    .await
                    {
                        job::Outcome::Released(_) => handed.push(d.task()),
                        job::Outcome::LeaseLost => {
                            self.log.info(format!(
                                "{}: no longer this runner's (the release was refused as lost): dropped locally",
                                d.task()
                            ));
                            dropped.push(d.task());
                        }
                        _ => {}
                    }
                }
                _ => {
                    self.log.info(format!(
                        "{}: held by the runner before this one but no longer by this runner (released, reassigned or finished meanwhile): dropped locally, nothing written",
                        d.task()
                    ));
                    dropped.push(d.task());
                }
            }
            local::end_lease(&d.path);
            // A `none` task's directory holds nothing to keep (handed back or
            // dropped, its next attempt starts in a new one).
            if d.record.is_scratch() {
                if let Err(e) = local::remove_scratch(&work_dir, &d.path) {
                    self.log
                        .warn(format!("{}: its directory was not removed: {e}", d.task()));
                }
            }
        }
        let mut left: Vec<String> = held.keys().map(|(t, n)| format!("{t}#{n}")).collect();
        left.sort();
        for k in left {
            self.log.warn(format!(
                "{k} is held by this runner but has no lease file here: it is left to the lease's end"
            ));
        }
        if !handed.is_empty() {
            self.log.info(format!(
                "handed back at start ({}): {}",
                job::Reason::RunnerRestarted.text(),
                handed.join(", ")
            ));
        }
        self.set_status(|s| {
            s.handed_back = handed;
            s.dropped_at_start = dropped;
        });
    }

    /// Read the state of each task in `pending.cleanup` and clean its directories when it is
    /// final (a running task is looked at again when its run ends).
    #[cfg(unix)]
    async fn clean_pending(&mut self) -> Result<(), Fail> {
        let Some(w) = self.work.as_ref() else {
            self.pending.cleanup.clear();
            return Ok(());
        };
        let running: HashSet<(String, i64)> =
            w.slots.iter().filter_map(|s| s.task.clone()).collect();
        let work_dir = w.setup.work_dir.clone();
        let repos = self.repo_paths();
        let owner = self.owner();
        while let Some(key) = self.pending.cleanup.pop_first() {
            if running.contains(&key) {
                continue;
            }
            // Taken off the list first: a failed read is tried again later (with a backoff)
            // and never holds up the other tasks.
            let path = format!("/v1/teams/{}/tasks/{}", key.0, key.1);
            let state = match self.api.get_authed(&path, &self.token).await {
                Ok(r) if r.status.is_success() => {
                    r.body["task"]["state"].as_str().unwrap_or("").to_string()
                }
                // Gone (a deleted task or team) or unreadable: nothing is touched.
                Ok(r) if r.status == reqwest::StatusCode::NOT_FOUND => {
                    self.log.info(format!(
                        "{}#{}: the server no longer has it; its local worktree and branch are left as they are",
                        key.0, key.1
                    ));
                    continue;
                }
                Ok(r) => {
                    self.cleanup_later(key, &explain(&r));
                    continue;
                }
                Err(e) => {
                    self.cleanup_later(key, &e);
                    continue;
                }
            };
            self.cleanup_retry.remove(&key);
            if !local::is_final(&state) {
                continue;
            }
            let dirs: Vec<local::TaskDir> = local::task_dirs(&work_dir, &owner)
                .into_iter()
                .filter(|d| d.key() == key && d.lease.is_none() && d.tampered.is_none())
                .collect();
            for d in dirs {
                let (wd, rp, dd) = (work_dir.clone(), repos.clone(), d.clone());
                let res = tokio::task::spawn_blocking(move || local::clean_final(&wd, &dd, &rp))
                    .await
                    .unwrap_or_else(|_| Err("the cleanup did not finish".into()));
                match res {
                    Ok(c) => {
                        self.log.info(format!(
                            "{} is {state}: its worktree is gone; branch {} {}",
                            d.task(),
                            d.branch,
                            if c.branch_deleted {
                                "deleted"
                            } else if c.branch_kept {
                                "kept (its work is not merged or pushed anywhere else; delete it with git when no longer wanted)"
                            } else {
                                "not found"
                            }
                        ));
                        self.set_status(|s| {
                            s.cleanup.worktrees_removed += c.worktree_removed as u64;
                            s.cleanup.branches_deleted += c.branch_deleted as u64;
                            s.cleanup.branches_kept += c.branch_kept as u64;
                        });
                    }
                    Err(e) => self
                        .log
                        .warn(format!("{}: the cleanup was not done: {e}", d.task())),
                }
            }
        }
        self.refresh_records();
        self.publish_kept();
        Ok(())
    }

    /// A task whose state could not be read for the cleanup: tried again after a backoff
    /// (10 s doubling, at most 10 min).
    fn cleanup_later(&mut self, key: (String, i64), why: &str) {
        let n = self
            .cleanup_retry
            .get(&key)
            .map(|(_, n)| n + 1)
            .unwrap_or(0);
        let wait = Duration::from_secs(10)
            .saturating_mul(2u32.saturating_pow(n.min(6)))
            .min(Duration::from_secs(600));
        self.log.warn(format!(
            "{}#{}: its state could not be read for the cleanup ({}); trying again in {} s",
            key.0,
            key.1,
            crate::login::clean(why),
            wait.as_secs()
        ));
        self.cleanup_retry
            .insert(key, (tokio::time::Instant::now() + wait, n));
    }

    /// Cleanup reads whose backoff is over go back on the list.
    fn cleanup_due(&mut self) {
        let now = tokio::time::Instant::now();
        let due: Vec<(String, i64)> = self
            .cleanup_retry
            .iter()
            .filter(|(_, (at, _))| *at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        if !due.is_empty() {
            // Each keeps its count; the time is set again on its next failure.
            self.pending.cleanup.extend(due);
            self.retry_at = now;
        }
    }

    /// The kept branches and the lease files of teams no longer watched, in the status.
    fn publish_kept(&self) {
        #[cfg(unix)]
        if let Some(w) = self.work.as_ref() {
            let owner = self.owner();
            let kept: Vec<KeptStatus> = local::kept_list(&w.setup.work_dir, &owner)
                .into_iter()
                .map(|(task, branch, age_secs)| KeptStatus {
                    task,
                    branch,
                    age_secs,
                })
                .collect();
            let other =
                local::lease_files_of_other_teams(&w.setup.work_dir, &owner, &self.settings.teams);
            self.set_status(|s| {
                s.cleanup.kept_branches = kept;
                s.lease_files_other_teams = other;
            });
        }
    }

    /// Who this runner's task directories belong to.
    fn owner(&self) -> local::Owner {
        local::Owner {
            server: self.api.server.clone(),
            account: self.serves.account.clone(),
            runner: self.runner_uid.clone(),
        }
    }

    /// Tests only: the runner's own work folder and owner (after [`Runner::enable_work`]).
    #[doc(hidden)]
    pub fn work_place(&self) -> Option<(std::path::PathBuf, local::Owner)> {
        self.work
            .as_ref()
            .map(|w| (w.setup.work_dir.clone(), self.owner()))
    }

    /// Tampered worktrees over the cap go (oldest first); the rest are listed in the status.
    fn cap_tampered(&mut self) {
        #[cfg(unix)]
        {
            let Some(w) = self.work.as_ref() else {
                return;
            };
            let work_dir = w.setup.work_dir.clone();
            let owner = self.owner();
            let (removed, errors) = local::cap_tampered(
                &work_dir,
                &owner,
                w.setup.tampered_keep_max,
                w.setup.tampered_keep,
                &self.repo_paths(),
            );
            for t in &removed {
                self.log.info(format!(
                    "{t}: its tampered worktree was removed (over the cap of {} or older than {} days)",
                    w.setup.tampered_keep_max,
                    w.setup.tampered_keep.as_secs() / 86_400
                ));
            }
            for e in errors {
                self.log
                    .warn(format!("a tampered worktree was not removed: {e}"));
            }
            let list: Vec<TamperedStatus> = local::tampered_list(&work_dir, &owner)
                .into_iter()
                .map(|(task, age_secs)| TamperedStatus { task, age_secs })
                .collect();
            self.set_status(|s| {
                s.cleanup.tampered_removed += removed.len() as u64;
                s.cleanup.tampered = list;
            });
            self.tampered_check_at = tokio::time::Instant::now() + Duration::from_secs(3600);
            self.tend_mirrors();
            if !removed.is_empty() {
                self.refresh_records();
            }
        }
    }
}

/// `text` without control characters and with `secret` replaced by `<redacted>`.
pub fn redacted(text: &str, secret: &str) -> String {
    let t = crate::login::clean(text);
    if secret.is_empty() {
        t
    } else {
        t.replace(secret, "<redacted>")
    }
}

/// Resolves when `rx` holds true (or its sender is gone).
pub async fn wait_true(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod accept_status_tests {
    use super::*;

    #[test]
    fn the_status_says_what_is_taken_and_why_not() {
        let own = settings::Accept::default();
        let a = AcceptStatus::of(&own, &matching::Foreign::default(), None);
        assert_eq!(
            a.takes,
            "own account's tasks only ([accept] scope = \"own\")"
        );
        assert!(a.plan_kind.is_none() && a.not_taken.is_empty());
        let any = settings::Accept {
            any: true,
            read: true,
            code: true,
            ..settings::Accept::default()
        };
        let consumer = plan::PlanRead {
            kind: plan::PlanKind::Consumer,
            how: "it timed out",
        };
        let f = matching::foreign_policy(&any, Some(consumer.kind), false, false, false);
        let a = AcceptStatus::of(&any, &f, Some(consumer));
        assert_eq!(a.takes, "own account's tasks only");
        assert_eq!(a.plan_kind.as_deref(), Some("consumer"));
        assert_eq!(a.plan_read.as_deref(), Some("it timed out"));
        assert!(a.not_taken[0].starts_with("consumer plan: other accounts' tasks refused"));
        let api = plan::PlanRead {
            kind: plan::PlanKind::ApiKey,
            how: "read",
        };
        let f = matching::foreign_policy(&any, Some(api.kind), false, false, false);
        let a = AcceptStatus::of(&any, &f, Some(api));
        assert_eq!(a.takes, "other accounts' read (workspace none)");
        assert_eq!(
            a.not_taken,
            vec!["class code: write-only jobs are not built yet".to_string()]
        );
        // The policy and the log follow a new read only when it changes something.
        let status: SharedStatus = Arc::new(Mutex::new(Status::default()));
        let (log, buf) = Log::buffer(true);
        assert!(apply_plan(&any, api, &status, &log));
        assert!(!apply_plan(&any, api, &status, &log));
        assert!(status.lock().unwrap().foreign.read);
        let text = buf.text();
        assert_eq!(
            text.matches("model sign-in kind: api_key").count(),
            1,
            "{text}"
        );
        assert!(apply_plan(&any, consumer, &status, &log));
        assert!(!status.lock().unwrap().foreign.any());
    }

    /// `same_company = true` on a personal subscription: the status and the log say it has no
    /// effect and why; nothing from other accounts is taken.
    #[test]
    fn the_status_and_log_say_same_company_has_no_effect_on_a_personal_subscription() {
        let company = settings::Accept {
            any: true,
            read: true,
            same_company: true,
            ..settings::Accept::default()
        };
        let consumer = plan::PlanRead {
            kind: plan::PlanKind::Consumer,
            how: "read (no API key, cloud or company plan named)",
        };
        let status: SharedStatus = Arc::new(Mutex::new(Status::default()));
        let (log, buf) = Log::buffer(true);
        apply_plan(&company, consumer, &status, &log);
        let st = status.lock().unwrap();
        assert!(!st.foreign.any() && !st.foreign.company_only);
        assert_eq!(st.accepts.takes, "own account's tasks only");
        assert_eq!(
            st.accepts.not_taken,
            vec![matching::SAME_COMPANY_PERSONAL.to_string()]
        );
        let text = buf.text();
        assert!(
            text.contains(&format!(
                "other accounts' tasks: {}",
                matching::SAME_COMPANY_PERSONAL
            )),
            "{text}"
        );
    }
}
