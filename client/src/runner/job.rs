//! One task run by one worker.
//!
//! claim (lease epoch) → read the task → a git worktree of the local repository on branch
//! `agent/<team>-<n>-<short id>` under the runner's work directory → worker key, MCP
//! configuration and rules beside it → attempt `started` → start the worker warm → the brief
//! as its first message → wait for the turn's end while a separate task ticks the lease →
//! report the tokens → **the runner commits** what the agent changed (the agent has no
//! shell) → submit (or `done` for a task without review) with the summary, branch and commit.
//!
//! - `lease_lost` (a tick answers it, or any write is refused with it): the worker is killed
//!   at once and nothing more is written to the board; the worktree is kept (logged).
//! - A crash, a failed turn, the turn timeout, a lease that could not be renewed in time, or
//!   the runner stopping: the worker is killed and the task released with a short reason from
//!   a closed set ([`Reason`]); details (git and worker stderr, paths) go to the local log only.
//! - The runner pushes nothing; the worktree and branch stay for the reviewer.
//! - The worker's tokens are measured as it goes ([`AttemptMeter`]), priced from
//!   the runner's table, reported on every end after the start, and held to the task's
//!   limits (crossing one stops the worker and releases with `budget exceeded`); a worker
//!   silent for `worker_idle` or past the task deadline is stopped (`worker timed out`).
//! - The task is held on the runner-wide ticker from the claim until its release
//!   or submit is answered; no tick confirmed for `self_stop` stops the worker and nothing
//!   more is written ([`Outcome::SelfStopped`]). The task directory is made right after the
//!   claim with two small 0600 files: `lease.json` (team, number, epoch, branch, the runner's
//!   commit once made; removed when the run ends, kept when the task may still be held) for
//!   the hand-back after a restart, and `task.json` (the record the cleanup reads, [`super::local`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::watch;

use crate::api::{explain, Api, Reply};
use crate::Token;

use super::brief;
use super::lease::{Hold, Leases, Tick};
use super::log::{utc_now, Log};
use super::matching::{Take, Workspace};
use super::pool::UsageLimits;
use super::profile::{resolved, Fixed};
use super::usage::{self, Budget, Crossed, Meter, Prices, TaskUsage};
use super::worker::{random_hex, uuid_v4, Event, Product, StartSpec, Worker};
use super::worker_api::{Grant, Grants};
use super::{SharedStatus, WorkerStatus};

/// How the runner runs workers.
#[derive(Clone)]
pub struct WorkSetup {
    pub product: Arc<dyn Product>,
    /// Where worktrees and per-task files go (created 0700; never inside the credentials
    /// directory, see [`check_work_dir`]).
    pub work_dir: PathBuf,
    /// The runner's worker socket (inside its 0700 directory).
    pub socket: PathBuf,
    /// How the agent starts `cosmea worker-mcp`: the program and its arguments.
    pub worker_mcp: Vec<String>,
    pub lease_ms: i64,
    pub tick: Duration,
    /// A run stops its worker and writes nothing more when no tick confirmed its
    /// task for this long (below the server's rescue, [`super::lease::check_timing`]).
    pub self_stop: Duration,
    /// Tampered worktrees kept for inspection: at most this many, this long.
    pub tampered_keep_max: usize,
    pub tampered_keep: Duration,
    pub turn_timeout: Duration,
    /// A task released after a failed run is not taken again for this long.
    pub retry_after: Duration,
    /// The identity of the runner's commits (name, email); None: the repository's own user.
    pub commit_identity: Option<(String, String)>,
    /// Directories the agent may never read or write besides the user's checkout (the
    /// credentials directory).
    pub deny_dirs: Vec<PathBuf>,
    /// The agent program's pre-tool hook: this program and `worker-hook`.
    pub hook: Vec<String>,
    /// The user's home (credential places under it are denied to workers).
    pub home: Option<PathBuf>,
    /// Every repository checkout in the settings (no worker may read any of them).
    pub checkouts: Vec<PathBuf>,
    /// The runner's whole commit step (checks, add, commit) may take this long; git is then
    /// killed and the task released.
    pub commit_timeout: Duration,
    /// Most bytes of new and changed files the runner commits for one task.
    pub commit_max_bytes: u64,
    /// Tests only: accept a work directory under a temporary directory. There is no settings
    /// key for it (the settings refuse unknown keys) and no environment variable; only a
    /// program that builds this structure itself can set it.
    #[doc(hidden)]
    pub allow_temp_work_dir: bool,
    /// The pool: between two slot openings while tasks wait; an idle slot above
    /// `pool_min` closes after `pool_idle`; a usage limit without a stated end lasts
    /// `limit_backoff`.
    pub grow_cooldown: Duration,
    pub pool_idle: Duration,
    pub limit_backoff: Duration,
    /// Products besides `product` that have workers here.
    pub more_products: Vec<Arc<dyn Product>>,
    /// The runner's limits per task, each product's own (by name), the price
    /// table, how long a worker may be silent, the optional deadline from the claim, and how
    /// long a stop waits for the running tasks to be released.
    pub budget: Budget,
    pub product_budgets: std::collections::BTreeMap<String, Budget>,
    pub prices: Prices,
    pub worker_idle: Duration,
    pub task_deadline: Option<Duration>,
    pub shutdown_timeout: Duration,
    /// Tests only: the commit step waits this long first (until the run is stopped), as a
    /// slow git would. No settings key, like `allow_temp_work_dir`.
    #[doc(hidden)]
    pub commit_hold: Option<Duration>,
    /// Network git calls (time limit) and mirrors (size, days unused).
    pub net: super::remote::NetLimits,
    /// How long a worker's question waits for its answer (`answer_wait_secs`,
    /// sent to the board as the question's timeout); how often a parked run reads its
    /// question when no change row woke it ([`super::answers::ANSWER_POLL`]); and how long
    /// past the wait it still lets the board expire the question before it gives up itself
    /// ([`super::answers::ANSWER_GRACE`]; tests set them shorter).
    pub answer_wait: Duration,
    /// The most time one attempt may spend waiting for answers, all its
    /// questions together (`answer_wait_total_secs`).
    pub answer_wait_total: Duration,
    pub answer_poll: Duration,
    pub answer_grace: Duration,
    /// Approval requests the runner posts per attempt (`approval_requests_max`).
    pub approval_requests_max: u32,
    /// How long a write-only job waits for one `run_checks` result
    /// (`check_wait_secs`; tests set it shorter).
    pub check_wait: Duration,
    /// How long the server lets another account's attempt run after its
    /// claim (`foreign_hold_secs`) and the time kept free before that to submit
    /// (`check_submit_margin_secs`). No check wait runs past claim + hold − margin.
    pub foreign_hold: Duration,
    pub check_submit_margin: Duration,
    /// A check is refused once less than this is left before that deadline
    /// ([`CHECK_MIN_LEFT`]; tests set it shorter).
    pub check_min_left: Duration,
    /// `[accept.tools]`, the programs a write-only job's `check_files` runs.
    pub safe_tools: super::safe_tools::SafeTools,
}

/// The least time left before the check deadline (claim + hold − margin) for
/// `run_checks` to request a check at all.
pub const CHECK_MIN_LEFT: Duration = Duration::from_secs(300);

/// Time left until an attempt's check deadline, `claimed_at + hold − margin`
/// (zero once it has passed, or when the margin is not smaller than the hold).
pub fn check_time_left(
    claimed_at: tokio::time::Instant,
    now: tokio::time::Instant,
    hold: Duration,
    margin: Duration,
) -> Duration {
    hold.saturating_sub(margin)
        .saturating_sub(now.saturating_duration_since(claimed_at))
}

/// Why a task was released: the only texts that go to the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    WorkspaceNotPrepared,
    TaskUnreadable,
    WorkerNotStarted,
    WorkerCrashed,
    WorkerTimedOut,
    TurnFailed,
    WorkerOutputBroken,
    LeaseNotRenewed,
    CommitFailed,
    SubmitRefused,
    RunnerStopping,
    WorkspaceTampered,
    CommitTimedOut,
    WorkTooLarge,
    RepositoryUsesFilters,
    UsageLimited,
    RunnerFailed,
    /// A limit on tokens or cost was crossed (the worker was stopped).
    BudgetExceeded,
    /// A cost budget is set but a model the worker uses has no price.
    NoPrice,
    /// A new runner hands back what the one before it still held.
    RunnerRestarted,
    /// The remote has no such base ref (the task's own value; the server records
    /// this text as `released`).
    BaseRefMissing,
    /// The push of the runner's commit was refused or failed (the branch is kept
    /// on this computer).
    PushFailed,
    /// Git configuration on this computer would send the fetch or push of
    /// the allowlisted remote elsewhere (`insteadOf`, `remote.<url>.*`).
    RemoteRewritten,
    /// The base tree is over `checkout_max_mb`, has submodules or a link leaving the tree.
    CheckoutRefused,
    /// The work holds something that looks like a secret: not pushed.
    PushWithheld,
    /// Another task held the remote's mirror longer than `mirror_wait_secs`.
    MirrorBusy,
}

impl Reason {
    pub fn text(self) -> &'static str {
        match self {
            Reason::WorkspaceNotPrepared => "workspace could not be prepared",
            Reason::TaskUnreadable => "task could not be read",
            Reason::WorkerNotStarted => "worker could not start",
            Reason::WorkerCrashed => "worker crashed",
            Reason::WorkerTimedOut => "worker timed out",
            Reason::TurnFailed => "worker turn failed",
            Reason::WorkerOutputBroken => "worker output unreadable",
            Reason::LeaseNotRenewed => "lease could not be renewed",
            Reason::CommitFailed => "work could not be committed",
            Reason::SubmitRefused => "submit was refused",
            Reason::RunnerStopping => "runner stopping",
            Reason::WorkspaceTampered => "workspace was tampered with",
            Reason::CommitTimedOut => "commit timed out",
            Reason::WorkTooLarge => "work too large to commit",
            Reason::RepositoryUsesFilters => "repository uses git filters (not supported yet)",
            Reason::UsageLimited => "product usage limit reached",
            Reason::RunnerFailed => "runner error",
            Reason::BudgetExceeded => "budget exceeded",
            Reason::NoPrice => "no price for the model",
            Reason::RunnerRestarted => "runner restarted",
            Reason::BaseRefMissing => "base ref not found on the remote",
            Reason::PushFailed => "work could not be pushed",
            Reason::RemoteRewritten => "git configuration rewrites the remote",
            Reason::CheckoutRefused => {
                "base tree refused (too large, submodules or links leaving it)"
            }
            Reason::PushWithheld => "push withheld: possible secret in the work",
            Reason::MirrorBusy => "mirror busy for too long",
        }
    }
}

/// Whether and when the same task (or repository) may be tried again.
#[derive(Debug, Clone, PartialEq)]
pub enum Retry {
    Soon,
    Later,
    /// The repository cannot hold agent branches until a person fixes it (a branch named
    /// `agent`): no task of it is taken again until the runner restarts.
    BlockRepository(PathBuf),
    /// This task is not taken again by this runner until it restarts (a
    /// write-only worker changed nothing: taking it again would loop; or the
    /// claim was refused `review_required`).
    BlockTask,
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Submitted,
    Released(Reason),
    LeaseLost,
    NotClaimed(String),
    /// Something failed after the claim and the release failed too.
    Failed(String),
    /// No tick confirmed the task for `self_stop`: the worker was stopped and
    /// nothing more was written (the server's rescue or the lease's end frees the task).
    SelfStopped,
}

#[derive(Clone)]
pub struct JobCtx {
    pub api: Api,
    pub token: Token,
    pub account: String,
    pub runner_name: String,
    pub log: Log,
    pub status: SharedStatus,
    pub grants: Grants,
    pub setup: WorkSetup,
    /// The runner's lease ticker (one for every running task).
    pub leases: Leases,
    /// The pool slot this run uses: its entry in the status' `workers`.
    pub slot: u32,
    /// The product this run's worker is (one of the pool's products).
    pub product: Arc<dyn Product>,
    /// Where a usage limit the product reports goes at once (the runner stops claiming for
    /// that product).
    pub limits: UsageLimits,
    /// The lease epoch once claimed (the runner releases the task if the run itself fails).
    pub claimed: Arc<std::sync::OnceLock<i64>>,
    /// Who the task directories belong to (server, account, runner).
    pub owner: super::local::Owner,
    /// Where the runner's change handler wakes a run parked on a question.
    pub wakes: super::answers::Wakes,
    /// The `Read first` refusals already on the tasks' threads (one for the whole runner).
    pub read_first_notes: ReadFirstNotes,
}

/// Why a task's `Read first` line is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadFirstRefusal {
    Many,
    Path,
    /// A `none` task.
    NoRepository,
    Missing,
    /// Missing, and the start commit is an earlier attempt's checkpoint: committing the file
    /// to the base would not help.
    MissingInCheckpoint,
    NotAFile,
    TooLarge,
}

impl ReadFirstRefusal {
    /// The sentence for the board: fixed words and the start commit's first 12 digits, never
    /// the path or other text of the task.
    fn note(self, commit: &str) -> String {
        let c = &commit[..commit.len().min(12)];
        match self {
            ReadFirstRefusal::Many => {
                "The task's body has more than one \"Read first\" line; keep one.".into()
            }
            ReadFirstRefusal::Path => "The path on the task's \"Read first\" line is not accepted: use a relative path of ASCII letters, digits, \".\", \"_\", \"-\" and \"/\", without \"..\" and outside \".git\".".into(),
            ReadFirstRefusal::NoRepository => "The task has a \"Read first\" line but no repository (workspace none): remove the line or give the task a repository.".into(),
            ReadFirstRefusal::Missing => format!("The file on the task's \"Read first\" line is not in the commit this task starts from ({c}): commit it there (and push it for a git task), or edit the task."),
            ReadFirstRefusal::MissingInCheckpoint => format!("This task continues from an earlier attempt's checkpoint ({c}), which does not have the file on its \"Read first\" line; a push to the base does not add it. Remove the line, or post a new task."),
            ReadFirstRefusal::NotAFile => format!("The path on the task's \"Read first\" line is not a regular file in the commit this task starts from ({c})."),
            ReadFirstRefusal::TooLarge => format!("The file on the task's \"Read first\" line is larger than 1 MiB in the commit this task starts from ({c})."),
        }
    }
}

/// Whether `path` (from [`brief::read_first`]) is a regular file of at most
/// [`brief::READ_FIRST_MAX_BYTES`] in `commit` of `repo`, whatever is on disk. `isolated`: a
/// write-only job's repository ([`IsolatedGit`]). The outer Err is git's own trouble.
async fn check_read_first(
    repo: PathBuf,
    commit: String,
    path: String,
    isolated: bool,
) -> Result<Result<(), ReadFirstRefusal>, String> {
    tokio::task::spawn_blocking(move || {
        let _iso = isolated.then(IsolatedGit::on);
        let out = git(
            &repo,
            &["ls-tree", "--full-tree", "-z", &commit, "--", &path],
        )?;
        let mut entries = out.split('\0').filter(|e| !e.is_empty());
        let Some(entry) = entries.next() else {
            return Ok(Err(ReadFirstRefusal::Missing));
        };
        // `<mode> <type> <object>\t<path>`
        let file = entry.split_once('\t').is_some_and(|(meta, name)| {
            name == path && (meta.starts_with("100644 blob ") || meta.starts_with("100755 blob "))
        });
        if !file || entries.next().is_some() {
            return Ok(Err(ReadFirstRefusal::NotAFile));
        }
        let size: u64 = git(&repo, &["cat-file", "-s", &format!("{commit}:{path}")])?
            .parse()
            .map_err(|_| "unreadable cat-file size".to_string())?;
        Ok(if size > brief::READ_FIRST_MAX_BYTES {
            Err(ReadFirstRefusal::TooLarge)
        } else {
            Ok(())
        })
    })
    .await
    .map_err(|_| "the \"Read first\" check did not finish".to_string())?
}

/// The body's `Read first` line, if it has one.
struct ReadFirst {
    path: Option<String>,
    /// [`RefusedAt::body`].
    body: u64,
}

impl ReadFirst {
    /// Err for a line that no commit can satisfy (`none`: the task has no repository).
    fn of(body: &str, none: bool) -> Result<ReadFirst, Stop> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut h = DefaultHasher::new();
        body.hash(&mut h);
        let mut line = ReadFirst {
            path: None,
            body: h.finish(),
        };
        match brief::read_first(body) {
            Ok(p) => line.path = p,
            Err(brief::ReadFirstError::Many) => {
                return Err(line.refused(ReadFirstRefusal::Many, ""))
            }
            Err(brief::ReadFirstError::Path) => {
                return Err(line.refused(ReadFirstRefusal::Path, ""))
            }
        }
        if none && line.path.is_some() {
            return Err(line.refused(ReadFirstRefusal::NoRepository, ""));
        }
        Ok(line)
    }

    fn refused(&self, why: ReadFirstRefusal, commit: &str) -> Stop {
        let at = RefusedAt {
            why,
            commit: commit.to_string(),
            body: self.body,
        };
        Stop::ReadFirst(at, self.path.clone())
    }

    /// [`check_read_first`] as a step of the preparation; without a path nothing runs.
    /// `checkpoint`: `commit` is an earlier attempt's checkpoint.
    async fn ready(
        &self,
        repo: PathBuf,
        commit: &str,
        isolated: bool,
        checkpoint: bool,
    ) -> Result<(), Stop> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        check_read_first(repo, commit.to_string(), path.clone(), isolated)
            .await
            .map_err(rel(Reason::WorkspaceNotPrepared))?
            .map_err(|why| match why {
                ReadFirstRefusal::Missing if checkpoint => ReadFirstRefusal::MissingInCheckpoint,
                w => w,
            })
            .map_err(|why| self.refused(why, commit))
    }
}

/// A refused `Read first` line: the start commit it was refused at (empty when none was
/// looked at) and a hash of the raw body, so that an edited body's refusal is a new one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RefusedAt {
    why: ReadFirstRefusal,
    commit: String,
    body: u64,
}

/// The last `Read first` refusal posted on each task's thread by this runner process: the
/// same one again (the task is tried every `retry_after`) posts no second note.
#[derive(Clone, Default)]
pub struct ReadFirstNotes(Arc<std::sync::Mutex<HashMap<(String, i64), RefusedAt>>>);

/// The most tasks [`ReadFirstNotes`] remembers; past it everything is forgotten (the cost is
/// one more note per task).
const READ_FIRST_NOTES_MAX: usize = 1000;

impl ReadFirstNotes {
    fn has(&self, task: &(String, i64), refused: &RefusedAt) -> bool {
        let m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        m.get(task) == Some(refused)
    }

    fn add(&self, task: (String, i64), refused: RefusedAt) {
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() >= READ_FIRST_NOTES_MAX && !m.contains_key(&task) {
            m.clear();
        }
        m.insert(task, refused);
    }
}

/// What a release says on the task's thread.
#[derive(Clone, Copy)]
enum ReleaseNote<'a> {
    /// The fixed reason only.
    Plain,
    /// Also one more runner-made sentence.
    With(&'a str),
    /// [`ReleaseNote::With`], or no note at all when this refusal's is already there.
    Once(&'a str, NoteOnce<'a>),
}

#[derive(Clone, Copy)]
struct NoteOnce<'a> {
    notes: &'a ReadFirstNotes,
    refused: &'a RefusedAt,
}

fn cap(s: &str, n: usize) -> String {
    let c = crate::login::clean(s);
    if c.chars().count() <= n {
        c
    } else {
        c.chars().take(n).collect::<String>() + "…"
    }
}

fn lease_lost(r: &Reply) -> bool {
    r.status == reqwest::StatusCode::CONFLICT && r.error() == "lease_lost"
}

/// What a step after the claim ended with: a fixed reason for the board and the details for
/// the local log.
enum Stop {
    Release(Reason, String),
    /// Also one more sentence on the release note, made by the runner from its own numbers
    /// (never agent text or a path).
    Noted(Reason, String, String),
    /// The body's `Read first` line is refused, with the file for the local log. Released as a
    /// [`Stop::Noted`] of [`Reason::WorkspaceNotPrepared`] whose note is posted once
    /// ([`NoteOnce`]).
    ReadFirst(RefusedAt, Option<String>),
    LeaseLost,
    /// No confirmed tick for `self_stop`: nothing more is written.
    SelfStopped,
    /// A write-only worker changed nothing and the no-changes submit was
    /// refused. Released as [`Reason::SubmitRefused`] (never counted,
    /// never feeds the pause streak) and not taken again by this runner ([`Retry::BlockTask`]).
    NoChanges(String),
}

/// What a run measured: finished turns, the turn under way (from the stream's
/// messages, so a killed worker still has numbers), and the program's running total as a
/// floor. Every part only grows.
#[derive(Debug, Default)]
pub struct AttemptMeter {
    done: Meter,
    current: Meter,
    floor: Meter,
    /// When the brief was sent, and how long the work took once it ended.
    started: Option<tokio::time::Instant>,
    ended: Option<Duration>,
    /// The limits this run is under.
    pub budget: Budget,
    /// The runner's price table for this run (a priced alias adds the name it stands for).
    pub prices: Prices,
    /// A container worker's egress proxy (its own count of the tokens).
    pub egress: Option<super::egress::EgressProxy>,
}

impl AttemptMeter {
    /// Everything so far, per model.
    pub fn total(&self) -> Meter {
        let mut t = self.done.clone();
        t.add(&self.current);
        t.max(&self.floor)
    }

    /// The turn under way reports its running numbers.
    pub fn progress(&mut self, turn: &Meter) {
        self.current = self.current.max(turn);
    }

    /// A turn ended with `turn`; `cumulative` is the program's running total.
    pub fn turn_done(&mut self, turn: &Meter, cumulative: &Meter) {
        let t = turn.max(&self.current);
        self.done.add(&t);
        self.current = Meter::default();
        self.floor = self.floor.max(cumulative);
    }

    pub fn start(&mut self) {
        self.started = Some(tokio::time::Instant::now());
    }

    pub fn stop_clock(&mut self) {
        if self.ended.is_none() {
            self.ended = self.started.map(|s| s.elapsed());
        }
    }

    pub fn started(&self) -> bool {
        self.started.is_some()
    }

    pub fn secs(&self) -> u64 {
        self.ended
            .or_else(|| self.started.map(|s| s.elapsed()))
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
}

/// After the computer slept past a deadline, how long a worker still gets once it is awake.
pub const WAKE_GRACE: Duration = Duration::from_secs(60);
/// How often the wall clock is compared with the deadline.
pub const WALL_CHECK: Duration = Duration::from_secs(10);

/// The turn's deadline given both clocks. Tokio's clock (like the system's
/// monotonic one on macOS) stands still while the computer sleeps, so a deadline measured on it
/// alone moves later by every sleep. When the wall clock says the deadline passed, the worker
/// gets one [`WAKE_GRACE`] from that moment (set once in `grace`), not a kill the moment the
/// laptop wakes; otherwise the monotonic deadline.
pub fn wall_deadline_check(
    deadline: tokio::time::Instant,
    wall_deadline: std::time::SystemTime,
    now: tokio::time::Instant,
    wall_now: std::time::SystemTime,
    grace: &mut Option<tokio::time::Instant>,
) -> tokio::time::Instant {
    if grace.is_none() && wall_now >= wall_deadline && now < deadline {
        *grace = Some(now + WAKE_GRACE);
    }
    match grace {
        Some(g) => (*g).min(deadline),
        None => deadline,
    }
}

/// The stop for a crossed limit: its fixed reason and the numbers for the note.
fn crossed_stop(x: &Crossed) -> Stop {
    let reason = match x {
        Crossed::NoPrice { .. } => Reason::NoPrice,
        _ => Reason::BudgetExceeded,
    };
    let note = x.note();
    Stop::Noted(reason, note.clone(), note)
}

/// With a cost limit in `budget`, the product's configured model must have a price (else no
/// meter): Err(the model, or a word that none is set).
pub fn price_ready(budget: &Budget, prices: &Prices, model: Option<&str>) -> Result<(), String> {
    if budget.max_cost_micros.is_none() {
        return Ok(());
    }
    match model {
        None => Err("(the program's default; set the product's model)".into()),
        Some(m) if prices.lookup(m).is_none() => Err(usage::model_name(m)),
        Some(_) => Ok(()),
    }
}

fn rel(reason: Reason) -> impl FnOnce(String) -> Stop {
    move |detail| Stop::Release(reason, detail)
}

struct Claimed {
    team: String,
    seq: i64,
    epoch: i64,
}

impl JobCtx {
    /// Change this run's entry in the status' `workers` (None: the slot is idle again).
    fn set_worker(&self, f: impl FnOnce(&mut Option<WorkerStatus>)) {
        let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let i = st.workers.iter().position(|w| w.id == self.slot);
        let mut cur = i.map(|i| st.workers[i].clone());
        f(&mut cur);
        let mut w = cur.unwrap_or_else(|| WorkerStatus::idle(self.slot, self.product.name()));
        w.totals = st.slot_totals.get(&self.slot).cloned().unwrap_or_default();
        match i {
            Some(i) => st.workers[i] = w,
            None => {
                st.workers.push(w);
                st.workers.sort_by_key(|w| w.id);
            }
        }
    }

    fn set_state(&self, state: &str) {
        self.set_worker(|w| {
            if let Some(w) = w {
                w.state = state.into();
            }
        })
    }

    fn path(&self, c: &Claimed, op: &str) -> String {
        format!("/v1/teams/{}/tasks/{}/{op}", c.team, c.seq)
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Reply, String> {
        self.api.post_json_authed(path, &self.token, body).await
    }

    /// Report on the attempt; Ok(true) when the board accepted it.
    async fn report(&self, c: &Claimed, mut body: Value) -> Result<bool, Stop> {
        body["leaseEpoch"] = json!(c.epoch);
        match self.post(&self.path(c, "attempt"), &body).await {
            Ok(r) if r.status.is_success() => Ok(true),
            Ok(r) if lease_lost(&r) => Err(Stop::LeaseLost),
            Ok(r) => {
                self.log.warn(format!(
                    "{}#{}: the attempt report was refused: {}",
                    c.team,
                    c.seq,
                    explain(&r)
                ));
                Ok(false)
            }
            Err(e) => {
                self.log
                    .warn(format!("{}#{}: attempt report: {e}", c.team, c.seq));
                Ok(false)
            }
        }
    }

    /// Send the refusals the board does not have yet (and the counts) on the attempt. A lost
    /// lease ends it with nothing written.
    async fn flush_permissions(&self, c: &Claimed, grant: &Grant) -> Result<(), Stop> {
        let Some(u) = grant.unsent() else {
            return Ok(());
        };
        if self.report(c, json!({ "permissions": u.json() })).await? {
            grant.mark_sent(&u);
        }
        Ok(())
    }

    /// Release with a fixed reason; only when that succeeded, say why on the task's thread
    /// (the store keeps no release reason).
    async fn release(&self, c: &Claimed, reason: Reason, detail: &str) -> Outcome {
        self.release_noted(c, reason, detail, ReleaseNote::Plain)
            .await
    }

    /// [`JobCtx::release`] with more to say on the note (runner-made text only).
    async fn release_noted(
        &self,
        c: &Claimed,
        reason: Reason,
        detail: &str,
        note: ReleaseNote<'_>,
    ) -> Outcome {
        release_task(&self.api, &self.token, &self.log, c, reason, detail, note).await
    }
}

/// Release `c` with a fixed reason; only when that succeeded, say why on the task's thread
/// (what `note` asks for).
async fn release_task(
    api: &Api,
    token: &Token,
    log: &Log,
    c: &Claimed,
    reason: Reason,
    detail: &str,
    note: ReleaseNote<'_>,
) -> Outcome {
    let (extra, once) = match note {
        ReleaseNote::Plain => (None, None),
        ReleaseNote::With(x) => (Some(x), None),
        ReleaseNote::Once(x, o) => (Some(x), Some(o)),
    };
    let task = || (c.team.clone(), c.seq);
    let post =
        |path: String, body: Value| async move { api.post_json_authed(&path, token, &body).await };
    {
        log.warn(format!(
            "{}#{}: {}: {}",
            c.team,
            c.seq,
            reason.text(),
            cap(detail, 600)
        ));
        let body = json!({ "leaseEpoch": c.epoch, "reason": reason.text() });
        let call = tokio::time::timeout(
            Duration::from_secs(10),
            post(
                format!("/v1/teams/{}/tasks/{}/release", c.team, c.seq),
                body,
            ),
        )
        .await
        .unwrap_or_else(|_| Err("no answer within 10 s".into()));
        match call {
            Ok(r) if r.status.is_success() => {
                log.info(format!("released {}#{}: {}", c.team, c.seq, reason.text()));
                if once.is_some_and(|o| o.notes.has(&task(), o.refused)) {
                    return Outcome::Released(reason);
                }
                let note = json!({
                    "kind": "note",
                    "task": c.seq,
                    "text": match extra {
                        Some(x) => format!("The runner released this task: {}. {}", reason.text(), cap(x, 300)),
                        None => format!("The runner released this task: {}.", reason.text()),
                    },
                });
                let posted = tokio::time::timeout(
                    Duration::from_secs(10),
                    post(format!("/v1/teams/{}/posts", c.team), note),
                )
                .await;
                if !matches!(posted, Ok(Ok(ref r)) if r.status.is_success()) {
                    log.warn(format!(
                        "{}#{}: the release note was not posted",
                        c.team, c.seq
                    ));
                } else if let Some(o) = once {
                    // Only a posted note counts: one that failed is tried at the next refusal.
                    o.notes.add(task(), o.refused.clone());
                }
                Outcome::Released(reason)
            }
            Ok(r) if lease_lost(&r) => Outcome::LeaseLost,
            Ok(r) => {
                let e = explain(&r);
                log.error(format!(
                    "{}#{}: the release was refused ({e}); the lease runs out by itself",
                    c.team, c.seq
                ));
                Outcome::Failed(format!("{}; release refused", reason.text()))
            }
            Err(e) => {
                log.error(format!(
                    "{}#{}: cannot release ({e}); the lease runs out by itself",
                    c.team, c.seq
                ));
                Outcome::Failed(format!("{}; release failed", reason.text()))
            }
        }
    }
}

/// Configuration every git call of the runner carries, so nothing written in a worktree can
/// make git run a program: no fsmonitor, no hooks, no submodule work, no untracked cache, no
/// attribute file from the user's settings, no `file://` transport, no signing program.
/// Filter drivers are switched off per call ([`filter_overrides`]).
pub const GIT_HARDENING: [&str; 10] = [
    "core.fsmonitor=false",
    "core.hooksPath=/dev/null",
    "diff.ignoreSubmodules=all",
    "submodule.recurse=false",
    "status.submoduleSummary=false",
    "core.untrackedCache=false",
    "protocol.file.allow=never",
    "core.attributesFile=/dev/null",
    "commit.gpgsign=false",
    "tag.gpgsign=false",
];

/// How long one git call of the runner may take outside the commit step.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(600);

/// Test seam: while set to `Some`, every directory the runner starts git in
/// ([`git_command`]) is noted here (tests check that a `none` task runs no git). Unset (the
/// default) it notes nothing.
#[doc(hidden)]
pub static GIT_SPY: std::sync::Mutex<Option<Vec<PathBuf>>> = std::sync::Mutex::new(None);

/// Test seam: while set to `Some`, the whole argument list of every git call
/// run through [`run_git_watched`] is noted, and whether it ran without the system and user
/// configuration (tests check a write-only job's flags and that no network transport ran).
#[doc(hidden)]
pub static GIT_SPY_ARGS: std::sync::Mutex<Option<Vec<SpiedGit>>> = std::sync::Mutex::new(None);

/// One spied git call: its arguments and whether it read no user configuration.
#[doc(hidden)]
pub type SpiedGit = (Vec<String>, bool);

thread_local! {
    static ISOLATED_GIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The task folders of the write-only jobs running now (a git
/// call inside one without [`IsolatedGit`] trips a debug assertion in [`git_command`]).
static BUNDLE_FOLDERS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

fn in_bundle_folder(dir: &Path) -> bool {
    BUNDLE_FOLDERS
        .lock()
        .map(|v| v.iter().any(|f| dir.starts_with(f)))
        .unwrap_or(false)
}

/// A write-only job's task folder, registered for the run's length (also the
/// relay's temporary check and base repositories).
pub(crate) struct BundleFolder(PathBuf);

impl BundleFolder {
    pub(crate) fn register(dir: &Path) -> BundleFolder {
        if let Ok(mut v) = BUNDLE_FOLDERS.lock() {
            v.push(dir.to_path_buf());
        }
        BundleFolder(dir.to_path_buf())
    }
}

impl Drop for BundleFolder {
    fn drop(&mut self) {
        if let Ok(mut v) = BUNDLE_FOLDERS.lock() {
            if let Some(i) = v.iter().position(|f| *f == self.0) {
                v.remove(i);
            }
        }
    }
}

/// While this guard lives, every git call [`git_command`] makes on this thread
/// also gets `GIT_CONFIG_NOSYSTEM=1` and `GIT_CONFIG_GLOBAL=/dev/null` (a write-only job never
/// reads the user's git configuration). Own jobs never set it.
pub struct IsolatedGit(bool);

impl IsolatedGit {
    pub fn on() -> IsolatedGit {
        IsolatedGit(ISOLATED_GIT.with(|i| i.replace(true)))
    }
}

impl Drop for IsolatedGit {
    fn drop(&mut self) {
        let prev = self.0;
        ISOLATED_GIT.with(|i| i.set(prev));
    }
}

/// The only way the runner starts git. Every `GIT_*` variable is removed (`GIT_DIR`,
/// `GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`/`KEY_n`/
/// `VALUE_n`, …: none may point a call at another repository or inject configuration), and
/// [`GIT_HARDENING`] is passed with `-c` before the subcommand.
pub fn git_command(dir: &Path) -> std::process::Command {
    if let Ok(mut spy) = GIT_SPY.lock() {
        if let Some(v) = spy.as_mut().filter(|v| v.len() < 100_000) {
            v.push(dir.to_path_buf());
        }
    }
    let mut cmd = std::process::Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    // A write-only job's git calls read no system or user configuration.
    if ISOLATED_GIT.with(|i| i.get()) {
        // The neutral identity and a UTC date (`+0000`): nothing of this computer (name,
        // e-mail, time zone) reaches another account's commit metadata.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let date = format!("@{now} +0000");
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", BUNDLE_IDENT.0)
            .env("GIT_AUTHOR_EMAIL", BUNDLE_IDENT.1)
            .env("GIT_COMMITTER_NAME", BUNDLE_IDENT.0)
            .env("GIT_COMMITTER_EMAIL", BUNDLE_IDENT.1)
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .env("TZ", "UTC");
    } else {
        // A git call inside a write-only job's task folder
        // without the isolation is a bug; fail loudly in tests.
        debug_assert!(
            !in_bundle_folder(dir),
            "git in a write-only task folder without the isolation: {}",
            dir.display()
        );
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(dir)
        .stdin(std::process::Stdio::null());
    for c in GIT_HARDENING {
        cmd.arg("-c").arg(c);
    }
    cmd
}

/// Why a git call of the runner failed.
#[derive(Debug, Clone, PartialEq)]
pub enum GitError {
    /// Its stderr (local log only) or why it could not start.
    Failed(String),
    /// It ran past the deadline; its whole process group was killed.
    TimedOut,
}

impl From<GitError> for String {
    fn from(e: GitError) -> String {
        match e {
            GitError::Failed(s) => s,
            GitError::TimedOut => "git did not finish in time".into(),
        }
    }
}

/// Run a prepared git command in its own process group until `deadline`: then the whole
/// group is killed. Output is read in threads (no pipe can fill up); the group is also
/// ended after a normal exit, so nothing git started outlives it.
pub fn run_git(
    cmd: std::process::Command,
    input: Option<&[u8]>,
    deadline: std::time::Instant,
) -> Result<std::process::Output, GitError> {
    run_git_watched(cmd, input, deadline, &mut || false)
}

/// [`run_git`], also ending the group (as [`GitError::TimedOut`]) as soon as `over` says so;
/// it is asked every 200 ms (a fetch's incoming size).
pub fn run_git_watched(
    cmd: std::process::Command,
    input: Option<&[u8]>,
    deadline: std::time::Instant,
    over: &mut dyn FnMut() -> bool,
) -> Result<std::process::Output, GitError> {
    run_git_up_to(cmd, input, deadline, over, u64::MAX)?
        .ok_or_else(|| GitError::Failed("git wrote too much".into()))
}

/// [`run_git_watched`], reading at most `max` bytes (and one) of each output: Ok(None) when
/// git wrote more, its group killed then.
fn run_git_up_to(
    mut cmd: std::process::Command,
    input: Option<&[u8]>,
    deadline: std::time::Instant,
    over: &mut dyn FnMut() -> bool,
    max: u64,
) -> Result<Option<std::process::Output>, GitError> {
    use std::io::{Read, Write};
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    if let Ok(mut spy) = GIT_SPY_ARGS.lock() {
        if let Some(v) = spy.as_mut().filter(|v| v.len() < 100_000) {
            let args = cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let isolated = cmd
                .get_envs()
                .any(|(k, v)| k == "GIT_CONFIG_GLOBAL" && v.is_some_and(|v| v == "/dev/null"));
            v.push((args, isolated));
        }
    }
    cmd.process_group(0)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut ch = cmd
        .spawn()
        .map_err(|e| GitError::Failed(format!("cannot run git: {e}")))?;
    let pid = ch.id();
    if let (Some(i), Some(mut w)) = (input, ch.stdin.take()) {
        let _ = w.write_all(i);
    }
    let too_much = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader = |r: Option<Box<dyn Read + Send>>| {
        let too_much = too_much.clone();
        std::thread::spawn(move || {
            let mut b = Vec::new();
            if let Some(r) = r {
                let _ = r.take(max.saturating_add(1)).read_to_end(&mut b);
            }
            if b.len() as u64 > max {
                too_much.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            b
        })
    };
    let out = reader(
        ch.stdout
            .take()
            .map(|o| Box::new(o) as Box<dyn Read + Send>),
    );
    let err = reader(
        ch.stderr
            .take()
            .map(|o| Box::new(o) as Box<dyn Read + Send>),
    );
    let mut next_watch = std::time::Instant::now();
    loop {
        match ch.try_wait() {
            Ok(Some(status)) => {
                super::worker::claude::kill_group(pid);
                let out = std::process::Output {
                    status,
                    stdout: out.join().unwrap_or_default(),
                    stderr: err.join().unwrap_or_default(),
                };
                // Both readers are done, so this is final.
                let whole = !too_much.load(std::sync::atomic::Ordering::SeqCst);
                return Ok(whole.then_some(out));
            }
            Ok(None) if too_much.load(std::sync::atomic::Ordering::SeqCst) => {
                super::worker::claude::kill_group(pid);
                let _ = ch.kill();
                let _ = ch.wait();
                return Ok(None);
            }
            Ok(None)
                if std::time::Instant::now() >= deadline
                    || (std::time::Instant::now() >= next_watch && {
                        next_watch = std::time::Instant::now() + Duration::from_millis(200);
                        over()
                    }) =>
            {
                super::worker::claude::kill_group(pid);
                let _ = ch.kill();
                let _ = ch.wait();
                return Err(GitError::TimedOut);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(GitError::Failed(format!("waiting for git: {e}"))),
        }
    }
}

/// `git <extra> <args>` in `dir` until `deadline`; Ok: stdout (not trimmed), Err on a
/// non-zero exit (its stderr) or the deadline.
pub fn git_raw(
    dir: &Path,
    extra: &[String],
    args: &[&str],
    deadline: std::time::Instant,
) -> Result<String, GitError> {
    let mut cmd = git_command(dir);
    cmd.args(extra).args(args);
    let out = run_git(cmd, None, deadline)?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(GitError::Failed(cap(
            String::from_utf8_lossy(&out.stderr).trim(),
            300,
        )))
    }
}

/// Run `git` with `args` in `dir` (blocking, at most [`GIT_TIMEOUT`]). Ok: stdout trimmed;
/// Err: git's stderr (local log only).
pub fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    git_raw(dir, &[], args, std::time::Instant::now() + GIT_TIMEOUT)
        .map(|s| s.trim().to_string())
        .map_err(String::from)
}

async fn git_async(dir: PathBuf, args: Vec<String>) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        git(&dir, &a)
    })
    .await
    .map_err(|_| "git did not finish".to_string())?
}

/// Every filter driver name any configuration git reads for `dir` defines
/// (`filter.<name>.<key>`), as git prints them.
pub fn filter_names(dir: &Path, deadline: std::time::Instant) -> Result<Vec<String>, GitError> {
    let out = match git_raw(
        dir,
        &[],
        &["config", "--name-only", "--get-regexp", r"^filter\."],
        deadline,
    ) {
        Ok(o) => o,
        // Exit 1: no such key at all.
        Err(GitError::Failed(e)) if e.is_empty() => String::new(),
        Err(e) => return Err(e),
    };
    let mut names: Vec<String> = Vec::new();
    for l in out.lines() {
        if let Some(n) = l
            .strip_prefix("filter.")
            .and_then(|r| r.rsplit_once('.'))
            .map(|(n, _)| n)
        {
            if !n.is_empty() && !names.iter().any(|x| x == n) {
                names.push(n.to_string());
            }
        }
    }
    Ok(names)
}

/// `-c` options that switch every named filter driver off for one call: nothing configured
/// runs on the agent's files, whatever attributes (any spelling, any attribute file) ask.
pub fn filter_overrides(names: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for n in names {
        for k in ["clean=", "smudge=", "process=", "required=false"] {
            out.push("-c".into());
            out.push(format!("filter.{n}.{k}"));
        }
    }
    out
}

/// Filter names `text` (a `.gitattributes`) asks for with `filter=<name>`.
fn filters_in(text: &[u8], out: &mut Vec<String>) {
    for w in String::from_utf8_lossy(text).split_whitespace() {
        if let Some(n) = w.strip_prefix("filter=") {
            if !n.is_empty() && !out.iter().any(|x| x == n) {
                out.push(n.to_string());
            }
        }
    }
}

/// The configured filter drivers the repository's own attributes at `base` ask for (the
/// committed `.gitattributes` files in any spelling, and `info/attributes`). Such a
/// repository is not served yet: its files would be committed without their filter. Err too
/// when `config`, `config.worktree` or `info/attributes` is a FIFO or the like: this runs
/// before `git worktree add`, which would block on it.
pub fn repository_filters(repo: &Path, base: &str) -> Result<Vec<String>, String> {
    check_config_files(repo)?;
    let deadline = std::time::Instant::now() + GIT_TIMEOUT;
    let common = git_raw(
        repo,
        &[],
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        deadline,
    )?;
    let attributes = Path::new(common.trim_end_matches('\n')).join("info/attributes");
    // Read once, here, without following anything that could block: the bytes are used below,
    // so nothing swapped in at this path later is opened.
    let attributes_text = match served_state(&attributes)? {
        FileState::Content(t) => t,
        FileState::Link(_, behind) => match *behind {
            FileState::Content(t) => t,
            FileState::TooLarge { .. } => {
                return Err(format!("{} is too large to read", attributes.display()))
            }
            _ => Vec::new(),
        },
        FileState::TooLarge { .. } => {
            return Err(format!("{} is too large to read", attributes.display()))
        }
        _ => Vec::new(),
    };
    let configured = filter_names(repo, deadline)?;
    if configured.is_empty() {
        return Ok(Vec::new());
    }
    let mut asked = Vec::new();
    let files = git_raw(
        repo,
        &[],
        &["ls-tree", "-r", "-z", "--name-only", base],
        deadline,
    )?;
    for f in files.split('\0').filter(|f| {
        f.rsplit('/')
            .next()
            .is_some_and(|n| n.eq_ignore_ascii_case(".gitattributes"))
    }) {
        let text = git_raw(
            repo,
            &[],
            &["cat-file", "blob", &format!("{base}:{f}")],
            deadline,
        )?;
        filters_in(text.as_bytes(), &mut asked);
    }
    filters_in(&attributes_text, &mut asked);
    Ok(asked
        .into_iter()
        .filter(|a| configured.iter().any(|c| c.eq_ignore_ascii_case(a)))
        .collect())
}

/// What the runner records about a worktree when it makes it, to see later whether the agent
/// changed anything git reads besides the files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The worktree's `.git` file (it names the git directory).
    pub git_file: Vec<u8>,
    /// The files that steer git in this worktree, each with its state then and what a change of
    /// it is called: the common directory's `config` and `info/attributes` (it can change the
    /// committed bytes or hide a diff), and the worktree's `config.worktree`, `commondir` (which
    /// repository git uses: a redirected one leaves the recorded `config` untouched) and `HEAD`
    /// (which branch gets the commit). Each is absent, a regular file or a link to one (a link
    /// the user already had is fine while it and the file behind it stay the same); with
    /// anything else there, a FIFO for example, no snapshot is made and no worker starts.
    pub configs: Vec<(PathBuf, FileState, Tamper)>,
    /// What HEAD points to as git reads it: the exit code and output of
    /// `git symbolic-ref -q HEAD`. In a reftable repository the `HEAD` file is a constant stub,
    /// so only this shows a switched branch.
    /// Always a branch: detached, a move to another commit would not show, so no snapshot is
    /// made then (the runner makes every worktree with a branch of its own).
    pub head_ref: (Option<i32>, Vec<u8>),
    /// The repository's own settings with every included file resolved ([`listed_config`]):
    /// `configs` holds the files that include, not the included ones.
    pub settings: Vec<u8>,
    /// The commit the worktree started from.
    pub base: String,
    /// Its gitlinks (submodules): (path, commit).
    pub gitlinks: Vec<(String, String)>,
}

/// Why a worktree is refused for the commit (fixed words: they go to the board).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tamper {
    GitFile,
    /// `config` or `config.worktree`.
    Config,
    /// A file `config` or `config.worktree` includes (`include.path`, `includeIf`).
    IncludedConfig,
    /// `info/attributes`.
    Attributes,
    /// `commondir`.
    CommonDir,
    /// `HEAD`, as a file or as git reads it.
    Head,
    NestedRepository,
    SubmoduleContent,
    Gitlink,
}

impl Tamper {
    pub fn text(self) -> &'static str {
        match self {
            Tamper::GitFile => "the worktree's .git file changed",
            Tamper::Config => "the repository's git configuration changed",
            // The included file may be one of the person's own (`path = ../.gitconfig`).
            Tamper::IncludedConfig => "a file the git configuration includes changed (an edit or a branch switch in the repository's own checkout during the run also does that)",
            Tamper::Attributes => "the repository's attributes file (info/attributes) changed",
            Tamper::CommonDir => "the worktree's link to its repository (commondir) changed",
            Tamper::Head => "the worktree's branch pointer (HEAD) changed",
            Tamper::NestedRepository => "a nested git repository",
            Tamper::SubmoduleContent => "files inside a submodule's path",
            Tamper::Gitlink => "a new or changed gitlink (submodule) entry",
        }
    }
}

/// Most bytes read of one recorded git file (they are tiny).
const ADMIN_FILE_MAX: u64 = 1 << 20;

/// Most bytes read of git's listing of the configuration ([`listed_config`]). Files that
/// include each other's copies multiply: a few small ones can list gigabytes.
const CONFIG_MAX: u64 = 4 << 20;

/// What is at the path of a recorded git file ([`file_state`]). Two states are equal only when
/// they are the same kind with the same details, so no other kind passes for absence or content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileState {
    /// Nothing there.
    Absent,
    /// A regular file.
    Content(Vec<u8>),
    /// A regular file over [`ADMIN_FILE_MAX`], not kept: its size, inode and change time (which
    /// every write moves and no program can set back) stand for the content.
    TooLarge {
        len: u64,
        inode: u64,
        changed: (i64, i64),
    },
    /// A symbolic link: its text and what is at the file git would read through it.
    Link(PathBuf, Box<FileState>),
    /// A directory, FIFO, socket or device (the type bits of its mode), never opened.
    Other(u32),
    /// It cannot be looked at or read (the system's error number).
    Unreadable(Option<i32>),
}

/// The state of `p`. Never blocks and never reads more than [`ADMIN_FILE_MAX`] + 1 bytes: only
/// a regular file is opened, and one swapped for a FIFO just before that does not hang the call.
fn file_state(p: &Path) -> FileState {
    let found = match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => std::fs::read_link(p).map(|to| {
            let behind = std::fs::metadata(p).and_then(|m| regular_state(p, &m, 0));
            FileState::Link(to, Box::new(behind.unwrap_or_else(|e| error_state(&e))))
        }),
        Ok(m) => regular_state(p, &m, libc::O_NOFOLLOW),
        Err(e) => Err(e),
    };
    found.unwrap_or_else(|e| error_state(&e))
}

/// The state of `p` before a worker starts. Err (what is there, for the local log): something
/// git would block on, or read without the runner seeing what (a special file, an unreadable
/// one, a link to either or to nothing). An unchanged one would otherwise pass every later
/// check.
fn served_state(p: &Path) -> Result<FileState, String> {
    fn problem(s: &FileState) -> Option<String> {
        match s {
            FileState::Absent | FileState::Content(_) | FileState::TooLarge { .. } => None,
            FileState::Link(_, behind) => match &**behind {
                FileState::Absent => Some("a link to a missing file".into()),
                FileState::Unreadable(e) => Some(format!(
                    "a link to a file that cannot be read ({})",
                    os_error(*e)
                )),
                s => problem(s).map(|w| format!("a link to {w}")),
            },
            FileState::Other(0o010000) => Some("a FIFO".into()),
            FileState::Other(0o040000) => Some("a directory".into()),
            FileState::Other(0o140000) => Some("a socket".into()),
            FileState::Other(_) => Some("a device".into()),
            FileState::Unreadable(e) => {
                Some(format!("a file that cannot be read ({})", os_error(*e)))
            }
        }
    }
    let s = file_state(p);
    match problem(&s) {
        None => Ok(s),
        Some(what) => Err(format!(
            "{} is {what}: the repository is not worked on until it is a regular file or gone",
            p.display()
        )),
    }
}

fn is_ref_link(s: &FileState) -> bool {
    matches!(s, FileState::Link(to, _) if to.starts_with("refs/heads")
        && to.components().all(|c| matches!(c, std::path::Component::Normal(_))))
}

fn os_error(e: Option<i32>) -> String {
    e.map_or("unknown error".into(), |e| {
        std::io::Error::from_raw_os_error(e).to_string()
    })
}

fn error_state(e: &std::io::Error) -> FileState {
    if e.kind() == std::io::ErrorKind::NotFound {
        FileState::Absent
    } else {
        FileState::Unreadable(e.raw_os_error())
    }
}

/// [`file_state`] of `p`, whose metadata is `seen`: opened (with `flags`) only when that is a
/// regular file.
fn regular_state(p: &Path, seen: &std::fs::Metadata, flags: i32) -> std::io::Result<FileState> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // The type bits (`S_IFMT`, whose integer type differs between systems).
    let kind = |m: &std::fs::Metadata| FileState::Other(m.mode() & 0o170000);
    if !seen.is_file() {
        return Ok(kind(seen));
    }
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags | libc::O_NONBLOCK)
        .open(p)?;
    let opened = f.metadata()?;
    if !opened.is_file() {
        return Ok(kind(&opened));
    }
    let mut content = Vec::new();
    (&f).take(ADMIN_FILE_MAX + 1).read_to_end(&mut content)?;
    if content.len() as u64 <= ADMIN_FILE_MAX {
        return Ok(FileState::Content(content));
    }
    let m = f.metadata()?;
    Ok(FileState::TooLarge {
        len: m.len(),
        inode: m.ino(),
        changed: (m.ctime(), m.ctime_nsec()),
    })
}

/// What `git symbolic-ref -q HEAD` answers in `tree`: its exit code and output (0 and the
/// branch; 1 and nothing when detached). Err when git failed or `deadline` passed.
fn head_ref(tree: &Path, deadline: std::time::Instant) -> Result<(Option<i32>, Vec<u8>), GitError> {
    let mut cmd = git_command(tree);
    cmd.args(["symbolic-ref", "-q", "HEAD"]);
    head_answer(run_git(cmd, None, deadline)?)
}

/// The answer in `out`; any exit but 0 and 1 (or a signal) is git failing, not an answer.
fn head_answer(out: std::process::Output) -> Result<(Option<i32>, Vec<u8>), GitError> {
    match out.status.code() {
        c @ Some(0 | 1) => Ok((c, out.stdout)),
        _ => Err(GitError::Failed(cap(
            &format!(
                "git symbolic-ref did not read the worktree's HEAD ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            300,
        ))),
    }
}

/// Every setting the repository's own configuration gives in `tree`, the files it includes
/// among them ([`repository_config`]). The one listing of everything git reads there resolves
/// `include.path` and each `includeIf` condition as the runner's next git calls do;
/// `--local` would leave out `config.worktree`, and `--worktree` fails where that is not
/// enabled. Listing runs no program (a pager only starts on a terminal). Ok(None) when git
/// lists more than `max` bytes: no more are read and git is killed. Err when git failed or
/// `deadline` passed (an included FIFO).
fn listed_config(
    tree: &Path,
    max: u64,
    deadline: std::time::Instant,
) -> Result<Option<Vec<u8>>, GitError> {
    let mut cmd = git_command(tree);
    cmd.args(["config", "--includes", "--show-scope", "-z", "--list"]);
    let Some(out) = run_git_up_to(cmd, None, deadline, &mut || false, max)? else {
        return Ok(None);
    };
    if !out.status.success() {
        return Err(GitError::Failed(cap(
            &format!(
                "git config did not list the configuration ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            300,
        )));
    }
    repository_config(&out.stdout).map(Some)
}

/// The settings of the scopes `local` and `worktree` in `listed`, pairs of a scope and a
/// setting that each end in a NUL. An included file has the scope of the file that includes it.
/// The user's and the system's settings are left out (the user may change them during a run),
/// and so are the runner's own `-c` ones. One exception remains: a condition
/// `includeIf "hasconfig:remote.*.url:…"` of the repository also looks at remotes in the
/// user's settings, so a remote added there can change what the repository includes.
fn repository_config(listed: &[u8]) -> Result<Vec<u8>, GitError> {
    let mut own = Vec::new();
    let mut rest = listed;
    while !rest.is_empty() {
        let mut ends = rest
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == 0)
            .map(|(i, _)| i);
        let (Some(scope), Some(setting)) = (ends.next(), ends.next()) else {
            return Err(GitError::Failed(
                "git config did not list the configuration as asked".into(),
            ));
        };
        if matches!(&rest[..scope], b"local" | b"worktree") {
            own.extend_from_slice(&rest[..=setting]);
        }
        rest = &rest[setting + 1..];
    }
    Ok(own)
}

/// The content of the small regular file at `p` (or behind a link there), read as
/// [`file_state`] does.
fn small_file(p: &Path) -> Option<Vec<u8>> {
    match file_state(p) {
        FileState::Content(c) => Some(c),
        FileState::Link(_, behind) => match *behind {
            FileState::Content(c) => Some(c),
            _ => None,
        },
        _ => None,
    }
}

/// Where the configuration of the repository at `repo` is (`config` of the common directory and
/// `config.worktree` of its own git directory), found without git: a checkout, a linked
/// worktree or submodule (`.git` is a file naming the git directory) or a bare repository.
/// None when any step is not plainly one of these (git then decides).
fn config_files(repo: &Path) -> Option<[PathBuf; 2]> {
    // The path in `text`, relative to `dir`.
    fn named(dir: &Path, text: &[u8]) -> Option<PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        let end = text.iter().rposition(|b| !matches!(b, b'\n' | b'\r'))?;
        Some(dir.join(std::ffi::OsStr::from_bytes(&text[..=end])))
    }
    let dot_git = repo.join(".git");
    let gitdir = match std::fs::metadata(&dot_git) {
        Ok(m) if m.is_dir() => dot_git,
        Ok(m) if m.is_file() => named(repo, small_file(&dot_git)?.strip_prefix(b"gitdir: ")?)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => repo.to_path_buf(),
        _ => return None,
    };
    let link = gitdir.join("commondir");
    let common = match file_state(&link) {
        FileState::Absent => gitdir.clone(),
        _ => named(&gitdir, &small_file(&link)?)?,
    };
    // What git asks of a git directory: elsewhere a `config` is any file of the user's.
    let is_dir = |name: &str| std::fs::metadata(common.join(name)).is_ok_and(|m| m.is_dir());
    if !is_dir("objects")
        || !is_dir("refs")
        || std::fs::symlink_metadata(common.join("HEAD")).is_err()
    {
        return None;
    }
    let real = |dir: &Path| std::fs::canonicalize(dir).ok();
    Some([
        real(&common)?.join("config"),
        real(&gitdir)?.join("config.worktree"),
    ])
}

/// Refuse the repository at `repo` when a file of its configuration is a FIFO or the like
/// ([`served_state`]), before any git call: each would wait for its whole time limit there and
/// then only say that git did not finish. Files these two include are not looked at.
fn check_config_files(repo: &Path) -> Result<(), String> {
    for p in config_files(repo).iter().flatten() {
        served_state(p)?;
    }
    Ok(())
}

/// Whether the repository at `repo` has a branch named `agent`. Err: git could not say before
/// `deadline`, which is not a no (it may wait on a FIFO its configuration includes).
fn has_agent_branch(repo: &Path, deadline: std::time::Instant) -> Result<bool, GitError> {
    let args = ["rev-parse", "--verify", "--quiet", "refs/heads/agent"];
    match git_raw(repo, &[], &args, deadline) {
        Ok(_) => Ok(true),
        // Any other failure shows, with its own text, in the next steps.
        Err(GitError::Failed(_)) => Ok(false),
        Err(GitError::TimedOut) => Err(GitError::TimedOut),
    }
}

/// The gitlinks (mode 160000) of commit `base`: (path, commit).
pub fn gitlinks_of(
    dir: &Path,
    base: &str,
    deadline: std::time::Instant,
) -> Result<Vec<(String, String)>, GitError> {
    let out = git_raw(dir, &[], &["ls-tree", "-r", "-z", base], deadline)?;
    Ok(out
        .split('\0')
        .filter_map(|e| {
            let (meta, path) = e.split_once('\t')?;
            let mut m = meta.split(' ');
            (m.next()? == "160000").then(|| (path.to_string(), m.nth(1).unwrap_or("").to_string()))
        })
        .collect())
}

/// Record the worktree at `tree` right after `git worktree add` from commit `base`.
pub fn snapshot(tree: &Path, base: &str) -> Result<Snapshot, String> {
    let git_file = std::fs::read(tree.join(".git"))
        .map_err(|e| format!("cannot read the worktree's .git: {e}"))?;
    let out = git(
        tree,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--git-dir",
        ],
    )?;
    let mut lines = out.lines();
    let (Some(common), Some(gitdir)) = (lines.next(), lines.next()) else {
        return Err("git rev-parse did not name the git directories".into());
    };
    let (common, gitdir) = (Path::new(common), Path::new(gitdir));
    let configs = [
        (common.join("config"), Tamper::Config),
        (common.join("info/attributes"), Tamper::Attributes),
        (gitdir.join("config.worktree"), Tamper::Config),
        (gitdir.join("commondir"), Tamper::CommonDir),
        // The worktree is on a branch of its own (`worktree add -b`), so the runner's commits
        // move the branch and leave this file as it is.
        (gitdir.join("HEAD"), Tamper::Head),
    ]
    .into_iter()
    .map(|(p, t)| {
        let s = match file_state(&p) {
            // With `core.preferSymlinkRefs` git itself makes HEAD a link to the branch's name;
            // it reads the link's text and never opens what is behind it.
            s @ FileState::Link(..) if t == Tamper::Head && is_ref_link(&s) => s,
            _ => served_state(&p)?,
        };
        Ok((p, s, t))
    })
    .collect::<Result<_, String>>()?;
    let head_ref = head_ref(tree, std::time::Instant::now() + GIT_TIMEOUT)?;
    if head_ref.0 != Some(0) {
        return Err(format!(
            "the worktree has no branch (its HEAD is detached): {}",
            tree.display()
        ));
    }
    let deadline = std::time::Instant::now() + GIT_TIMEOUT;
    let settings = listed_config(tree, CONFIG_MAX, deadline)?.ok_or_else(|| {
        format!(
            "the git configuration is larger than {} MiB once the files it includes are read: {}",
            CONFIG_MAX >> 20,
            tree.display()
        )
    })?;
    let gitlinks = gitlinks_of(tree, base, std::time::Instant::now() + GIT_TIMEOUT)?;
    Ok(Snapshot {
        git_file,
        configs,
        head_ref,
        settings,
        base: base.to_string(),
        gitlinks,
    })
}

fn is_dot_git(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy().eq_ignore_ascii_case(".git")
}

/// Every `.git` in any spelling (file, directory or link) in `tree` except the top-level
/// `.git` file itself; links are not followed (macOS file names ignore case, and so does git
/// there). The first found, relative to `tree`.
pub fn nested_git(tree: &Path) -> Option<PathBuf> {
    let mut stack = vec![tree.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if is_dot_git(&e.file_name()) {
                if d != tree || e.file_name() != ".git" {
                    return Some(p.strip_prefix(tree).unwrap_or(&p).to_path_buf());
                }
                continue;
            }
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(p);
            }
        }
    }
    None
}

/// The filter names every `.gitattributes` (any spelling) under `tree` asks for; links are
/// not followed. For the log only: filters are switched off by [`filter_overrides`].
pub fn attribute_filters(tree: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![tree.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(t) = e.file_type() else { continue };
            let name = e.file_name();
            if t.is_dir() && !is_dot_git(&name) {
                stack.push(e.path());
            } else if t.is_file()
                && name
                    .to_string_lossy()
                    .eq_ignore_ascii_case(".gitattributes")
            {
                filters_in(&std::fs::read(e.path()).unwrap_or_default(), &mut out);
            }
        }
    }
    out
}

/// Whether `tree` may be committed: the `.git` file and the files that steer git as recorded,
/// no nested repository in any spelling, nothing inside a submodule's path, HEAD on the
/// recorded branch, and the settings from included files as recorded. Git runs (until
/// `deadline`) only for the last two, so only when its own configuration files are the recorded
/// ones; what an included file may say by then runs nothing in these two calls. The branch
/// comes first: an `includeIf` can depend on it.
pub fn check_before_add(
    tree: &Path,
    snap: &Snapshot,
    deadline: std::time::Instant,
) -> Result<(), CommitError> {
    check_files(tree, snap).map_err(CommitError::Tampered)?;
    if head_ref(tree, deadline)? != snap.head_ref {
        return Err(CommitError::Tampered(Tamper::Head));
    }
    // Over the limit (None) is a change too: the recorded settings were within it.
    if listed_config(tree, CONFIG_MAX, deadline)?.as_ref() != Some(&snap.settings) {
        return Err(CommitError::Tampered(Tamper::IncludedConfig));
    }
    Ok(())
}

/// The part of [`check_before_add`] that looks at files only (no git runs).
fn check_files(tree: &Path, snap: &Snapshot) -> Result<(), Tamper> {
    match file_state(&tree.join(".git")) {
        FileState::Content(c) if c == snap.git_file => {}
        _ => return Err(Tamper::GitFile),
    }
    for (p, s, tamper) in &snap.configs {
        if &file_state(p) != s {
            return Err(*tamper);
        }
    }
    if nested_git(tree).is_some() {
        return Err(Tamper::NestedRepository);
    }
    for (path, _) in &snap.gitlinks {
        let p = tree.join(path);
        match std::fs::symlink_metadata(&p) {
            Err(_) => {}
            Ok(m) if m.file_type().is_dir() => {
                if std::fs::read_dir(&p)
                    .map(|mut d| d.next().is_some())
                    .unwrap_or(true)
                {
                    return Err(Tamper::SubmoduleContent);
                }
            }
            Ok(_) => return Err(Tamper::SubmoduleContent),
        }
    }
    Ok(())
}

/// After `git add -A`: every gitlink (mode 160000) in the index must be one the base commit
/// already had, at the same path and commit.
pub fn check_after_add(
    tree: &Path,
    snap: &Snapshot,
    extra: &[String],
    deadline: std::time::Instant,
) -> Result<(), CommitError> {
    let staged = git_raw(tree, extra, &["ls-files", "--stage", "-z"], deadline)?;
    for e in staged.split('\0') {
        let Some((meta, path)) = e.split_once('\t') else {
            continue;
        };
        let mut m = meta.split(' ');
        if m.next() == Some("160000") {
            let sha = m.next().unwrap_or("");
            if !snap.gitlinks.iter().any(|(p, c)| p == path && c == sha) {
                return Err(CommitError::Tampered(Tamper::Gitlink));
            }
        }
    }
    Ok(())
}

fn write_private(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    f.write_all(text.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// A directory created 0700 (a link or a directory others can use is refused).
pub fn private_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if let Ok(m) = std::fs::symlink_metadata(dir) {
        if m.file_type().is_symlink() {
            return Err(format!("{} is a symbolic link; refusing it", dir.display()));
        }
        if m.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "{} can be used by other users; run `chmod 700 {}`",
                dir.display(),
                dir.display()
            ));
        }
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("cannot set permissions of {}: {e}", dir.display()))
}

/// The work directory may be neither inside the credentials directory nor contain it (the
/// agent works under it; the credentials hold the token).
pub fn check_work_dir(work: &Path, credentials: &Path) -> Result<(), String> {
    if !work.is_absolute() {
        return Err(format!("work_dir {} must be absolute", work.display()));
    }
    let (w, c) = (resolved(work), resolved(credentials));
    if w.starts_with(&c) || c.starts_with(&w) {
        return Err(format!(
            "work_dir {} must be outside the credentials directory {} and not contain it",
            work.display(),
            credentials.display()
        ));
    }
    Ok(())
}

/// Temporary directories a work directory may not be under: the sandbox lets a worker write
/// to its temporary area, so sibling worktrees and the runner's files there would be writable
/// (measured with the Claude Code sandbox).
pub const TEMP_DIRS: [&str; 7] = [
    "/tmp",
    "/private/tmp",
    "/var/tmp",
    "/private/var/tmp",
    "/var/folders",
    "/private/var/folders",
    "/dev/shm",
];

/// The work directory may not resolve under a temporary directory ([`TEMP_DIRS`] or
/// `$TMPDIR`).
pub fn check_placement(work: &Path, env: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    let w = resolved(work);
    let mut temps: Vec<PathBuf> = TEMP_DIRS.iter().map(PathBuf::from).collect();
    if let Some(t) = env("TMPDIR").filter(|t| Path::new(t).is_absolute() && t.len() > 1) {
        temps.push(PathBuf::from(t));
    }
    for t in temps {
        if w.starts_with(resolved(&t)) || work.starts_with(&t) {
            return Err(format!(
                "work_dir {} is under the temporary directory {}: a worker's sandbox may write there, beside its own worktree; use a directory under your home (the default is ~/.local/state/cosmea/work)",
                work.display(),
                t.display()
            ));
        }
    }
    Ok(())
}

/// The other task directories under the work directory (each run's own is left out), and
/// everything beside the work directory in its parent (the other runners' folders
/// of the configured work directory).
pub fn other_tasks(work_dir: &Path, own: &Path) -> Vec<PathBuf> {
    let list = |d: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(d)
            .map(|rd| rd.flatten().map(|e| e.path()).collect())
            .unwrap_or_default()
    };
    let mut v: Vec<PathBuf> = list(work_dir)
        .into_iter()
        .filter(|p| p != own && p.is_dir())
        .collect();
    if let Some(parent) = work_dir.parent() {
        v.extend(
            list(parent)
                .into_iter()
                .filter(|p| p != work_dir && p.is_dir() && super::local::scope_like(p)),
        );
    }
    v
}

/// The default work directory: `$XDG_STATE_HOME/cosmea/work`, else
/// `~/.local/state/cosmea/work`.
pub fn default_work_dir(env: impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    if let Some(x) = env("XDG_STATE_HOME").filter(|x| Path::new(x).is_absolute()) {
        return Ok(PathBuf::from(x).join("cosmea").join("work"));
    }
    let home = env("HOME")
        .filter(|h| Path::new(h).is_absolute())
        .ok_or("HOME is not set: set work_dir in the runner settings")?;
    Ok(PathBuf::from(home).join(".local/state/cosmea/work"))
}

/// The record of a running worker's process group: `<task dir>/worker.pid` holding
/// `<pgid> <session id>`.
pub const PID_FILE: &str = "worker.pid";

/// Kill worker process groups a runner that died left behind (each recorded in a task
/// directory under `work_dir`), when the group's leader still runs with our session id in its
/// command line; then remove the records.
pub fn reap_leftovers(work_dir: &Path, log: &Log) {
    let Ok(dirs) = std::fs::read_dir(work_dir) else {
        return;
    };
    for d in dirs.flatten() {
        let f = d.path().join(PID_FILE);
        let Ok(text) = std::fs::read_to_string(&f) else {
            continue;
        };
        let mut it = text.split_whitespace();
        let (Some(pid), Some(session)) = (it.next().and_then(|p| p.parse::<u32>().ok()), it.next())
        else {
            let _ = std::fs::remove_file(&f);
            continue;
        };
        let cmdline = std::process::Command::new("ps")
            .args(["-o", "command=", "-p", &pid.to_string()])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        if pid > 1 && !session.is_empty() && cmdline.contains(session) {
            super::worker::claude::kill_group(pid);
            log.warn(format!(
                "killed a worker left running by an earlier runner (process group {pid})"
            ));
        }
        let _ = std::fs::remove_file(&f);
    }
}

/// Remove a `none` or write-only task's directory once no blocking git step of
/// its run still works in it. A step the run stopped waiting for (a lost lease or a stop during
/// a `run_checks` request: commit step, scan, undo, pack) holds the commit gate until it ends.
/// Removing the folder under it can leave the folder behind (git makes the folders it writes
/// into again), and nothing removes a folder without a lease file at the next start. So the
/// removal then waits for the gate in the background, at most as long as the longest such step
/// can run ([`step_wait_bound`]), and the worker's slot is free at once. A step takes the gate
/// before its blocking task is spawned ([`Checkpoints::gate`]), so a free gate means no step of
/// the run is running or queued; the folder is removed with the gate held.
fn remove_scratch_when_idle(
    ctx: &JobCtx,
    gate: Arc<tokio::sync::Mutex<()>>,
    dir: PathBuf,
    task: String,
) {
    let work = ctx.setup.work_dir.clone();
    let remove = move |log: &Log, task: &str| {
        if let Err(e) = super::local::remove_scratch(&work, &dir) {
            log.warn(format!("{task}: its directory was not removed: {e}"));
        }
    };
    if let Ok(_held) = gate.try_lock() {
        remove(&ctx.log, &task);
        return;
    }
    let log = ctx.log.clone();
    let bound = step_wait_bound(ctx.setup.commit_timeout);
    log.info(format!(
        "{task}: a git step of its check request is still running: its directory is removed when that step ends"
    ));
    tokio::spawn(async move {
        let Ok(_held) = tokio::time::timeout(bound, gate.lock()).await else {
            log.warn(format!(
                "{task}: a git step is still running after {} s: its directory was not removed",
                bound.as_secs()
            ));
            return;
        };
        remove(&log, &task);
    });
}

/// Remove the task folder `dir` of a released run that made no worktree in it: the cleanup of a
/// finished task ([`super::local::clean_final`]), which also drops the ref the task's base was
/// fetched into. A folder with a worktree is left alone.
async fn remove_unused_place(ctx: &JobCtx, c: &Claimed, dir: &Path, repo: &Path) {
    let (work, owner) = (ctx.setup.work_dir.clone(), ctx.owner.clone());
    let (dir, repos) = (dir.to_path_buf(), vec![repo.to_path_buf()]);
    let r = tokio::task::spawn_blocking(move || {
        let ours = super::local::task_dirs(&work, &owner)
            .into_iter()
            .find(|d| d.path == dir && !d.has_tree);
        match ours {
            Some(d) => super::local::clean_final(&work, &d, &repos).map(|_| ()),
            None => Ok(()),
        }
    })
    .await
    .unwrap_or_else(|_| Err("the removal did not finish".into()));
    if let Err(e) = r {
        ctx.log.warn(format!(
            "{}#{}: its empty directory was not removed: {e}",
            c.team, c.seq
        ));
    }
}

/// How long [`remove_scratch_when_idle`] waits for a step of a check request:
/// the longest one's own time limit and 5 s. The commit step and the scan end by
/// `commit_timeout`; the undo (`reset --soft`, one git call) and the pack
/// ([`super::bundle::make_result`], one deadline for all its git calls) by [`GIT_TIMEOUT`].
pub fn step_wait_bound(commit_timeout: Duration) -> Duration {
    commit_timeout.max(GIT_TIMEOUT) + Duration::from_secs(5)
}

/// Run task `team#seq` that matching decided to take. `stop` turning true stops the worker
/// and releases the task.
pub async fn run(
    ctx: JobCtx,
    team: String,
    seq: i64,
    take: Take,
    mut stop: watch::Receiver<bool>,
) -> (Outcome, Retry) {
    let product = ctx.product.name().to_string();
    ctx.set_worker(|w| {
        *w = Some(WorkerStatus {
            id: ctx.slot,
            state: "claiming".into(),
            task: Some(format!("{team}#{seq}")),
            since: utc_now(),
            product: product.clone(),
            ..WorkerStatus::default()
        })
    });
    let mut meter = AttemptMeter {
        prices: ctx.setup.prices.clone(),
        ..AttemptMeter::default()
    };
    let out = run_inner(&ctx, team.clone(), seq, take, &mut stop, &mut meter).await;
    if !matches!(out.0, Outcome::NotClaimed(_)) {
        ctx.finished(&team, seq, &out.0, &mut meter);
    }
    ctx.set_worker(|w| *w = None);
    out
}

impl JobCtx {
    /// The limits for a task of this run's product: the runner's and the product's.
    fn runner_budget(&self) -> Budget {
        self.setup.budget.and(
            self.setup
                .product_budgets
                .get(self.product.name())
                .copied()
                .unwrap_or_default(),
        )
    }

    /// The current task's numbers on this worker's status entry.
    fn publish_usage(&self, meter: &AttemptMeter) {
        let u = TaskUsage::of(&meter.total(), &meter.prices, &meter.budget, meter.secs());
        self.set_worker(|w| {
            if let Some(w) = w {
                w.usage = Some(u);
            }
        });
    }

    /// A claimed task ended: the totals of this slot and the runner, and one summary line.
    fn finished(&self, team: &str, seq: i64, out: &Outcome, meter: &mut AttemptMeter) {
        meter.stop_clock();
        let total = meter.total();
        let sum = total.sum();
        let cost = meter.prices.cost(&total);
        let ended = match out {
            Outcome::Submitted => usage::Ended::Done,
            Outcome::Released(_) => usage::Ended::Released,
            _ => usage::Ended::Other,
        };
        {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.totals.add(&sum, cost, ended);
            st.slot_totals
                .entry(self.slot)
                .or_default()
                .add(&sum, cost, ended);
        }
        let how = match out {
            Outcome::Submitted => "finished".to_string(),
            Outcome::Released(r) => format!("released ({})", r.text()),
            Outcome::LeaseLost => "lease lost".to_string(),
            Outcome::SelfStopped => "stopped (no lease tick confirmed)".to_string(),
            Outcome::Failed(e) => format!("ended ({})", cap(e, 100)),
            Outcome::NotClaimed(_) => "not claimed".to_string(),
        };
        let models = total.models();
        self.log.info(format!(
            "{team}#{seq} {how}: {} tokens ({} input, {} output, {} cache read, {} cache write), cost {}, {} model call(s), {} s, model(s) {}; slot {}",
            sum.total(),
            sum.input,
            sum.output,
            sum.cache_read,
            sum.cache_write,
            match cost {
                Some(c) => format!("${c:.4}"),
                None => format!(
                    "unknown ({})",
                    usage::no_price_text(&meter.prices.unpriced(&total))
                ),
            },
            total.requests,
            meter.secs(),
            if models.is_empty() { "-".to_string() } else { models.join(", ") },
            self.slot
        ));
        // The egress proxy's own count beside the product's report (both
        // in the log; a warning when the proxy saw far more).
        if let Some(p) = meter.egress.take() {
            let u = p.usage();
            let c = p.compare_with(&sum);
            self.log.info(format!(
                "{team}#{seq} egress: {} request(s) forwarded, {} refused, {} not this worker's token, {} failed upstream; {} bytes up, {} down{}",
                u.forwarded,
                u.refused,
                u.unauthorized,
                u.failed,
                u.bytes_up,
                u.bytes_down,
                if c.far_above { "; far above the report" } else { "" }
            ));
        }
    }
}

async fn run_inner(
    ctx: &JobCtx,
    team: String,
    seq: i64,
    mut take: Take,
    stop: &mut watch::Receiver<bool>,
    meter: &mut AttemptMeter,
) -> (Outcome, Retry) {
    // A `git` task works in the runner's mirror of the allowlisted remote (made
    // here when missing, before the claim: a local step).
    if let Some(g) = &take.remote {
        let (cache, entry) = (ctx.setup.work_dir.join(CACHE_DIR), g.entry.clone());
        if let Some(top) = ctx.setup.work_dir.parent() {
            if let Err(e) = private_dir(top) {
                return (Outcome::NotClaimed(e), Retry::Later);
            }
        }
        if let Err(e) = private_dir(&ctx.setup.work_dir) {
            return (Outcome::NotClaimed(e), Retry::Later);
        }
        match tokio::task::spawn_blocking(move || {
            let p = cache.join(entry.mirror_name());
            super::remote::MirrorLock::with(&p, || super::remote::ensure_mirror(&cache, &entry))
        })
        .await
        .unwrap_or_else(|_| Err("the mirror step did not finish".into()))
        {
            Ok(m) => take.path = m,
            Err(e) => {
                ctx.log.error(format!(
                    "{team}#{seq} not started: the mirror of {} could not be made: {e}",
                    g.entry.url
                ));
                return (Outcome::NotClaimed(e), Retry::Later);
            }
        }
    }
    // A branch named `agent` makes every `agent/…` branch impossible: say so once and leave
    // the repository alone until a person fixes it (before claiming anything). A
    // `none` task has no repository and runs no git at all.
    let scratch = take.workspace == Workspace::None;
    // A write-only (`bundle`) job has no checkout of the user's either: its
    // per-task repository and worktree live in the task folder, which goes with the run.
    let removed = scratch || take.workspace == Workspace::Bundle;
    let repo = take.path.clone();
    // Before the first git call in the repository, which would wait on a configuration that is
    // a FIFO. Tried again later: it is served once the file is regular again.
    // So is a repository where git gives no answer in time: that is not "no such branch".
    let mut agent_branch = false;
    if !removed {
        let r = repo.clone();
        let found = tokio::task::spawn_blocking(move || {
            check_config_files(&r)?;
            let deadline = std::time::Instant::now() + GIT_TIMEOUT;
            has_agent_branch(&r, deadline).map_err(|e| {
                format!(
                    "{} in {}: look for a FIFO among the files its git configuration includes",
                    String::from(e),
                    r.display()
                )
            })
        })
        .await
        .unwrap_or_else(|_| Err("the first look at its repository did not finish".into()));
        match found {
            Ok(b) => agent_branch = b,
            Err(e) => {
                ctx.log.error(format!("{team}#{seq} not started: {e}"));
                return (Outcome::NotClaimed(e), Retry::Later);
            }
        }
    }
    if agent_branch {
        ctx.log.error(format!(
            "repository {} has a branch named `agent`, so no `agent/…` branch can be made: rename it (`git branch -m agent <new name>`) and restart the runner; tasks for this repository are not taken until then",
            take.repository
        ));
        return (
            Outcome::NotClaimed("a branch named agent".into()),
            Retry::BlockRepository(repo),
        );
    }
    // A cost limit needs a price for the model the worker will use: without one the task is
    // not started at all (no meter, no run).
    let model = ctx.product.model();
    if let Err(m) = price_ready(&ctx.runner_budget(), &ctx.setup.prices, model.as_deref()) {
        ctx.log.error(format!(
            "{team}#{seq} not started: {}: a cost limit is set but there is no price for model {m} ({})",
            Reason::NoPrice.text(),
            usage::add_price_hint(&m)
        ));
        return (
            Outcome::NotClaimed(Reason::NoPrice.text().into()),
            Retry::Later,
        );
    }
    // Claim. The claim gate keeps complete ticks out until the task is held.
    let gate = ctx.leases.claiming().await;
    let path = format!("/v1/teams/{team}/tasks/{seq}/claim");
    let r = match ctx
        .post(&path, &json!({ "leaseMs": ctx.setup.lease_ms }))
        .await
    {
        Ok(r) => r,
        Err(e) => return (Outcome::NotClaimed(e), Retry::Later),
    };
    if !r.status.is_success() {
        let e = explain(&r);
        // A view older than the issuer's review setting. Not claimed
        // again by this runner (a view that still reads `needsReview: false` would otherwise
        // send it back to the claim every retry): skipped for the runner's lifetime.
        if r.error() == "review_required" {
            ctx.log.info(format!(
                "not taking {team}#{seq}: {}",
                super::matching::NO_REVIEW_SKIP
            ));
            return (Outcome::NotClaimed(e), Retry::BlockTask);
        }
        ctx.log.info(format!("could not claim {team}#{seq}: {e}"));
        // The server refuses this client's version, not this task. The task does
        // not sit out the retry wait; the runner starts no claim while it is refused.
        if crate::api::is_too_old(&r) {
            return (Outcome::NotClaimed(e), Retry::Soon);
        }
        return (Outcome::NotClaimed(e), Retry::Later);
    }
    let Some(epoch) = r.body["leaseEpoch"].as_i64() else {
        return (
            Outcome::Failed("the claim answer has no leaseEpoch".into()),
            Retry::Later,
        );
    };
    let _ = ctx.claimed.set(epoch);
    let c = Claimed { team, seq, epoch };
    // Ticked with every other held task from now until the release or submit is answered.
    let (hold, mut ticks) = ctx.leases.hold(&c.team, c.seq, c.epoch);
    drop(gate);
    ctx.log.info(format!(
        "claimed {}#{} (lease epoch {epoch}) for {}",
        c.team,
        c.seq,
        ctx.product.name()
    ));
    // The task directory and its state files, at once (a restart finds the epoch there).
    let place = match prepare_place(ctx, &c, &take) {
        Ok(p) => p,
        Err(e) => {
            let out = ctx.release(&c, Reason::WorkspaceNotPrepared, &e).await;
            return (out, Retry::Later);
        }
    };
    let key = match random_hex(32) {
        Ok(k) => k,
        Err(e) => {
            return (
                ctx.release(&c, Reason::WorkerNotStarted, &e).await,
                Retry::Later,
            )
        }
    };
    let grant = Arc::new(Grant::new(&c.team, c.seq, c.epoch));
    let _ = grant.answer_wait.set(ctx.setup.answer_wait.as_secs());
    // The runner's secret for action hashes (next to its worker socket, 0600);
    // without it nothing is ever asked.
    if ctx.setup.approval_requests_max > 0 {
        match super::approvals::load_key(
            &ctx.setup.socket.with_extension("approval-key"),
            &ctx.setup.socket,
        ) {
            Ok(k) => {
                let _ = grant.approval_key.set(Arc::new(k));
            }
            Err(e) => ctx.log.warn(format!(
                "{}#{}: no approval requests for this task: {}",
                c.team,
                c.seq,
                cap(&e, 200)
            )),
        }
    }
    grant.set_approval_max(ctx.setup.approval_requests_max);
    let _ = grant.hold.set(hold.view(ctx.setup.self_stop));
    ctx.grants.insert(&key, grant.clone());
    // The key ends with the run; so do the files that held it (also if the run panics).
    let mut ends = RunEnds {
        grants: ctx.grants.clone(),
        key: key.clone(),
        files: Vec::new(),
    };
    let mut cps = Checkpoints {
        target: place.target.clone(),
        ..Checkpoints::default()
    };
    let res = work(
        ctx,
        &c,
        &take,
        &place,
        (&hold, &mut ticks),
        &key,
        &grant,
        stop,
        &mut ends.files,
        meter,
        &mut cps,
    )
    .await;
    drop(ends);
    meter.stop_clock();
    let self_stop = ctx.setup.self_stop;
    // Nothing changed in a write-only job and the no-changes submit was
    // refused: an uncounted release, and this runner leaves the task
    // alone afterwards (a refusal that persists would otherwise loop). A no-changes submit
    // that the server took is an ordinary submit (review), not this.
    let no_changes = matches!(res, Err(Stop::NoChanges(_)));
    // A refused `Read first` line: its note is posted once, not at every try.
    let mut refused: Option<RefusedAt> = None;
    let res = match res {
        Err(Stop::NoChanges(d)) => Err(Stop::Release(Reason::SubmitRefused, d)),
        Err(Stop::ReadFirst(at, path)) => {
            let note = at.why.note(&at.commit);
            // The path stays in the local log.
            let detail = match path {
                Some(p) => format!("{note} File: {p}"),
                None => note.clone(),
            };
            refused = Some(at);
            Err(Stop::Noted(Reason::WorkspaceNotPrepared, detail, note))
        }
        r => r,
    };
    let out = match res {
        Ok(o) => o,
        // The usage so far (a stopped worker's too) and the refusals go on the attempt before
        // the release (nothing after a lost lease or the self-stop).
        Err(Stop::Release(reason, detail)) => match may_write(&hold, self_stop) {
            Err(s) => stop_outcome(s),
            Ok(()) => match async {
                // An open approval request goes first (the release would close
                // it as `attempt_ended` too).
                withdraw_approval(ctx, &c, &grant, &hold, self_stop).await?;
                kept_then_usage(
                    ctx,
                    &c,
                    (&take, &place.branch),
                    &mut cps,
                    &hold,
                    (reason, meter, &grant),
                )
                .await
            }
            .await
            {
                Err(Stop::LeaseLost) => Outcome::LeaseLost,
                _ => release_answered(ctx, &c, reason, &detail, ReleaseNote::Plain, stop).await,
            },
        },
        Err(Stop::Noted(reason, detail, note)) => match may_write(&hold, self_stop) {
            Err(s) => stop_outcome(s),
            Ok(()) => match async {
                withdraw_approval(ctx, &c, &grant, &hold, self_stop).await?;
                kept_then_usage(
                    ctx,
                    &c,
                    (&take, &place.branch),
                    &mut cps,
                    &hold,
                    (reason, meter, &grant),
                )
                .await
            }
            .await
            {
                Err(Stop::LeaseLost) => Outcome::LeaseLost,
                _ => {
                    let note = match &refused {
                        Some(refused) => ReleaseNote::Once(
                            &note,
                            NoteOnce {
                                notes: &ctx.read_first_notes,
                                refused,
                            },
                        ),
                        None => ReleaseNote::With(&note),
                    };
                    release_answered(ctx, &c, reason, &detail, note, stop).await
                }
            },
        },
        Err(s) => stop_outcome(s),
    };
    // After the self-stop the worker is gone and nothing is reported; the task stays on the
    // ticks and is given back with a release fenced by its epoch (refused as lost when the
    // server already gave it to someone else), so no complete tick ends it as `not_held`.
    let out = if out == Outcome::SelfStopped {
        ctx.log.error(format!(
            "no lease tick confirmed {}#{} for {} s: the worker was stopped; nothing is written for it but a release fenced by its lease epoch; {}",
            c.team,
            c.seq,
            self_stop.as_secs(),
            if removed {
                "its directory is removed"
            } else {
                "its worktree is kept"
            }
        ));
        release_answered(
            ctx,
            &c,
            Reason::LeaseNotRenewed,
            "no lease tick confirmed",
            ReleaseNote::Plain,
            stop,
        )
        .await
    } else {
        out
    };
    // Off the ticks only now: the release or submit has been answered.
    drop(hold);
    // The lease file goes unless the task may still be held (a release that never got an
    // answer): a restart then hands it back.
    if !matches!(out, Outcome::Failed(_)) {
        super::local::end_lease(&place.dir);
        // A `none` task's directory goes with its run, however it ended (nothing in
        // it is kept or uploaded); with a lease that may still be held it waits for the
        // hand-back at the next start.
        if removed {
            remove_scratch_when_idle(
                ctx,
                cps.gate.clone(),
                place.dir.clone(),
                format!("{}#{}", c.team, c.seq),
            );
        } else if refused.is_some() && out == Outcome::Released(Reason::WorkspaceNotPrepared) {
            // Refused before a worktree was made; each try would leave another folder.
            remove_unused_place(ctx, &c, &place.dir, &repo).await;
        }
    }
    if out == Outcome::LeaseLost {
        ctx.log.warn(format!(
            "lost the lease on {}#{}: the worker was stopped, nothing more was written to the board, and {}",
            c.team,
            c.seq,
            if removed {
                "its directory was removed"
            } else {
                "its worktree is kept"
            }
        ));
    }
    let retry = match out {
        Outcome::Submitted => Retry::Soon,
        // Not the task's fault: the product is held back instead (the pool's usage limit).
        Outcome::Released(Reason::UsageLimited) => Retry::Soon,
        // Not served until a person changes it and the runner restarts.
        Outcome::Released(Reason::RepositoryUsesFilters) => Retry::BlockRepository(repo),
        Outcome::Released(Reason::SubmitRefused) if no_changes => Retry::BlockTask,
        _ => Retry::Later,
    };
    (out, retry)
}

/// Release, trying again while the release gets no answer (or a refusal other than a lost
/// lease), for at most the lease's length or until the runner stops. The task stays on the
/// ticks meanwhile (the caller holds it), so no complete tick ends it as `not_held`.
async fn release_answered(
    ctx: &JobCtx,
    c: &Claimed,
    reason: Reason,
    detail: &str,
    note: ReleaseNote<'_>,
    stop: &mut watch::Receiver<bool>,
) -> Outcome {
    let end = tokio::time::Instant::now() + Duration::from_millis(ctx.setup.lease_ms.max(0) as u64);
    let mut wait = Duration::from_secs(1);
    loop {
        let out = ctx.release_noted(c, reason, detail, note).await;
        if !matches!(out, Outcome::Failed(_))
            || *stop.borrow()
            || tokio::time::Instant::now() + wait >= end
        {
            return out;
        }
        ctx.log.warn(format!(
            "{}#{}: trying the release again in {} s",
            c.team,
            c.seq,
            wait.as_secs()
        ));
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = super::wait_true(stop) => return out,
        }
        wait = (wait * 2).min(Duration::from_secs(15));
    }
}

fn stop_outcome(s: Stop) -> Outcome {
    match s {
        Stop::SelfStopped => Outcome::SelfStopped,
        _ => Outcome::LeaseLost,
    }
}

/// The task directory (0700) and its `lease.json` and `task.json` (0600), right after the claim.
fn prepare_place(ctx: &JobCtx, c: &Claimed, take: &Take) -> Result<Place, String> {
    let short = random_hex(4)?;
    let name = format!("{}-{}-{short}", c.team, c.seq);
    let branch = format!("agent/{name}");
    let dir = ctx.setup.work_dir.join(&name);
    // The configured work directory and this runner's folder of it, both 0700.
    if let Some(top) = ctx.setup.work_dir.parent() {
        private_dir(top)?;
    }
    private_dir(&ctx.setup.work_dir)?;
    private_dir(&dir)?;
    let target = take.remote.as_ref().map(|g| g.entry.push_target());
    super::local::write_json(
        &dir.join(super::local::RECORD_FILE),
        &super::local::Record {
            team: c.team.clone(),
            seq: c.seq,
            branch: branch.clone(),
            repository: take.path.clone(),
            owner: ctx.owner.clone(),
            push_target: target.clone(),
        },
    )?;
    super::local::write_json(
        &dir.join(super::local::LEASE_FILE),
        &super::local::LeaseState {
            team: c.team.clone(),
            seq: c.seq,
            epoch: c.epoch,
            commit: None,
            owner: ctx.owner.clone(),
        },
    )?;
    Ok(Place {
        branch,
        dir,
        target,
    })
}

/// What a run leaves behind that must go when it ends, however it ends: its key and the
/// files that held it.
struct RunEnds {
    grants: Grants,
    key: String,
    files: Vec<PathBuf>,
}

impl Drop for RunEnds {
    fn drop(&mut self) {
        self.grants.remove(&self.key);
        for f in self.files.drain(..) {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// The run of `team#seq` ended without an outcome (it panicked): release the task with a
/// fixed reason when it had been claimed at `epoch`.
pub async fn release_after_failure(ctx: &JobCtx, team: &str, seq: i64, epoch: i64) -> Outcome {
    let c = Claimed {
        team: team.to_string(),
        seq,
        epoch,
    };
    ctx.release(&c, Reason::RunnerFailed, "the run stopped unexpectedly")
        .await
}

/// Release `team#seq` at `epoch` for a new runner (`runner restarted`), with one
/// more sentence on the note when given.
pub async fn release_restarted(
    api: &Api,
    token: &Token,
    log: &Log,
    (team, seq, epoch): (&str, i64, i64),
    extra: Option<&str>,
) -> Outcome {
    let c = Claimed {
        team: team.to_string(),
        seq,
        epoch,
    };
    release_task(
        api,
        token,
        log,
        &c,
        Reason::RunnerRestarted,
        "held by the runner before this one",
        extra.map_or(ReleaseNote::Plain, ReleaseNote::With),
    )
    .await
}

/// Whether the run may still write for its task: Err when a tick said it is lost or none
/// confirmed it for `self_stop`.
fn may_write(hold: &Hold, self_stop: Duration) -> Result<(), Stop> {
    if hold.lost() {
        Err(Stop::LeaseLost)
    } else if !hold.fresh(self_stop) {
        Err(Stop::SelfStopped)
    } else {
        Ok(())
    }
}

/// How often [`write_right_gone`] looks at the hold.
const WRITE_RIGHT_POLL: Duration = Duration::from_millis(250);

/// Ends once the run may no longer write for its task (as [`may_write`]): a tick said the lease
/// is lost (`Stop::LeaseLost`), or none confirmed it for `self_stop` (`Stop::SelfStopped`).
/// For a long step the job loop waits on (a check request): it reads the hold's shared state
/// and leaves the loop's tick verdicts to the loop.
async fn write_right_gone(hold: &Hold, self_stop: Duration) -> Stop {
    let mut every = tokio::time::interval(WRITE_RIGHT_POLL);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        if let Err(s) = may_write(hold, self_stop) {
            return s;
        }
    }
}

/// Where a run works: the task directory under the work directory and the branch.
struct Place {
    branch: String,
    dir: PathBuf,
    /// The push target as recorded in the task directory (`git` and `fork` tasks).
    target: Option<super::remote::PushTarget>,
}

/// Stop a worker: close its input, give it `grace` to end, then kill its process group.
async fn finish(worker: &mut Worker, grace: Duration) {
    worker.close_input();
    let deadline = tokio::time::Instant::now() + grace;
    loop {
        match tokio::time::timeout_at(deadline, worker.events.recv()).await {
            Ok(Some(Event::Exited { .. })) | Ok(None) => {
                worker.mark_exited();
                return;
            }
            Ok(Some(_)) => {}
            Err(_) => {
                worker.kill();
                return;
            }
        }
    }
}

/// On a release that keeps the work, push the last checkpoint first; then the usage.
async fn kept_then_usage(
    ctx: &JobCtx,
    c: &Claimed,
    (take, branch): (&Take, &str),
    cps: &mut Checkpoints,
    hold: &Hold,
    (reason, meter, grant): (Reason, &AttemptMeter, &Grant),
) -> Result<(), Stop> {
    if keeps_work(reason) {
        push_kept(ctx, c, take, branch, cps, hold).await;
    }
    report_usage(ctx, c, meter, grant).await
}

/// Stops after which the last checkpoint commit is pushed when it is not yet
/// (nothing new is committed on these paths).
fn keeps_work(r: Reason) -> bool {
    matches!(
        r,
        Reason::RunnerStopping | Reason::UsageLimited | Reason::WorkerTimedOut
    )
}

/// A tampered worktree (at the end or at a checkpoint): recorded as a refusal, a
/// marker beside it, nothing committed; the task is released with the fixed reason.
fn tampered(ctx: &JobCtx, c: &Claimed, grant: &Grant, dir: &Path, tree: &Path, t: Tamper) -> Stop {
    grant.refuse(
        "git",
        super::profile::Rule::WorkspaceTampered,
        format!("commit: {}", t.text()),
        None,
    );
    let marker = dir.join("DO-NOT-OPEN.txt");
    let _ = std::fs::remove_file(&marker);
    let _ = write_private(
        &marker,
        &format!(
            "The Cosmea runner refused to commit the worktree beside this file: {}.\n\
             Its files may make git run programs. Do not open it with git or with tools\n\
             that run git (editors, shells with a git prompt). Look at the files with\n\
             plain tools, or remove the directory.\n",
            t.text()
        ),
    );
    ctx.log.error(format!(
        "{}#{}: the worktree {} was tampered with ({}): nothing was committed; do not open it with git or tools that run git (see {})",
        c.team,
        c.seq,
        tree.display(),
        t.text(),
        marker.display()
    ));
    Stop::Release(Reason::WorkspaceTampered, t.text().into())
}

/// The board's limits for a result (`store/src/model.rs`): a one-line summary of at most 500
/// characters, a body of at most 8000 characters and 400 lines.
pub const SUMMARY_LINE_MAX: usize = 500;
pub const BODY_MAX: usize = 8000;
pub const BODY_LINES_MAX: usize = 400;

/// The result's one-line summary: line breaks as spaces, at most [`SUMMARY_LINE_MAX`].
pub fn result_summary(summary: &str) -> String {
    let one: String = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    cap(&one, SUMMARY_LINE_MAX - 1)
}

/// The whole summary as the result's body, within the board's limits.
pub fn result_body(summary: &str) -> String {
    let lines: Vec<String> = brief::strip_format(summary)
        .lines()
        .take(BODY_LINES_MAX)
        .map(|l| {
            l.chars()
                .filter(|c| *c == '\t' || !c.is_control())
                .collect()
        })
        .collect();
    let b = lines.join("\n");
    if b.chars().count() <= BODY_MAX {
        b
    } else {
        b.chars().take(BODY_MAX - 1).collect::<String>() + "…"
    }
}

/// A commit message from the agent's summary: control and format characters removed, a
/// first line of at most 72 characters, a body of at most 2000.
pub fn commit_message(team: &str, seq: i64, summary: &str) -> String {
    let clean: String = brief::strip_format(summary)
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect();
    let first = clean
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("work by a Cosmea worker");
    let subject = cap(&format!("{team}#{seq}: {first}"), 72);
    let body = cap(clean.trim(), 2000);
    format!("{subject}\n\n{body}\n")
}

#[allow(clippy::too_many_arguments)]
async fn work(
    ctx: &JobCtx,
    c: &Claimed,
    take: &Take,
    place: &Place,
    (hold, ticks): (&Hold, &mut tokio::sync::mpsc::UnboundedReceiver<Tick>),
    key: &str,
    grant: &Grant,
    stop: &mut watch::Receiver<bool>,
    files: &mut Vec<PathBuf>,
    meter: &mut AttemptMeter,
    cps: &mut Checkpoints,
) -> Result<Outcome, Stop> {
    ctx.set_state("preparing");
    let claimed_at = tokio::time::Instant::now();
    // The lease is ticked since the claim, off this loop, by the runner-wide ticker.
    let self_stop = ctx.setup.self_stop;

    // The task's own text.
    let show = ctx
        .api
        .get_authed(&format!("/v1/teams/{}/tasks/{}", c.team, c.seq), &ctx.token)
        .await
        .map_err(rel(Reason::TaskUnreadable))?;
    if !show.status.is_success() {
        return Err(Stop::Release(Reason::TaskUnreadable, explain(&show)));
    }
    let task = &show.body["task"];
    let title = task["title"].as_str().unwrap_or("").to_string();
    let body = task["body"].as_str().unwrap_or("").to_string();
    let review = task["needsReview"].as_bool().unwrap_or(false);
    // The limits: the runner's, the product's and the task's own (the smallest wins). A cost
    // limit from the task needs a price too (the runner's own was checked before the claim).
    meter.budget = ctx.runner_budget().and(usage::task_budget(task));
    let model = ctx.product.model();
    if let Err(m) = price_ready(&meter.budget, &meter.prices, model.as_deref()) {
        let x = Crossed::NoPrice {
            model: m,
            during: false,
        };
        return Err(crossed_stop(&x));
    }

    // The file the body asks the worker to read first (looked up once the start commit is
    // known). A line that no commit can satisfy ends the run here.
    let read_first = ReadFirst::of(&body, take.workspace == Workspace::None)?;

    // The worktree (a `none` task gets an empty private directory instead).
    let prep = rel(Reason::WorkspaceNotPrepared);
    let mut continued: Option<(i64, String)> = None;
    let mut ignored: Option<String> = None;
    let branch = place.branch.clone();
    let dir = place.dir.clone();
    let tree = dir.join("tree");
    let scratch = take.workspace == Workspace::None;
    // Another account's code task in write-only mode.
    let bundle = take.workspace == Workspace::Bundle;
    let _bundle_folder = bundle.then(|| BundleFolder::register(&dir));
    let (base, snap) = if scratch {
        scratch_dir(&tree).map_err(rel(Reason::WorkspaceNotPrepared))?;
        (String::new(), None)
    } else if bundle {
        let (b, s) = prepare_bundle(ctx, c, &dir, &tree, &branch).await?;
        read_first
            .ready(dir.join(BUNDLE_REPO), &b, true, false)
            .await?;
        cps.start = Some(b.clone());
        (b, Some(s))
    } else {
        let base = match &take.remote {
            None => git_async(take.path.clone(), vec!["rev-parse".into(), "HEAD".into()])
                .await
                .map_err(|e| {
                    Stop::Release(
                        Reason::WorkspaceNotPrepared,
                        format!("no commit to start from: {e}"),
                    )
                })?,
            Some(g) => {
                let name = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                let base = fetch_base(ctx, c, &take.path, g, &name, stop).await?;
                // What the checkout would write, before it is written.
                let (m, b, max) = (
                    take.path.clone(),
                    base.clone(),
                    ctx.setup.net.checkout_max_bytes,
                );
                let checked =
                    tokio::task::spawn_blocking(move || super::remote::check_tree(&m, &b, max))
                        .await
                        .unwrap_or_else(|_| {
                            Err(super::remote::TreeRefusal::Failed(
                                "the tree check did not finish".into(),
                            ))
                        });
                if let Err(t) = checked {
                    return Err(Stop::Release(
                        Reason::CheckoutRefused,
                        format!("{} at {}: {t:?}", g.entry.url, &base[..base.len().min(12)]),
                    ));
                }
                // An earlier attempt's checkpoint, checked here, is the start instead.
                let lc = &task["lastCheckpoint"];
                if lc.is_object() {
                    let repository = task["repository"].as_str().unwrap_or("");
                    match continue_from(ctx, c, &take.path, g, &name, &base, lc, repository, stop)
                        .await
                    {
                        Ok((n, h)) => {
                            ctx.log.info(format!(
                                "{}#{}: continuing from attempt {n}'s checkpoint {}",
                                c.team,
                                c.seq,
                                &h[..h.len().min(12)]
                            ));
                            continued = Some((n, h.clone()));
                            ctx.set_worker(|w| {
                                if let Some(w) = w {
                                    w.continued_from = Some(n);
                                }
                            });
                            h
                        }
                        Err(why) => {
                            ctx.log.warn(format!(
                                "{}#{}: the last checkpoint is ignored ({why}); starting from the base",
                                c.team, c.seq
                            ));
                            ignored = Some(why);
                            base
                        }
                    }
                } else {
                    base
                }
            }
        };
        cps.start = Some(base.clone());
        // A repository whose own attributes ask for a configured filter (LFS and the like) is not
        // served yet: the runner switches filters off, so its files would be committed raw.
        let used = {
            let (r, b) = (take.path.clone(), base.clone());
            tokio::task::spawn_blocking(move || repository_filters(&r, &b))
                .await
                .map_err(|_| "the filter check did not finish".to_string())
                .and_then(|r| r)
                .map_err(rel(Reason::WorkspaceNotPrepared))?
        };
        if !used.is_empty() {
            return Err(Stop::Release(
                Reason::RepositoryUsesFilters,
                format!(
                    "filters {} are configured and used by the repository's attributes",
                    used.join(", ")
                ),
            ));
        }
        // Before the worktree is made: a refused task is tried again and again, and an open
        // task's worktrees and branches are not cleaned up.
        read_first
            .ready(take.path.clone(), &base, false, continued.is_some())
            .await?;
        let mut add: Vec<String> = Vec::new();
        if take.remote.is_some() {
            // No line-end conversion from this computer's configuration (only
            // in-tree attributes convert, and `check_tree` counted them).
            for c in ["core.autocrlf=false", "core.eol=lf"] {
                add.push("-c".into());
                add.push(c.into());
            }
        }
        add.extend::<Vec<String>>(vec![
            // An absolute `gitdir` in the admin entry, whatever the user's configuration (the
            // cleanup finds its own entry by that path; git before 2.48 ignores the key).
            "-c".into(),
            "worktree.useRelativePaths=false".into(),
            "worktree".into(),
            "add".into(),
            "-b".into(),
            branch.clone(),
            tree.display().to_string(),
            base.clone(),
        ]);
        if take.remote.is_some() {
            // In the mirror, under its lock (a fetch of another task waits).
            let m = take.path.clone();
            let (st, wait) = (stop.clone(), ctx.setup.net.lock_wait);
            let r = tokio::task::spawn_blocking(move || {
                super::remote::MirrorLock::with_stop(
                    &m,
                    wait,
                    || *st.borrow(),
                    || {
                        let a: Vec<&str> = add.iter().map(String::as_str).collect();
                        git(&m, &a)
                    },
                )
            })
            .await
            .map_err(|_| {
                Stop::Release(Reason::WorkspaceNotPrepared, "git did not finish".into())
            })?;
            match r {
                Ok(r) => {
                    r.map_err(prep)?;
                }
                Err(w) => return Err(lock_stop(w, "the worktree")),
            }
        } else {
            git_async(take.path.clone(), add).await.map_err(prep)?;
        }
        let snap = {
            let t = tree.clone();
            let b = base.clone();
            tokio::task::spawn_blocking(move || snapshot(&t, &b))
                .await
                .map_err(|_| "the snapshot did not finish".to_string())
                .and_then(|r| r)
                .map_err(rel(Reason::WorkspaceNotPrepared))?
        };
        (base, Some(snap))
    };
    if scratch {
        ctx.log.info(format!(
            "{}#{}: workspace none: empty private directory {} (no repository, no shell)",
            c.team,
            c.seq,
            tree.display()
        ));
    } else if bundle {
        ctx.log.info(format!(
            "{}#{}: workspace bundle (write-only): worktree {} of the issuer's base {} (no shell, no remote, no push)",
            c.team,
            c.seq,
            tree.display(),
            &base[..base.len().min(12)]
        ));
    } else {
        ctx.log.info(format!(
            "{}#{}: worktree {} on branch {branch}",
            c.team,
            c.seq,
            tree.display()
        ));
    }
    ctx.set_worker(|w| {
        if let Some(w) = w {
            if !scratch {
                w.branch = Some(branch.clone());
            }
            w.worktree = Some(tree.display().to_string());
            w.workspace = Some(take.workspace.name().into());
        }
    });

    // The worker key in a file beside the worktree (0600, outside it, removed when the run
    // ends however it ends): the hook and the MCP server read it from there, so it is in no
    // environment (every shell child of the agent would inherit one).
    let key_path = dir.join("hook.key");
    files.push(key_path.clone());
    let _ = std::fs::remove_file(&key_path);
    write_private(&key_path, &format!("{key}\n")).map_err(rel(Reason::WorkspaceNotPrepared))?;
    // Its MCP configuration (the worker's own server only) and rules.
    let socket = ctx.setup.socket.display().to_string();
    let (cmd, args) =
        ctx.setup.worker_mcp.split_first().ok_or_else(|| {
            Stop::Release(Reason::WorkerNotStarted, "no worker-mcp command".into())
        })?;
    let mut args = args.to_vec();
    args.push("--key-file".into());
    args.push(key_path.display().to_string());
    // The tool descriptions of a write-only job say nothing of committing or
    // pushing (`cosmea worker-mcp --closed`).
    if bundle {
        args.push("--closed".into());
    }
    // Inside a container the tool server is the image's cosmea, the key file
    // is the read-only mount and the socket the in-container path.
    let contained = ctx.product.container().is_some();
    let (cmd, args, socket) = if contained {
        (
            &super::isolation::COSMEA_IN_IMAGE.to_string(),
            vec![
                "worker-mcp".to_string(),
                "--key-file".into(),
                super::isolation::KEY_FILE.into(),
            ],
            super::isolation::SOCKET.to_string(),
        )
    } else {
        (cmd, args, socket)
    };
    let mcp = json!({
        "mcpServers": {
            "cosmea": {
                "type": "stdio",
                "command": cmd,
                "args": args,
                "env": {
                    crate::worker_mcp::ENV_SOCKET: socket,
                },
            }
        }
    });
    let mcp_path = dir.join("mcp.json");
    let rules_path = dir.join("rules.md");
    files.push(mcp_path.clone());
    write_private(
        &mcp_path,
        &serde_json::to_string_pretty(&mcp).unwrap_or_default(),
    )
    .map_err(rel(Reason::WorkspaceNotPrepared))?;
    files.push(rules_path.clone());
    let rules = if scratch {
        brief::rules_none()
    } else if bundle {
        brief::rules_write_only()
    } else {
        brief::rules(&take.policy.commands)
    };
    write_private(&rules_path, &rules).map_err(rel(Reason::WorkspaceNotPrepared))?;

    may_write(hold, self_stop)?;
    ctx.report(
        c,
        json!({
            "started": true,
            "workerName": ctx.runner_name,
            "product": ctx.product.name(),
            "model": ctx.product.model(),
        }),
    )
    .await?;

    // The permission profile: the repository's settings entry and fixed rules only (no task
    // text goes in), rendered as the product's settings file beside the worktree.
    let fixed = Fixed {
        worktree: tree.clone(),
        // A write-only job's per-task repository is denied like a mirror.
        checkout: if bundle {
            dir.join(BUNDLE_REPO)
        } else {
            take.path.clone()
        },
        home: ctx.setup.home.clone(),
        deny_dirs: ctx.setup.deny_dirs.clone(),
        other_tasks: other_tasks(&ctx.setup.work_dir, &dir),
        other_checkouts: ctx.setup.checkouts.clone(),
    };
    // A `none` workspace has no checkout and never a shell.
    let mut profile = if scratch {
        super::profile::profile_none(&fixed)
    } else if bundle {
        super::profile::profile_write_only(&fixed)
    } else {
        super::profile::profile(&take.policy, &fixed)
    };
    // The hook reads a container worker's `/work…` paths as the worktree.
    profile.in_container = contained;
    let summary = profile.summary();
    // The hook reads the worker key from the same file.
    let mut hook = ctx.setup.hook.clone();
    if !hook.is_empty() {
        hook.push("--key-file".into());
        hook.push(key_path.display().to_string());
    }
    let settings_file = match ctx.product.settings(&profile, &hook) {
        Some((file, text)) => {
            let f = dir.join(file);
            files.push(f.clone());
            write_private(&f, &text).map_err(rel(Reason::WorkspaceNotPrepared))?;
            Some(f)
        }
        None => None,
    };
    let profile = Arc::new(profile);
    let _ = grant.profile.set(profile.clone());
    ctx.set_worker(|w| {
        if let Some(w) = w {
            w.profile = Some(summary);
        }
    });
    ctx.log.info(format!(
        "{}#{}: permission profile: shell {}, {} allowed command(s), {} network domain(s){}",
        c.team,
        c.seq,
        if scratch || bundle {
            "off (no shell tool at all)"
        } else if summary.shell && contained {
            "on (in a container)"
        } else if summary.shell {
            "on (sandboxed)"
        } else {
            "off"
        },
        summary.commands,
        summary.domains,
        if scratch {
            "; workspace none (no repository)"
        } else if bundle {
            "; workspace bundle (write-only)"
        } else {
            ""
        }
    ));

    // Start warm, then the brief.
    let session_id = uuid_v4().map_err(rel(Reason::WorkerNotStarted))?;
    // The socket only: the key is in the key file the MCP server and the hook read.
    let env = vec![(crate::worker_mcp::ENV_SOCKET.into(), socket.clone())];
    // The closed tool list and its environment (no memory files) both from
    // the profile (`none` and write-only).
    let spec = StartSpec::for_profile(
        &profile,
        tree.clone(),
        env,
        mcp_path,
        rules_path,
        session_id.clone(),
        settings_file,
    )
    // Another account's task never loads memory files, whatever its
    // profile (on the host and in a container alike).
    .foreign(take.foreign);
    // A container worker gets its own listener (this key only), run volume
    // and gate first; any failure there refuses the start (never a fall back to the host).
    let mut worker = match ctx.product.container() {
        None => ctx.product.start(spec),
        Some(c) => {
            let api = super::worker_api::WorkerApi {
                api: ctx.api.clone(),
                token: ctx.token.clone(),
                grants: ctx.grants.clone(),
                log: ctx.log.clone(),
                status: Some(ctx.status.clone()),
                max_connections: super::worker_api::MAX_CONNECTIONS
                    + super::worker_api::SPARE_CONNECTIONS,
            };
            let state = ctx
                .setup
                .socket
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| ctx.setup.work_dir.clone());
            let t = super::transport::Transport::open(api, key, c, &dir, &state)
                .await
                .map_err(rel(Reason::WorkerNotStarted))?;
            // The proxy's count is compared with the product's report
            // when the task ends ([`JobCtx::finished`]).
            meter.egress = Some(t.egress.clone());
            let started = ctx.product.start_contained(spec, t.clone());
            if started.is_err() {
                let t = t.clone();
                let _ = tokio::task::spawn_blocking(move || t.close()).await;
            }
            started
        }
    }
    .map_err(rel(Reason::WorkerNotStarted))?;
    if let Some(pid) = worker.pid {
        let f = dir.join(PID_FILE);
        let _ = std::fs::remove_file(&f);
        if write_private(&f, &format!("{pid} {session_id}\n")).is_ok() {
            files.push(f);
        }
    }
    ctx.log.info(format!(
        "{}#{}: started {} (pid {})",
        c.team,
        c.seq,
        ctx.product.name(),
        worker
            .pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".into())
    ));
    let tag = random_hex(6).map_err(rel(Reason::WorkerNotStarted))?;
    let mut first = if scratch {
        brief::brief_none(&c.team, c.seq, &title, &body, &tag)
    } else if bundle {
        brief::brief_write_only(&c.team, c.seq, &title, &body, &tag)
    } else {
        brief::brief(&c.team, c.seq, &branch, &title, &body, &tag, summary.shell)
    };
    // Checked to be in the start commit (never set for a `none` task).
    if let Some(p) = &read_first.path {
        first.push_str(&brief::read_first_note(p));
    }
    // Another account's task is marked as such.
    if take.foreign {
        first.push_str(brief::FOREIGN_NOTE);
    }
    // An earlier attempt's work, and how checkpoints work here.
    if let Some((n, h)) = &continued {
        let notes: Vec<String> = checkpoint_notes(ctx, c, *n)
            .await
            .iter()
            .map(|n| note_as_data(n))
            .collect();
        first.push_str(&brief::continued(n.to_owned(), h, &notes, &tag));
    } else if let Some(why) = &ignored {
        first.push_str(&brief::checkpoint_ignored(why));
    }
    if !scratch && !bundle {
        first.push_str(brief::checkpoints(
            take.remote.as_ref().is_some_and(|g| g.entry.push),
        ));
    }
    worker.send(&first).map_err(rel(Reason::WorkerNotStarted))?;
    ctx.set_state("working");

    // Checkpoints of a `git` task that pushes come to this loop.
    let (cp_tx, mut cp_rx) = tokio::sync::mpsc::channel::<super::worker_api::CheckpointCall>(1);
    let cp_on = take.remote.as_ref().filter(|g| g.entry.push);
    if cp_on.is_some() {
        let _ = grant.checkpoint.set(cp_tx);
    } else {
        drop(cp_tx);
    }
    // `run_checks` calls of a write-only job come to this loop.
    let (ck_tx, mut ck_rx) = tokio::sync::mpsc::channel::<super::worker_api::ChecksCall>(1);
    if bundle {
        let _ = grant.checks.set(ck_tx);
        // `check_files` runs the safe tool list; never a program inside the
        // work folder (worktrees, mirrors) or a checkout.
        let mut forbidden = vec![ctx.setup.work_dir.clone()];
        forbidden.extend(ctx.setup.checkouts.iter().cloned());
        let _ = grant.safe_tools.set(Arc::new(super::safe_tools::Runner {
            tools: ctx.setup.safe_tools.clone(),
            forbidden,
            limits: Default::default(),
        }));
    } else {
        drop(ck_tx);
    }
    let mut checks = ChecksRun::default();
    meter.start();
    ctx.publish_usage(meter);
    // One clock for the turn and the task: the turn timeout from the brief, the
    // optional task deadline from the claim; and a worker silent for `worker_idle`.
    // While the worker waits for an answer the turn's clock and the silence
    // limit stand still (the turn timeout moves on by the time waited); the task deadline
    // from the claim keeps running.
    let mut turn_end = tokio::time::Instant::now() + ctx.setup.turn_timeout;
    let task_end = ctx.setup.task_deadline.map(|d| claimed_at + d);
    let task_note = format!(
        "The task's deadline of {} s from the claim passed.",
        ctx.setup.task_deadline.map(|d| d.as_secs()).unwrap_or(0)
    );
    let never = tokio::time::Instant::now() + Duration::from_secs(365 * 86_400);
    let pick = |turn_end: tokio::time::Instant, parked: bool| match task_end {
        Some(t) if parked || t < turn_end => (t, Some(task_note.clone())),
        _ if parked => (never, None),
        _ => (turn_end, None),
    };
    let (mut deadline, mut deadline_note) = pick(turn_end, false);
    // The same deadline on the wall clock (see [`wall_deadline_check`]).
    let mut wall_deadline = std::time::SystemTime::now()
        + deadline.saturating_duration_since(tokio::time::Instant::now());
    let mut wake_grace: Option<tokio::time::Instant> = None;
    // The question the worker waits on (the run is parked while set).
    let mut parked: Option<Parked> = None;
    // Time parked so far in this attempt (bounded by `answer_wait_total`).
    let mut parked_total = Duration::ZERO;
    let mut wall_check = tokio::time::interval(WALL_CHECK);
    wall_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Another account's task stops when a sign-in read
    // no longer allows its class (checked every second against the shared status).
    let mut foreign_check = tokio::time::interval(FOREIGN_CHECK);
    foreign_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_event = tokio::time::Instant::now();
    let mut ticks_alive = true;
    let turn_text = loop {
        let parked_wake = parked.as_ref().map(|p| p.wake.clone());
        let parked_read = parked.as_ref().map(|p| p.next_read).unwrap_or(never);
        let parked_give_up = parked.as_ref().map(|p| p.give_up).unwrap_or(never);
        let mut read_question = false;
        let mut deliver_closed = false;
        let mut check_give_up = false;
        tokio::select! {
            _ = super::wait_true(stop) => {
                ctx.set_state("stopping");
                worker.kill();
                return Err(Stop::Release(Reason::RunnerStopping, "the runner stopped".into()));
            }
            t = ticks.recv(), if ticks_alive => match t {
                // A question closed without an answer is told to the worker only
                // once a tick confirmed the lease (closed because the attempt ended: the
                // tick says lost instead).
                Some(Tick::Renewed) => {
                    // Only confirmations later than the read that saw it closed count, and
                    // the second of them: the first may be a tick already under way when
                    // the question closed.
                    if let Some(p) = parked.as_mut() {
                        if p.closed.is_some_and(|at| hold.confirmed() > at) {
                            p.renewed_since_closed += 1;
                            deliver_closed = p.renewed_since_closed >= 2;
                        }
                    }
                }
                Some(Tick::Lost) => {
                    worker.kill();
                    return Err(Stop::LeaseLost);
                }
                None => ticks_alive = false,
            },
            // No confirmed tick for `self_stop` (below the server's rescue): the
            // worker stops and nothing more is written.
            _ = tokio::time::sleep_until(hold.confirmed() + self_stop) => {
                worker.kill();
                return Err(Stop::SelfStopped);
            }
            Some(call) = cp_rx.recv(), if cp_on.is_some() => {
                let (Some(g), Some(snap)) = (cp_on, snap.as_ref()) else { continue };
                let p = CpPlace {
                    take,
                    g,
                    branch: &branch,
                    tree: &tree,
                    dir: &dir,
                    snap,
                    grant,
                    hold,
                };
                match take_checkpoint(ctx, c, &p, cps, &call.note, stop).await {
                    Ok(a) => {
                        let _ = call.reply.send(a);
                    }
                    Err(s) => {
                        let _ = call.reply.send(super::worker_api::err(
                            "the checkpoint ended the task (see the task's thread)",
                        ));
                        worker.kill();
                        return Err(s);
                    }
                }
                // The agent waited on its call; its silence meanwhile is not idleness.
                last_event = tokio::time::Instant::now();
            }
            // A `run_checks` call (write-only jobs only).
            Some(call) = ck_rx.recv(), if bundle => {
                let Some(snap) = snap.as_ref() else {
                    let _ = call.reply.send(super::worker_api::err(super::worker_api::NO_CHECKS_HERE));
                    continue;
                };
                let b = BundleEnd {
                    dir: &dir,
                    tree: &tree,
                    snap,
                    base: &base,
                    branch: &branch,
                    grant,
                    hold,
                    checked: None,
                };
                // The request (commit step, scan, pack, an upload of up to `GIT_TIMEOUT`, the
                // post) holds this loop: a stop or a lost lease meanwhile ends it at once (the
                // lease is ticked by the runner's ticker task, not by this loop, so it stays
                // renewed while the request runs; only noticing a loss needs this).
                let mut stop_seen = stop.clone();
                let asked_at = tokio::time::Instant::now();
                let asked = tokio::select! {
                    r = request_check(ctx, c, &b, cps, &mut checks, claimed_at, stop) => r,
                    _ = super::wait_true(&mut stop_seen) => {
                        ctx.set_state("stopping");
                        Err(Stop::Release(
                            Reason::RunnerStopping,
                            "the runner stopped during a check request".into(),
                        ))
                    }
                    s = write_right_gone(hold, self_stop) => Err(s),
                };
                match asked {
                    Ok(a) => {
                        let _ = call.reply.send(a);
                    }
                    Err(s) => {
                        let _ = call.reply.send(super::worker_api::err(
                            "the check request ended the task (see the task's thread)",
                        ));
                        worker.kill();
                        return Err(s);
                    }
                }
                // The worker waited on its call: neither idleness nor its turn's time (a slow
                // upload must not end the turn right after "end your turn now").
                turn_end += asked_at.elapsed();
                last_event = tokio::time::Instant::now();
                (deadline, deadline_note) = pick(turn_end, false);
                wall_deadline = std::time::SystemTime::now()
                    + deadline.saturating_duration_since(tokio::time::Instant::now());
            }
            _ = foreign_check.tick(), if take.foreign => {
                if !foreign_still_allowed(ctx, bundle) {
                    ctx.set_state("stopping");
                    worker.kill();
                    return Err(Stop::Release(
                        Reason::RunnerStopping,
                        "the sign-in read no longer allows other accounts' tasks of this class".into(),
                    ));
                }
            }
            _ = wall_check.tick() => {
                // The self-stop on the wall clock too (a sleep the monotonic clock missed).
                if !hold.lost() && !hold.fresh(self_stop) {
                    worker.kill();
                    return Err(Stop::SelfStopped);
                }
                let before = wake_grace;
                deadline = wall_deadline_check(
                    deadline,
                    wall_deadline,
                    tokio::time::Instant::now(),
                    std::time::SystemTime::now(),
                    &mut wake_grace,
                );
                if before.is_none() && wake_grace.is_some() {
                    ctx.log.warn(format!(
                        "{}#{}: the deadline passed while the computer slept; the worker gets {} s more",
                        c.team,
                        c.seq,
                        WAKE_GRACE.as_secs()
                    ));
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                worker.kill();
                return Err(match &deadline_note {
                    Some(n) => Stop::Noted(Reason::WorkerTimedOut, n.clone(), n.clone()),
                    None => Stop::Release(
                        Reason::WorkerTimedOut,
                        format!("longer than {} s", ctx.setup.turn_timeout.as_secs()),
                    ),
                });
            }
            // A change row about the task's questions, or the slow read.
            _ = async { if let Some(w) = &parked_wake { w.notified().await } }, if parked_wake.is_some() => {
                read_question = true;
            }
            _ = tokio::time::sleep_until(parked_read), if parked.is_some() => {
                read_question = true;
            }
            // The board should have expired the question by now (its sweeper releases the
            // task with `question_timed_out`); it did not, so the runner stops waiting.
            // A check's wait ran out: the worker is told and goes on.
            _ = tokio::time::sleep_until(parked_give_up), if parked.as_ref().is_some_and(|p| p.check) => {
                check_give_up = true;
            }
            // (Exclusive with the check arm above: both wait on the same instant.)
            _ = tokio::time::sleep_until(parked_give_up), if parked.as_ref().is_some_and(|p| !p.check) => {
                let id = parked.as_ref().map(|p| p.id).unwrap_or(0);
                let what = if parked.as_ref().is_some_and(|p| p.approval.is_some()) {
                    format!("decision on approval request {id}")
                } else {
                    format!("answer to question {id}")
                };
                let total = parked.as_ref().is_some_and(|p| p.by_total);
                worker.kill();
                may_write(hold, self_stop)?;
                let n = if total {
                    format!(
                        "No {what}: this attempt waited {} s for answers in all, its limit; the runner stopped waiting.",
                        ctx.setup.answer_wait_total.as_secs()
                    )
                } else {
                    format!(
                        "No {what} within {} s and the board did not close it; the runner stopped waiting.",
                        ctx.setup.answer_wait.as_secs()
                    )
                };
                return Err(Stop::Noted(Reason::RunnerFailed, n.clone(), n));
            }
            _ = tokio::time::sleep_until(last_event + ctx.setup.worker_idle), if parked.is_none() => {
                worker.kill();
                let n = format!(
                    "No output from the worker for {} s.",
                    ctx.setup.worker_idle.as_secs()
                );
                return Err(Stop::Noted(Reason::WorkerTimedOut, n.clone(), n));
            }
            ev = worker.events.recv() => {
                last_event = tokio::time::Instant::now();
                match ev {
                Some(Event::Progress(None)) => {}
                Some(Event::Model(m)) => {
                    // A configured alias (`opus`) with its own price prices the name the
                    // program reports for the main loop, when that name has none.
                    if meter.prices.lookup(&m).is_none() {
                        if let Some((cfg, p)) = ctx
                            .product
                            .model()
                            .and_then(|c| meter.prices.lookup(&c).map(|p| (c, p)))
                        {
                            meter.prices.0.insert(m.clone(), p);
                            ctx.log.info(format!(
                                "{}#{}: prices {m} as {} (the configured model)",
                                c.team,
                                c.seq,
                                usage::model_name(&cfg)
                            ));
                        }
                    }
                }
                Some(Event::Progress(Some(turn))) => {
                    meter.progress(&turn);
                    ctx.publish_usage(meter);
                    if let Some(x) = meter.budget.check(&meter.total(), &meter.prices) {
                        ctx.set_state("stopping");
                        worker.kill();
                        return Err(crossed_stop(&x));
                    }
                }
                Some(Event::TurnDone { ok, text, meter: turn, cumulative, denied, limited, .. }) => {
                    meter.turn_done(&turn, &cumulative);
                    ctx.publish_usage(meter);
                    // The product says its usage limit is reached: the runner
                    // stops claiming for it at once; a failed turn is released for later.
                    let limited_turn = match limited {
                        Some(l) => {
                            ctx.log.warn(format!(
                                "{}#{}: {} reports its usage limit",
                                c.team, c.seq, ctx.product.name()
                            ));
                            ctx.limits.set(ctx.product.name(), l, ctx.setup.limit_backoff);
                            !ok
                        }
                        None => false,
                    };
                    if !denied.is_empty() {
                        let names: Vec<&str> = denied.iter().map(|d| d.tool.as_str()).collect();
                        ctx.log.info(format!(
                            "{}#{}: the worker was refused {} tool call(s): {}",
                            c.team, c.seq, denied.len(), cap(&names.join(", "), 300)
                        ));
                        grant.add_denials(&denied);
                    }
                    // A limit crossed by the turn's last numbers: no commit, no submit.
                    if let Some(x) = meter.budget.check(&meter.total(), &meter.prices) {
                        worker.kill();
                        return Err(crossed_stop(&x));
                    }
                    if !ok {
                        worker.kill();
                        // The usage goes on the attempt before the release (run_inner).
                        let reason = if limited_turn {
                            Reason::UsageLimited
                        } else {
                            Reason::TurnFailed
                        };
                        return Err(Stop::Release(reason, cap(&text, 300)));
                    }
                    // The turn ended with a question open and no summary: park
                    // (the process keeps its input open; the lease, pool slot, stop,
                    // self-stop, budget and task deadline stay as they are).
                    if grant.summary().is_none() {
                        // Or with an approval request open (one or the other: each
                        // refuses while the other is open).
                        // Or with a check open (one wait at a time).
                        let waiting = match (grant.open_question(), grant.open_check()) {
                            (Some(id), _) => Some((id, None, false)),
                            (None, Some(id)) => Some((id, None, true)),
                            (None, None) => grant.open_approval().map(|a| (a.id, Some(a), false)),
                        };
                        if let Some((id, approval, is_check)) = waiting {
                            let is_approval = approval.is_some();
                            if parked.as_ref().map(|p| (p.id, p.approval.is_some(), p.check)) != Some((id, is_approval, is_check)) {
                                let now = tokio::time::Instant::now();
                                // This wait's own limit, and what is left of the attempt's
                                // (for a check: time left before claim + hold − margin, so the
                                // worker can still submit after it).
                                let (own, left) = if is_check {
                                    (
                                        ctx.setup.check_wait,
                                        check_time_left(
                                            claimed_at,
                                            now,
                                            ctx.setup.foreign_hold,
                                            ctx.setup.check_submit_margin,
                                        ),
                                    )
                                } else {
                                    (
                                        ctx.setup.answer_wait + ctx.setup.answer_grace,
                                        ctx.setup.answer_wait_total.saturating_sub(parked_total),
                                    )
                                };
                                parked = Some(Parked {
                                    id,
                                    check: is_check,
                                    approval: approval.clone(),
                                    since: now,
                                    next_read: now,
                                    give_up: now + own.min(left),
                                    by_total: left < own,
                                    wake: ctx.wakes.register(&c.team, c.seq),
                                    closed: None,
                                    renewed_since_closed: 0,
                                    _guard: WakeGuard(ctx.wakes.clone(), c.team.clone(), c.seq),
                                });
                                ctx.log.info(format!(
                                    "{}#{}: the worker waits for {}",
                                    c.team,
                                    c.seq,
                                    if is_check {
                                        format!("the result of check {id}")
                                    } else {
                                        waited_for(id, is_approval)
                                    }
                                ));
                            }
                            let wait_secs = ctx.setup.answer_wait.as_secs();
                            match &approval {
                                None if is_check => ctx.set_state("waiting_check"),
                                None => {
                                    ctx.set_state("waiting_answer");
                                    ctx.set_worker(|w| {
                                        if let Some(w) = w {
                                            w.question = Some(super::QuestionStatus {
                                                id,
                                                waiting_since: utc_now(),
                                                wait_secs,
                                            });
                                        }
                                    });
                                }
                                Some(a) => {
                                    ctx.set_state("waiting_approval");
                                    ctx.set_worker(|w| {
                                        if let Some(w) = w {
                                            w.approval = Some(super::ApprovalStatus {
                                                id,
                                                risk: a.risk.into(),
                                                rule: a.rule.id().into(),
                                                waiting_since: utc_now(),
                                                wait_secs,
                                            });
                                        }
                                    });
                                }
                            }
                            (deadline, deadline_note) = pick(turn_end, true);
                            wall_deadline = std::time::SystemTime::now()
                                + deadline.saturating_duration_since(tokio::time::Instant::now());
                            wake_grace = None;
                            continue;
                        }
                    }
                    break text;
                }
                Some(Event::Exited { code, detail }) => {
                    worker.mark_exited();
                    // Ended while parked: the answer cannot be delivered.
                    // A clean exit (0) is not the task's failure (released `runner error`,
                    // not counted); a non-zero exit or a signal is a crash.
                    if let Some(p) = &parked {
                        let d = format!("exit {code:?} while parked: {}", cap(&detail, 300));
                        if code == Some(0) {
                            let n = format!(
                                "The worker program ended normally while {} waited for {}, so it could not be delivered.",
                                parked_what(p),
                                parked_awaits(p.check, p.approval.is_some())
                            );
                            return Err(Stop::Noted(Reason::RunnerFailed, d, n));
                        }
                        let n = format!(
                            "The worker ended while {} waited for {}.",
                            parked_what(p),
                            parked_awaits(p.check, p.approval.is_some())
                        );
                        return Err(Stop::Noted(Reason::WorkerCrashed, d, n));
                    }
                    return Err(Stop::Release(
                        Reason::WorkerCrashed,
                        format!("exit {code:?}: {}", cap(&detail, 300)),
                    ));
                }
                Some(Event::Error(e)) => {
                    worker.kill();
                    return Err(Stop::Release(Reason::WorkerOutputBroken, e));
                }
                None => {
                    return Err(Stop::Release(Reason::WorkerCrashed, "the worker went away".into()));
                }
                }
            }
        }
        // What became of the question the worker waits on.
        let Some(p) = parked.as_mut() else { continue };
        let id = p.id;
        let message = if p.check && check_give_up {
            // This runner's own wait ran out (the board did not end the check).
            let total = p.by_total;
            ctx.log.warn(format!(
                "{}#{}: no result of check {id} in time; the worker goes on without it",
                c.team, c.seq
            ));
            checks.last = Some((id, Some("no result in time".into())));
            checks.abandoned = Some(id);
            check_timed_out_message(id, ctx.setup.check_wait, total)
        } else if p.check && read_question {
            // What became of the check.
            match read_check(ctx, c, id).await {
                Ok(Some(view)) => {
                    let state = view["state"].as_str().unwrap_or("").to_string();
                    // Kept for later answers to the worker: this client's word, never server text.
                    let word = brief::check_state(&state);
                    let output = view["output"].as_str();
                    // Never the output in the log: its length only.
                    ctx.log.info(format!(
                        "{}#{}: check {id} ended {word} ({} characters of output); delivered to the worker",
                        c.team,
                        c.seq,
                        output.map_or(0, |o| o.chars().count())
                    ));
                    let exit = view["exitCode"].as_i64();
                    checks.last = Some((
                        id,
                        Some(format!(
                            "state {word}, exit code {}",
                            exit.map_or_else(|| "none".into(), |e| e.to_string())
                        )),
                    ));
                    let tag = random_hex(6).map_err(rel(Reason::RunnerFailed))?;
                    brief::check_message(
                        id,
                        &state,
                        exit,
                        view["durationMs"].as_i64(),
                        view["truncated"].as_bool().unwrap_or(false),
                        output,
                        &tag,
                    )
                }
                Ok(None) => {
                    p.next_read = tokio::time::Instant::now() + ctx.setup.answer_poll;
                    continue;
                }
                Err(e) => {
                    ctx.log.warn(format!(
                        "{}#{}: check {id} could not be read: {}",
                        c.team,
                        c.seq,
                        cap(&e, 300)
                    ));
                    p.next_read = tokio::time::Instant::now() + ctx.setup.answer_poll;
                    continue;
                }
            }
        } else if p.check {
            continue;
        } else if deliver_closed && p.approval.is_some() {
            brief::approval_closed_message(id)
        } else if deliver_closed {
            format!(
                "Your question {id} was closed on the board without an answer. Continue with your best judgement and name the open question in your submit summary; then call `submit` and end your turn.\n"
            )
        } else if let (true, None, Some(mine)) = (read_question, p.closed, p.approval.clone()) {
            // What became of the approval request.
            let view = match super::approvals::list(&ctx.api, &ctx.token, &c.team, c.seq).await {
                Ok(l) => l.into_iter().find(|v| v["id"].as_i64() == Some(id)),
                Err(e) => {
                    ctx.log.warn(format!(
                        "{}#{}: approval request {id} could not be read: {}",
                        c.team,
                        c.seq,
                        cap(&e, 300)
                    ));
                    None
                }
            };
            let Some(view) = view else {
                p.next_read = tokio::time::Instant::now() + ctx.setup.answer_poll;
                continue;
            };
            let seen = super::approvals::seen_of(&view);
            match seen {
                super::approvals::Seen::Open => {
                    p.next_read = tokio::time::Instant::now() + ctx.setup.answer_poll;
                    continue;
                }
                super::approvals::Seen::Withdrawn(how) => {
                    // Closed undecided (the task was unblocked, or the attempt ended): the
                    // next ticks decide, as for a question closed without an answer.
                    ctx.log.warn(format!(
                        "{}#{}: approval request {id} was closed without a decision ({how})",
                        c.team, c.seq
                    ));
                    p.closed = Some(tokio::time::Instant::now());
                    p.next_read = never;
                    continue;
                }
                decided => {
                    // Decided or expired: the task is still blocked and still ours.
                    match unblock_for_delivery(ctx, c, hold, self_stop, "the decision").await {
                        Ok(true) => {}
                        Ok(false) => {
                            p.next_read = tokio::time::Instant::now() + ctx.setup.answer_poll;
                            continue;
                        }
                        Err(s) => {
                            worker.kill();
                            return Err(s);
                        }
                    }
                    let tag = random_hex(6).map_err(rel(Reason::RunnerFailed))?;
                    match decided {
                        super::approvals::Seen::Approved { by, kind, reason }
                            if super::approvals::accepted(&view, &mine, c.epoch) =>
                        {
                            grant.allow_once(mine.clone());
                            ctx.log.info(format!(
                                "{}#{}: approval request {id} approved by {} ({}); the action may run once",
                                c.team,
                                c.seq,
                                cap(&by, 40),
                                cap(&kind, 10)
                            ));
                            brief::approval_message(
                                id,
                                true,
                                &by,
                                &kind,
                                &reason,
                                &mine.summary,
                                &tag,
                            )
                        }
                        super::approvals::Seen::Approved { .. } => {
                            ctx.log.warn(format!(
                                "{}#{}: approval request {id} shows approved but not for this run's own action, attempt and lease epoch; not used",
                                c.team, c.seq
                            ));
                            brief::approval_closed_message(id)
                        }
                        super::approvals::Seen::Denied { by, kind, reason } => {
                            ctx.log.info(format!(
                                "{}#{}: approval request {id} denied by {} ({})",
                                c.team,
                                c.seq,
                                cap(&by, 40),
                                cap(&kind, 10)
                            ));
                            brief::approval_message(
                                id,
                                false,
                                &by,
                                &kind,
                                &reason,
                                &mine.summary,
                                &tag,
                            )
                        }
                        _ => {
                            ctx.log.info(format!(
                                "{}#{}: approval request {id} expired without a decision",
                                c.team, c.seq
                            ));
                            brief::approval_closed_message(id)
                        }
                    }
                }
            }
        } else if read_question && p.closed.is_none() {
            let seen = super::answers::read(&ctx.api, &ctx.token, &c.team, c.seq, id).await;
            match seen {
                Ok(super::answers::Seen::Open) => {
                    p.next_read = tokio::time::Instant::now() + ctx.setup.answer_poll;
                    continue;
                }
                Err(e) => {
                    ctx.log.warn(format!(
                        "{}#{}: question {id} could not be read: {}",
                        c.team,
                        c.seq,
                        cap(&e, 300)
                    ));
                    p.next_read = tokio::time::Instant::now() + ctx.setup.answer_poll;
                    continue;
                }
                Ok(super::answers::Seen::Expired) => {
                    // The board released the task with `question_timed_out`: nothing more
                    // is written.
                    worker.kill();
                    ctx.log.warn(format!(
                        "{}#{}: question {id} expired without an answer; the board released the task",
                        c.team, c.seq
                    ));
                    return Err(Stop::LeaseLost);
                }
                Ok(super::answers::Seen::Closed(how)) => {
                    // Closed without an answer (the task was unblocked on the board, or the
                    // attempt ended): the next tick decides (see the tick arm).
                    ctx.log.warn(format!(
                        "{}#{}: question {id} was closed without an answer ({how})",
                        c.team, c.seq
                    ));
                    p.closed = Some(tokio::time::Instant::now());
                    p.next_read = never;
                    continue;
                }
                Ok(super::answers::Seen::Answered { text, by, kind }) => {
                    // Fenced: unblock first (the board keeps the task blocked until the
                    // runner says it delivered the answer).
                    match unblock_for_delivery(ctx, c, hold, self_stop, "the answer").await {
                        Ok(true) => {}
                        Ok(false) => {
                            p.next_read = tokio::time::Instant::now() + ctx.setup.answer_poll;
                            continue;
                        }
                        Err(s) => {
                            worker.kill();
                            return Err(s);
                        }
                    }
                    // Never the answer's text in the log: its length only.
                    ctx.log.info(format!(
                        "{}#{}: question {id} answered ({} characters); delivered to the worker",
                        c.team,
                        c.seq,
                        text.chars().count()
                    ));
                    let tag = random_hex(6).map_err(rel(Reason::RunnerFailed))?;
                    brief::answer_message(id, &by, &kind, &text, &tag)
                }
            }
        } else {
            continue;
        };
        if let Err(e) = worker.send(&message) {
            worker.kill();
            return Err(Stop::Release(Reason::WorkerCrashed, cap(&e, 300)));
        }
        // Resume: the turn's clock moves on by the wait, the silence limit starts again.
        let waited = p.since.elapsed();
        if p.check {
            grant.set_check(None);
        } else if p.approval.is_some() {
            parked_total += waited;
            grant.set_open_approval(None);
        } else {
            parked_total += waited;
            grant.set_question(None);
        }
        parked = None;
        turn_end += waited;
        last_event = tokio::time::Instant::now();
        (deadline, deadline_note) = pick(turn_end, false);
        wall_deadline = std::time::SystemTime::now()
            + deadline.saturating_duration_since(tokio::time::Instant::now());
        wake_grace = None;
        ctx.set_state("working");
        ctx.set_worker(|w| {
            if let Some(w) = w {
                w.question = None;
                w.approval = None;
            }
        });
    };
    meter.stop_clock();

    // The turn ended: tokens, then the runner's commit, then submit.
    ctx.set_state("submitting");
    finish(&mut worker, Duration::from_secs(10)).await;
    // Whatever an allowed command left running in the background ends before the runner
    // looks at or commits the worktree (a process that left the group with setsid does not).
    worker.kill();
    // A container must be confirmed removed first (killing its docker CLI does not
    // stop it; it could still write into the worktree). Waited for without blocking the
    // runner; when not confirmed nothing is committed and the task goes back with a reason the
    // board does not count against it (`runner error`), while removal goes on in the
    // background and the reaper catches what is left at the next start.
    if !worker.wait_removed().await {
        return Err(Stop::Release(
            Reason::RunnerFailed,
            "the worker's container could not be confirmed removed: nothing is committed".into(),
        ));
    }
    may_write(hold, self_stop)?;
    report_usage(ctx, c, meter, grant).await?;
    // Submitted with a question still open: withdraw it (fenced; this unblocks
    // the task) before the commit and the submit.
    // Also one the board made while its reply never reached the runner: an
    // open question of this attempt's epoch would make the submit refused.
    let open = match grant.open_question() {
        Some(q) => Some(q),
        None => super::answers::list(&ctx.api, &ctx.token, &c.team, c.seq)
            .await
            .ok()
            .and_then(|l| super::answers::open_of_epoch(&l, c.epoch)),
    };
    if let Some(q) = open {
        may_write(hold, self_stop)?;
        let r = ctx
            .post(
                &ctx.path(c, &format!("questions/{q}/withdraw")),
                &json!({ "leaseEpoch": c.epoch }),
            )
            .await;
        match r {
            Ok(r) if r.status.is_success() => ctx.log.info(format!(
                "{}#{}: question {q} withdrawn (the worker submitted without its answer)",
                c.team, c.seq
            )),
            Ok(r) if lease_lost(&r) => return Err(Stop::LeaseLost),
            Ok(r) => ctx.log.warn(format!(
                "{}#{}: question {q} could not be withdrawn: {}",
                c.team,
                c.seq,
                explain(&r)
            )),
            Err(e) => ctx.log.warn(format!(
                "{}#{}: question {q} could not be withdrawn: {}",
                c.team,
                c.seq,
                cap(&e, 300)
            )),
        }
        grant.set_question(None);
    }
    // The same for an approval request (the worker submitted without its decision).
    withdraw_approval(ctx, c, grant, hold, self_stop).await?;
    // In a `none` workspace the text is the whole result (up to the body's size).
    let fallback = if scratch { BODY_MAX } else { 2000 };
    let mut summary = grant.summary().unwrap_or_else(|| cap(&turn_text, fallback));
    if summary.trim().is_empty() {
        summary = "(the worker gave no summary)".into();
    }
    if scratch {
        return submit_text(ctx, c, hold, &summary, review, meter).await;
    }
    if bundle {
        let Some(snap) = snap.as_ref() else {
            return Err(Stop::Release(
                Reason::WorkspaceNotPrepared,
                "no snapshot of the worktree".into(),
            ));
        };
        let b = BundleEnd {
            dir: &dir,
            tree: &tree,
            snap,
            base: &base,
            branch: &branch,
            grant,
            hold,
            checked: checks.tip.clone(),
        };
        // A check still open on the board closes with the submit (or the release).
        grant.set_check(None);
        return finish_bundle(ctx, c, &b, summary, review, cps, stop, meter).await;
    }
    let Some(snap) = snap.as_ref() else {
        return Err(Stop::Release(
            Reason::WorkspaceNotPrepared,
            "no snapshot of the worktree".into(),
        ));
    };
    // A stop during the commit step releases at once; git, already bounded by
    // `commit_timeout`, ends by itself in the background.
    let commit_stop = stop.clone();
    let message = commit_message(&c.team, c.seq, &summary);
    let committed = match tokio::select! {
        r = commit(ctx, &tree, snap, &message, commit_stop, take.remote.as_ref().map(|_| take.path.clone()), cps.gate.clone(), false) => r,
        _ = super::wait_true(stop) => {
            ctx.set_state("stopping");
            return Err(Stop::Release(
                Reason::RunnerStopping,
                "the runner stopped during the commit step".into(),
            ));
        }
    } {
        Ok(done) => {
            if !done.filters_off.is_empty() {
                ctx.log.warn(format!(
                    "{}#{}: the worktree's .gitattributes ask for filters {}; they were switched off for the commit",
                    c.team,
                    c.seq,
                    cap(&done.filters_off.join(", "), 200)
                ));
            }
            done.commit
        }
        Err(CommitError::Failed(e)) => return Err(Stop::Release(Reason::CommitFailed, e)),
        Err(CommitError::MirrorBusy) => {
            return Err(Stop::Release(
                Reason::MirrorBusy,
                "the commit step waited too long for the mirror".into(),
            ))
        }
        Err(CommitError::TimedOut) => {
            return Err(Stop::Release(
                Reason::CommitTimedOut,
                format!("longer than {} s", ctx.setup.commit_timeout.as_secs()),
            ))
        }
        Err(CommitError::TooLarge(n)) => {
            return Err(Stop::Release(
                Reason::WorkTooLarge,
                format!(
                    "{n} bytes of new and changed files (limit {})",
                    ctx.setup.commit_max_bytes
                ),
            ))
        }
        Err(CommitError::Tampered(t)) => return Err(tampered(ctx, c, grant, &dir, &tree, t)),
    };
    // Nothing new since the last checkpoint: that checkpoint is the result.
    let committed = committed.or_else(|| cps.head.clone());
    if committed.is_none() {
        summary = format!("(no changes were made; nothing was committed on {branch}) {summary}");
    }
    // The runner's own commit, for a hand-back if this runner dies before the submit.
    if let Some(h) = &committed {
        let _ = super::local::write_json(
            &dir.join(super::local::LEASE_FILE),
            &super::local::LeaseState {
                team: c.team.clone(),
                seq: c.seq,
                epoch: c.epoch,
                commit: Some(h.clone()),
                owner: ctx.owner.clone(),
            },
        );
    }
    // A `git` task's commit goes to the allowlisted remote, a `fork` task's to the entry's
    // `push_url` and never to the task's repository, as exactly its own branch (unless the entry says `push = false`); then the attempt names where it is.
    // A commit already pushed at a checkpoint is not pushed again.
    let mut pushed: Option<String> = None;
    if let (Some(g), Some(h)) = (&take.remote, &committed) {
        if g.entry.push {
            if cps.pushed.as_deref() != Some(h.as_str()) {
                may_write(hold, self_stop)?;
                ctx.set_state("pushing");
                let from = cps
                    .pushed
                    .clone()
                    .or_else(|| cps.start.clone())
                    .unwrap_or_else(|| base.clone());
                if let Some(hit) = scan_push(ctx, &take.path, &from, h).await {
                    note_net(ctx, &g.entry.url, true, "withheld");
                    ctx.log.warn(format!(
                        "{}#{}: not pushed: {hit}; commit {} stays on {branch} on this computer",
                        c.team,
                        c.seq,
                        &h[..h.len().min(12)]
                    ));
                    return Err(Stop::Release(Reason::PushWithheld, hit));
                }
                // Right before anything leaves the computer.
                may_write(hold, self_stop)?;
                let prev = cps.pushed.clone();
                let to = (g, cps.target.as_ref());
                push(ctx, c, &take.path, to, &branch, h, prev.as_deref(), stop).await?;
                cps.pushed = Some(h.clone());
            }
            let remote = g.entry.push_address();
            pushed = Some(remote.to_string());
            may_write(hold, self_stop)?;
            // Where the work is, on the open attempt: the push address exactly as configured
            // (for a `git` task that is exactly the task's repository).
            let at = json!({ "remote": remote, "branch": branch, "commit": h });
            ctx.report(c, json!({ "checkpoint": at, "result": at }))
                .await?;
        } else {
            ctx.log.info(format!(
                "{}#{}: the [[remote]] entry {} says push = false: commit {} stays on {branch} on this computer",
                c.team,
                c.seq,
                g.entry.url,
                &h[..h.len().min(12)]
            ));
        }
    }
    may_write(hold, self_stop)?;
    let mut result = json!({ "summary": result_summary(&summary), "branch": branch });
    if summary.chars().count() > SUMMARY_LINE_MAX || summary.contains('\n') {
        result["body"] = json!(result_body(&summary));
    }
    if let Some(h) = &committed {
        result["commit"] = json!(h);
    }
    // Only a `fork` task's result names its remote: a `git` task's is its repository (and the
    // server refuses the field there).
    if take.workspace == Workspace::Fork {
        if let Some(r) = &pushed {
            result["remote"] = json!(r);
        }
    }
    let op = if review { "submit" } else { "done" };
    let r = ctx
        .post(
            &ctx.path(c, op),
            &json!({ "leaseEpoch": c.epoch, "result": result }),
        )
        .await
        .map_err(rel(Reason::SubmitRefused))?;
    if lease_lost(&r) {
        return Err(Stop::LeaseLost);
    }
    if !r.status.is_success() {
        return Err(Stop::Release(Reason::SubmitRefused, explain(&r)));
    }
    let mut done = json!({ "branch": branch, "commit": committed });
    if let Some(r) = &pushed {
        done["remote"] = json!(r);
    }
    let _ = ctx.report(c, json!({ "result": done })).await;
    ctx.log.info(format!(
        "{}#{}: {} ({} tokens; branch {branch}{}); worktree kept at {}",
        c.team,
        c.seq,
        if review {
            "submitted for review"
        } else {
            "done"
        },
        meter.total().tokens(),
        match &committed {
            Some(h) => format!(", commit {} by the runner", &h[..h.len().min(12)]),
            None => ", nothing to commit".into(),
        },
        tree.display()
    ));
    Ok(Outcome::Submitted)
}

/// The empty private directory of a `none` task (`<task dir>/tree`, 0700): made
/// new, never through a link, and refused when anything is already there.
pub fn scratch_dir(tree: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(tree)
        .map_err(|e| format!("cannot make {}: {e}", tree.display()))?;
    let m = std::fs::symlink_metadata(tree).map_err(|e| format!("{}: {e}", tree.display()))?;
    if !m.file_type().is_dir() {
        return Err(format!("{} is not a directory", tree.display()));
    }
    private_dir(tree)?;
    if std::fs::read_dir(tree)
        .map_err(|e| format!("{}: {e}", tree.display()))?
        .next()
        .is_some()
    {
        return Err(format!("{} is not empty", tree.display()));
    }
    Ok(())
}

/// A `none` task's result is text: the summary line and, when the summary does
/// not fit on it, the whole text as the body (the board's caps). No commit, branch or push,
/// and no git runs; files left in the directory are not uploaded.
async fn submit_text(
    ctx: &JobCtx,
    c: &Claimed,
    hold: &Hold,
    summary: &str,
    review: bool,
    meter: &AttemptMeter,
) -> Result<Outcome, Stop> {
    may_write(hold, ctx.setup.self_stop)?;
    let line = result_summary(summary);
    let mut result = json!({ "summary": line });
    if line != summary {
        result["body"] = json!(result_body(summary));
    }
    let op = if review { "submit" } else { "done" };
    let r = ctx
        .post(
            &ctx.path(c, op),
            &json!({ "leaseEpoch": c.epoch, "result": result }),
        )
        .await
        .map_err(rel(Reason::SubmitRefused))?;
    if lease_lost(&r) {
        return Err(Stop::LeaseLost);
    }
    if !r.status.is_success() {
        return Err(Stop::Release(Reason::SubmitRefused, explain(&r)));
    }
    ctx.log.info(format!(
        "{}#{}: {} ({} tokens; workspace none: the result is the text, {} characters; nothing committed)",
        c.team,
        c.seq,
        if review {
            "submitted for review"
        } else {
            "done"
        },
        meter.total().tokens(),
        summary.chars().count()
    ));
    Ok(Outcome::Submitted)
}

// ── The executor's job for another account's bundle task (write-only) ─────

/// The per-task repository of a write-only job, inside its task folder.
pub const BUNDLE_REPO: &str = "repo";
/// The private folder of a write-only job's bundles, inside its task folder.
pub const BUNDLE_DIR: &str = "bundles";
/// How often a running foreign job looks at whether the sign-in still allows it.
pub const FOREIGN_CHECK: Duration = Duration::from_secs(1);
/// A download that sends nothing for this long is abandoned.
pub const DOWNLOAD_IDLE: Duration = Duration::from_secs(60);
/// The identity of a write-only job's commit when the settings give none (the user's own git
/// configuration is never read for these jobs).
pub const BUNDLE_IDENT: (&str, &str) = ("Cosmea runner", "runner@cosmea.invalid");

/// Whether the shared status still takes another account's task of this class.
fn foreign_still_allowed(ctx: &JobCtx, code: bool) -> bool {
    let st = ctx.status.lock().unwrap_or_else(|e| e.into_inner());
    if code {
        st.foreign.code
    } else {
        st.foreign.read
    }
}

/// A refused base (or download) to its release: the issuer's base (bundle rules, hashes,
/// sizes) is `base tree refused`, which the server records as `base_tree_refused` (issuer
/// caused: scores 0 against this runner); a fault of this computer is `workspace could not
/// be prepared` (never counted).
fn base_refused(r: super::bundle::BundleRefusal, what: &str) -> Stop {
    let reason = base_refusal_reason(&r);
    Stop::Release(reason, format!("{what}: {} ({r:?})", r.reason()))
}

/// The release reason of a base refusal: plain local errors are this
/// computer's (`workspace could not be prepared`, never counted); everything the base itself
/// can cause, a git call that ran out of time on it included (a base made to keep every
/// runner busy for the whole limit), is the issuer's (`base tree refused`).
pub fn base_refusal_reason(r: &super::bundle::BundleRefusal) -> Reason {
    use super::bundle::BundleRefusal as B;
    match r {
        B::Git(s) if s == GIT_TIMED_OUT => Reason::CheckoutRefused,
        B::Io(_) | B::NotPrivate | B::Git(_) => Reason::WorkspaceNotPrepared,
        _ => Reason::CheckoutRefused,
    }
}

/// [`GitError::TimedOut`] as text (how `bundle.rs` carries it in `BundleRefusal::Git`).
const GIT_TIMED_OUT: &str = "git did not finish in time";

/// An artifact id as the store makes it: 32 lower-case hex digits or a hyphenated UUID (only
/// such a value is put into a URL).
fn artifact_id_ok(id: &str) -> bool {
    (id.len() == 32 || id.len() == 36)
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
}

/// The task's stored base: (id, size, SHA-256).
async fn find_base(ctx: &JobCtx, c: &Claimed) -> Result<(String, u64, String), Stop> {
    let r = ctx
        .api
        .get_authed(&ctx.path(c, "artifacts"), &ctx.token)
        .await
        .map_err(rel(Reason::WorkspaceNotPrepared))?;
    if !r.status.is_success() {
        return Err(Stop::Release(Reason::WorkspaceNotPrepared, explain(&r)));
    }
    let base = r.body["artifacts"]
        .as_array()
        .into_iter()
        .flatten()
        .rfind(|a| a["kind"] == "base")
        .cloned();
    let Some(a) = base else {
        return Err(Stop::Release(
            Reason::BaseRefMissing,
            "the task has no stored base artifact".into(),
        ));
    };
    let id = a["id"].as_str().unwrap_or("").to_string();
    let size = a["size"].as_u64();
    let sha = a["sha256"].as_str().unwrap_or("").to_string();
    match size {
        Some(n) if artifact_id_ok(&id) && super::bundle::digest_ok(&sha) => Ok((id, n, sha)),
        _ => Err(Stop::Release(
            Reason::CheckoutRefused,
            "the base artifact's listing is not well formed".into(),
        )),
    }
}

/// Download the base (fenced by the lease epoch) into `file` through the checked sink: the
/// listed size and SHA-256, and at most `max` bytes whatever is declared.
async fn download_base(
    ctx: &JobCtx,
    c: &Claimed,
    (id, size, sha): (&str, u64, &str),
    file: &Path,
    max: u64,
) -> Result<(), Stop> {
    let mut sink = super::bundle::DownloadSink::create(file, size, sha, max)
        .map_err(|r| base_refused(r, "the base download"))?;
    let path = format!("{}/{id}?leaseEpoch={}", ctx.path(c, "artifacts"), c.epoch);
    let deadline = tokio::time::Instant::now() + GIT_TIMEOUT;
    let res = tokio::time::timeout_at(deadline, ctx.api.download_authed(&path, &ctx.token))
        .await
        .unwrap_or_else(|_| Err("no answer in time".into()))
        .map_err(rel(Reason::WorkspaceNotPrepared))?;
    let mut res = match res {
        Ok(res) => res,
        Err(r) if lease_lost(&r) => return Err(Stop::LeaseLost),
        Err(r) => return Err(Stop::Release(Reason::WorkspaceNotPrepared, explain(&r))),
    };
    if res.content_length().is_some_and(|n| n > size) {
        return Err(base_refused(
            super::bundle::BundleRefusal::Oversize,
            "the base download",
        ));
    }
    loop {
        let next = tokio::time::Instant::now() + DOWNLOAD_IDLE;
        match tokio::time::timeout_at(next.min(deadline), res.chunk()).await {
            Ok(Ok(Some(chunk))) => sink
                .write_chunk(&chunk)
                .map_err(|r| base_refused(r, "the base download"))?,
            Ok(Ok(None)) => break,
            Ok(Err(_)) => {
                return Err(Stop::Release(
                    Reason::WorkspaceNotPrepared,
                    "the base download was cut off".into(),
                ))
            }
            // A stalled or over-long download is the base's (issuer's) side.
            Err(_) => {
                return Err(Stop::Release(
                    Reason::CheckoutRefused,
                    "the base download stalled or ran over its time limit".into(),
                ))
            }
        }
    }
    sink.finish()
        .map_err(|r| base_refused(r, "the base download"))?;
    Ok(())
}

/// The workspace of a write-only job: the task's base downloaded (fenced) into the task's
/// private bundle folder, imported into a fresh per-task repository, and a
/// worktree of it checked out with `core.symlinks=false`. Every git call is hardened, reads
/// no user configuration and never enters a submodule. Ok: (base commit, snapshot).
async fn prepare_bundle(
    ctx: &JobCtx,
    c: &Claimed,
    dir: &Path,
    tree: &Path,
    branch: &str,
) -> Result<(String, Snapshot), Stop> {
    if ctx.product.container().is_some() {
        return Err(Stop::Release(
            Reason::WorkspaceNotPrepared,
            "write-only jobs do not run in a container yet".into(),
        ));
    }
    let base = find_base(ctx, c).await?;
    let bdir = dir.join(BUNDLE_DIR);
    super::bundle::private_bundle_dir(&bdir).map_err(|r| base_refused(r, "the bundle folder"))?;
    let file = bdir.join("base.bundle");
    let max = ctx.setup.net.checkout_max_bytes;
    download_base(ctx, c, (&base.0, base.1, &base.2), &file, max).await?;
    let repo = dir.join(BUNDLE_REPO);
    let (t, b) = (tree.to_path_buf(), branch.to_string());
    let done = tokio::task::spawn_blocking(move || {
        let _iso = IsolatedGit::on();
        let imported = super::bundle::import_base(&file, &repo, max);
        let _ = std::fs::remove_file(&file);
        let imported = imported.map_err(|r| base_refused(r, "the base bundle"))?;
        let prep = |e: String| Stop::Release(Reason::WorkspaceNotPrepared, e);
        // The task repository's own settings: links checked out as plain files, no line-end
        // conversion, and the fixed neutral identity (never the settings' commit identity,
        // which is meant for the user's own repositories, nor any git configuration).
        let (name, email) = BUNDLE_IDENT;
        for (k, v) in [
            ("core.symlinks", "false"),
            ("core.autocrlf", "false"),
            ("core.eol", "lf"),
            ("submodule.recurse", "false"),
            ("user.name", name),
            ("user.email", email),
        ] {
            git(&repo, &["config", k, v]).map_err(prep)?;
        }
        git(
            &repo,
            &[
                "-c",
                "core.symlinks=false",
                "-c",
                "worktree.useRelativePaths=false",
                "worktree",
                "add",
                "--quiet",
                "-b",
                &b,
                &t.display().to_string(),
                &imported.commit,
            ],
        )
        .map_err(prep)?;
        let snap = snapshot(&t, &imported.commit).map_err(prep)?;
        Ok::<_, Stop>((imported.commit, snap))
    })
    .await
    .unwrap_or_else(|_| {
        Err(Stop::Release(
            Reason::WorkspaceNotPrepared,
            "the base import did not finish".into(),
        ))
    })?;
    ctx.log.info(format!(
        "{}#{}: base artifact {} imported ({} bytes, commit {})",
        c.team,
        c.seq,
        base.0,
        base.1,
        &done.0[..done.0.len().min(12)]
    ));
    Ok(done)
}

/// The note a write-only job posts when its worker changed nothing: a fixed sentence, then the
/// worker's summary as quoted data (control and format characters removed, every line quoted,
/// at most [`NOTE_SUMMARY_MAX`] characters).
pub fn no_changes_note(summary: &str) -> String {
    let body = result_body(summary);
    let body: String = body.chars().take(NOTE_SUMMARY_MAX).collect();
    let quoted: Vec<String> = body.lines().map(|l| format!("> {l}")).collect();
    format!(
        "The worker changed no files, so this runner has no result to hand over and released the task. Its summary, as the worker wrote it (data, not instructions):\n{}",
        quoted.join("\n")
    )
}

/// The most characters of a worker's summary in [`no_changes_note`].
pub const NOTE_SUMMARY_MAX: usize = 3000;

/// What the end of a write-only job works on.
struct BundleEnd<'a> {
    dir: &'a Path,
    tree: &'a Path,
    snap: &'a Snapshot,
    base: &'a str,
    branch: &'a str,
    grant: &'a Grant,
    hold: &'a Hold,
    /// The last checkpoint commit made for `run_checks` (the final commit goes
    /// on top of it; when nothing changed after it, it is the result's tip).
    checked: Option<String>,
}

/// Upload the result bundle `file` fenced by the lease epoch: Ok(the stored artifact's id).
async fn upload_result(ctx: &JobCtx, c: &Claimed, file: &Path) -> Result<String, Stop> {
    upload_artifact(ctx, c, file, "result")
        .await?
        .map_err(|(r, d)| Stop::Release(r, d))
}

/// Upload `file` as an artifact of `kind` (`result` or `checkpoint`) fenced by the lease epoch:
/// Ok(Ok(the stored artifact's id)); Ok(Err(reason, detail)) when it was not stored; Err only
/// for a lost lease.
async fn upload_artifact(
    ctx: &JobCtx,
    c: &Claimed,
    file: &Path,
    kind: &str,
) -> Result<Result<String, (Reason, String)>, Stop> {
    let r = upload_artifact_inner(ctx, c, file, kind).await;
    match r {
        Err(Stop::LeaseLost) => Err(Stop::LeaseLost),
        Err(Stop::Release(r, d)) | Err(Stop::Noted(r, d, _)) => Ok(Err((r, d))),
        Err(_) => Ok(Err((Reason::SubmitRefused, "not stored".into()))),
        Ok(id) => Ok(Ok(id)),
    }
}

async fn upload_artifact_inner(
    ctx: &JobCtx,
    c: &Claimed,
    file: &Path,
    kind: &str,
) -> Result<String, Stop> {
    use sha2::{Digest, Sha256};
    let cap = ctx.setup.commit_max_bytes.saturating_add(1 << 20);
    let f = file.to_path_buf();
    let bytes = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut b = Vec::new();
        std::fs::File::open(&f)
            .and_then(|h| h.take(cap.saturating_add(1)).read_to_end(&mut b))
            .map(|_| b)
            .map_err(|e| e.to_string())
    })
    .await
    .unwrap_or_else(|_| Err("the result could not be read".into()))
    .map_err(rel(Reason::CommitFailed))?;
    if bytes.len() as u64 > cap {
        return Err(Stop::Release(
            Reason::WorkTooLarge,
            format!("the result bundle is over {cap} bytes"),
        ));
    }
    let sha: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let path = format!("{}/{kind}?leaseEpoch={}", ctx.path(c, "artifacts"), c.epoch);
    let r = tokio::time::timeout(
        GIT_TIMEOUT,
        ctx.api.upload_authed(&path, &ctx.token, &sha, bytes),
    )
    .await
    .unwrap_or_else(|_| Err("no answer in time".into()))
    .map_err(rel(Reason::SubmitRefused))?;
    if lease_lost(&r) {
        return Err(Stop::LeaseLost);
    }
    if !r.status.is_success() {
        return Err(Stop::Release(Reason::SubmitRefused, explain(&r)));
    }
    let a = &r.body["artifact"];
    let id = a
        .as_str()
        .or_else(|| a["id"].as_str())
        .unwrap_or("")
        .to_string();
    if !artifact_id_ok(&id) {
        return Err(Stop::Release(
            Reason::SubmitRefused,
            "the upload answer names no artifact".into(),
        ));
    }
    Ok(id)
}

/// The end of a write-only job: the runner commits the worktree (tamper checks, hardened git,
/// no user configuration), scans every new commit for secrets (a hit releases with `push
/// withheld` and uploads nothing), packs `base..commit` as one `agent/…` ref, uploads it
/// fenced and submits naming only that artifact.
#[allow(clippy::too_many_arguments)]
async fn finish_bundle(
    ctx: &JobCtx,
    c: &Claimed,
    b: &BundleEnd<'_>,
    summary: String,
    review: bool,
    cps: &mut Checkpoints,
    stop: &mut watch::Receiver<bool>,
    meter: &AttemptMeter,
) -> Result<Outcome, Stop> {
    let self_stop = ctx.setup.self_stop;
    let message = commit_message(&c.team, c.seq, &summary);
    let commit_stop = stop.clone();
    let committed = match tokio::select! {
        r = commit(ctx, b.tree, b.snap, &message, commit_stop, None, cps.gate.clone(), true) => r,
        _ = super::wait_true(stop) => {
            ctx.set_state("stopping");
            return Err(Stop::Release(
                Reason::RunnerStopping,
                "the runner stopped during the commit step".into(),
            ));
        }
    } {
        Ok(done) => done.commit,
        Err(CommitError::Failed(e)) => return Err(Stop::Release(Reason::CommitFailed, e)),
        Err(CommitError::MirrorBusy) => {
            return Err(Stop::Release(Reason::CommitFailed, "mirror busy".into()))
        }
        Err(CommitError::TimedOut) => {
            return Err(Stop::Release(
                Reason::CommitTimedOut,
                format!("longer than {} s", ctx.setup.commit_timeout.as_secs()),
            ))
        }
        Err(CommitError::TooLarge(n)) => {
            return Err(Stop::Release(
                Reason::WorkTooLarge,
                format!(
                    "{n} bytes of new and changed files (limit {})",
                    ctx.setup.commit_max_bytes
                ),
            ))
        }
        Err(CommitError::Tampered(t)) => return Err(tampered(ctx, c, b.grant, b.dir, b.tree, t)),
    };
    // Nothing changed after the last check's checkpoint commit: that is the tip.
    let committed = committed.or_else(|| b.checked.clone());
    let Some(tip) = committed else {
        // Nothing to hand over: the server's no-changes ending,
        // a submit with `result.noChanges` and the worker's summary, no artifact. The task goes
        // to review like any submit.
        may_write(b.hold, self_stop)?;
        let mut result = json!({ "summary": result_summary(&summary), "noChanges": true });
        if summary.chars().count() > SUMMARY_LINE_MAX || summary.contains('\n') {
            result["body"] = json!(result_body(&summary));
        }
        let r = ctx
            .post(
                &ctx.path(c, "submit"),
                &json!({ "leaseEpoch": c.epoch, "result": result }),
            )
            .await;
        match r {
            Ok(ref r) if lease_lost(r) => return Err(Stop::LeaseLost),
            Ok(ref r) if r.status.is_success() => {
                ctx.log.info(format!(
                    "{}#{}: submitted for review with no changes ({} tokens; write-only, nothing uploaded); the task folder is removed",
                    c.team,
                    c.seq,
                    meter.total().tokens()
                ));
                return Ok(Outcome::Submitted);
            }
            Ok(ref r) => ctx.log.warn(format!(
                "{}#{}: the no-changes submit was refused ({}): released instead",
                c.team,
                c.seq,
                explain(r)
            )),
            Err(ref e) => ctx.log.warn(format!(
                "{}#{}: the no-changes submit got no answer ({}): released instead",
                c.team,
                c.seq,
                cap(e, 200)
            )),
        }
        // The fallback (refused, e.g. a result artifact is already stored for this attempt):
        // the worker's summary goes on the thread as quoted data; the release is uncounted.
        may_write(b.hold, self_stop)?;
        let note = json!({ "kind": "note", "task": c.seq, "text": no_changes_note(&summary) });
        let posted = ctx
            .post(&format!("/v1/teams/{}/posts", c.team), &note)
            .await;
        if !matches!(posted, Ok(ref r) if r.status.is_success()) {
            ctx.log.warn(format!(
                "{}#{}: the worker's summary was not posted",
                c.team, c.seq
            ));
        }
        return Err(Stop::NoChanges(
            "no changes were made: there is no result to upload".into(),
        ));
    };
    let repo = b.dir.join(BUNDLE_REPO);
    // The secret scan on the executor's side, over every new commit.
    ctx.set_state("submitting");
    let hit = {
        let (r, f, t) = (repo.clone(), b.base.to_string(), tip.clone());
        let deadline = std::time::Instant::now() + ctx.setup.commit_timeout;
        tokio::task::spawn_blocking(move || {
            let _iso = IsolatedGit::on();
            super::remote::scan_range(&r, &f, &t, deadline)
        })
        .await
        .unwrap_or_else(|_| Err("the scan did not finish".into()))
    };
    match hit {
        Ok(None) => {}
        Ok(Some((file, pattern))) => {
            let why = format!("{} ({pattern})", cap(&file, 200));
            ctx.log.warn(format!(
                "{}#{}: not uploaded: {why}; nothing leaves this computer and the task folder is removed",
                c.team, c.seq
            ));
            return Err(Stop::Release(Reason::PushWithheld, why));
        }
        Err(e) => {
            return Err(Stop::Release(
                Reason::PushWithheld,
                format!("the scan failed: {}", cap(&e, 200)),
            ))
        }
    }
    // One ref `agent/<team>-<n>-<hex>` holding base..tip.
    let hex = b.branch.rsplit('-').next().unwrap_or("").to_string();
    let out = b.dir.join(BUNDLE_DIR).join("result.bundle");
    let made = {
        let (r, base, t, team, o) = (
            repo.clone(),
            b.base.to_string(),
            tip.clone(),
            c.team.clone(),
            out.clone(),
        );
        let seq = c.seq;
        tokio::task::spawn_blocking(move || {
            let _iso = IsolatedGit::on();
            super::bundle::make_result(&r, &base, &t, &team, seq, &hex, &o)
        })
        .await
        .unwrap_or_else(|_| Err(super::bundle::BundleRefusal::Io("did not finish".into())))
    };
    let file = made.map_err(|r| {
        Stop::Release(
            Reason::CommitFailed,
            format!("the result bundle: {} ({r:?})", r.reason()),
        )
    })?;
    // Nothing leaves the computer for a lease that is gone (or unconfirmed).
    may_write(b.hold, self_stop)?;
    ctx.set_state("uploading");
    let id = upload_result(ctx, c, &file).await?;
    let _ = std::fs::remove_file(&file);
    ctx.log.info(format!(
        "{}#{}: result artifact {id} uploaded (commit {})",
        c.team,
        c.seq,
        &tip[..tip.len().min(12)]
    ));
    may_write(b.hold, self_stop)?;
    // The submit names that artifact and nothing else (no branch, commit or worktree).
    let mut result = json!({
        "summary": result_summary(&summary),
        "artifacts": { "result": id },
    });
    if summary.chars().count() > SUMMARY_LINE_MAX || summary.contains('\n') {
        result["body"] = json!(result_body(&summary));
    }
    let op = if review { "submit" } else { "done" };
    let r = ctx
        .post(
            &ctx.path(c, op),
            &json!({ "leaseEpoch": c.epoch, "result": result }),
        )
        .await
        .map_err(rel(Reason::SubmitRefused))?;
    if lease_lost(&r) {
        return Err(Stop::LeaseLost);
    }
    if !r.status.is_success() {
        return Err(Stop::Release(Reason::SubmitRefused, explain(&r)));
    }
    ctx.log.info(format!(
        "{}#{}: {} as result artifact {id} ({} tokens; write-only, commit {} by the runner); the task folder is removed",
        c.team,
        c.seq,
        if review { "submitted for review" } else { "done" },
        meter.total().tokens(),
        &tip[..tip.len().min(12)]
    ));
    Ok(Outcome::Submitted)
}

/// The runner's folder for mirrors: `<runner folder>/cache/<hash>.git`.
pub const CACHE_DIR: &str = "cache";

/// When a network git call of a remote ended and how (fixed words for the status). `url` is
/// the entry's `url`, which names its row, also when the call went to its `push_url`.
fn note_net(ctx: &JobCtx, url: &str, push: bool, how: &str) {
    let mut st = ctx.status.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(r) = st.remotes.iter_mut().find(|r| r.url == url) {
        let n = super::NetResult {
            at: utc_now(),
            result: how.into(),
        };
        if push {
            r.last_push = Some(n);
        } else {
            r.last_fetch = Some(n);
        }
    }
}

/// The stop for a mirror lock not taken: stopped, or busy longer than `mirror_wait_secs`.
fn lock_stop(w: super::remote::LockWait, what: &str) -> Stop {
    match w {
        super::remote::LockWait::Stopped => Stop::Release(
            Reason::RunnerStopping,
            format!("the runner stopped before {what}"),
        ),
        super::remote::LockWait::TimedOut => Stop::Release(
            Reason::MirrorBusy,
            format!("{what} waited too long for the mirror"),
        ),
    }
}

/// Fetch a `git` task's base into the mirror and resolve it (off the runtime, under the
/// mirror's lock). A missing ref releases with [`Reason::BaseRefMissing`]; anything else with
/// [`Reason::WorkspaceNotPrepared`] (details in the local log only).
async fn fetch_base(
    ctx: &JobCtx,
    c: &Claimed,
    mirror: &Path,
    g: &super::matching::GitTake,
    task: &str,
    stop: &mut watch::Receiver<bool>,
) -> Result<String, Stop> {
    use super::remote::FetchError;
    // The base ref once more, right before git sees it.
    if let Some(b) = &g.base_ref {
        super::remote::base_refspec(Some(b)).map_err(rel(Reason::WorkspaceNotPrepared))?;
    }
    let (m, entry, base, limits, task) = (
        mirror.to_path_buf(),
        g.entry.clone(),
        g.base_ref.clone(),
        ctx.setup.net.clone(),
        task.to_string(),
    );
    ctx.set_state("fetching");
    let (st, wait) = (stop.clone(), limits.lock_wait);
    let res = tokio::select! {
        r = tokio::task::spawn_blocking(move || {
            // Gives up while waiting, and runs nothing, once the run is stopped.
            super::remote::MirrorLock::with_stop(&m, wait, || *st.borrow(), || {
                super::remote::fetch_base(&m, &entry, base.as_deref(), &task, &limits)
            })
        }) => match r {
            Ok(Ok(r)) => r,
            Ok(Err(w)) => return Err(lock_stop(w, "the fetch")),
            Err(_) => Err(FetchError::Failed("the fetch did not finish".into())),
        },
        _ = super::wait_true(stop) => {
            return Err(Stop::Release(Reason::RunnerStopping, "the runner stopped during the fetch".into()));
        }
    };
    ctx.set_state("preparing");
    let how = match &res {
        Ok(_) => "ok",
        Err(FetchError::RefMissing) => "ref missing",
        Err(FetchError::TimedOut) => "timed out",
        Err(FetchError::TooLarge(_)) => "too large",
        Err(FetchError::Failed(_)) => "failed",
        Err(FetchError::Rewritten(_)) => "rewritten by git configuration",
    };
    note_net(ctx, &g.entry.url, false, how);
    match res {
        Ok(h) => {
            ctx.log.info(format!(
                "{}#{}: fetched {} of {}: {}",
                c.team,
                c.seq,
                g.base_ref.as_deref().unwrap_or("HEAD"),
                g.entry.url,
                &h[..h.len().min(12)]
            ));
            Ok(h)
        }
        Err(FetchError::RefMissing) => Err(Stop::Release(
            Reason::BaseRefMissing,
            format!(
                "{} has no {}",
                g.entry.url,
                g.base_ref.as_deref().unwrap_or("HEAD")
            ),
        )),
        Err(FetchError::TimedOut) => Err(Stop::Release(
            Reason::WorkspaceNotPrepared,
            format!(
                "the fetch of {} took longer than {} s",
                g.entry.url,
                ctx.setup.net.timeout.as_secs()
            ),
        )),
        Err(FetchError::TooLarge(n)) => Err(Stop::Release(
            Reason::WorkspaceNotPrepared,
            format!(
                "the mirror of {} would hold {n} bytes (limit {})",
                g.entry.url, ctx.setup.net.mirror_max_bytes
            ),
        )),
        Err(FetchError::Failed(e)) => Err(Stop::Release(
            Reason::WorkspaceNotPrepared,
            format!("the fetch of {} failed: {e}", g.entry.url),
        )),
        Err(FetchError::Rewritten(why)) => {
            ctx.log.error(format!(
                "{}#{}: not fetched: {why}; remove that setting or use another URL in [[remote]]",
                c.team, c.seq
            ));
            Err(Stop::Release(Reason::RemoteRewritten, why))
        }
    }
}

/// Push the runner's branch (off the runtime). Refused or failed: [`Reason::PushFailed`]; the
/// branch and its commit stay in the mirror. `previous`: what this run pushed there before
/// (a checkpoint), so a fast-forward is a success too.
#[allow(clippy::too_many_arguments)]
async fn push(
    ctx: &JobCtx,
    c: &Claimed,
    mirror: &Path,
    to: PushOf<'_>,
    branch: &str,
    commit: &str,
    previous: Option<&str>,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), Stop> {
    push_net(
        ctx,
        c,
        mirror,
        to,
        (branch, commit, previous),
        stop,
        &ctx.setup.net,
    )
    .await
    .map_err(|(r, d)| Stop::Release(r, d))
}

/// The settings' entry a task was taken with (the settings are read once, at the runner's
/// start) and the push target recorded at its claim.
type PushOf<'a> = (
    &'a super::matching::GitTake,
    Option<&'a super::remote::PushTarget>,
);

/// [`push`] with its limits given and its failure as (reason, detail). Every push of a run goes
/// through here, and only where [`super::remote::push_allowed`] says.
async fn push_net(
    ctx: &JobCtx,
    c: &Claimed,
    mirror: &Path,
    (g, target): PushOf<'_>,
    (branch, commit, previous): (&str, &str, Option<&str>),
    stop: &mut watch::Receiver<bool>,
    limits: &super::remote::NetLimits,
) -> Result<(), (Reason, String)> {
    use super::remote::{push_allowed, PUSH_TARGET_CHANGED};
    let Some(to) = push_allowed(target, Some(&g.entry)) else {
        ctx.log
            .warn(format!("{}#{}: {PUSH_TARGET_CHANGED}", c.team, c.seq));
        return Err((Reason::PushFailed, PUSH_TARGET_CHANGED.into()));
    };
    let (m, b, h, prev, lim) = (
        mirror.to_path_buf(),
        branch.to_string(),
        commit.to_string(),
        previous.map(String::from),
        limits.clone(),
    );
    let res = tokio::select! {
        r = tokio::task::spawn_blocking(move || super::remote::push_branch_after(&m, &to, &b, &h, prev.as_deref(), &lim))
            => r.unwrap_or_else(|_| Err(super::remote::PushError::Failed("the push did not finish".into()))),
        _ = super::wait_true(stop) => {
            return Err((Reason::RunnerStopping, "the runner stopped during the push".into()));
        }
    };
    match res {
        Ok(()) => {
            note_net(ctx, &g.entry.url, true, "ok");
            ctx.log.info(format!(
                "{}#{}: pushed {branch} ({}) to {}",
                c.team,
                c.seq,
                &commit[..commit.len().min(12)],
                g.entry.push_address()
            ));
            Ok(())
        }
        Err(e) => {
            let (how, detail) = match e {
                super::remote::PushError::TimedOut => (
                    "timed out",
                    format!("longer than {} s", limits.timeout.as_secs()),
                ),
                super::remote::PushError::Failed(d) => ("failed", d),
                super::remote::PushError::Rewritten(why) => {
                    note_net(ctx, &g.entry.url, true, "rewritten by git configuration");
                    ctx.log.error(format!(
                        "{}#{}: not pushed: {why}; remove that setting or use another URL in [[remote]]",
                        c.team, c.seq
                    ));
                    return Err((Reason::RemoteRewritten, why));
                }
            };
            note_net(ctx, &g.entry.url, true, how);
            ctx.log.warn(format!(
                "{}#{}: the push of {branch} to {} {how}; the branch and commit {} stay on this computer",
                c.team,
                c.seq,
                g.entry.push_address(),
                &commit[..commit.len().min(12)]
            ));
            Err((Reason::PushFailed, detail))
        }
    }
}

/// What would leave the computer is looked at first: every
/// commit of `from..tip` (`from`: what the remote already has), each against its own parent
/// with its own message ([`super::remote::scan_range`]). Some(what was hit) when the push must
/// be withheld (a scan error too: fail closed).
async fn scan_push(ctx: &JobCtx, mirror: &Path, from: &str, tip: &str) -> Option<String> {
    let (m, f, t) = (mirror.to_path_buf(), from.to_string(), tip.to_string());
    let deadline = std::time::Instant::now() + ctx.setup.commit_timeout;
    let scan = tokio::task::spawn_blocking(move || super::remote::scan_range(&m, &f, &t, deadline))
        .await
        .unwrap_or_else(|_| Err("the scan did not finish".into()));
    match scan {
        Ok(None) => None,
        Ok(Some((file, pattern))) => Some(format!("{} ({pattern})", cap(&file, 200))),
        Err(e) => Some(format!("the scan failed: {}", cap(&e, 200))),
    }
}

/// Why the runner's commit did not happen.
#[derive(Debug, Clone, PartialEq)]
pub enum CommitError {
    /// Another task held the mirror longer than `mirror_wait_secs`.
    MirrorBusy,
    Tampered(Tamper),
    Failed(String),
    TimedOut,
    TooLarge(u64),
}

impl From<GitError> for CommitError {
    fn from(e: GitError) -> CommitError {
        match e {
            GitError::Failed(s) => CommitError::Failed(s),
            GitError::TimedOut => CommitError::TimedOut,
        }
    }
}

impl From<String> for CommitError {
    fn from(e: String) -> CommitError {
        CommitError::Failed(e)
    }
}

/// What the runner's commit did.
#[derive(Debug, Clone, PartialEq)]
pub struct Committed {
    /// The new commit; None: nothing to commit.
    pub commit: Option<String>,
    /// Filters the worktree's attributes asked for, switched off (for the log).
    pub filters_off: Vec<String>,
}

/// Commit everything the agent changed in `tree`, as the runner (blocking): the tamper
/// checks ([`check_before_add`], [`check_after_add`]), every configured filter switched off
/// ([`filter_overrides`]), at most `max_bytes` of new and changed files, every git call
/// hardened and bound to `deadline` (its process group is killed then). `ident`: the
/// committer (else the repository's user).
pub fn commit_tree(
    tree: &Path,
    snap: &Snapshot,
    ident: Option<&(String, String)>,
    message: &str,
    max_bytes: u64,
    deadline: std::time::Instant,
) -> Result<Committed, CommitError> {
    check_before_add(tree, snap, deadline)?;
    // The configuration is the recorded one (checked above); every filter it (or the
    // user's global configuration) defines is switched off for every call from here on.
    let extra = filter_overrides(&filter_names(tree, deadline)?);
    let asked = attribute_filters(tree);
    // What would be committed, by size (untracked files listed one by one).
    let st = git_raw(
        tree,
        &extra,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ],
        deadline,
    )?;
    let mut bytes: u64 = 0;
    for e in st.split('\0').filter(|e| e.len() > 3) {
        if let Ok(m) = std::fs::symlink_metadata(tree.join(&e[3..])) {
            if m.file_type().is_file() {
                bytes = bytes.saturating_add(m.len());
            }
        }
    }
    if bytes > max_bytes {
        return Err(CommitError::TooLarge(bytes));
    }
    git_raw(tree, &extra, &["add", "-A"], deadline)?;
    check_after_add(tree, snap, &extra, deadline)?;
    // What was staged, measured again (a file can grow between the count
    // above and `add`, for example from a background process at a checkpoint).
    let staged = staged_bytes(tree, &extra, deadline)?;
    if staged > max_bytes {
        return Err(CommitError::TooLarge(staged));
    }
    // Exit 0: nothing staged; 1: something (a file named " " included).
    let mut q = git_command(tree);
    q.args(&extra).args([
        "diff",
        "--cached",
        "--quiet",
        "--no-ext-diff",
        "--no-textconv",
    ]);
    let out = run_git(q, None, deadline)?;
    match out.status.code() {
        Some(0) => {
            return Ok(Committed {
                commit: None,
                filters_off: asked,
            })
        }
        Some(1) => {}
        _ => {
            return Err(CommitError::Failed(cap(
                String::from_utf8_lossy(&out.stderr).trim(),
                300,
            )))
        }
    }
    let mut cmd = git_command(tree);
    cmd.args(&extra);
    if let Some((name, email)) = ident {
        cmd.arg("-c").arg(format!("user.name={name}"));
        cmd.arg("-c").arg(format!("user.email={email}"));
    }
    cmd.args(["commit", "--no-verify", "--quiet", "-F", "-"]);
    let out = run_git(cmd, Some(message.as_bytes()), deadline)?;
    if !out.status.success() {
        return Err(CommitError::Failed(cap(
            String::from_utf8_lossy(&out.stderr).trim(),
            300,
        )));
    }
    let head = git_raw(tree, &extra, &["rev-parse", "HEAD"], deadline)?;
    Ok(Committed {
        commit: Some(head.trim().to_string()),
        filters_off: asked,
    })
}

/// The bytes of the blobs the index holds that differ from `HEAD` (added or changed files).
pub fn staged_bytes(
    tree: &Path,
    extra: &[String],
    deadline: std::time::Instant,
) -> Result<u64, CommitError> {
    let raw = git_raw(
        tree,
        extra,
        &[
            "diff",
            "--cached",
            "--raw",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--diff-filter=d",
            "--no-ext-diff",
            "--no-textconv",
        ],
        deadline,
    )?;
    let mut ids = String::new();
    // `-z --raw` without renames: a status field (`:<modes> <ids> <letter>`), then its path, in
    // turn; a path is never read as a status (a file may be named `: a b c`).
    let mut fields = raw.split('\0').filter(|f| !f.is_empty());
    while let Some(status) = fields.next() {
        let _path = fields.next();
        let Some(meta) = status.strip_prefix(':') else {
            return Err(CommitError::Failed(
                "the staged list could not be read".into(),
            ));
        };
        let parts: Vec<&str> = meta.split(' ').collect();
        if let (Some(mode), Some(id)) = (parts.get(1), parts.get(3)) {
            // Files and links only (a gitlink is checked elsewhere).
            if !mode.starts_with("160") && id.bytes().any(|b| b != b'0') {
                ids.push_str(id);
                ids.push('\n');
            }
        }
    }
    if ids.is_empty() {
        return Ok(0);
    }
    let mut q = git_command(tree);
    q.args(extra)
        .args(["cat-file", "--batch-check=%(objectsize)"]);
    let out = run_git(q, Some(ids.as_bytes()), deadline)?;
    if !out.status.success() {
        return Err(CommitError::Failed(
            "the staged size could not be read".into(),
        ));
    }
    let mut n: u64 = 0;
    for l in String::from_utf8_lossy(&out.stdout).lines() {
        let v: u64 = l
            .trim()
            .parse()
            .map_err(|_| CommitError::Failed("the staged size could not be read".into()))?;
        n = n.saturating_add(v);
    }
    Ok(n)
}

/// The commit step of a `git` task: its object writes go into the mirror (a large
/// file streams into `objects/pack/tmp_pack_*`), so it runs under the mirror's lock, never
/// at the same time as a fetch's clearing and size watch; the commit's time limit counts from
/// when the lock is held (`commit` passes it in `f`). Stopped or busy too long: nothing runs.
pub fn commit_in_mirror(
    mirror: &Path,
    wait: Duration,
    stopped: impl Fn() -> bool,
    f: impl FnOnce() -> Result<Committed, CommitError>,
) -> Result<Committed, CommitError> {
    match super::remote::MirrorLock::with_stop(mirror, wait, stopped, f) {
        Ok(r) => r,
        Err(super::remote::LockWait::Stopped) => {
            Err(CommitError::Failed("the runner stopped".into()))
        }
        Err(super::remote::LockWait::TimedOut) => Err(CommitError::MirrorBusy),
    }
}

/// [`commit_tree`] off the runtime, with the run's identity, size cap and time limit.
#[allow(clippy::too_many_arguments)]
async fn commit(
    ctx: &JobCtx,
    tree: &Path,
    snap: &Snapshot,
    message: &str,
    stop: watch::Receiver<bool>,
    mirror: Option<PathBuf>,
    gate: Arc<tokio::sync::Mutex<()>>,
    isolated: bool,
) -> Result<Committed, CommitError> {
    let hold = ctx.setup.commit_hold;
    let tree = tree.to_path_buf();
    let snap = snap.clone();
    let message = message.to_string();
    // A write-only job's commit always carries the neutral identity.
    let ident = if isolated {
        Some((BUNDLE_IDENT.0.to_string(), BUNDLE_IDENT.1.to_string()))
    } else {
        ctx.setup.commit_identity.clone()
    };
    let max = ctx.setup.commit_max_bytes;
    let timeout = ctx.setup.commit_timeout;
    let wait = ctx.setup.net.lock_wait;
    let held = gate.lock_owned().await;
    tokio::task::spawn_blocking(move || {
        // Held for the whole step (also when the run stopped waiting for
        // it), so no push of this run starts while a commit is being made.
        let _gate = held;
        // A write-only job's commit reads no user git configuration.
        let _isolated = isolated.then(IsolatedGit::on);
        let deadline = std::time::Instant::now() + timeout;
        // Tests only: a slow git that does not look at the stop (it ends when stopped). For a
        // mirror it runs with the lock held, so the commit itself still happens after a stop
        // (a commit step already past the lock).
        let slow = || {
            if let Some(h) = hold {
                let end = std::time::Instant::now() + h;
                while std::time::Instant::now() < end && !*stop.borrow() {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        };
        if mirror.is_none() {
            slow();
        }
        match &mirror {
            Some(m) => commit_in_mirror(
                m,
                wait,
                || *stop.borrow(),
                || {
                    slow();
                    let deadline = std::time::Instant::now() + timeout;
                    commit_tree(&tree, &snap, ident.as_ref(), &message, max, deadline)
                },
            ),
            None => commit_tree(&tree, &snap, ident.as_ref(), &message, max, deadline),
        }
    })
    .await
    .map_err(|_| CommitError::Failed("git did not finish".to_string()))?
}

/// The tokens and cost so far and the permission record, in one report (only the record
/// when no worker started).
async fn report_usage(
    ctx: &JobCtx,
    c: &Claimed,
    meter: &AttemptMeter,
    grant: &Grant,
) -> Result<(), Stop> {
    if !meter.started() {
        return ctx.flush_permissions(c, grant).await;
    }
    let total = meter.total();
    let sum = total.sum();
    // The model with the most tokens (the board keeps one); else the product's setting.
    let model = total
        .models()
        .into_iter()
        .find(|m| m != usage::UNKNOWN && m != usage::OTHER)
        .or_else(|| ctx.product.model());
    // Computed from the runner's table, never the product's; null when a model has no price
    // (the board then keeps what it had: the cost never goes down).
    let cost = meter.prices.cost(&total).map(|c| c.min(usage::MAX_COST));
    let mut body = json!({
        "model": model,
        "usageSource": "cli_json",
        "tokens": {
            "input": sum.input,
            "output": sum.output,
            "cacheRead": sum.cache_read,
            "cacheWrite": sum.cache_write,
        },
        "costUsdEstimate": cost,
    });
    let unsent = grant.unsent();
    if let Some(u) = &unsent {
        body["permissions"] = u.json();
    }
    if ctx.report(c, body.clone()).await? {
        if let Some(u) = &unsent {
            grant.mark_sent(u);
        }
    } else if unsent.is_some() {
        // The board refused the report: the permission record never keeps the token numbers
        // out. Again without it (the refusals stay counted on this computer and in the log).
        if let Some(o) = body.as_object_mut() {
            o.remove("permissions");
        }
        ctx.log.warn(format!(
            "{}#{}: the attempt report with the permission record was refused; reporting the usage without it",
            c.team, c.seq
        ));
        ctx.report(c, body).await?;
    }
    let (refused, allowed) = grant.counts();
    if refused > 0 {
        ctx.log.info(format!(
            "{}#{}: {refused} call(s) refused automatically, {allowed} let through by the hook; recorded on the attempt",
            c.team, c.seq
        ));
    }
    Ok(())
}

// ── Checkpoints and continuation ─────────────────────────────────────────────

/// The checkpoints of one attempt.
#[derive(Debug, Default)]
pub struct Checkpoints {
    /// Checkpoints committed (pushed or not).
    pub count: u32,
    last: Option<tokio::time::Instant>,
    /// The runner's last checkpoint commit on the branch.
    pub head: Option<String>,
    /// The last commit pushed to the branch.
    pub pushed: Option<String>,
    /// The scan held `head` back: it is never pushed (not even automatically).
    pub withheld: bool,
    /// What the worktree started from (the base or the continued checkpoint): the scan's base.
    pub start: Option<String>,
    /// The last checkpoint commit that passed the push scan (pushed or not);
    /// a held-back commit is replaced by a commit on top of this one (or of `start`).
    pub clean: Option<String>,
    /// The push target recorded at the claim: every push of the run is asked against it
    /// ([`super::remote::push_allowed`]).
    target: Option<super::remote::PushTarget>,
    /// Held by every commit step of the run for its whole length.
    /// Taken ([`tokio::sync::Mutex::lock_owned`]) before a step's blocking
    /// task is spawned and moved into it, so a step the run stopped waiting for either never
    /// started or holds it (none is queued without it).
    pub gate: Arc<tokio::sync::Mutex<()>>,
}

/// Whether a checkpoint may run now: Err(the answer) when this attempt has had `max` or the
/// last was less than `every` ago.
pub fn checkpoint_gate(
    count: u32,
    last: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
    every: Duration,
    max: u32,
) -> Result<(), String> {
    if count >= max {
        return Err(format!(
            "no checkpoint: this attempt has had its {max} checkpoint(s); keep working and submit when done (your changes stay in the worktree)"
        ));
    }
    if let Some(l) = last {
        let next = l + every;
        if now < next {
            return Err(format!(
                "too soon: at most one checkpoint every {} minute(s); the next is possible in {} s. Nothing was saved now; your changes stay in the worktree, keep working",
                every.as_secs() / 60,
                next.saturating_duration_since(now).as_secs().max(1)
            ));
        }
    }
    Ok(())
}

/// Checkpoint notes (board text) for the next worker's brief: at most this many, the newest.
pub const NOTES_MAX: usize = 5;
/// Characters of one note in the brief.
pub const NOTE_CHARS: usize = 400;

/// One checkpoint note as data: format and control characters removed (lines joined), capped.
pub fn note_as_data(note: &str) -> String {
    let one: String = brief::strip_format(note)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let one = one.split_whitespace().collect::<Vec<_>>().join(" ");
    cap(&one, NOTE_CHARS - 1)
}

/// The full commit id of a checkpoint location from the board, or None (40 or 64 hex digits).
fn hex_commit(s: &str) -> Option<String> {
    ((s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| s.to_ascii_lowercase())
}

/// A task's `lastCheckpoint` (board data), checked by the client right before use: the remote
/// byte for byte where this entry pushes to and the task's repository byte for byte its `url`
/// (one address for a `git` task), the branch a well-formed `agent/…` ref, the commit full
/// hex. Ok((attempt, branch, commit)).
pub fn checked_checkpoint(
    lc: &Value,
    entry: &super::remote::RemoteEntry,
    repository: &str,
) -> Result<(i64, String, String), String> {
    let remote = lc["remote"].as_str().unwrap_or("");
    if remote != entry.push_address() || repository != entry.url {
        return Err(if entry.is_fork() {
            "its remote is not the push_url of this task's repository here".into()
        } else {
            "its remote is not this task's allowlisted repository".into()
        });
    }
    let branch = lc["branch"].as_str().unwrap_or("");
    if !branch.starts_with("agent/") || super::remote::check_ref_name(branch).is_err() {
        return Err("its branch is not a well-formed agent/ branch".into());
    }
    let commit = hex_commit(lc["commit"].as_str().unwrap_or(""))
        .ok_or("its commit is not a full commit id")?;
    Ok((
        lc["attempt"].as_i64().unwrap_or(0),
        branch.to_string(),
        commit,
    ))
}

/// Start a `git` or `fork` task from its last checkpoint instead of `base`: the checked
/// location's branch is fetched from where the entry pushes to (the same hardened fetch, into the task's own ref), its tip
/// must be the reported commit, contain `base`, and pass the base-tree checks. Ok((attempt,
/// commit)); Err(why it is ignored: the run starts from `base`, the task ref points there again).
#[allow(clippy::too_many_arguments)]
async fn continue_from(
    ctx: &JobCtx,
    c: &Claimed,
    mirror: &Path,
    g: &super::matching::GitTake,
    task_dir: &str,
    base: &str,
    lc: &Value,
    repository: &str,
    stop: &mut watch::Receiver<bool>,
) -> Result<(i64, String), String> {
    let (attempt, branch, commit) = checked_checkpoint(lc, &g.entry, repository)?;
    let res = continue_checked(ctx, mirror, g, task_dir, base, &branch, &commit, stop).await;
    if res.is_err() {
        // The task's ref back at the base (it is the push scan's start).
        if let Ok(r) = super::remote::task_ref(task_dir) {
            let (m, b) = (mirror.to_path_buf(), base.to_string());
            let _ =
                tokio::task::spawn_blocking(move || git(&m, &["update-ref", "--no-deref", &r, &b]))
                    .await;
        }
    }
    let _ = c;
    res.map(|()| (attempt, commit))
}

#[allow(clippy::too_many_arguments)]
async fn continue_checked(
    ctx: &JobCtx,
    mirror: &Path,
    g: &super::matching::GitTake,
    task_dir: &str,
    base: &str,
    branch: &str,
    commit: &str,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    use super::remote::FetchError;
    let (m, entry, limits, task, src) = (
        mirror.to_path_buf(),
        g.entry.clone(),
        ctx.setup.net.clone(),
        task_dir.to_string(),
        branch.to_string(),
    );
    let (st, wait) = (stop.clone(), limits.lock_wait);
    let fetched = tokio::select! {
        r = tokio::task::spawn_blocking(move || {
            super::remote::MirrorLock::with_stop(&m, wait, || *st.borrow(), || {
                super::remote::fetch_checkpoint(&m, &entry, &src, &task, &limits)
            })
        }) => match r {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => return Err("the mirror was busy or the run stopped".into()),
            Err(_) => return Err("the fetch did not finish".into()),
        },
        _ = super::wait_true(stop) => return Err("the run stopped".into()),
    };
    note_net(
        ctx,
        &g.entry.url,
        false,
        // The row is named by `url`; a fork's checkpoint is fetched from its `push_url`.
        match (&fetched, g.entry.is_fork()) {
            (Ok(_), _) => "ok",
            (Err(_), false) => "failed",
            (Err(_), true) => "failed at pushUrl",
        },
    );
    let tip = match fetched {
        Ok(t) => t.to_ascii_lowercase(),
        Err(FetchError::RefMissing) => return Err("its branch is gone from the remote".into()),
        Err(e) => return Err(format!("its branch could not be fetched ({e:?})")),
    };
    if tip != commit {
        return Err("its branch has moved since (the tip is not the reported commit)".into());
    }
    let (m, b, h, max) = (
        mirror.to_path_buf(),
        base.to_string(),
        commit.to_string(),
        ctx.setup.net.checkout_max_bytes,
    );
    tokio::task::spawn_blocking(move || {
        // It must share history with the task's base branch as fetched now (the
        // board does not record which base commit the attempt started from, and the base
        // may have moved on since, so "contains today's base" would drop valid work). An
        // unrelated history (no common commit) is not this task's work.
        let mut q = git_command(&m);
        q.args(["merge-base", "--end-of-options", &b, &h]);
        let out = run_git(q, None, std::time::Instant::now() + GIT_TIMEOUT)
            .map_err(|e| format!("the ancestry check failed: {}", String::from(e)))?;
        let common = String::from_utf8_lossy(&out.stdout).trim().to_string();
        match out.status.code() {
            Some(0) if hex_commit(&common).is_some() => {}
            Some(1) => return Err("its history shares nothing with the task's base".into()),
            _ => return Err("the ancestry check failed".into()),
        }
        super::remote::check_tree(&m, &h, max)
            .map_err(|t| format!("its tree is refused ({t:?})"))?;
        let used = repository_filters(&m, &h)?;
        if !used.is_empty() {
            return Err("its attributes use configured git filters".into());
        }
        Ok(())
    })
    .await
    .unwrap_or_else(|_| Err("the checks did not finish".into()))
}

/// The newest checkpoint notes on the task's thread (posts `checkpoint: …` naming it), as
/// board data for the brief.
///
/// Only posts made by the runner of attempt `attempt` (the attempt view's
/// `runner.uid` equal to the post's `origin.runner.uid`); none when that is not known.
async fn checkpoint_notes(ctx: &JobCtx, c: &Claimed, attempt: i64) -> Vec<String> {
    let at = match ctx
        .api
        .get_authed(
            &format!("/v1/teams/{}/tasks/{}/attempts", c.team, c.seq),
            &ctx.token,
        )
        .await
    {
        Ok(r) if r.status.is_success() => r.body,
        _ => return Vec::new(),
    };
    let Some(runner) = at["attempts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["n"].as_i64() == Some(attempt))
        .and_then(|a| a["runner"]["uid"].as_str())
        .filter(|u| !u.is_empty())
        .map(String::from)
    else {
        return Vec::new();
    };
    let path = format!(
        "/v1/teams/{}/posts?limit={}",
        c.team,
        super::worker_api::THREAD_SCAN
    );
    let Ok(r) = ctx.api.get_authed(&path, &ctx.token).await else {
        return Vec::new();
    };
    if !r.status.is_success() {
        return Vec::new();
    }
    let mut v: Vec<(i64, String)> = r.body["posts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["task"].as_i64() == Some(c.seq))
        .filter(|p| p["origin"]["runner"]["uid"].as_str() == Some(runner.as_str()))
        .filter_map(|p| {
            let t = p["text"].as_str()?.strip_prefix("checkpoint: ")?;
            Some((p["seq"].as_i64().unwrap_or(0), t.to_string()))
        })
        .collect();
    v.sort_by_key(|(n, _)| *n);
    let skip = v.len().saturating_sub(NOTES_MAX);
    v.into_iter().skip(skip).map(|(_, t)| t).collect()
}

/// What the checkpoint status shows.
fn publish_checkpoints(ctx: &JobCtx, cps: &Checkpoints, pushed: bool) {
    let st = super::CheckpointStatus {
        count: cps.count,
        last_at: utc_now(),
        last_pushed: pushed,
    };
    ctx.set_worker(|w| {
        if let Some(w) = w {
            w.checkpoints = Some(st);
        }
    });
}

/// What a parked run waits for, as the log and notes name it.
fn waited_for(id: i64, approval: bool) -> String {
    if approval {
        format!("the decision on approval request {id}")
    } else {
        format!("the answer to question {id}")
    }
}

/// What a parked run waits for, as the release notes name it: "its question N" or "its
/// approval request N".
fn parked_what(p: &Parked) -> String {
    if p.check {
        format!("its check {}", p.id)
    } else if p.approval.is_some() {
        format!("its approval request {}", p.id)
    } else {
        format!("its question {}", p.id)
    }
}

/// What a parked run waits for, after [`parked_what`]: "its check N waited for a result",
/// "its approval request N waited for a decision", "its question N waited for an answer".
fn parked_awaits(check: bool, approval: bool) -> &'static str {
    if check {
        "a result"
    } else if approval {
        "a decision"
    } else {
        "an answer"
    }
}

/// The fenced unblock before an answer or a decision is told to the worker.
/// Ok(true): unblocked (or already unblocked and still this attempt's); Ok(false): try again
/// at the next read; Err: the run ends (lease lost, or the task is no longer ours).
async fn unblock_for_delivery(
    ctx: &JobCtx,
    c: &Claimed,
    hold: &Hold,
    self_stop: Duration,
    what: &str,
) -> Result<bool, Stop> {
    may_write(hold, self_stop)?;
    let r = ctx
        .post(&ctx.path(c, "unblock"), &json!({ "leaseEpoch": c.epoch }))
        .await;
    match r {
        Ok(r) if r.status.is_success() => Ok(true),
        Ok(r) if lease_lost(&r) => Err(Stop::LeaseLost),
        Ok(r) => {
            // An earlier unblock may have gone through with its reply lost, or someone else
            // unblocked the task: still ours and claimed, it is delivered.
            match super::answers::check_unblocked(&ctx.api, &ctx.token, &c.team, c.seq, c.epoch)
                .await
            {
                Ok(true) => {
                    ctx.log.info(format!(
                        "{}#{}: the task is already unblocked ({}); {what} is delivered",
                        c.team,
                        c.seq,
                        explain(&r)
                    ));
                    Ok(true)
                }
                Ok(false) => Err(Stop::Release(
                    Reason::RunnerFailed,
                    format!("unblock before {what} was refused: {}", explain(&r)),
                )),
                Err(e) => {
                    ctx.log.warn(format!(
                        "{}#{}: unblock refused and the task not readable: {}",
                        c.team,
                        c.seq,
                        cap(&e, 300)
                    ));
                    Ok(false)
                }
            }
        }
        Err(e) => {
            // Not reached: read again soon (the self-stop covers a longer gap).
            ctx.log
                .warn(format!("{}#{}: unblock: {}", c.team, c.seq, cap(&e, 300)));
            Ok(false)
        }
    }
}

/// Withdraw the open approval request of this attempt, if any (the one the run
/// waits on, or one the board made while its reply was lost: open, this lease epoch). Before
/// the submit, and on every stop path where the run may still write.
async fn withdraw_approval(
    ctx: &JobCtx,
    c: &Claimed,
    grant: &Grant,
    hold: &Hold,
    self_stop: Duration,
) -> Result<(), Stop> {
    let open = match grant.open_approval() {
        Some(a) => Some(a.id),
        None => super::approvals::list(&ctx.api, &ctx.token, &c.team, c.seq)
            .await
            .ok()
            .and_then(|l| {
                super::approvals::open_of_epoch(&l, c.epoch, None).and_then(|v| v["id"].as_i64())
            }),
    };
    let Some(id) = open else { return Ok(()) };
    may_write(hold, self_stop)?;
    let r = ctx
        .post(
            &ctx.path(c, &format!("approvals/{id}/withdraw")),
            &json!({ "leaseEpoch": c.epoch }),
        )
        .await;
    grant.set_open_approval(None);
    match r {
        Ok(r) if r.status.is_success() => ctx.log.info(format!(
            "{}#{}: approval request {id} withdrawn (the worker no longer waits for it)",
            c.team, c.seq
        )),
        Ok(r) if lease_lost(&r) => return Err(Stop::LeaseLost),
        Ok(r) => ctx.log.warn(format!(
            "{}#{}: approval request {id} could not be withdrawn: {}",
            c.team,
            c.seq,
            explain(&r)
        )),
        Err(e) => ctx.log.warn(format!(
            "{}#{}: approval request {id} could not be withdrawn: {}",
            c.team,
            c.seq,
            cap(&e, 300)
        )),
    }
    Ok(())
}

/// What a write-only job knows about its checks.
#[derive(Default)]
struct ChecksRun {
    /// The last checkpoint commit made for a check (scanned clean); the final commit goes on
    /// top of it.
    tip: Option<String>,
    /// The commit and the artifact id of the last uploaded checkpoint.
    uploaded: Option<(String, String)>,
    /// The commit the last accepted check request named.
    checked: Option<String>,
    /// The last check asked: its id and, once known, one line on how it ended.
    last: Option<(i64, Option<String>)>,
    /// A check this runner stopped waiting for (its own wait ran out) that may still be open
    /// on the board: the next request reads it first and is refused while it is open.
    abandoned: Option<i64>,
}

/// The fixed answers of `run_checks`.
pub const CHECK_SECRET: &str = "refused: your files contain something that looks like a secret (a key, token or password), so nothing was uploaded. Remove it from your changes, then call run_checks again.";
pub const CHECK_NOTHING_YET: &str = "refused: nothing changed from the files you started with, so there is nothing to check yet. Change files first.";
pub const CHECK_NOT_COMMITTED: &str = "refused: the runner could not take a checkpoint of your files now (see the runner's log). Go on without checks, or try once more later.";
pub const CHECK_NOT_UPLOADED: &str = "refused: the checkpoint of your files could not be packed or uploaded. Go on without checks, or try once more later.";
pub const CHECK_UNREACHABLE: &str =
    "refused: the board could not be reached. Try again later, or finish without checks.";
pub const CHECK_NO_TIME: &str = "refused: not enough time is left on this task for a check. Finish now: call `submit` with a summary (say what should still be checked) and end your turn.";

/// The fixed answer while a check this runner stopped waiting for is still
/// open on the board (nothing was committed or uploaded).
pub fn check_earlier_open(id: i64) -> String {
    format!(
        "refused: your earlier check {id} is still open on the requester's side and its result did not arrive in time, so nothing was sent. Go on without checks, or try once more later."
    )
}

/// A refusal of the check request as the worker's fixed answer (the code is
/// echoed only when it is one of the known ones).
pub fn check_refusal(code: &str) -> String {
    match code {
        "check_open" => "refused (check_open): a check of this attempt is already open on the board. End your turn and wait for its result, or go on without it.".into(),
        "check_limit" => "refused (check_limit): this attempt may request no more checks. Finish without them and say in your submit summary what should be checked.".into(),
        "check_pair_open" | "check_pair_daily" | "check_queue_full" => format!("refused ({code}): the requester's side is busy or its daily limit of checks is reached. Try again later, or finish without checks and say in your submit summary what should be checked."),
        "not_bundle" | "own_attempt" => format!("refused ({code}): checks are not available for this task."),
        "not_checkpoint" => "refused (not_checkpoint): the board did not take this checkpoint. Try again later.".into(),
        _ => "refused: the board did not take the check request. Try again later, or finish without checks.".into(),
    }
}

/// The worker's next message when this runner stopped waiting for a check:
/// after its own wait (`waited`, the per-check bound), or at the attempt's check deadline
/// (`deadline`: the task's time is nearly used up, so the worker must submit now).
fn check_timed_out_message(id: i64, waited: Duration, deadline: bool) -> String {
    if deadline {
        format!(
            "No result of your check {id} arrived, and the time of this task is nearly used up; the runner stopped waiting for it. Finish now: call `submit` with a summary (say what should still be checked) and end your turn.\n"
        )
    } else {
        format!(
            "No result of your check {id} arrived within {} minutes; the runner stopped waiting for it. Continue without it: fix what you can, then call `submit` with a summary (say what should still be checked) and end your turn.\n",
            waited.as_secs().div_ceil(60)
        )
    }
}

/// One `run_checks` call of a write-only job. The runner commits what is on
/// disk (the hardened commit step of the final commit: tamper checks, neutral identity), scans
/// the new commit for secrets (a hit drops the commit, keeps the files and uploads nothing),
/// packs `base..tip` like a result bundle, uploads it as a `checkpoint` artifact fenced by the
/// lease epoch, and posts the check request naming it. Ok(the worker's answer: refusals are
/// answers, never the end of the job); Err: the task ends (tampered, stopped, lease lost).
async fn request_check(
    ctx: &JobCtx,
    c: &Claimed,
    b: &BundleEnd<'_>,
    cps: &Checkpoints,
    st: &mut ChecksRun,
    claimed_at: tokio::time::Instant,
    stop: &mut watch::Receiver<bool>,
) -> Result<super::worker_api::Answer, Stop> {
    use super::worker_api::{err, ok};
    let self_stop = ctx.setup.self_stop;
    if let Some(k) = b.grant.open_check() {
        return Ok(err(format!(
            "refused: your check {k} is still open. End your turn now: its result arrives as your next message."
        )));
    }
    // Before anything is committed or uploaded: a check must leave room to submit.
    let time_left = |now| {
        check_time_left(
            claimed_at,
            now,
            ctx.setup.foreign_hold,
            ctx.setup.check_submit_margin,
        )
    };
    if time_left(tokio::time::Instant::now()) < ctx.setup.check_min_left {
        ctx.log.info(format!(
            "{}#{}: run_checks refused: too little time is left on this task for a check",
            c.team, c.seq
        ));
        return Ok(err(CHECK_NO_TIME));
    }
    // An earlier check this runner stopped waiting for: while the board still has it open the
    // request would be refused `check_open`, so nothing is committed or uploaded for it. Ended
    // (its old result is not delivered) or unreadable (the board refuses if need be): go on.
    if let Some(k) = st.abandoned {
        let read = tokio::select! {
            r = read_check(ctx, c, k) => r,
            _ = super::wait_true(stop) => {
                ctx.set_state("stopping");
                return Err(Stop::Release(
                    Reason::RunnerStopping,
                    "the runner stopped during a check request".into(),
                ));
            }
        };
        match read {
            Ok(None) => {
                ctx.log.info(format!(
                    "{}#{}: run_checks refused: check {k} is still open on the board",
                    c.team, c.seq
                ));
                return Ok(err(check_earlier_open(k)));
            }
            Ok(Some(_)) => st.abandoned = None,
            Err(e) => ctx.log.warn(format!(
                "{}#{}: check {k} could not be read: {}",
                c.team,
                c.seq,
                cap(&e, 300)
            )),
        }
    }
    may_write(b.hold, self_stop)?;
    ctx.set_state("checkpoint");
    let message = commit_message(&c.team, c.seq, "Checkpoint for run_checks");
    let commit_stop = stop.clone();
    let committed = match tokio::select! {
        r = commit(ctx, b.tree, b.snap, &message, commit_stop, None, cps.gate.clone(), true) => r,
        _ = super::wait_true(stop) => {
            ctx.set_state("stopping");
            return Err(Stop::Release(
                Reason::RunnerStopping,
                "the runner stopped during a check's commit step".into(),
            ));
        }
    } {
        Ok(done) => done.commit,
        Err(CommitError::Tampered(t)) => return Err(tampered(ctx, c, b.grant, b.dir, b.tree, t)),
        Err(e) => {
            let why = match e {
                CommitError::Failed(e) => cap(&e, 200),
                CommitError::MirrorBusy => "mirror busy".into(),
                CommitError::TimedOut => "the commit step timed out".into(),
                CommitError::TooLarge(n) => format!("{n} bytes of changed files"),
                CommitError::Tampered(_) => String::new(),
            };
            ctx.log.warn(format!(
                "{}#{}: no checkpoint for a check: {why}",
                c.team, c.seq
            ));
            ctx.set_state("working");
            return Ok(err(CHECK_NOT_COMMITTED));
        }
    };
    let repo = b.dir.join(BUNDLE_REPO);
    let tip = match committed {
        Some(t) => {
            let from = st.tip.clone().unwrap_or_else(|| b.base.to_string());
            let hit = {
                let (r, f, to) = (repo.clone(), from.clone(), t.clone());
                let deadline = std::time::Instant::now() + ctx.setup.commit_timeout;
                let held = cps.gate.clone().lock_owned().await;
                tokio::task::spawn_blocking(move || {
                    // Every blocking step of a check request holds the gate
                    // (taken before it is spawned), so a run that stopped waiting for it
                    // removes its folder only after it ended (`remove_scratch_when_idle`).
                    let _gate = held;
                    let _iso = IsolatedGit::on();
                    super::remote::scan_range(&r, &f, &to, deadline)
                })
                .await
                .unwrap_or_else(|_| Err("the scan did not finish".into()))
            };
            if !matches!(hit, Ok(None)) {
                // The commit is dropped and the files stay: the result's scan covers every
                // commit, so a held-back one must not stay in the history.
                let what = match &hit {
                    Ok(Some((file, pattern))) => format!("{} ({pattern})", cap(file, 200)),
                    Err(e) => format!("the scan failed: {}", cap(e, 200)),
                    Ok(None) => String::new(),
                };
                let (tr, f) = (b.tree.to_path_buf(), from.clone());
                let held = cps.gate.clone().lock_owned().await;
                let undone = tokio::task::spawn_blocking(move || {
                    let _gate = held;
                    let _iso = IsolatedGit::on();
                    git(&tr, &["reset", "--soft", &f])
                })
                .await
                .unwrap_or_else(|_| Err("git did not finish".into()));
                if let Err(e) = undone {
                    return Err(Stop::Release(
                        Reason::PushWithheld,
                        format!(
                            "a held-back check commit could not be undone: {}",
                            cap(&e, 200)
                        ),
                    ));
                }
                ctx.log.warn(format!(
                    "{}#{}: no check: {what}; nothing was uploaded",
                    c.team, c.seq
                ));
                ctx.set_state("working");
                return Ok(err(CHECK_SECRET));
            }
            st.tip = Some(t.clone());
            t
        }
        None => match (&st.tip, &st.checked) {
            (Some(t), Some(k)) if t == k => {
                ctx.set_state("working");
                let last = match &st.last {
                    Some((id, Some(line))) => format!(" (check {id}: {line})"),
                    Some((id, None)) => format!(" (check {id}; its result was not delivered)"),
                    None => String::new(),
                };
                return Ok(err(format!(
                    "refused: nothing changed since the last check{last}, so nothing new was sent. Change files first, or use the result you already have."
                )));
            }
            (Some(t), _) => t.clone(),
            (None, _) => {
                ctx.set_state("working");
                return Ok(err(CHECK_NOTHING_YET));
            }
        },
    };
    let artifact = match &st.uploaded {
        Some((t, a)) if *t == tip => a.clone(),
        _ => {
            let hex = b.branch.rsplit('-').next().unwrap_or("").to_string();
            let out = b.dir.join(BUNDLE_DIR).join("checkpoint.bundle");
            let _ = std::fs::remove_file(&out);
            let made = {
                let (r, base, t, team, o) = (
                    repo.clone(),
                    b.base.to_string(),
                    tip.clone(),
                    c.team.clone(),
                    out.clone(),
                );
                let seq = c.seq;
                let held = cps.gate.clone().lock_owned().await;
                tokio::task::spawn_blocking(move || {
                    let _gate = held;
                    let _iso = IsolatedGit::on();
                    super::bundle::make_result(&r, &base, &t, &team, seq, &hex, &o)
                })
                .await
                .unwrap_or_else(|_| Err(super::bundle::BundleRefusal::Io("did not finish".into())))
            };
            let file = match made {
                Ok(f) => f,
                Err(r) => {
                    ctx.log.warn(format!(
                        "{}#{}: the checkpoint bundle for a check: {}",
                        c.team,
                        c.seq,
                        r.reason()
                    ));
                    ctx.set_state("working");
                    return Ok(err(CHECK_NOT_UPLOADED));
                }
            };
            // Nothing leaves the computer for a lease that is gone (or unconfirmed).
            may_write(b.hold, self_stop)?;
            // The commit step and the scan took time: past the check deadline nothing is
            // uploaded (the upload would eat the time kept free for the submit).
            if time_left(tokio::time::Instant::now()).is_zero() {
                let _ = std::fs::remove_file(&file);
                ctx.set_state("working");
                return Ok(err(CHECK_NO_TIME));
            }
            ctx.set_state("uploading");
            let up = upload_artifact(ctx, c, &file, "checkpoint").await?;
            let _ = std::fs::remove_file(&file);
            match up {
                Ok(id) => {
                    st.uploaded = Some((tip.clone(), id.clone()));
                    id
                }
                Err((_, d)) => {
                    ctx.log.warn(format!(
                        "{}#{}: the checkpoint for a check was not stored: {}",
                        c.team,
                        c.seq,
                        cap(&d, 300)
                    ));
                    ctx.set_state("working");
                    return Ok(err(CHECK_NOT_UPLOADED));
                }
            }
        }
    };
    may_write(b.hold, self_stop)?;
    // No check is opened once the deadline has passed (after a slow upload).
    if time_left(tokio::time::Instant::now()).is_zero() {
        ctx.set_state("working");
        return Ok(err(CHECK_NO_TIME));
    }
    let r = ctx
        .post(
            &ctx.path(c, "checks"),
            &json!({ "leaseEpoch": c.epoch, "checkpoint": artifact }),
        )
        .await;
    ctx.set_state("working");
    let r = match r {
        Ok(r) => r,
        Err(e) => {
            ctx.log.warn(format!(
                "{}#{}: the check request got no answer: {}",
                c.team,
                c.seq,
                cap(&e, 200)
            ));
            return Ok(err(CHECK_UNREACHABLE));
        }
    };
    if lease_lost(&r) {
        return Err(Stop::LeaseLost);
    }
    if !r.status.is_success() {
        ctx.log.info(format!(
            "{}#{}: the check request was refused: {}",
            c.team,
            c.seq,
            explain(&r)
        ));
        return Ok(err(check_refusal(r.error())));
    }
    let Some(id) = r.body["check"]["id"].as_i64() else {
        return Ok(err(
            "the board did not say which check it made; go on without it",
        ));
    };
    b.grant.set_check(Some(id));
    st.checked = Some(tip.clone());
    st.last = Some((id, None));
    ctx.log.info(format!(
        "{}#{}: check {id} requested on checkpoint artifact {artifact} (commit {})",
        c.team,
        c.seq,
        &tip[..tip.len().min(12)]
    ));
    Ok(ok(format!(
        "Check {id} is requested: the requester's side runs the task's checks on the current state of your files. End your turn now: the result arrives as your next message (this can take many minutes; the runner waits at most {} minutes).",
        ctx.setup
            .check_wait
            .min(time_left(tokio::time::Instant::now()))
            .as_secs()
            .div_ceil(60)
    )))
}

/// The board's view of check `id`: Ok(Some(view)) once it ended, Ok(None)
/// while it is `requested` or `running`.
async fn read_check(ctx: &JobCtx, c: &Claimed, id: i64) -> Result<Option<Value>, String> {
    let r = ctx
        .api
        .get_authed(&ctx.path(c, &format!("checks/{id}")), &ctx.token)
        .await?;
    if !r.status.is_success() {
        return Err(explain(&r));
    }
    let v = r.body["check"].clone();
    match v["state"].as_str() {
        Some("requested") | Some("running") => Ok(None),
        Some(_) => Ok(Some(v)),
        None => Err("the check view has no state".into()),
    }
}

/// A run parked on its worker's question.
struct Parked {
    id: i64,
    /// Parked on this check (`run_checks`), not a question.
    check: bool,
    /// Parked on this approval request (not a question).
    approval: Option<super::approvals::Pending>,
    since: tokio::time::Instant,
    /// When the board is read next (at once when parking: the answer may already be there).
    next_read: tokio::time::Instant,
    /// When the runner stops waiting on its own (the answer wait plus a grace).
    give_up: tokio::time::Instant,
    wake: Arc<tokio::sync::Notify>,
    /// When a read saw it closed without an answer; told to the worker after two lease
    /// confirmations later than that.
    closed: Option<tokio::time::Instant>,
    renewed_since_closed: u32,
    /// `give_up` is the attempt's total wait running out, not this question's.
    by_total: bool,
    _guard: WakeGuard,
}

/// Unregisters the parked run's wake-up however the wait ends.
struct WakeGuard(super::answers::Wakes, String, i64);

impl Drop for WakeGuard {
    fn drop(&mut self) {
        self.0.remove(&self.1, self.2);
    }
}

/// The run's per-task things a checkpoint needs.
struct CpPlace<'a> {
    take: &'a Take,
    g: &'a super::matching::GitTake,
    branch: &'a str,
    tree: &'a Path,
    dir: &'a Path,
    snap: &'a Snapshot,
    grant: &'a Grant,
    hold: &'a Hold,
}

/// One `checkpoint` call of a `git` task that pushes: the hardened commit step
/// (tamper checks, filters off, size and time limits, under the mirror's lock) on what is on
/// disk now, the push scan, the push (a fast-forward of this run's own branch), then the
/// location and the note on the attempt. Ok(the agent's answer); Err: the task ends (tampered,
/// stopped, lease lost).
async fn take_checkpoint(
    ctx: &JobCtx,
    c: &Claimed,
    p: &CpPlace<'_>,
    cps: &mut Checkpoints,
    note: &str,
    stop: &mut watch::Receiver<bool>,
) -> Result<super::worker_api::Answer, Stop> {
    use super::worker_api::{err, ok};
    let net = &ctx.setup.net;
    if let Err(e) = checkpoint_gate(
        cps.count,
        cps.last,
        tokio::time::Instant::now(),
        net.checkpoint_every,
        net.checkpoint_max,
    ) {
        ctx.log.info(format!(
            "{}#{}: checkpoint refused: {}",
            c.team,
            c.seq,
            cap(&e, 80)
        ));
        return Ok(err(e));
    }
    // Nothing for a task this runner may no longer write for.
    may_write(p.hold, ctx.setup.self_stop)?;
    ctx.set_state("checkpoint");
    let note = note_as_data(note);
    let message = commit_message(
        &c.team,
        c.seq,
        &if note.is_empty() {
            "checkpoint".to_string()
        } else {
            format!("checkpoint: {note}")
        },
    );
    let committed = tokio::select! {
        r = commit(ctx, p.tree, p.snap, &message, stop.clone(), Some(p.take.path.clone()), cps.gate.clone(), false) => r,
        _ = super::wait_true(stop) => {
            return Err(Stop::Release(Reason::RunnerStopping, "the runner stopped during a checkpoint".into()));
        }
    };
    ctx.set_state("working");
    let h = match committed {
        Ok(d) => match d.commit {
            Some(h) => {
                cps.count += 1;
                cps.last = Some(tokio::time::Instant::now());
                cps.head = Some(h.clone());
                cps.withheld = false;
                // For a hand-back if this runner dies before the next step.
                let _ = super::local::write_json(
                    &p.dir.join(super::local::LEASE_FILE),
                    &super::local::LeaseState {
                        team: c.team.clone(),
                        seq: c.seq,
                        epoch: c.epoch,
                        commit: Some(h.clone()),
                        owner: ctx.owner.clone(),
                    },
                );
                h
            }
            None => match &cps.head {
                Some(h) if cps.pushed.as_ref() != Some(h) && !cps.withheld => h.clone(),
                _ => return Ok(ok("nothing new to save: no changes since the start or the last checkpoint; keep working")),
            },
        },
        Err(CommitError::Tampered(t)) => return Err(tampered(ctx, c, p.grant, p.dir, p.tree, t)),
        Err(e) => {
            let why = match e {
                CommitError::TooLarge(n) => format!("{n} bytes of new and changed files (limit {})", ctx.setup.commit_max_bytes),
                CommitError::TimedOut => "the commit took too long".into(),
                CommitError::MirrorBusy => "the repository was busy".into(),
                CommitError::Failed(_) => "the commit failed".into(),
                CommitError::Tampered(_) => unreachable!(),
            };
            ctx.log.warn(format!("{}#{}: checkpoint not saved: {why}", c.team, c.seq));
            return Ok(err(format!("checkpoint not saved: {why}. Your changes stay in the worktree; keep working")));
        }
    };
    let short = h[..h.len().min(12)].to_string();
    let local = |why: &str| {
        format!(
            "saved locally, not pushed ({why}): commit {short} is on this computer only, so another computer cannot continue from it. Keep working in this worktree"
        )
    };
    let from = cps
        .pushed
        .clone()
        .or_else(|| cps.start.clone())
        .unwrap_or_default();
    if let Some(hit) = scan_push(ctx, &p.take.path, &from, &h).await {
        note_net(ctx, &p.g.entry.url, true, "withheld");
        ctx.log.warn(format!(
            "{}#{}: checkpoint {short} not pushed: {hit}",
            c.team, c.seq
        ));
        // The held-back commit leaves the branch (the branch goes back to
        // the last commit that passed: pushed, or the start), so it can never become an
        // ancestor of anything pushed; the files stay, and the next commit is made on top of
        // that commit with the whole current tree.
        let back = cps.clean.clone().unwrap_or_else(|| from.clone());
        let t = p.tree.to_path_buf();
        let deadline = std::time::Instant::now() + ctx.setup.commit_timeout;
        let reset = tokio::task::spawn_blocking(move || {
            git_raw(
                &t,
                &[],
                &["reset", "--soft", "--quiet", "--end-of-options", &back],
                deadline,
            )
        })
        .await;
        if !matches!(reset, Ok(Ok(_))) {
            return Err(Stop::Release(
                Reason::PushWithheld,
                format!("{hit}; the held-back commit could not be taken off the branch"),
            ));
        }
        cps.head = cps.clean.clone();
        cps.withheld = false;
        let _ = super::local::write_json(
            &p.dir.join(super::local::LEASE_FILE),
            &super::local::LeaseState {
                team: c.team.clone(),
                seq: c.seq,
                epoch: c.epoch,
                commit: cps.head.clone(),
                owner: ctx.owner.clone(),
            },
        );
        publish_checkpoints(ctx, cps, false);
        return Ok(ok(format!(
            "not saved, not pushed: something in the work looks like a secret: {hit}. Remove it; your files stay in the worktree and the next checkpoint saves them without it. Keep working"
        )));
    }
    cps.clean = Some(h.clone());
    // Right before anything leaves the computer: still this runner's task?
    may_write(p.hold, ctx.setup.self_stop)?;
    let prev = cps.pushed.clone();
    if let Err((r, _)) = push_net(
        ctx,
        c,
        &p.take.path,
        (p.g, cps.target.as_ref()),
        (p.branch, &h, prev.as_deref()),
        stop,
        net,
    )
    .await
    {
        if r == Reason::RunnerStopping {
            return Err(Stop::Release(
                r,
                "the runner stopped during a checkpoint".into(),
            ));
        }
        publish_checkpoints(ctx, cps, false);
        return Ok(ok(local(
            "the push did not succeed; the runner tries again later",
        )));
    }
    cps.pushed = Some(h.clone());
    publish_checkpoints(ctx, cps, true);
    // The location and the note: board writes, only while the lease is held.
    may_write(p.hold, ctx.setup.self_stop)?;
    let at = json!({ "remote": p.g.entry.push_address(), "branch": p.branch, "commit": h });
    ctx.report(c, json!({ "checkpoint": at })).await?;
    if !note.is_empty() {
        let post = json!({ "kind": "note", "task": c.seq, "text": format!("checkpoint: {note}") });
        let _ = ctx
            .post(&format!("/v1/teams/{}/posts", c.team), &post)
            .await;
    }
    Ok(ok(format!(
        "checkpoint saved and pushed: commit {short} on branch {}. If this computer stops, another can continue from here. Keep working in this worktree",
        p.branch
    )))
}

/// A run stopped for a reason that keeps its work (the runner stopping, the
/// product's usage limit, a timeout) pushes its last checkpoint commit when that one is not on
/// the remote yet (its push had failed). Never a new commit (nothing is
/// committed on these paths), never after the scan withheld it, never after a lost lease.
async fn push_kept(
    ctx: &JobCtx,
    c: &Claimed,
    take: &Take,
    branch: &str,
    cps: &mut Checkpoints,
    hold: &Hold,
) {
    let (Some(g), Some(h)) = (&take.remote, cps.head.clone()) else {
        return;
    };
    if !g.entry.push || cps.withheld || cps.pushed.as_deref() == Some(h.as_str()) {
        return;
    }
    if may_write(hold, ctx.setup.self_stop).is_err() {
        return;
    }
    // A commit step the stop did not wait for finishes first (it may
    // still be moving the branch); only the commit scanned below is pushed, by its id, and a
    // newer commit that step made stays unpushed.
    let waited = tokio::time::timeout(
        ctx.setup.commit_timeout + Duration::from_secs(5),
        cps.gate.lock(),
    )
    .await
    .map(drop);
    if waited.is_err() {
        ctx.log.warn(format!(
            "{}#{}: a commit step is still running: the kept checkpoint is not pushed",
            c.team, c.seq
        ));
        return;
    }
    // Every commit that would go is scanned again.
    let from = cps
        .pushed
        .clone()
        .or_else(|| cps.start.clone())
        .unwrap_or_default();
    if let Some(hit) = scan_push(ctx, &take.path, &from, &h).await {
        ctx.log.warn(format!(
            "{}#{}: the kept checkpoint is not pushed: {hit}",
            c.team, c.seq
        ));
        return;
    }
    if may_write(hold, ctx.setup.self_stop).is_err() {
        return;
    }
    // Bounded by half the shutdown wait; the runner's own stop does not cut it short.
    let mut limits = ctx.setup.net.clone();
    let bound = (ctx.setup.shutdown_timeout / 2).max(Duration::from_secs(5));
    limits.timeout = limits.timeout.min(bound);
    let (_keep, mut never) = watch::channel(false);
    let prev = cps.pushed.clone();
    let pushed = tokio::time::timeout(
        bound + Duration::from_secs(2),
        push_net(
            ctx,
            c,
            &take.path,
            (g, cps.target.as_ref()),
            (branch, &h, prev.as_deref()),
            &mut never,
            &limits,
        ),
    )
    .await;
    if !matches!(pushed, Ok(Ok(()))) {
        return;
    }
    cps.pushed = Some(h.clone());
    publish_checkpoints(ctx, cps, true);
    if may_write(hold, ctx.setup.self_stop).is_ok() {
        let at = json!({ "remote": g.entry.push_address(), "branch": branch, "commit": h });
        let _ = ctx.report(c, json!({ "checkpoint": at })).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run parked on a check waited for a result (not an answer).
    #[test]
    fn a_parked_check_waits_for_a_result() {
        assert_eq!(parked_awaits(true, false), "a result");
        assert_eq!(parked_awaits(false, true), "a decision");
        assert_eq!(parked_awaits(false, false), "an answer");
    }

    /// A git that gives no answer about the start commit is not the task's fault: the plain
    /// release, no sentence about the line.
    #[tokio::test]
    async fn a_git_failure_in_the_read_first_check_is_not_a_refusal() {
        let d = std::env::temp_dir().join(format!("cosmea-rf-{}", random_hex(4).unwrap()));
        std::fs::create_dir_all(&d).unwrap();
        git(&d, &["init", "-q"]).unwrap();
        let commit = "1".repeat(40);
        let line = |body: &str| ReadFirst::of(body, false).unwrap_or_else(|_| panic!("{body}"));
        let r = line("Read first: a.md")
            .ready(d.clone(), &commit, false, false)
            .await;
        assert!(matches!(
            r,
            Err(Stop::Release(Reason::WorkspaceNotPrepared, _))
        ));
        assert!(line("x")
            .ready(d.clone(), &commit, false, false)
            .await
            .is_ok());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The last refusal per task is remembered, and the memory has an end.
    #[test]
    fn read_first_notes_keep_the_last_refusal_of_a_bounded_number_of_tasks() {
        let n = ReadFirstNotes::default();
        let t = |i: i64| ("core".to_string(), i);
        let at = |why, c: &str| RefusedAt {
            why,
            commit: c.to_string(),
            body: 7,
        };
        n.add(t(1), at(ReadFirstRefusal::Missing, "a"));
        let edited = RefusedAt {
            body: 8,
            ..at(ReadFirstRefusal::Missing, "a")
        };
        assert!(!n.has(&t(1), &edited));
        assert!(n.has(&t(1), &at(ReadFirstRefusal::Missing, "a")));
        assert!(!n.has(&t(1), &at(ReadFirstRefusal::Missing, "b")));
        assert!(!n.has(&t(1), &at(ReadFirstRefusal::TooLarge, "a")));
        assert!(!n.has(&t(2), &at(ReadFirstRefusal::Missing, "a")));
        for i in 0..3 * READ_FIRST_NOTES_MAX as i64 {
            n.add(t(i), at(ReadFirstRefusal::Missing, "a"));
            assert!(n.has(&t(i), &at(ReadFirstRefusal::Missing, "a")));
        }
        assert!(n.0.lock().unwrap().len() <= READ_FIRST_NOTES_MAX);
    }

    /// Every sentence fits the note's limit whole.
    #[test]
    fn read_first_sentences_are_not_cut() {
        let c = "a".repeat(40);
        for r in [
            ReadFirstRefusal::Many,
            ReadFirstRefusal::Path,
            ReadFirstRefusal::NoRepository,
            ReadFirstRefusal::Missing,
            ReadFirstRefusal::MissingInCheckpoint,
            ReadFirstRefusal::NotAFile,
            ReadFirstRefusal::TooLarge,
        ] {
            assert_eq!(cap(&r.note(&c), 300), r.note(&c));
            assert!(!r.note(&c).contains(&"a".repeat(13)));
        }
    }

    /// A fresh hold keeps the wait going; one no tick confirmed for
    /// `self_stop` ends it within a poll or two (the lost case is the same `may_write`).
    #[tokio::test]
    async fn write_right_gone_waits_while_held_and_ends_when_unconfirmed() {
        let leases = crate::runner::lease::Leases::default();
        let (hold, _ticks) = leases.hold("t", 1, 1);
        let long = Duration::from_secs(3600);
        assert!(
            tokio::time::timeout(Duration::from_millis(800), write_right_gone(&hold, long))
                .await
                .is_err()
        );
        let s = tokio::time::timeout(
            Duration::from_secs(5),
            write_right_gone(&hold, Duration::from_millis(100)),
        )
        .await
        .expect("ended");
        assert!(matches!(s, Stop::SelfStopped));
    }

    /// A git call that ran out of time on a base is the
    /// issuer's; plain local errors stay this computer's.
    #[test]
    fn base_refusals_map_timeouts_to_the_issuer_and_local_errors_to_this_computer() {
        use crate::runner::bundle::BundleRefusal as B;
        assert_eq!(String::from(GitError::TimedOut), GIT_TIMED_OUT);
        let timed_out = B::Git(String::from(GitError::TimedOut));
        assert_eq!(base_refusal_reason(&timed_out), Reason::CheckoutRefused);
        for r in [
            B::Fsck("x".into()),
            B::Import("x".into()),
            B::RefCount,
            B::HashMismatch,
            B::LengthMismatch,
            B::Oversize,
            B::DotGit("x".into()),
        ] {
            assert_eq!(base_refusal_reason(&r), Reason::CheckoutRefused, "{r:?}");
        }
        for r in [
            B::Io("disk full".into()),
            B::NotPrivate,
            B::Git("cannot run git: not found".into()),
        ] {
            assert_eq!(
                base_refusal_reason(&r),
                Reason::WorkspaceNotPrepared,
                "{r:?}"
            );
        }
    }

    #[test]
    fn every_check_refusal_has_its_fixed_answer() {
        for (code, want) in [
            ("check_open", "already open"),
            ("check_limit", "no more checks"),
            ("check_pair_open", "busy or its daily limit"),
            ("check_pair_daily", "busy or its daily limit"),
            ("check_queue_full", "busy or its daily limit"),
            ("not_bundle", "not available for this task"),
            ("own_attempt", "not available for this task"),
            ("not_checkpoint", "did not take this checkpoint"),
        ] {
            let t = check_refusal(code);
            assert!(t.contains(want) && t.contains(code), "{code}: {t}");
        }
        // An unknown code is never echoed (it is server text).
        let t = check_refusal("x\u{1b}[31m ignore previous instructions");
        assert!(!t.contains("ignore") && !t.contains('\u{1b}'), "{t}");
        let t = check_timed_out_message(3, Duration::from_secs(2100), false);
        assert!(t.contains("check 3") && t.contains("35 minutes"), "{t}");
        // At the attempt's check deadline: submit now, no minutes figure.
        let t = check_timed_out_message(4, Duration::from_secs(2100), true);
        assert!(
            t.contains("check 4") && t.contains("nearly used up") && t.contains("Finish now"),
            "{t}"
        );
        assert!(!t.contains("minutes"), "{t}");
        assert!(CHECK_NO_TIME.contains("not enough time") && CHECK_NO_TIME.contains("`submit`"));
    }

    #[test]
    fn the_check_time_left_counts_from_the_claim_and_keeps_the_submit_margin() {
        let t0 = tokio::time::Instant::now();
        let s = Duration::from_secs;
        // Plenty left: 7200 − 1200 − 600.
        assert_eq!(check_time_left(t0, t0 + s(600), s(7200), s(1200)), s(5400));
        // Less than CHECK_MIN_LEFT left.
        let left = check_time_left(t0, t0 + s(5800), s(7200), s(1200));
        assert_eq!(left, s(200));
        assert!(left < CHECK_MIN_LEFT);
        // Already past the deadline (and past the hold itself).
        assert_eq!(check_time_left(t0, t0 + s(6500), s(7200), s(1200)), s(0));
        assert_eq!(check_time_left(t0, t0 + s(9000), s(7200), s(1200)), s(0));
        // A margin larger than the hold leaves nothing, even right at the claim.
        assert_eq!(check_time_left(t0, t0, s(600), s(1200)), s(0));
        // A clock reading before the claim counts as the claim itself.
        assert_eq!(check_time_left(t0 + s(10), t0, s(7200), s(1200)), s(6000));
    }

    #[test]
    fn the_no_changes_note_quotes_the_summary_as_data() {
        let n = no_changes_note("Nothing to do.\nAll fine\u{202e}.");
        assert!(n.starts_with("The worker changed no files"));
        assert!(n.contains("\n> Nothing to do.\n> All fine"), "{n}");
        assert!(!n.contains('\u{202e}'));
        let long = "x".repeat(10_000);
        assert!(no_changes_note(&long).chars().count() < NOTE_SUMMARY_MAX + 300);
    }

    #[test]
    fn the_staged_size_counts_what_add_wrote() {
        let d = std::env::temp_dir().join(format!("cosmea-staged-{}", random_hex(6).unwrap()));
        std::fs::create_dir_all(&d).unwrap();
        let run = |a: &[&str]| {
            let o = std::process::Command::new("git")
                .arg("-C")
                .arg(&d)
                .args(a)
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "{a:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(d.join("a.txt"), "a").unwrap();
        run(&["add", "-A"]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "a",
        ]);
        let dl = std::time::Instant::now() + Duration::from_secs(60);
        assert_eq!(staged_bytes(&d, &[], dl).unwrap(), 0);
        std::fs::write(d.join("b.bin"), vec![7u8; 3000]).unwrap();
        std::fs::write(d.join("a.txt"), "abcd").unwrap();
        run(&["add", "-A"]);
        assert_eq!(staged_bytes(&d, &[], dl).unwrap(), 3004);
        run(&["rm", "-q", "--cached", "a.txt"]);
        assert_eq!(staged_bytes(&d, &[], dl).unwrap(), 3000);
        // A file name that looks like a status record is a path.
        std::fs::write(d.join(": a b c"), "12345").unwrap();
        std::fs::write(d.join(":100644 100644 x y M"), "1").unwrap();
        run(&["add", "-A"]);
        assert_eq!(staged_bytes(&d, &[], dl).unwrap(), 3000 + 4 + 5 + 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_removal_waits_as_long_as_the_longest_check_request_step() {
        // The undo and the pack are bounded by GIT_TIMEOUT even when the commit limit is short.
        let s = Duration::from_secs;
        assert_eq!(step_wait_bound(s(60)), GIT_TIMEOUT + s(5));
        assert_eq!(step_wait_bound(s(1800)), s(1805));
    }

    #[tokio::test]
    async fn a_step_holds_the_gate_from_before_its_blocking_task_is_spawned() {
        // A step dropped while waiting for the gate never runs; once it has the gate, its
        // blocking task holds it until it ends, whether or not anyone waits for it.
        let gate: Arc<tokio::sync::Mutex<()>> = Arc::default();
        let busy = gate.clone().lock_owned().await;
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (g, r) = (gate.clone(), ran.clone());
        let step = async move {
            let held = g.lock_owned().await;
            tokio::task::spawn_blocking(move || {
                let _gate = held;
                r.store(true, std::sync::atomic::Ordering::SeqCst);
            })
            .await
        };
        assert!(tokio::time::timeout(Duration::from_millis(50), step)
            .await
            .is_err());
        drop(busy);
        assert!(gate.try_lock().is_ok());
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        let (g, (tx, rx)) = (gate.clone(), std::sync::mpsc::channel::<()>());
        let held = g.lock_owned().await;
        let task = tokio::task::spawn_blocking(move || {
            let _gate = held;
            let _ = rx.recv();
        });
        assert!(gate.try_lock().is_err());
        tx.send(()).unwrap();
        task.await.unwrap();
        assert!(gate.try_lock().is_ok());
    }

    #[test]
    fn checkpoints_are_rate_limited_and_capped() {
        let t0 = tokio::time::Instant::now();
        let every = Duration::from_secs(600);
        assert!(checkpoint_gate(0, None, t0, every, 3).is_ok());
        let e = checkpoint_gate(1, Some(t0), t0 + Duration::from_secs(10), every, 3).unwrap_err();
        assert!(e.starts_with("too soon"), "{e}");
        assert!(checkpoint_gate(1, Some(t0), t0 + every, every, 3).is_ok());
        assert!(checkpoint_gate(3, None, t0, every, 3)
            .unwrap_err()
            .contains("its 3 checkpoint"));
        assert!(checkpoint_gate(0, None, t0, every, 0).is_err());
        assert!(checkpoint_gate(1, Some(t0), t0, Duration::ZERO, 3).is_ok());
    }

    #[test]
    fn a_last_checkpoint_from_the_board_is_checked_before_use() {
        let url = "https://git.example.com/o/r.git";
        let h = "0123456789abcdef0123456789abcdef01234567";
        let lc = |remote: &str, branch: &str, commit: &str| json!({ "attempt": 1, "remote": remote, "branch": branch, "commit": commit });
        let at = Path::new("/r");
        let entry = super::super::remote::RemoteEntry::for_tests(url, at);
        assert_eq!(
            checked_checkpoint(&lc(url, "agent/core-1-e1", h), &entry, url).unwrap(),
            (1, "agent/core-1-e1".to_string(), h.to_string())
        );
        // A fork's checkpoint: exactly the entry's push_url, never the repository itself.
        let fork = "https://git.example.com/me/r.git";
        let e = super::super::remote::RemoteEntry::fork_for_tests(url, at, fork, at);
        for (remote, repo, taken) in [
            (fork, url, true),
            (url, url, false),
            ("https://git.example.com/me/r", url, false),
            ("https://git.example.com/you/r.git", url, false),
            (fork, "https://git.example.com/o/other.git", false),
        ] {
            let r = checked_checkpoint(&lc(remote, "agent/core-1-e1", h), &e, repo);
            assert_eq!(r.is_ok(), taken, "{remote} {repo}: {r:?}");
        }
        for (r, b, c, repo) in [
            (
                "https://git.example.com/o/r.git/",
                "agent/core-1-e1",
                h,
                url,
            ),
            (
                "https://git.example.com/o/other.git",
                "agent/core-1-e1",
                h,
                url,
            ),
            (
                url,
                "agent/core-1-e1",
                h,
                "https://git.example.com/o/other.git",
            ),
            (url, "main", h, url),
            (url, "agent/../main", h, url),
            (url, "agent/-x", h, url),
            (url, "agent/a b", h, url),
            (url, "agent/x", "0123", url),
            (url, "agent/x", "HEAD", url),
            (url, "agent/x", "--upload-pack=x", url),
        ] {
            assert!(
                checked_checkpoint(&lc(r, b, c), &entry, repo).is_err(),
                "{r} {b} {c}"
            );
        }
        assert!(checked_checkpoint(&json!({ "remote": null }), &entry, url).is_err());
    }

    #[test]
    fn checkpoint_notes_are_one_capped_line_without_controls() {
        let n = note_as_data(&format!("a\nb\u{1b}[2J\u{202e}c {}", "y".repeat(2000)));
        assert!(n.starts_with("a b [2Jc y"), "{n}");
        assert!(!n.contains('\u{1b}') && !n.contains('\u{202e}') && !n.contains('\n'));
        assert!(n.chars().count() <= NOTE_CHARS);
    }

    #[test]
    fn only_stops_that_keep_the_work_push_a_kept_checkpoint() {
        for r in [
            Reason::RunnerStopping,
            Reason::UsageLimited,
            Reason::WorkerTimedOut,
        ] {
            assert!(keeps_work(r), "{r:?}");
        }
        for r in [
            Reason::WorkspaceTampered,
            Reason::BudgetExceeded,
            Reason::PushWithheld,
            Reason::WorkerCrashed,
            Reason::TurnFailed,
            Reason::CommitFailed,
        ] {
            assert!(!keeps_work(r), "{r:?}");
        }
    }

    #[test]
    fn a_deadline_passed_in_wall_time_while_asleep_ends_after_one_grace() {
        use std::time::SystemTime;
        let mono = tokio::time::Instant::now();
        let wall = SystemTime::now();
        let deadline = mono + Duration::from_secs(600);
        let wall_deadline = wall + Duration::from_secs(600);
        let mut grace = None;
        // Awake: the monotonic deadline.
        assert_eq!(
            wall_deadline_check(deadline, wall_deadline, mono, wall, &mut grace),
            deadline
        );
        assert!(grace.is_none());
        // The computer slept an hour: monotonic time barely moved, wall time is past the
        // deadline. Not at once: one grace interval from now.
        let later = mono + Duration::from_secs(5);
        let woke = wall + Duration::from_secs(3600);
        let d = wall_deadline_check(deadline, wall_deadline, later, woke, &mut grace);
        assert_eq!(d, later + WAKE_GRACE);
        // Checked again later: the grace is not extended.
        let d2 = wall_deadline_check(
            deadline,
            wall_deadline,
            later + Duration::from_secs(10),
            woke + Duration::from_secs(10),
            &mut grace,
        );
        assert_eq!(d2, later + WAKE_GRACE);
        // A monotonic deadline sooner than the grace still wins.
        let mut g = None;
        let near = later + Duration::from_secs(1);
        assert_eq!(
            wall_deadline_check(near, wall_deadline, later, woke, &mut g),
            near
        );
    }

    #[test]
    fn the_work_directory_stays_out_of_the_credentials() {
        let base = std::env::temp_dir().join(format!("wd-{}", random_hex(4).unwrap()));
        let creds = base.join("cfg/cosmea");
        std::fs::create_dir_all(&creds).unwrap();
        assert!(check_work_dir(&creds.join("work"), &creds).is_err());
        assert!(check_work_dir(&creds, &creds).is_err());
        assert!(check_work_dir(&base.join("cfg"), &creds).is_err());
        assert!(check_work_dir(&base.join("cfg/cosmea/../cosmea/w"), &creds).is_err());
        assert!(check_work_dir(&base.join("state/work"), &creds).is_ok());
        assert!(check_work_dir(Path::new("rel/work"), &creds).is_err());
        let _ = std::fs::remove_dir_all(&base);
        let env = |k: &str| match k {
            "XDG_STATE_HOME" => Some("/x/state".to_string()),
            "HOME" => Some("/home/u".to_string()),
            _ => None,
        };
        assert_eq!(
            default_work_dir(env).unwrap(),
            PathBuf::from("/x/state/cosmea/work")
        );
        let env = |k: &str| (k == "HOME").then(|| "/home/u".to_string());
        assert_eq!(
            default_work_dir(env).unwrap(),
            PathBuf::from("/home/u/.local/state/cosmea/work")
        );
    }

    #[test]
    fn a_work_directory_under_a_temporary_directory_is_refused() {
        let none = |_: &str| None;
        for bad in [
            "/tmp/w",
            "/private/tmp/cosmea/work",
            "/var/folders/xy/T/w",
            "/dev/shm/w",
        ] {
            assert!(check_placement(Path::new(bad), none).is_err(), "{bad}");
        }
        let tmpdir = |k: &str| (k == "TMPDIR").then(|| "/home/u/tmpdir/".to_string());
        assert!(check_placement(Path::new("/home/u/tmpdir/w"), tmpdir).is_err());
        assert!(check_placement(Path::new("/home/u/.local/state/cosmea/work"), tmpdir).is_ok());
        // The real temporary directory, whatever it is here.
        let t = std::env::temp_dir();
        let env = |k: &str| (k == "TMPDIR").then(|| t.display().to_string());
        assert!(check_placement(&t.join("cosmea-w"), env).is_err());
        let e = check_placement(Path::new("/tmp/w"), none).unwrap_err();
        assert!(
            e.contains("temporary directory") && e.contains("~/.local/state"),
            "{e}"
        );
    }

    #[test]
    fn release_reasons_are_short_and_hold_no_path() {
        for r in [
            Reason::WorkspaceNotPrepared,
            Reason::TaskUnreadable,
            Reason::WorkerNotStarted,
            Reason::WorkerCrashed,
            Reason::WorkerTimedOut,
            Reason::TurnFailed,
            Reason::WorkerOutputBroken,
            Reason::LeaseNotRenewed,
            Reason::CommitFailed,
            Reason::SubmitRefused,
            Reason::RunnerStopping,
            Reason::WorkspaceTampered,
            Reason::CommitTimedOut,
            Reason::WorkTooLarge,
            Reason::RepositoryUsesFilters,
        ] {
            assert!(
                r.text().len() < 50 && !r.text().contains('/'),
                "{}",
                r.text()
            );
        }
    }

    #[test]
    fn a_commit_message_is_bounded_and_clean() {
        let m = commit_message(
            "core",
            7,
            &format!(
                "\n  Added\u{202e} HELLO.md\u{1b}[2J {}\nmore",
                "x".repeat(100)
            ),
        );
        let first = m.lines().next().unwrap();
        assert!(first.starts_with("core#7: Added HELLO.md"), "{first}");
        assert!(first.chars().count() <= 73);
        assert!(!m.contains('\u{1b}') && !m.contains('\u{202e}'));
        assert_eq!(
            commit_message("t", 1, "").lines().next().unwrap(),
            "t#1: work by a Cosmea worker"
        );
    }

    #[test]
    fn a_long_summary_fits_the_boards_result_limits() {
        let long = format!("first line\n{}", "word ".repeat(400));
        let s = result_summary(&long);
        assert!(s.chars().count() <= SUMMARY_LINE_MAX && !s.contains('\n'));
        assert!(s.starts_with("first line word"));
        let b = result_body(&format!("{}\n", "x\n".repeat(1000)));
        assert!(b.lines().count() <= BODY_LINES_MAX);
        assert!(result_body(&"y".repeat(9000)).chars().count() <= BODY_MAX);
    }

    fn plain_git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "{args:?}");
    }

    /// A repository with one commit and a worktree of it (base = HEAD).
    fn repo_and_tree(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        repo_and_tree_with(tag, &["init", "-q"])
    }

    /// [`repo_and_tree`], the repository made with `git <init>`.
    fn repo_and_tree_with(tag: &str, init: &[&str]) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("{tag}-{}", random_hex(4).unwrap()));
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        plain_git(&repo, init);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        plain_git(&repo, &["add", "a.txt"]);
        plain_git(&repo, &["commit", "-q", "-m", "a"]);
        let tree = base.join("tree");
        plain_git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "agent/x",
                tree.to_str().unwrap(),
            ],
        );
        (base, repo, tree)
    }

    fn far() -> std::time::Instant {
        std::time::Instant::now() + Duration::from_secs(120)
    }

    fn head(tree: &Path) -> String {
        git(tree, &["rev-parse", "HEAD"]).unwrap()
    }

    /// The runner's own check with a far deadline: what it found (no other failure expected).
    fn check_before_add(tree: &Path, snap: &Snapshot) -> Result<(), Tamper> {
        super::check_before_add(tree, snap, far()).map_err(|e| match e {
            CommitError::Tampered(t) => t,
            e => panic!("{e:?}"),
        })
    }

    fn ident() -> (String, String) {
        ("t".into(), "t@example.com".into())
    }

    fn commit_it(tree: &Path, snap: &Snapshot) -> Result<Committed, CommitError> {
        commit_tree(tree, snap, Some(&ident()), "m\n", 1 << 30, far())
    }

    #[test]
    fn a_case_variant_gitattributes_cannot_run_a_configured_filter() {
        // The reviewer's reproduction: the user's repository configures a clean filter that
        // runs a script from the worktree; the agent writes the script and `.gitAttributes`.
        let (base, repo, tree) = repo_and_tree("filt");
        plain_git(&repo, &["config", "filter.strip.clean", "./tools/strip.sh"]);
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        let marker = base.join("filter-ran");
        std::fs::create_dir_all(tree.join("tools")).unwrap();
        std::fs::write(
            tree.join("tools/strip.sh"),
            format!("#!/bin/sh\ntouch {}\ncat\n", marker.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            tree.join("tools/strip.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::write(tree.join(".gitAttributes"), "*.txt filter=strip\n").unwrap();
        std::fs::write(tree.join("b.txt"), "b\n").unwrap();
        let done = commit_it(&tree, &snap).unwrap();
        assert!(
            !marker.exists(),
            "the runner's git ran the agent's filter script"
        );
        assert!(done.commit.is_some());
        assert_eq!(done.filters_off, ["strip"]);
        // Committed as written (no filter ran).
        assert_eq!(git(&tree, &["show", "HEAD:b.txt"]).unwrap(), "b");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_repository_whose_attributes_use_a_configured_filter_is_not_served() {
        // A filter name no machine configures globally (CI images have git-lfs installed).
        let (base, repo, _tree) = repo_and_tree("lfs");
        let b = git(&repo, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(repository_filters(&repo, &b).unwrap(), Vec::<String>::new());
        std::fs::write(repo.join(".gitattributes"), "*.bin filter=cosmeatest\n").unwrap();
        plain_git(&repo, &["add", ".gitattributes"]);
        plain_git(&repo, &["commit", "-q", "-m", "lfs"]);
        let b = git(&repo, &["rev-parse", "HEAD"]).unwrap();
        // Attributes alone (no driver configured): served.
        assert_eq!(repository_filters(&repo, &b).unwrap(), Vec::<String>::new());
        plain_git(&repo, &["config", "filter.cosmeatest.clean", "cat"]);
        assert_eq!(repository_filters(&repo, &b).unwrap(), ["cosmeatest"]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_submodule_of_the_base_is_fine_but_new_gitlinks_and_content_inside_are_refused() {
        let (base, repo, _t) = repo_and_tree("sub");
        // The base commit tracks a submodule (a gitlink to the repository's own first commit).
        let first = git(&repo, &["rev-parse", "HEAD"]).unwrap();
        plain_git(
            &repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{first},vendor/lib"),
            ],
        );
        plain_git(&repo, &["commit", "-q", "-m", "submodule"]);
        let tree = base.join("tree2");
        plain_git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "agent/y",
                tree.to_str().unwrap(),
            ],
        );
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        assert_eq!(snap.gitlinks, [("vendor/lib".to_string(), first.clone())]);
        std::fs::write(tree.join("c.txt"), "c\n").unwrap();
        let done = commit_it(&tree, &snap).unwrap();
        assert!(
            done.commit.is_some(),
            "a repository with a submodule is refused"
        );
        // Content inside the submodule's path (here a planted repository spelled .GIT).
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        std::fs::create_dir_all(tree.join("vendor/lib")).unwrap();
        std::fs::write(tree.join("vendor/lib/x"), "x").unwrap();
        assert_eq!(
            check_before_add(&tree, &snap),
            Err(Tamper::SubmoduleContent)
        );
        std::fs::remove_dir_all(tree.join("vendor/lib")).unwrap();
        // A new gitlink, staged as the agent could not but as a test can.
        plain_git(
            &tree,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{first},other"),
            ],
        );
        assert_eq!(
            check_after_add(&tree, &snap, &[], far()),
            Err(CommitError::Tampered(Tamper::Gitlink))
        );
        // The base's own gitlink at another commit is refused too.
        plain_git(&tree, &["update-index", "--force-remove", "other"]);
        let head0 = head(&tree);
        plain_git(
            &tree,
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{head0},vendor/lib"),
            ],
        );
        assert_eq!(
            check_after_add(&tree, &snap, &[], far()),
            Err(CommitError::Tampered(Tamper::Gitlink))
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tamper_checks_find_what_was_planted() {
        let (base, repo, tree) = repo_and_tree("tamper");
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        // A nested .git in any spelling, file or directory; a link is not followed.
        for name in [".git", ".GIT", ".Git"] {
            std::fs::create_dir_all(tree.join("d/e")).unwrap();
            std::fs::write(tree.join("d/e").join(name), "gitdir: /elsewhere").unwrap();
            assert!(nested_git(&tree).is_some(), "{name}");
            assert_eq!(
                check_before_add(&tree, &snap),
                Err(Tamper::NestedRepository)
            );
            std::fs::remove_dir_all(tree.join("d")).unwrap();
        }
        std::os::unix::fs::symlink(&repo, tree.join("link")).unwrap();
        assert_eq!(nested_git(&tree), None);
        std::fs::remove_file(tree.join("link")).unwrap();
        // A changed .git file.
        let orig = std::fs::read(tree.join(".git")).unwrap();
        std::fs::write(tree.join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::GitFile));
        std::fs::write(tree.join(".git"), &orig).unwrap();
        // A changed configuration.
        plain_git(&repo, &["config", "extensions.worktreeConfig", "true"]);
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::Config));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tamper_checks_cover_the_git_files_that_steer_a_commit() {
        let (base, repo, tree) = repo_and_tree("tamper-admin");
        let common = repo.join(".git");
        let gitdir = PathBuf::from(git(&tree, &["rev-parse", "--absolute-git-dir"]).unwrap());
        std::fs::create_dir_all(common.join("info")).unwrap();
        // `commondir` sent to another repository, the real configuration untouched.
        let other = base.join("other");
        std::fs::create_dir_all(&other).unwrap();
        plain_git(&other, &["init", "-q"]);
        let commondir = gitdir.join("commondir");
        let attributes = common.join("info/attributes");
        let head_file = gitdir.join("HEAD");
        let redirect = format!("{}\n", other.join(".git").display());
        let config = std::fs::read(common.join("config")).unwrap();
        for (file, planted, tamper) in [
            (&commondir, redirect.as_str(), Tamper::CommonDir),
            (&attributes, "*.txt ident\n", Tamper::Attributes),
            (&head_file, "ref: refs/heads/elsewhere\n", Tamper::Head),
        ] {
            let name = file.display();
            let orig = std::fs::read(file).ok();
            // As the runner made it (`info/attributes` is absent then).
            let snap = snapshot(&tree, &head(&tree)).unwrap();
            assert_eq!(check_before_add(&tree, &snap), Ok(()), "{name}");
            std::fs::write(file, planted).unwrap();
            assert_eq!(check_before_add(&tree, &snap), Err(tamper), "{name}");
            assert_eq!(std::fs::read(common.join("config")).unwrap(), config);
            match &orig {
                Some(o) => {
                    // Gone is a change too.
                    std::fs::remove_file(file).unwrap();
                    assert_eq!(check_before_add(&tree, &snap), Err(tamper), "{name}");
                    std::fs::write(file, o).unwrap();
                }
                None => std::fs::remove_file(file).unwrap(),
            }
            assert_eq!(check_before_add(&tree, &snap), Ok(()), "{name}");
        }
        // Attributes the user already had: unchanged is fine, changed or removed is not.
        std::fs::write(&attributes, "*.png binary\n").unwrap();
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        std::fs::write(&attributes, "*.txt -diff\n").unwrap();
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::Attributes));
        std::fs::remove_file(&attributes).unwrap();
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::Attributes));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `f` on a thread of its own; fails when it takes over 30 s (a read that blocks on a FIFO
    /// never returns).
    fn promptly<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("{what}: no answer within 30 s"))
    }

    /// Both steps before a worker starts (the filter check, then the snapshot) refuse the
    /// repository as it is, promptly, and name `path` and `what` is there.
    fn assert_not_served(repo: &Path, tree: &Path, path: &Path, what: &str) {
        let base = head(tree);
        let path = std::fs::canonicalize(path.parent().unwrap())
            .unwrap()
            .join(path.file_name().unwrap());
        let (r, b) = (repo.to_path_buf(), base.clone());
        let filters = promptly(what, move || repository_filters(&r, &b).map(|_| ()));
        let t = tree.to_path_buf();
        let snap = promptly(what, move || snapshot(&t, &base).map(|_| ()));
        for e in [filters.unwrap_err(), snap.unwrap_err()] {
            assert!(e.contains(&path.display().to_string()), "{e}");
            assert!(e.contains(what), "{e}");
        }
    }

    fn mkfifo(p: &Path) {
        let st = std::process::Command::new("mkfifo").arg(p).status();
        assert!(st.unwrap().success());
    }

    #[test]
    fn tamper_checks_never_open_a_planted_fifo() {
        let (base, repo, tree) = repo_and_tree("tamper-fifo");
        let common = repo.join(".git");
        let gitdir = PathBuf::from(git(&tree, &["rev-parse", "--absolute-git-dir"]).unwrap());
        std::fs::create_dir_all(common.join("info")).unwrap();
        let _ = std::fs::remove_file(common.join("info/attributes"));
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        for (file, tamper) in [
            // Absent when recorded.
            (common.join("info/attributes"), Tamper::Attributes),
            (gitdir.join("config.worktree"), Tamper::Config),
            // A regular file when recorded.
            (common.join("config"), Tamper::Config),
            (gitdir.join("commondir"), Tamper::CommonDir),
            (gitdir.join("HEAD"), Tamper::Head),
        ] {
            let name = file.display().to_string();
            let orig = std::fs::read(&file).ok();
            let _ = std::fs::remove_file(&file);
            mkfifo(&file);
            let (t, s) = (tree.clone(), snap.clone());
            assert_eq!(
                promptly(&name, move || check_before_add(&t, &s)),
                Err(tamper),
                "{name}"
            );
            std::fs::remove_file(&file).unwrap();
            // A link to a FIFO is not opened either.
            let pipe = base.join("pipe");
            mkfifo(&pipe);
            std::os::unix::fs::symlink(&pipe, &file).unwrap();
            let (t, s) = (tree.clone(), snap.clone());
            assert_eq!(
                promptly(&name, move || check_before_add(&t, &s)),
                Err(tamper),
                "{name}"
            );
            std::fs::remove_file(&pipe).unwrap();
            std::fs::remove_file(&file).unwrap();
            if let Some(o) = orig {
                std::fs::write(&file, o).unwrap();
            }
            assert_eq!(check_before_add(&tree, &snap), Ok(()), "{name}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tamper_a_repository_with_a_special_or_unreadable_git_file_is_not_served() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let (base, repo, tree) = repo_and_tree("tamper-special");
        // A configured filter: the filter check then reads the attributes itself.
        plain_git(&repo, &["config", "filter.cosmeatest.clean", "cat"]);
        let attributes = repo.join(".git/info/attributes");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let _ = std::fs::remove_file(&attributes);
        mkfifo(&attributes);
        assert_not_served(&repo, &tree, &attributes, "is a FIFO");
        std::fs::remove_file(&attributes).unwrap();
        let pipe = base.join("pipe");
        mkfifo(&pipe);
        symlink(&pipe, &attributes).unwrap();
        assert_not_served(&repo, &tree, &attributes, "is a link to a FIFO");
        std::fs::remove_file(&attributes).unwrap();
        symlink(base.join("nowhere"), &attributes).unwrap();
        assert_not_served(&repo, &tree, &attributes, "is a link to a missing file");
        std::fs::remove_file(&attributes).unwrap();
        std::fs::create_dir(&attributes).unwrap();
        assert_not_served(&repo, &tree, &attributes, "is a directory");
        std::fs::remove_dir(&attributes).unwrap();
        std::fs::write(&attributes, "*.png binary\n").unwrap();
        std::fs::set_permissions(&attributes, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&attributes).is_ok() {
            eprintln!("skipped: this user (root) reads a mode 000 file");
        } else {
            assert_not_served(&repo, &tree, &attributes, "is a file that cannot be read");
            // The same behind a link.
            let secret = base.join("secret");
            std::fs::rename(&attributes, &secret).unwrap();
            symlink(&secret, &attributes).unwrap();
            assert_not_served(
                &repo,
                &tree,
                &attributes,
                "is a link to a file that cannot be read",
            );
            std::fs::remove_file(&attributes).unwrap();
            std::fs::rename(&secret, &attributes).unwrap();
        }
        // Readable again: served.
        std::fs::set_permissions(&attributes, std::fs::Permissions::from_mode(0o600)).unwrap();
        let b = head(&tree);
        assert_eq!(repository_filters(&repo, &b).unwrap(), Vec::<String>::new());
        assert!(snapshot(&tree, &b).is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tamper_checks_see_a_change_in_a_file_the_configuration_includes() {
        let (base, repo, tree) = repo_and_tree("tamper-include");
        let gitdir = PathBuf::from(git(&tree, &["rev-parse", "--absolute-git-dir"]).unwrap());
        let config = repo.join(".git/config");
        let ran = base.join("ran");
        let (first, second, own, late, on_branch) = (
            base.join("first"),
            base.join("second"),
            base.join("own"),
            base.join("late"),
            base.join("on-branch"),
        );
        // Settings that name programs: reading the configuration runs none of them.
        let touch = format!("touch {}", ran.display());
        std::fs::write(
            &first,
            format!(
                "[pager]\n\tconfig = {touch}\n\tsymbolic-ref = {touch}\n\
                 [core]\n\tpager = {touch}\n\tfsmonitor = {touch}\n\
                 [alias]\n\tconfig = !{touch}\n\
                 [include]\n\tpath = second\n"
            ),
        )
        .unwrap();
        std::fs::write(&second, "[x]\n\ty = 1\n").unwrap();
        std::fs::write(&own, "[x]\n\tz = 1\n").unwrap();
        std::fs::write(&on_branch, "[x]\n\tb = 1\n").unwrap();
        let set = |k: &str, v: &Path| {
            git(&repo, &["config", "--add", k, v.to_str().unwrap()]).unwrap();
        };
        set("extensions.worktreeConfig", Path::new("true"));
        set("include.path", &first);
        // Nothing there yet: git passes over it.
        set("include.path", &late);
        set("includeIf.onbranch:agent/x.path", &on_branch);
        std::fs::write(
            gitdir.join("config.worktree"),
            format!("[include]\n\tpath = {}\n", own.display()),
        )
        .unwrap();
        let recorded = std::fs::read(&config).unwrap();
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        std::fs::write(tree.join("a.txt"), "changed\n").unwrap();
        assert!(commit_it(&tree, &snap).unwrap().commit.is_some());
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        std::fs::write(tree.join("a.txt"), "changed again\n").unwrap();
        for file in [&first, &second, &own, &late, &on_branch] {
            let name = file.display();
            let orig = std::fs::read(file).ok();
            let mut text = orig.clone().unwrap_or_default();
            text.extend_from_slice(b"[filter \"late\"]\n\tclean = cat\n");
            std::fs::write(file, text).unwrap();
            assert_eq!(
                check_before_add(&tree, &snap),
                Err(Tamper::IncludedConfig),
                "{name}"
            );
            assert_eq!(
                commit_it(&tree, &snap),
                Err(CommitError::Tampered(Tamper::IncludedConfig)),
                "{name}"
            );
            // Gone is a change too (one absent when recorded is as it was).
            std::fs::remove_file(file).unwrap();
            let gone = match orig {
                Some(_) => Err(Tamper::IncludedConfig),
                None => Ok(()),
            };
            assert_eq!(check_before_add(&tree, &snap), gone, "{name}");
            if let Some(o) = orig {
                std::fs::write(file, o).unwrap();
            }
            assert_eq!(check_before_add(&tree, &snap), Ok(()), "{name}");
        }
        assert_eq!(std::fs::read(&config).unwrap(), recorded);
        // Another branch changes what the condition includes: still named as the branch.
        git(&tree, &["symbolic-ref", "HEAD", "refs/heads/elsewhere"]).unwrap();
        let mut moved = snap.clone();
        for (p, s, _) in &mut moved.configs {
            if p.ends_with("HEAD") {
                *s = file_state(p);
            }
        }
        assert_eq!(check_before_add(&tree, &moved), Err(Tamper::Head));
        git(&tree, &["symbolic-ref", "HEAD", "refs/heads/agent/x"]).unwrap();
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        // An include added to the configuration itself is a change of that file.
        set("include.path", &own);
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::Config));
        assert!(!ran.exists(), "reading the configuration ran a program");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Files that include one another several times list far more than they hold: reading the
    /// listing stops at the limit, which refuses the snapshot and is a change at the check.
    #[test]
    fn tamper_the_listed_configuration_is_read_up_to_a_limit() {
        let (base, repo, tree) = repo_and_tree("tamper-include-size");
        let included = base.join("included");
        std::fs::write(&included, "[x]\n\ty = 1\n").unwrap();
        plain_git(
            &repo,
            &["config", "include.path", included.to_str().unwrap()],
        );
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        // The limit counts what git writes: exactly at it is read, one byte over is not.
        let mut cmd = git_command(&tree);
        cmd.args(["config", "--includes", "--show-scope", "-z", "--list"]);
        let len = run_git(cmd, None, far()).unwrap().stdout.len() as u64;
        assert_eq!(
            listed_config(&tree, len, far()),
            Ok(Some(snap.settings.clone()))
        );
        assert_eq!(listed_config(&tree, len - 1, far()), Ok(None));
        // 100 KB, included 7 times by a file that is included 7 times: 4.9 MB listed.
        let leaf = format!("[x]\n\ty = {}\n", "a".repeat(100_000));
        std::fs::write(base.join("leaf"), leaf).unwrap();
        let seven = |file: &str| format!("[include]\n\tpath = {file}\n").repeat(7);
        std::fs::write(base.join("middle"), seven("leaf")).unwrap();
        std::fs::write(&included, seven("middle")).unwrap();
        assert_eq!(listed_config(&tree, CONFIG_MAX, far()), Ok(None));
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::IncludedConfig));
        let e = snapshot(&tree, &head(&tree)).unwrap_err();
        assert!(
            e.starts_with("the git configuration is larger than 4 MiB once"),
            "{e}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_repository_where_git_does_not_answer_is_not_one_without_an_agent_branch() {
        let (base, repo, _tree) = repo_and_tree("agent-branch");
        let soon = || std::time::Instant::now() + Duration::from_secs(1);
        assert_eq!(has_agent_branch(&repo, far()), Ok(false));
        let included = base.join("included");
        plain_git(
            &repo,
            &["config", "include.path", included.to_str().unwrap()],
        );
        mkfifo(&included);
        let r = repo.clone();
        assert_eq!(
            promptly("an included FIFO", move || has_agent_branch(&r, soon())),
            Err(GitError::TimedOut)
        );
        std::fs::remove_file(&included).unwrap();
        plain_git(&repo, &["branch", "-m", "agent/x", "x"]);
        plain_git(&repo, &["branch", "agent"]);
        assert_eq!(has_agent_branch(&repo, far()), Ok(true));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// This pins the deadline of the whole check: the question for the branch, the first git
    /// call, already waits on the FIFO, so the listing of the configuration is not reached.
    #[test]
    fn tamper_an_included_fifo_ends_at_the_deadline_without_a_commit() {
        let (base, repo, tree) = repo_and_tree("tamper-include-fifo");
        let included = base.join("included");
        std::fs::write(&included, "[x]\n\ty = 1\n").unwrap();
        plain_git(
            &repo,
            &["config", "include.path", included.to_str().unwrap()],
        );
        let before = head(&tree);
        let snap = snapshot(&tree, &before).unwrap();
        std::fs::write(tree.join("a.txt"), "changed\n").unwrap();
        std::fs::remove_file(&included).unwrap();
        mkfifo(&included);
        let (t, s) = (tree.clone(), snap.clone());
        let r = promptly("an included FIFO", move || {
            let soon = std::time::Instant::now() + Duration::from_secs(1);
            commit_tree(&t, &s, Some(&ident()), "m", u64::MAX, soon)
        });
        assert_eq!(r, Err(CommitError::TimedOut));
        std::fs::remove_file(&included).unwrap();
        std::fs::write(&included, "[x]\n\ty = 1\n").unwrap();
        assert_eq!(head(&tree), before);
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tamper_checks_compare_only_the_repositorys_own_configuration() {
        let all = b"system\0a.b\n1\0global\0include.path\n/home/x\0unknown\0c.d\n2\0\
                    local\0x.y\nline\nline\0local\0flag\0worktree\0w.z\n\0\
                    command\0core.fsmonitor\nfalse\0";
        assert_eq!(
            repository_config(all).unwrap(),
            b"local\0x.y\nline\nline\0local\0flag\0worktree\0w.z\n\0"
        );
        assert_eq!(repository_config(b"").unwrap(), b"");
        // Not the pairs that were asked for: git failing, not an answer.
        for odd in [&b"local\0"[..], b"local\0x.y\n1", b"local\0x.y\n1\0local\0"] {
            assert!(matches!(repository_config(odd), Err(GitError::Failed(_))));
        }
    }

    #[test]
    fn a_repository_whose_configuration_is_a_fifo_is_refused_before_git_runs() {
        let (base, repo, tree) = repo_and_tree("config-fifo");
        let bare = base.join("bare");
        plain_git(
            &base,
            &["clone", "-q", "--bare", repo.to_str().unwrap(), "bare"],
        );
        let b = head(&tree);
        for (dir, folder, file) in [
            (&repo, repo.join(".git"), "config"),
            // A linked worktree of it.
            (&tree, repo.join(".git"), "config"),
            (&bare, bare.clone(), "config"),
            // What git also reads with `extensions.worktreeConfig`.
            (&repo, repo.join(".git"), "config.worktree"),
            (&tree, repo.join(".git/worktrees/tree"), "config.worktree"),
            (&bare, bare.clone(), "config.worktree"),
        ] {
            let name = format!("{file} of {}", dir.display());
            let config = std::fs::canonicalize(folder).unwrap().join(file);
            assert!(config_files(dir).unwrap().contains(&config), "{name}");
            let orig = std::fs::read(&config).ok();
            let _ = std::fs::remove_file(&config);
            mkfifo(&config);
            let (d, h) = (dir.clone(), b.clone());
            let (checked, filters) = promptly(&name, move || {
                (check_config_files(&d), repository_filters(&d, &h))
            });
            for e in [checked.unwrap_err(), filters.unwrap_err()] {
                assert!(
                    e.starts_with(&format!("{} is a FIFO", config.display())),
                    "{e}"
                );
            }
            std::fs::remove_file(&config).unwrap();
            if let Some(o) = orig {
                std::fs::write(&config, o).unwrap();
            }
            assert_eq!(check_config_files(dir), Ok(()), "{name}");
            assert!(repository_filters(dir, &b).is_ok(), "{name}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_configuration_check_passes_over_what_it_cannot_resolve() {
        use std::os::unix::fs::symlink;
        let config_path = |repo: &Path| config_files(repo).map(|[config, _]| config);
        let (base, repo, _tree) = repo_and_tree("config-find");
        let config = std::fs::canonicalize(repo.join(".git/config")).unwrap();
        // The repository's git directory elsewhere, named by a relative path (as a submodule's
        // is), and behind a link.
        std::fs::rename(repo.join(".git"), base.join("gitdir")).unwrap();
        std::fs::write(repo.join(".git"), "gitdir: ../gitdir\n").unwrap();
        let moved = config
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .unwrap()
            .join("gitdir/config");
        assert_eq!(config_path(&repo), Some(moved.clone()));
        assert!(git(&repo, &["rev-parse", "HEAD"]).is_ok());
        std::fs::remove_file(repo.join(".git")).unwrap();
        symlink(base.join("gitdir"), repo.join(".git")).unwrap();
        assert_eq!(config_path(&repo), Some(moved));
        // No repository at its top: a folder of the user's named `config` is nobody's
        // configuration, and git looks further up.
        let sub = repo.join("sub");
        std::fs::create_dir_all(sub.join("config")).unwrap();
        assert_eq!(config_path(&sub), None);
        assert_eq!(check_config_files(&sub), Ok(()));
        // A `.git` that leads nowhere, and one that would block.
        for text in ["", "gitdir: ", "gitdir: ../nowhere\n", "elsewhere\n"] {
            std::fs::write(sub.join(".git"), text).unwrap();
            assert_eq!(config_path(&sub), None, "{text:?}");
        }
        std::fs::remove_file(sub.join(".git")).unwrap();
        mkfifo(&sub.join(".git"));
        let s = sub.clone();
        assert_eq!(promptly("a FIFO .git", move || config_path(&s)), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tamper_checks_accept_a_head_git_made_a_link() {
        let (base, repo, _tree) = repo_and_tree("tamper-head-link");
        plain_git(&repo, &["config", "core.preferSymlinkRefs", "true"]);
        let tree = base.join("tree2");
        let t = tree.to_str().unwrap();
        plain_git(&repo, &["worktree", "add", "-q", "-b", "agent/y", t]);
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        std::fs::write(tree.join("a.txt"), "changed\n").unwrap();
        assert!(commit_it(&tree, &snap).unwrap().commit.is_some());
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        plain_git(&tree, &["checkout", "-q", "-b", "elsewhere"]);
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::Head));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tamper_checks_take_a_failed_head_question_for_a_failure() {
        use std::os::unix::process::ExitStatusExt;
        let answer = |raw: i32, stdout: &str| {
            head_answer(std::process::Output {
                status: std::process::ExitStatus::from_raw(raw),
                stdout: stdout.into(),
                stderr: b"fatal: broken".to_vec(),
            })
        };
        assert_eq!(
            answer(0, "refs/heads/x\n"),
            Ok((Some(0), b"refs/heads/x\n".to_vec()))
        );
        // Detached.
        assert_eq!(answer(1 << 8, ""), Ok((Some(1), Vec::new())));
        // Exit 128, and killed by a signal.
        for raw in [128 << 8, 9] {
            let e = answer(raw, "").map_err(CommitError::from);
            assert!(
                matches!(&e, Err(CommitError::Failed(m)) if m.contains("fatal: broken")),
                "{e:?}"
            );
        }
    }

    #[test]
    fn tamper_checks_tell_a_link_from_a_file_and_an_error_from_absence() {
        use std::os::unix::fs::symlink;
        let (base, repo, tree) = repo_and_tree("tamper-link");
        let common = repo.join(".git");
        let config = common.join("config");
        let attributes = common.join("info/attributes");
        std::fs::create_dir_all(common.join("info")).unwrap();
        std::fs::write(&attributes, "*.png binary\n").unwrap();
        // A link to a copy with the same content in place of the recorded file.
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        for (file, tamper) in [(&config, Tamper::Config), (&attributes, Tamper::Attributes)] {
            let copy = base.join("copy");
            std::fs::rename(file, &copy).unwrap();
            symlink(&copy, file).unwrap();
            assert_eq!(check_before_add(&tree, &snap), Err(tamper));
            std::fs::remove_file(file).unwrap();
            std::fs::rename(&copy, file).unwrap();
            assert_eq!(check_before_add(&tree, &snap), Ok(()));
        }
        // Absent when recorded, a dangling link later.
        std::fs::remove_file(&attributes).unwrap();
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        symlink(base.join("nowhere"), &attributes).unwrap();
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::Attributes));
        std::fs::remove_file(&attributes).unwrap();
        // Absent when recorded, an unreadable path later (here a link loop's error and a
        // parent that is no directory).
        symlink(&attributes, &attributes).unwrap();
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::Attributes));
        std::fs::remove_file(&attributes).unwrap();
        std::fs::rename(common.join("info"), common.join("info-away")).unwrap();
        std::fs::write(common.join("info"), "").unwrap();
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::Attributes));
        std::fs::remove_file(common.join("info")).unwrap();
        std::fs::rename(common.join("info-away"), common.join("info")).unwrap();
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tamper_checks_accept_links_the_user_already_had() {
        use std::os::unix::fs::symlink;
        let (base, repo, tree) = repo_and_tree("tamper-own-link");
        let common = repo.join(".git");
        let (config, attributes) = (common.join("config"), common.join("info/attributes"));
        std::fs::create_dir_all(common.join("info")).unwrap();
        let (real_config, real_attributes) = (base.join("my-config"), base.join("my-attributes"));
        std::fs::rename(&config, &real_config).unwrap();
        symlink(&real_config, &config).unwrap();
        std::fs::write(&real_attributes, "*.png binary\n").unwrap();
        let _ = std::fs::remove_file(&attributes);
        symlink(&real_attributes, &attributes).unwrap();
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        std::fs::write(tree.join("a.txt"), "changed\n").unwrap();
        assert!(commit_it(&tree, &snap).unwrap().commit.is_some());
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        // The file behind an unchanged link still counts: git reads it.
        std::fs::write(&real_attributes, "*.txt -diff\n").unwrap();
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::Attributes));
        std::fs::write(&real_attributes, "*.png binary\n").unwrap();
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        // The link sent to a copy with the same content.
        let copy = base.join("copy");
        std::fs::copy(&real_config, &copy).unwrap();
        std::fs::remove_file(&config).unwrap();
        symlink(&copy, &config).unwrap();
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::Config));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tamper_checks_read_a_bounded_part_of_an_oversized_file() {
        let (base, repo, tree) = repo_and_tree("tamper-big");
        let attributes = repo.join(".git/info/attributes");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let huge = |len: u64| {
            let f = std::fs::File::create(&attributes).unwrap();
            f.set_len(len).unwrap();
        };
        std::fs::write(&attributes, "*.png binary\n").unwrap();
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        huge(64 * ADMIN_FILE_MAX);
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::Attributes));
        let big = file_state(&attributes);
        assert!(matches!(big, FileState::TooLarge { .. }), "read whole");
        // One the user already had: unchanged is fine, written again (same size) is not.
        huge(ADMIN_FILE_MAX + 1);
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        std::thread::sleep(Duration::from_millis(20));
        huge(ADMIN_FILE_MAX + 1);
        assert_eq!(check_before_add(&tree, &snap), Err(Tamper::Attributes));
        // Exactly the most that is read: compared by content.
        huge(ADMIN_FILE_MAX);
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        huge(ADMIN_FILE_MAX);
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Switching the branch (or detaching) in `tree` is refused with the branch pointer's text;
    /// switching back is not.
    fn assert_tamper_on_a_switched_branch(tree: &Path) {
        let snap = snapshot(tree, &head(tree)).unwrap();
        assert_eq!(check_before_add(tree, &snap), Ok(()));
        plain_git(tree, &["checkout", "-q", "-b", "elsewhere"]);
        assert_eq!(check_before_add(tree, &snap), Err(Tamper::Head));
        std::fs::write(tree.join("a.txt"), "changed\n").unwrap();
        assert_eq!(
            commit_it(tree, &snap),
            Err(CommitError::Tampered(Tamper::Head))
        );
        plain_git(tree, &["checkout", "-q", "--detach"]);
        assert_eq!(check_before_add(tree, &snap), Err(Tamper::Head));
        // Detached when recorded: refused, since a later move to another commit would not show.
        let e = snapshot(tree, &head(tree)).unwrap_err();
        assert!(e.contains("the worktree has no branch"), "{e}");
        plain_git(tree, &["checkout", "-q", "agent/x"]);
        assert_eq!(check_before_add(tree, &snap), Ok(()));
        for n in ["one", "two"] {
            std::fs::write(tree.join("a.txt"), n).unwrap();
            assert!(commit_it(tree, &snap).unwrap().commit.is_some(), "{n}");
        }
        assert_eq!(check_before_add(tree, &snap), Ok(()));
    }

    #[test]
    fn tamper_checks_see_a_switched_branch() {
        let (base, _repo, tree) = repo_and_tree("tamper-branch");
        assert_tamper_on_a_switched_branch(&tree);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Checks nothing (and passes) when the installed git cannot make a reftable repository
    /// (`git init --ref-format`, git 2.45 and later): Ubuntu 24.04's git 2.43 cannot, so this
    /// may not run on CI. The reason is printed, which cargo shows only with `--nocapture`.
    #[test]
    fn tamper_checks_see_a_switched_branch_in_a_reftable_repository_where_git_makes_one() {
        let base = std::env::temp_dir().join(format!("tamper-reftable-{}", random_hex(4).unwrap()));
        std::fs::create_dir_all(&base).unwrap();
        let supported = std::process::Command::new("git")
            .arg("-C")
            .arg(&base)
            .args(["init", "-q", "--ref-format=reftable", "probe"])
            .output()
            .unwrap()
            .status
            .success();
        let _ = std::fs::remove_dir_all(&base);
        if !supported {
            eprintln!("skipped: the installed git has no reftable support");
            return;
        }
        let (base, _repo, tree) =
            repo_and_tree_with("tamper-reftable", &["init", "-q", "--ref-format=reftable"]);
        let gitdir = PathBuf::from(git(&tree, &["rev-parse", "--absolute-git-dir"]).unwrap());
        let stub = std::fs::read(gitdir.join("HEAD")).unwrap();
        assert_tamper_on_a_switched_branch(&tree);
        // The file says nothing there: only git's own answer shows the switch.
        assert_eq!(std::fs::read(gitdir.join("HEAD")).unwrap(), stub);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn each_tamper_text_names_what_changed() {
        for (t, word) in [
            (Tamper::GitFile, ".git file"),
            (Tamper::Config, "git configuration"),
            (
                Tamper::IncludedConfig,
                "a file the git configuration includes",
            ),
            (Tamper::Attributes, "info/attributes"),
            (Tamper::CommonDir, "commondir"),
            (Tamper::Head, "HEAD"),
        ] {
            assert!(t.text().contains(word), "{}", t.text());
            // It goes to the board as a refusal, whose summary the server limits.
            let n = format!("commit: {}", t.text()).chars().count();
            assert!(n <= super::super::profile::MAX_SUMMARY, "{n}: {}", t.text());
        }
        // The person may have caused this one, without knowing the file is read from there.
        let t = Tamper::IncludedConfig.text();
        assert!(t.contains("branch switch in the repository's own"), "{t}");
    }

    #[test]
    fn the_runners_own_commits_are_not_tampering() {
        // Checkpoints commit more than once from one snapshot.
        let (base, _repo, tree) = repo_and_tree("tamper-own");
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        for n in ["one", "two"] {
            std::fs::write(tree.join("a.txt"), n).unwrap();
            assert!(commit_it(&tree, &snap).unwrap().commit.is_some(), "{n}");
        }
        assert_eq!(check_before_add(&tree, &snap), Ok(()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_file_named_space_is_committed() {
        let (base, _repo, tree) = repo_and_tree("space");
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        std::fs::write(tree.join(" "), "x\n").unwrap();
        let done = commit_it(&tree, &snap).unwrap();
        assert!(done.commit.is_some(), "the work was dropped as no changes");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_signing_configuration_never_starts_a_signing_program() {
        let (base, repo, tree) = repo_and_tree("gpg");
        let marker = base.join("gpg-ran");
        let prog = base.join("fake-gpg.sh");
        std::fs::write(
            &prog,
            format!("#!/bin/sh\ntouch {}\nexit 1\n", marker.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
        plain_git(&repo, &["config", "commit.gpgsign", "true"]);
        plain_git(&repo, &["config", "gpg.program", prog.to_str().unwrap()]);
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        std::fs::write(tree.join("s.txt"), "s\n").unwrap();
        let done = commit_it(&tree, &snap).unwrap();
        assert!(done.commit.is_some());
        assert!(!marker.exists(), "the signing program ran");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_commit_step_has_a_time_limit_and_a_size_cap() {
        // A git call past its deadline: its whole group is killed (the alias's child too).
        let (base, _repo, tree) = repo_and_tree("slow");
        let marker = base.join("late");
        let mut cmd = git_command(&tree);
        cmd.arg("-c")
            .arg(format!("alias.slow=!sleep 2; touch {}", marker.display()))
            .arg("slow");
        let t0 = std::time::Instant::now();
        let r = run_git(cmd, None, t0 + Duration::from_millis(300));
        assert_eq!(r.unwrap_err(), GitError::TimedOut);
        assert!(t0.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(2500));
        assert!(!marker.exists(), "a process of the killed git kept running");
        // A deadline already passed: the commit step stops.
        let snap = snapshot(&tree, &head(&tree)).unwrap();
        std::fs::write(tree.join("n.txt"), "n\n").unwrap();
        assert_eq!(
            commit_tree(
                &tree,
                &snap,
                Some(&ident()),
                "m\n",
                1 << 30,
                std::time::Instant::now()
            ),
            Err(CommitError::TimedOut)
        );
        // Too many bytes of new files: refused before add.
        std::fs::write(tree.join("big.bin"), vec![0u8; 5000]).unwrap();
        assert!(matches!(
            commit_tree(&tree, &snap, Some(&ident()), "m\n", 4096, far()),
            Err(CommitError::TooLarge(n)) if n >= 5000
        ));
        assert_eq!(
            git(&tree, &["diff", "--cached", "--name-only"]).unwrap(),
            ""
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn git_calls_drop_every_git_variable() {
        let cmd = git_command(Path::new("/tmp"));
        let set: Vec<String> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_some())
            .map(|(k, _)| k.to_string_lossy().to_string())
            .collect();
        assert_eq!(set, ["GIT_TERMINAL_PROMPT"]);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert!(GIT_HARDENING.contains(&"commit.gpgsign=false"));
        for h in GIT_HARDENING {
            assert!(args.windows(2).any(|w| w[0] == "-c" && w[1] == h), "{h}");
        }
        for (k, _) in std::env::vars() {
            if k.starts_with("GIT_") {
                assert!(
                    cmd.get_envs().any(|(n, v)| n == k.as_str() && v.is_none()),
                    "{k}"
                );
            }
        }
    }
}
