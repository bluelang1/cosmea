//! Which open tasks this runner would take: one pure function, [`decide`], over a task as the
//! board shows it ([`TaskView`]) and what this computer serves ([`Serves`]).
//!
//! Conditions, checked in this order (the first that fails is the reason):
//! 1. the task is `open`;
//! 2. it waits on no dependency;
//! 3. **[`OWN_TASKS_ONLY`]**: it was issued by this runner's own account, unless the runner
//!    accepts other accounts' tasks ([`Foreign`] from `[accept]`, the plan
//!    kind and the platform). The default accepts none. A task with no issuer is never
//!    another account's to take. Another account's task is then checked by
//!    [`decide_foreign`] after the type and product: its scope is `any`; `secrets` never;
//!    `read` only with workspace `none`; `code` only in write-only mode (workspace `bundle`,
//!    `baseReady`), and only once [`BUNDLE_JOBS_BUILT`]; a company-only runner only when the
//!    board says `sameCompany`;
//! 4. its type is one this runner takes;
//! 5. its product (when it names one) is offered here and not at a usage limit; a task without
//!    a product takes any offered product;
//! 6. its workspace: `local` (or none given): its repository is on this computer (a
//!    task that names no repository is not taken). `git`: its repository is **exactly** the URL
//!    of a `[[remote]]` entry of the settings after the runner's own check of the value
//!    ([`super::remote::check_git_remote`]), its base ref (if any) is well formed, and git here
//!    is new enough; a local checkout of the same repository is never used for it. `fork`: the
//!    same, but only by an entry with a `push_url`, which in turn takes no `git` task. `none`:
//!    taken unless the settings turn it off (`none_workspace = false`); it names
//!    no repository (one that does is refused) and is worked in an empty private directory
//!    with no shell. Anything else: not taken.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::Value;

use super::settings::Repo;

/// The safety rule's name, as it appears in reasons.
pub const OWN_TASKS_ONLY: &str = "own-tasks-only";

/// Whether the runner can execute a `bundle` (write-only) job
/// (`job.rs` runs the job: `prepare_bundle`, `finish_bundle`). While false,
/// another account's `code` task is skipped ("write-only jobs are not built yet") and presence
/// declares neither `writeOnly` nor the class `code`.
pub const BUNDLE_JOBS_BUILT: bool = true;

/// A task as the board answers it (only what matching reads).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskView {
    pub team: String,
    pub seq: i64,
    pub state: String,
    /// Open but waiting on dependencies (`waiting`, `waitingOn`).
    pub waiting_on: Vec<i64>,
    pub waiting: bool,
    pub kind: String,
    pub product: Option<String>,
    pub repository: Option<String>,
    /// The issuing account's uid.
    pub issuer: Option<String>,
    /// `local`, `git`, `none` or anything the board sent (None: absent, `local`).
    pub workspace: Option<String>,
    pub base_ref: Option<String>,
    /// `own` or `any` (None: absent, `own`).
    pub scope: Option<String>,
    /// `read`, `code` or `secrets` (None: absent, `code`).
    pub capability: Option<String>,
    /// A `bundle` task's base is stored (false when absent).
    pub base_ready: bool,
    /// Another account's task is of the same company (None: not said).
    pub same_company: Option<bool>,
    /// The task's `needsReview` (None: not said). Another account's
    /// bundle task without review is refused at the claim (`review_required`).
    pub needs_review: Option<bool>,
}

/// Why another account's bundle task without review is skipped (the
/// server refuses its claim with `review_required`).
pub const NO_REVIEW_SKIP: &str =
    "a bundle task without review (the server refuses other accounts' claims until its issuer sets review)";

impl TaskView {
    /// From a task object of the board API (`tasks[]` or `task`). None when it has no number.
    pub fn from_json(team: &str, t: &Value) -> Option<TaskView> {
        let s = |k: &str| t.get(k).and_then(Value::as_str).map(String::from);
        Some(TaskView {
            team: team.to_string(),
            seq: t.get("seq")?.as_i64()?,
            state: s("state").unwrap_or_default(),
            waiting_on: t
                .get("waitingOn")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_i64).take(64).collect())
                .unwrap_or_default(),
            waiting: t.get("waiting").and_then(Value::as_bool).unwrap_or(false),
            kind: s("type").unwrap_or_else(|| "other".into()),
            product: s("product").filter(|p| !p.is_empty()),
            repository: s("repository").filter(|r| !r.is_empty()),
            issuer: s("issuer"),
            workspace: s("workspace").filter(|w| !w.is_empty()),
            base_ref: s("baseRef").filter(|b| !b.is_empty()),
            scope: s("scope").filter(|v| !v.is_empty()),
            capability: s("capability").filter(|v| !v.is_empty()),
            base_ready: t.get("baseReady").and_then(Value::as_bool).unwrap_or(false),
            same_company: t.get("sameCompany").and_then(Value::as_bool),
            needs_review: t.get("needsReview").and_then(Value::as_bool),
        })
    }
}

/// What this runner serves now.
#[derive(Debug, Clone)]
pub struct Serves {
    /// This runner's account uid.
    pub account: String,
    pub types: BTreeSet<String>,
    pub products: BTreeSet<String>,
    /// Products at a usage limit now.
    pub limited: BTreeSet<String>,
    pub repositories: Vec<Repo>,
    /// The remotes `git` and `fork` tasks may name, and whether git here serves them at all
    /// (new enough: [`super::remote::MIN_GIT`]).
    pub remotes: Vec<super::remote::RemoteEntry>,
    pub git_ok: bool,
    /// Tasks whose workspace is `none` are taken (`none_workspace`).
    pub none_ok: bool,
}

/// Why a task is not taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skip {
    NotOpen(String),
    WaitingOn(Vec<i64>),
    /// [`OWN_TASKS_ONLY`].
    NotOwnTask,
    TypeNotServed(String),
    ProductNotServed(String),
    ProductLimited(String),
    NoProductAvailable,
    NoRepositoryNamed,
    RepositoryNotHere(String),
    /// A `git` or `fork` task whose repository fails the runner's own check.
    RemoteRefused(String),
    /// A `git` task whose remote is not in the settings' allowlist (exact URL).
    RemoteNotAllowed(String),
    /// A `fork` task whose repository is no entry's `url` (exact URL).
    ForkNotAllowed(String),
    /// A `git` task whose remote is listed, by an entry that serves `fork` tasks (`push_url`).
    RemoteIsFork(String),
    /// A `fork` task whose remote is listed, by an entry that serves `git` tasks.
    RemoteNotFork(String),
    /// The remote's entry names products and none of them is available.
    ProductNotForRemote(String),
    BadBaseRef(String),
    /// git on this computer is older than [`super::remote::MIN_GIT`].
    GitTooOld,
    /// A workspace kind this runner does not know.
    WorkspaceNotServed(String),
    /// A `none` task, and the settings turn these off (`none_workspace = false`).
    NoneTurnedOff,
    /// A `none` task that names a repository (the board refuses that; checked
    /// again here).
    NoneWithRepository,
    /// Another account's task, and this runner takes none now for a reason
    /// other than its settings (plan kind, platform, server): the reason.
    ForeignRefused(String),
    /// Another account's task that this runner's rules do not take: why.
    Foreign(ForeignSkip),
}

/// Why this runner's rules do not take another account's task ([`decide_foreign`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForeignSkip {
    /// Its scope (`own` when absent) is not `any`.
    Scope(String),
    /// Company-only, and the board says it is of another company.
    OtherCompany,
    /// Company-only, and the board does not say.
    CompanyNotSaid,
    Secrets,
    ReadNotAccepted,
    /// Its class is `read` and its workspace is not `none`.
    ReadWorkspace(String),
    CodeNotBuilt,
    CodeNotAccepted,
    /// Its class is `code` and its workspace is not `bundle`.
    CodeWorkspace(String),
    BaseNotReady,
    /// [`NO_REVIEW_SKIP`].
    NoReview,
    ClassUnknown(String),
}

/// `SkipCode` with every code in `ALL`: one code for each reason in [`Skip`] and
/// [`ForeignSkip`].
macro_rules! skip_codes {
    ($($name:ident = $code:literal),* $(,)?) => {
        /// The kind of a [`Skip`], as the status answer names it. The names are read by other
        /// versions and by programs: they do not change.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum SkipCode { $($name),* }

        impl SkipCode {
            pub const ALL: &[SkipCode] = &[$(SkipCode::$name),*];

            pub fn name(self) -> &'static str {
                match self { $(SkipCode::$name => $code),* }
            }

            /// None: a code of another version.
            pub fn from_name(name: &str) -> Option<SkipCode> {
                match name {
                    $($code => Some(SkipCode::$name),)*
                    _ => None,
                }
            }
        }
    };
}

skip_codes! {
    NotOpen = "not_open",
    WaitingOn = "waiting_on",
    NotOwnTask = "not_own_task",
    TypeNotServed = "type_not_served",
    ProductNotServed = "product_not_served",
    ProductLimited = "product_limited",
    NoProductAvailable = "no_product_available",
    NoRepositoryNamed = "no_repository_named",
    RepositoryNotHere = "repository_not_here",
    RemoteRefused = "remote_refused",
    RemoteNotAllowed = "remote_not_allowed",
    ForkNotAllowed = "fork_not_allowed",
    RemoteIsFork = "remote_is_fork",
    RemoteNotFork = "remote_not_fork",
    ProductNotForRemote = "product_not_for_remote",
    BadBaseRef = "bad_base_ref",
    GitTooOld = "git_too_old",
    WorkspaceNotServed = "workspace_not_served",
    NoneTurnedOff = "none_turned_off",
    NoneWithRepository = "none_with_repository",
    ForeignRefused = "foreign_refused",
    ForeignScope = "foreign_scope",
    ForeignOtherCompany = "foreign_other_company",
    ForeignCompanyNotSaid = "foreign_company_not_said",
    ForeignSecrets = "foreign_secrets",
    ForeignReadNotAccepted = "foreign_read_not_accepted",
    ForeignReadWorkspace = "foreign_read_workspace",
    ForeignCodeNotBuilt = "foreign_code_not_built",
    ForeignCodeNotAccepted = "foreign_code_not_accepted",
    ForeignCodeWorkspace = "foreign_code_workspace",
    ForeignBaseNotReady = "foreign_base_not_ready",
    ForeignNoReview = "foreign_no_review",
    ForeignClassUnknown = "foreign_class_unknown",
}

/// The most task numbers of [`Skip::WaitingOn`] in the status answer.
const MAX_WAITING_SHOWN: usize = 20;

impl Skip {
    pub fn code(&self) -> SkipCode {
        match self {
            Skip::NotOpen(_) => SkipCode::NotOpen,
            Skip::WaitingOn(_) => SkipCode::WaitingOn,
            Skip::NotOwnTask => SkipCode::NotOwnTask,
            Skip::TypeNotServed(_) => SkipCode::TypeNotServed,
            Skip::ProductNotServed(_) => SkipCode::ProductNotServed,
            Skip::ProductLimited(_) => SkipCode::ProductLimited,
            Skip::NoProductAvailable => SkipCode::NoProductAvailable,
            Skip::NoRepositoryNamed => SkipCode::NoRepositoryNamed,
            Skip::RepositoryNotHere(_) => SkipCode::RepositoryNotHere,
            Skip::RemoteRefused(_) => SkipCode::RemoteRefused,
            Skip::RemoteNotAllowed(_) => SkipCode::RemoteNotAllowed,
            Skip::ForkNotAllowed(_) => SkipCode::ForkNotAllowed,
            Skip::RemoteIsFork(_) => SkipCode::RemoteIsFork,
            Skip::RemoteNotFork(_) => SkipCode::RemoteNotFork,
            Skip::ProductNotForRemote(_) => SkipCode::ProductNotForRemote,
            Skip::BadBaseRef(_) => SkipCode::BadBaseRef,
            Skip::GitTooOld => SkipCode::GitTooOld,
            Skip::WorkspaceNotServed(_) => SkipCode::WorkspaceNotServed,
            Skip::NoneTurnedOff => SkipCode::NoneTurnedOff,
            Skip::NoneWithRepository => SkipCode::NoneWithRepository,
            Skip::ForeignRefused(_) => SkipCode::ForeignRefused,
            Skip::Foreign(f) => match f {
                ForeignSkip::Scope(_) => SkipCode::ForeignScope,
                ForeignSkip::OtherCompany => SkipCode::ForeignOtherCompany,
                ForeignSkip::CompanyNotSaid => SkipCode::ForeignCompanyNotSaid,
                ForeignSkip::Secrets => SkipCode::ForeignSecrets,
                ForeignSkip::ReadNotAccepted => SkipCode::ForeignReadNotAccepted,
                ForeignSkip::ReadWorkspace(_) => SkipCode::ForeignReadWorkspace,
                ForeignSkip::CodeNotBuilt => SkipCode::ForeignCodeNotBuilt,
                ForeignSkip::CodeNotAccepted => SkipCode::ForeignCodeNotAccepted,
                ForeignSkip::CodeWorkspace(_) => SkipCode::ForeignCodeWorkspace,
                ForeignSkip::BaseNotReady => SkipCode::ForeignBaseNotReady,
                ForeignSkip::NoReview => SkipCode::ForeignNoReview,
                ForeignSkip::ClassUnknown(_) => SkipCode::ForeignClassUnknown,
            },
        }
    }

    /// The one value the reason is about, for the status answer: without control characters
    /// and at most 80 characters. A repository that holds what looks like a credential has
    /// none, nor has a reason whose own text is English prose.
    pub fn value(&self) -> Option<String> {
        let v = match self {
            Skip::NotOpen(v)
            | Skip::TypeNotServed(v)
            | Skip::ProductNotServed(v)
            | Skip::ProductLimited(v)
            | Skip::WorkspaceNotServed(v)
            | Skip::Foreign(
                ForeignSkip::Scope(v)
                | ForeignSkip::ReadWorkspace(v)
                | ForeignSkip::CodeWorkspace(v)
                | ForeignSkip::ClassUnknown(v),
            ) => v.clone(),
            Skip::RepositoryNotHere(r)
            | Skip::RemoteNotAllowed(r)
            | Skip::ForkNotAllowed(r)
            | Skip::RemoteIsFork(r)
            | Skip::RemoteNotFork(r)
            | Skip::ProductNotForRemote(r) => {
                // Checked as it came and as it is shown: cleaning must not join a credential.
                super::settings::check_remote(r).ok()?;
                let shown = crate::login::clean(r);
                super::settings::check_remote(&shown).ok()?;
                shown
            }
            Skip::GitTooOld => {
                let (major, minor) = super::remote::MIN_GIT;
                format!("{major}.{minor}")
            }
            Skip::WaitingOn(_)
            | Skip::NotOwnTask
            | Skip::NoProductAvailable
            | Skip::NoRepositoryNamed
            | Skip::RemoteRefused(_)
            | Skip::BadBaseRef(_)
            | Skip::NoneTurnedOff
            | Skip::NoneWithRepository
            | Skip::ForeignRefused(_)
            | Skip::Foreign(
                ForeignSkip::OtherCompany
                | ForeignSkip::CompanyNotSaid
                | ForeignSkip::Secrets
                | ForeignSkip::ReadNotAccepted
                | ForeignSkip::CodeNotBuilt
                | ForeignSkip::CodeNotAccepted
                | ForeignSkip::BaseNotReady
                | ForeignSkip::NoReview,
            ) => return None,
        };
        let v = crate::login::clean(&v);
        Some(match v.char_indices().nth(MAX_SHOWN) {
            None => v,
            Some(_) => v.chars().take(MAX_SHOWN - 1).chain(['…']).collect(),
        })
    }

    /// The numbers of the tasks it waits on (the first [`MAX_WAITING_SHOWN`]).
    pub fn waiting_on(&self) -> Vec<i64> {
        match self {
            Skip::WaitingOn(n) => n.iter().copied().take(MAX_WAITING_SHOWN).collect(),
            _ => Vec::new(),
        }
    }
}

/// The most characters of a value from the board that are shown.
const MAX_SHOWN: usize = 80;

/// A value from the board for a local log line: at most 80 characters, escaped.
pub(super) fn shown(v: &str) -> String {
    let s: String = v.chars().take(MAX_SHOWN).collect();
    let more = v.chars().count() > MAX_SHOWN;
    format!("{:?}{}", s, if more { "…" } else { "" })
}

impl std::fmt::Display for ForeignSkip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ForeignSkip::Scope(s) => write!(
                f,
                "its scope is {} (only its issuer's runners take it)",
                shown(s)
            ),
            ForeignSkip::OtherCompany => {
                write!(f, "not the same company (this runner takes same-company tasks only)")
            }
            ForeignSkip::CompanyNotSaid => write!(
                f,
                "the board did not mark it as the same company (this runner takes same-company tasks only)"
            ),
            ForeignSkip::Secrets => {
                write!(f, "class secrets is never taken for another account")
            }
            ForeignSkip::ReadNotAccepted => {
                write!(f, "class read is not accepted here ([accept] classes)")
            }
            ForeignSkip::ReadWorkspace(w) => write!(
                f,
                "its class is read: taken only with workspace none, not {}",
                shown(w)
            ),
            ForeignSkip::CodeNotBuilt => write!(f, "write-only jobs are not built yet"),
            ForeignSkip::CodeNotAccepted => {
                write!(f, "class code is not accepted here ([accept] classes)")
            }
            ForeignSkip::CodeWorkspace(w) => write!(
                f,
                "its class is code: taken only in write-only mode (workspace bundle), not {}",
                shown(w)
            ),
            ForeignSkip::BaseNotReady => {
                write!(f, "its base is not stored on the board yet (baseReady false)")
            }
            ForeignSkip::NoReview => f.write_str(NO_REVIEW_SKIP),
            ForeignSkip::ClassUnknown(c) => write!(f, "class {} is not known here", shown(c)),
        }
    }
}

impl std::fmt::Display for Skip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Skip::NotOpen(s) => write!(f, "it is {s}, not open"),
            Skip::WaitingOn(n) => write!(
                f,
                "it waits on {}",
                n.iter()
                    .map(|n| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Skip::NotOwnTask => write!(
                f,
                "{OWN_TASKS_ONLY}: another account issued it and this runner takes no other account's tasks ([accept] scope = \"own\")"
            ),
            Skip::ForeignRefused(why) => {
                write!(f, "{OWN_TASKS_ONLY}: another account issued it: {why}")
            }
            Skip::Foreign(why) => write!(f, "another account issued it: {why}"),
            Skip::TypeNotServed(t) => write!(f, "type {t} is not served here"),
            Skip::ProductNotServed(p) => write!(f, "product {p} is not offered here"),
            Skip::ProductLimited(p) => write!(f, "product {p} is at its usage limit"),
            Skip::NoProductAvailable => write!(f, "no product is available here"),
            Skip::NoRepositoryNamed => write!(
                f,
                "its workspace is local but it names no repository; post it with a repository this runner lists under [[repositories]] in its settings, or with workspace none if it needs no files"
            ),
            Skip::RepositoryNotHere(r) => write!(f, "repository {r} is not on this computer"),
            Skip::RemoteRefused(r) => write!(
                f,
                "a git or fork workspace whose remote is refused here: {r}"
            ),
            Skip::RemoteNotAllowed(r) => write!(
                f,
                "a git workspace for {}, which is not a [[remote]] of this runner's settings (exact URL)",
                shown(r)
            ),
            Skip::ForkNotAllowed(r) => write!(
                f,
                "a fork workspace for {}, which is not the url of a [[remote]] of this runner's settings (exact URL)",
                shown(r)
            ),
            Skip::RemoteIsFork(r) => write!(
                f,
                "a git workspace for {}, whose [[remote]] entry has a push_url: it serves fork workspaces only",
                shown(r)
            ),
            Skip::RemoteNotFork(r) => write!(
                f,
                "a fork workspace for {}, whose [[remote]] entry has no push_url: it serves git workspaces only",
                shown(r)
            ),
            Skip::ProductNotForRemote(r) => {
                write!(f, "no product the [[remote]] entry {r} allows is available")
            }
            Skip::BadBaseRef(e) => write!(f, "its base ref is refused: {e}"),
            Skip::GitTooOld => write!(
                f,
                "git on this computer is older than {}.{} (needed for git and fork workspaces)",
                super::remote::MIN_GIT.0,
                super::remote::MIN_GIT.1
            ),
            Skip::WorkspaceNotServed(w) => {
                write!(f, "workspace {} is not served here", shown(w))
            }
            Skip::NoneTurnedOff => write!(
                f,
                "workspace \"none\" (turned off: none_workspace = false) is not served here"
            ),
            Skip::NoneWithRepository => {
                write!(f, "a none workspace that names a repository is refused")
            }
        }
    }
}

/// A task this runner would take, and with what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Take {
    pub product: String,
    pub repository: String,
    pub path: PathBuf,
    /// The repository's permission entry from the settings.
    pub policy: super::profile::Policy,
    /// A `git` workspace (the allowlist entry and the checked base ref); None: a
    /// worktree of the local checkout at `path`. With a remote, `path` is empty until the run
    /// sets it to the mirror.
    pub remote: Option<GitTake>,
    /// The task's workspace kind (`none`: no repository, `path` and `repository`
    /// are empty, `policy` is the empty one: no shell).
    pub workspace: Workspace,
    /// Another account issued it (never a `[[remote]]`, never an approval).
    pub foreign: bool,
}

/// The workspace a taken task is worked in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workspace {
    /// A worktree of a repository checkout on this computer (`local` or absent).
    Local,
    /// A worktree of the runner's mirror of an allowlisted remote.
    Git,
    /// As `Git`, but pushed only to the entry's `push_url`
    /// ([`super::remote::RemoteEntry::push_url`]), never to the task's repository.
    Fork,
    /// An empty private directory; no repository, no shell, the result is text.
    None,
    /// Another account's code task in write-only mode: its base comes as a
    /// bundle from the board, the result goes back as one. Never taken
    /// while [`BUNDLE_JOBS_BUILT`] is false.
    Bundle,
}

impl Workspace {
    /// The board's word for it.
    pub fn name(self) -> &'static str {
        match self {
            Workspace::Local => "local",
            Workspace::Git => "git",
            Workspace::Fork => "fork",
            Workspace::None => "none",
            Workspace::Bundle => "bundle",
        }
    }
}

/// What a `git` or `fork` task is worked from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitTake {
    pub entry: super::remote::RemoteEntry,
    pub base_ref: Option<String>,
}

impl Take {
    /// The one-line reason (no board text: product and repository are checked names).
    pub fn reason(&self, kind: &str) -> String {
        let by = if self.foreign {
            "issued by another account"
        } else {
            "issued by this account"
        };
        match self.workspace {
            Workspace::None => format!(
                "{kind} task, product {}, workspace none: an empty private directory, no shell ({by})",
                self.product
            ),
            Workspace::Bundle => format!(
                "{kind} task, product {}, workspace bundle: write-only, no shell ({by})",
                self.product
            ),
            _ => format!(
                "{kind} task, product {}, repository {} ({by})",
                self.product, self.repository
            ),
        }
    }
}

pub type Decision = Result<Take, Skip>;

/// A repository name or remote reduced for comparison: no scheme, no user, no `.git`, no
/// trailing slash, scp-like `host:path` as `host/path`, lower case.
/// `https://Git.Example.com/Org/Repo.git` and `git@git.example.com:org/repo` are the same.
pub fn normalize_repository(r: &str) -> String {
    let r = r.trim();
    let (rest, had_scheme) = match r.split_once("://") {
        Some((_, after)) => (after, true),
        None => (r, false),
    };
    // Drop a user part before the host.
    let rest = match rest.split_once('/') {
        Some((head, tail)) => {
            let head = head.rsplit_once('@').map(|(_, h)| h).unwrap_or(head);
            format!("{head}/{tail}")
        }
        None => rest
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(rest)
            .to_string(),
    };
    // scp-like `host:org/repo` (no scheme, a colon before the first slash).
    let rest = if !had_scheme {
        match rest.split_once(':') {
            Some((host, path)) if !host.contains('/') => format!("{host}/{path}"),
            _ => rest,
        }
    } else {
        rest
    };
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    rest.trim_end_matches('/').to_ascii_lowercase()
}

/// Whether `task` is one this runner would take, accepting no other account's tasks (see the
/// module notes for the order).
pub fn decide(task: &TaskView, s: &Serves) -> Decision {
    decide_with(task, s, &Foreign::default(), BUNDLE_JOBS_BUILT)
}

/// Whether `task` is one this runner would take with `foreign` accepted;
/// `bundle_jobs_built` is [`BUNDLE_JOBS_BUILT`] (a parameter so tests try both values).
pub fn decide_with(
    task: &TaskView,
    s: &Serves,
    foreign: &Foreign,
    bundle_jobs_built: bool,
) -> Decision {
    if task.state != "open" {
        return Err(Skip::NotOpen(task.state.clone()));
    }
    if task.waiting || !task.waiting_on.is_empty() {
        return Err(Skip::WaitingOn(task.waiting_on.clone()));
    }
    let own = task.issuer.as_deref() == Some(s.account.as_str());
    if !own {
        // A task with no issuer is nobody's to take but its own account's runners.
        if task.issuer.is_none() || !foreign.any() {
            return Err(match &foreign.refused {
                Some(why) if task.issuer.is_some() => Skip::ForeignRefused(why.clone()),
                _ => Skip::NotOwnTask,
            });
        }
    }
    if !s.types.contains(&task.kind) {
        return Err(Skip::TypeNotServed(task.kind.clone()));
    }
    let product = match &task.product {
        Some(p) if !s.products.contains(p) => return Err(Skip::ProductNotServed(p.clone())),
        Some(p) if s.limited.contains(p) => return Err(Skip::ProductLimited(p.clone())),
        Some(p) => p.clone(),
        None => s
            .products
            .iter()
            .find(|p| !s.limited.contains(*p))
            .cloned()
            .ok_or(Skip::NoProductAvailable)?,
    };
    if !own {
        return decide_foreign(task, product, foreign, bundle_jobs_built);
    }
    match task.workspace.as_deref() {
        None | Some("local") => {}
        Some("git") => return decide_git(task, s, product, Workspace::Git),
        Some("fork") => return decide_git(task, s, product, Workspace::Fork),
        Some("none") if s.none_ok => return decide_none(task, product),
        Some("none") => return Err(Skip::NoneTurnedOff),
        Some(w) => return Err(Skip::WorkspaceNotServed(w.to_string())),
    }
    let Some(wanted) = &task.repository else {
        return Err(Skip::NoRepositoryNamed);
    };
    let key = normalize_repository(wanted);
    let repo = s
        .repositories
        .iter()
        .filter(|r| r.available)
        .find(|r| r.names.iter().any(|n| normalize_repository(n) == key))
        .ok_or_else(|| Skip::RepositoryNotHere(wanted.clone()))?;
    Ok(Take {
        product,
        repository: wanted.clone(),
        path: repo.path.clone(),
        policy: repo.policy.clone(),
        remote: None,
        workspace: Workspace::Local,
        foreign: false,
    })
}

/// What this runner takes from other accounts now. The default takes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Foreign {
    /// Another account's `read` task with workspace `none`.
    pub read: bool,
    /// Another account's `code` task in write-only mode (workspace `bundle`).
    pub code: bool,
    /// Only tasks the board marks `sameCompany` (presence `accepts.companyOnly`).
    pub company_only: bool,
    /// Why nothing is taken although the settings opt in (plan kind, platform, server).
    pub refused: Option<String>,
    /// What the settings ask for and is not taken, with why (status only).
    pub notes: Vec<String>,
    /// The caps sent with `accepts` (the server enforces them).
    pub daily_max_tokens: Option<i64>,
    pub daily_max_cost_micros: Option<i64>,
}

impl Foreign {
    /// Takes any other account's task at all.
    pub fn any(&self) -> bool {
        self.read || self.code
    }
}

/// What is taken from other accounts, from `[accept]`, the plan kind (None:
/// not read), whether the server knows the company fields
/// ([`super::presence::SERVER_HAS_COMPANY_FIELDS`]), [`BUNDLE_JOBS_BUILT`] and the platform.
/// Pure.
pub fn foreign_policy(
    a: &super::settings::Accept,
    plan: Option<super::plan::PlanKind>,
    server_has_company: bool,
    bundle_jobs_built: bool,
    windows: bool,
) -> Foreign {
    use super::plan::PlanKind;
    if !a.any {
        return Foreign::default();
    }
    let refused = |why: &str| Foreign {
        refused: Some(why.to_string()),
        ..Foreign::default()
    };
    if windows {
        return refused("other accounts' tasks are not taken on Windows (not verified there)");
    }
    // A plan kind not read counts as consumer. `same_company` changes nothing here.
    let consumer = plan.unwrap_or(PlanKind::Consumer) == PlanKind::Consumer;
    if consumer && a.same_company {
        return refused(SAME_COMPANY_PERSONAL);
    }
    if consumer {
        return refused(
            "consumer plan: other accounts' tasks refused (an API key, cloud credentials or a Team/Enterprise plan may take them)",
        );
    }
    if a.same_company && !server_has_company {
        return refused(
            "same_company: the server cannot offer same-company tasks only yet, so other accounts' tasks are refused",
        );
    }
    let mut notes = Vec::new();
    if a.code && !bundle_jobs_built {
        notes.push("class code: write-only jobs are not built yet".to_string());
    } else if a.code && a.container {
        // Neither taken nor declared (a claim would only be
        // released again).
        notes.push(CONTAINER_NO_CODE.to_string());
    }
    let f = Foreign {
        read: a.read,
        code: a.code && bundle_jobs_built && !a.container,
        company_only: a.same_company,
        refused: None,
        notes,
        daily_max_tokens: a.daily_max_tokens,
        daily_max_cost_micros: a.daily_max_cost_micros,
    };
    if !f.any() {
        let why = if bundle_jobs_built && a.container {
            CONTAINER_NO_CODE
        } else {
            "write-only jobs are not built yet (class code)"
        };
        return Foreign {
            refused: Some(why.into()),
            ..f
        };
    }
    f
}

/// Why a runner on a personal subscription (or one whose sign-in kind could not be read) with
/// `same_company = true` takes no other account's task.
pub const SAME_COMPANY_PERSONAL: &str = "consumer plan: same_company = true has no effect: this setting is not available with a personal subscription, so other accounts' tasks are refused (a sign-in kind that cannot be read counts as a personal subscription)";

/// Why a container runner takes no other account's code task.
pub const CONTAINER_NO_CODE: &str =
    "class code: write-only jobs do not run in a container ([isolation] mode = \"container\")";

/// Another account's task, after its type and product matched: its scope,
/// class, workspace and (company-only) the board's `sameCompany` mark. The result is never
/// pushed to a `[[remote]]` (`remote` is None) and the issuer is marked as another account.
pub fn decide_foreign(
    task: &TaskView,
    product: String,
    foreign: &Foreign,
    bundle_jobs_built: bool,
) -> Decision {
    let skip = |why: ForeignSkip| Err(Skip::Foreign(why));
    let scope = task.scope.as_deref().unwrap_or("own");
    if scope != "any" {
        return skip(ForeignSkip::Scope(scope.to_string()));
    }
    if foreign.company_only && task.same_company != Some(true) {
        return skip(match task.same_company {
            Some(false) => ForeignSkip::OtherCompany,
            _ => ForeignSkip::CompanyNotSaid,
        });
    }
    let workspace = task.workspace.as_deref().unwrap_or("local");
    match task.capability.as_deref().unwrap_or("code") {
        "secrets" => skip(ForeignSkip::Secrets),
        "read" if !foreign.read => skip(ForeignSkip::ReadNotAccepted),
        "read" if workspace == "none" => {
            decide_none(task, product).map(|t| Take { foreign: true, ..t })
        }
        "read" => skip(ForeignSkip::ReadWorkspace(workspace.to_string())),
        "code" if !bundle_jobs_built => skip(ForeignSkip::CodeNotBuilt),
        "code" if !foreign.code => skip(ForeignSkip::CodeNotAccepted),
        "code" if workspace != "bundle" => skip(ForeignSkip::CodeWorkspace(workspace.to_string())),
        "code" if !task.base_ready => skip(ForeignSkip::BaseNotReady),
        "code" if task.needs_review == Some(false) => skip(ForeignSkip::NoReview),
        "code" => Ok(Take {
            product,
            repository: String::new(),
            path: PathBuf::new(),
            policy: super::profile::Policy::default(),
            remote: None,
            workspace: Workspace::Bundle,
            foreign: true,
        }),
        c => skip(ForeignSkip::ClassUnknown(c.to_string())),
    }
}

/// A `none` task: no repository, no path, the empty permission entry (no commands,
/// no network, nothing more readable): the profile has no shell.
fn decide_none(task: &TaskView, product: String) -> Decision {
    if task.repository.is_some() || task.base_ref.is_some() {
        return Err(Skip::NoneWithRepository);
    }
    Ok(Take {
        product,
        repository: String::new(),
        path: PathBuf::new(),
        policy: super::profile::Policy::default(),
        remote: None,
        workspace: Workspace::None,
        foreign: false,
    })
}

/// A `git` or `fork` task (`kind`): the remote checked again here (the board's check is a first
/// line only), then matched with the allowlist by exact string; never a local checkout. An
/// entry with a `push_url` serves only `fork` tasks, one without only `git` tasks.
fn decide_git(task: &TaskView, s: &Serves, product: String, kind: Workspace) -> Decision {
    let fork = kind == Workspace::Fork;
    let Some(wanted) = &task.repository else {
        return Err(Skip::NoRepositoryNamed);
    };
    if !s.git_ok {
        return Err(Skip::GitTooOld);
    }
    let url = super::remote::check_git_remote(wanted)
        .map_err(|e| Skip::RemoteRefused(format!("{}: {e}", shown(wanted))))?;
    let entry = s
        .remotes
        .iter()
        .find(|e| e.url == url)
        .ok_or_else(|| match fork {
            true => Skip::ForkNotAllowed(wanted.clone()),
            false => Skip::RemoteNotAllowed(wanted.clone()),
        })?;
    match (fork, entry.is_fork()) {
        (true, false) => return Err(Skip::RemoteNotFork(wanted.clone())),
        (false, true) => return Err(Skip::RemoteIsFork(wanted.clone())),
        _ => {}
    }
    // The entry's own rule again (internal hosts need `allow_internal`).
    super::remote::check_entry_url(&entry.url, entry.allow_internal)
        .map_err(|e| Skip::RemoteRefused(format!("{}: {e}", shown(wanted))))?;
    if let Some(p) = &entry.push_url {
        super::remote::check_entry_url(p, entry.allow_internal)
            .map_err(|e| Skip::RemoteRefused(format!("{}: push_url: {e}", shown(wanted))))?;
    }
    let product = if entry.products.is_empty() || entry.products.contains(&product) {
        product
    } else if task.product.is_some() {
        return Err(Skip::ProductNotForRemote(entry.url.clone()));
    } else {
        entry
            .products
            .iter()
            .find(|p| s.products.contains(*p) && !s.limited.contains(*p))
            .cloned()
            .ok_or_else(|| Skip::ProductNotForRemote(entry.url.clone()))?
    };
    let base_ref = match &task.base_ref {
        None => None,
        Some(b) => {
            super::remote::base_refspec(Some(b))
                .map_err(|e| Skip::BadBaseRef(format!("{}: {e}", shown(b))))?;
            Some(b.clone())
        }
    };
    Ok(Take {
        product,
        repository: entry.url.clone(),
        path: PathBuf::new(),
        policy: entry.policy.clone(),
        remote: Some(GitTake {
            entry: entry.clone(),
            base_ref,
        }),
        workspace: kind,
        foreign: false,
    })
}

/// One [`Skip`] of every [`SkipCode`], in the order of [`SkipCode::ALL`], with its log text.
#[cfg(test)]
pub(crate) fn one_of_each() -> Vec<(Skip, &'static str)> {
    let s = |v: &str| v.to_string();
    let url = || "https://git.example.com/o/r.git".to_string();
    vec![
        (Skip::NotOpen(s("claimed")), "it is claimed, not open"),
        (Skip::WaitingOn(vec![4, 7]), "it waits on #4, #7"),
        (Skip::NotOwnTask, "own-tasks-only: another account issued it and this runner takes no other account's tasks ([accept] scope = \"own\")"),
        (Skip::TypeNotServed(s("other")), "type other is not served here"),
        (Skip::ProductNotServed(s("gemini")), "product gemini is not offered here"),
        (Skip::ProductLimited(s("claude")), "product claude is at its usage limit"),
        (Skip::NoProductAvailable, "no product is available here"),
        (Skip::NoRepositoryNamed, "its workspace is local but it names no repository; post it with a repository this runner lists under [[repositories]] in its settings, or with workspace none if it needs no files"),
        (Skip::RepositoryNotHere(s("elsewhere")), "repository elsewhere is not on this computer"),
        (Skip::RemoteRefused(s("\"file:///x\": why")), "a git or fork workspace whose remote is refused here: \"file:///x\": why"),
        (Skip::RemoteNotAllowed(url()), "a git workspace for \"https://git.example.com/o/r.git\", which is not a [[remote]] of this runner's settings (exact URL)"),
        (Skip::ForkNotAllowed(url()), "a fork workspace for \"https://git.example.com/o/r.git\", which is not the url of a [[remote]] of this runner's settings (exact URL)"),
        (Skip::RemoteIsFork(url()), "a git workspace for \"https://git.example.com/o/r.git\", whose [[remote]] entry has a push_url: it serves fork workspaces only"),
        (Skip::RemoteNotFork(url()), "a fork workspace for \"https://git.example.com/o/r.git\", whose [[remote]] entry has no push_url: it serves git workspaces only"),
        (Skip::ProductNotForRemote(url()), "no product the [[remote]] entry https://git.example.com/o/r.git allows is available"),
        (Skip::BadBaseRef(s("\"-x\": why")), "its base ref is refused: \"-x\": why"),
        (Skip::GitTooOld, "git on this computer is older than 2.40 (needed for git and fork workspaces)"),
        (Skip::WorkspaceNotServed(s("s3")), "workspace \"s3\" is not served here"),
        (Skip::NoneTurnedOff, "workspace \"none\" (turned off: none_workspace = false) is not served here"),
        (Skip::NoneWithRepository, "a none workspace that names a repository is refused"),
        (Skip::ForeignRefused(s("consumer plan")), "own-tasks-only: another account issued it: consumer plan"),
        (Skip::Foreign(ForeignSkip::Scope(s("own"))), "another account issued it: its scope is \"own\" (only its issuer's runners take it)"),
        (Skip::Foreign(ForeignSkip::OtherCompany), "another account issued it: not the same company (this runner takes same-company tasks only)"),
        (Skip::Foreign(ForeignSkip::CompanyNotSaid), "another account issued it: the board did not mark it as the same company (this runner takes same-company tasks only)"),
        (Skip::Foreign(ForeignSkip::Secrets), "another account issued it: class secrets is never taken for another account"),
        (Skip::Foreign(ForeignSkip::ReadNotAccepted), "another account issued it: class read is not accepted here ([accept] classes)"),
        (Skip::Foreign(ForeignSkip::ReadWorkspace(s("git"))), "another account issued it: its class is read: taken only with workspace none, not \"git\""),
        (Skip::Foreign(ForeignSkip::CodeNotBuilt), "another account issued it: write-only jobs are not built yet"),
        (Skip::Foreign(ForeignSkip::CodeNotAccepted), "another account issued it: class code is not accepted here ([accept] classes)"),
        (Skip::Foreign(ForeignSkip::CodeWorkspace(s("git"))), "another account issued it: its class is code: taken only in write-only mode (workspace bundle), not \"git\""),
        (Skip::Foreign(ForeignSkip::BaseNotReady), "another account issued it: its base is not stored on the board yet (baseReady false)"),
        (Skip::Foreign(ForeignSkip::NoReview), "another account issued it: a bundle task without review (the server refuses other accounts' claims until its issuer sets review)"),
        (Skip::Foreign(ForeignSkip::ClassUnknown(s("admin"))), "another account issued it: class \"admin\" is not known here"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    impl ForeignSkip {
        /// Whether its log text has `s` in it.
        fn contains(&self, s: &str) -> bool {
            self.to_string().contains(s)
        }
    }

    #[test]
    fn every_reason_has_a_code_of_its_own_and_its_log_text() {
        let each = one_of_each();
        let codes: Vec<SkipCode> = each.iter().map(|(s, _)| s.code()).collect();
        assert_eq!(codes, SkipCode::ALL);
        for (skip, log) in &each {
            assert_eq!(skip.to_string(), *log);
            let name = skip.code().name();
            assert_eq!(SkipCode::from_name(name), Some(skip.code()));
            assert!(
                name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{name}"
            );
        }
        assert_eq!(SkipCode::from_name("NotOpen"), None);
    }

    /// What the status answer holds of a board's value: no control characters, no long text,
    /// nothing that looks like a credential.
    #[test]
    fn the_value_of_a_reason_is_cleaned_and_short() {
        let value = |v: &str| Skip::TypeNotServed(v.into()).value().unwrap();
        assert_eq!(value("a\u{1b}[2J\nb\u{202e}"), "a[2Jb");
        assert_eq!(value(&"é".repeat(80)), "é".repeat(80));
        let long = value(&"é".repeat(5000));
        assert_eq!(long.chars().count(), 80);
        assert!(long.ends_with('…'));
        for r in [
            "https://ada:hunter2@git.example.com/o/r.git",
            "https://git.example.com/o/r.git?token=hunter2",
        ] {
            assert_eq!(Skip::RepositoryNotHere(r.into()).value(), None, "{r}");
        }
        // Their own words are English prose, and may quote a refused value.
        assert_eq!(Skip::RemoteRefused("why".into()).value(), None);
        assert_eq!(Skip::BadBaseRef("why".into()).value(), None);
        assert_eq!(Skip::ForeignRefused("why".into()).value(), None);
        assert_eq!(Skip::GitTooOld.value().as_deref(), Some("2.40"));
        let many = Skip::WaitingOn((1..=64).collect());
        assert_eq!(many.waiting_on(), (1..=20).collect::<Vec<i64>>());
        assert!(Skip::NotOwnTask.waiting_on().is_empty());
    }

    const ME: &str = "0190aaaa-0000-7000-8000-000000000001";
    const OTHER: &str = "0190bbbb-0000-7000-8000-000000000002";

    fn serves() -> Serves {
        Serves {
            account: ME.into(),
            types: ["implement".to_string(), "test".to_string()].into(),
            products: ["claude".to_string(), "codex".to_string()].into(),
            limited: BTreeSet::new(),
            repositories: vec![
                Repo {
                    names: vec![
                        "example-repo".into(),
                        "https://git.example.com/example-org/example-repo.git".into(),
                    ],
                    path: "/src/example-repo".into(),
                    available: true,
                    policy: Default::default(),
                },
                Repo {
                    names: vec!["gone".into()],
                    path: "/src/gone".into(),
                    available: false,
                    policy: Default::default(),
                },
            ],
            remotes: vec![super::super::remote::RemoteEntry {
                url: REMOTE.into(),
                name: None,
                push: true,
                products: BTreeSet::new(),
                allow_internal: false,
                policy: Default::default(),
                bundle: false,
                bundle_refs: None,
                check: None,
                scans: true,
                test_path: None,
                push_url: None,
                test_push_path: None,
            }],
            git_ok: true,
            // Off here, so `none` stays refused in the workspace table; the test of
            // `none` tasks turns it on.
            none_ok: false,
        }
    }

    const REMOTE: &str = "https://git.example.com/example-org/example-repo.git";

    fn git_task(repo: &str) -> TaskView {
        TaskView {
            workspace: Some("git".into()),
            repository: Some(repo.into()),
            ..task()
        }
    }

    #[test]
    fn a_git_task_is_taken_only_for_an_allowlisted_remote_never_from_a_local_checkout() {
        let s = serves();
        // The same repository is a local checkout here too: the git task still gets the mirror.
        let t = decide(&git_task(REMOTE), &s).unwrap();
        assert_eq!(t.path, PathBuf::new());
        let g = t.remote.unwrap();
        assert_eq!(g.entry.url, REMOTE);
        assert_eq!(g.base_ref, None);
        assert_eq!(t.repository, REMOTE);
        let mut bt = git_task(REMOTE);
        bt.base_ref = Some("release/1.0".into());
        assert_eq!(
            decide(&bt, &s).unwrap().remote.unwrap().base_ref.as_deref(),
            Some("release/1.0")
        );
        // Other spellings of the same remote, short names and local paths: not allowlisted.
        for r in [
            "https://Git.Example.com/example-org/example-repo.git",
            "https://git.example.com/example-org/example-repo",
            "git@git.example.com:example-org/example-repo.git",
            "example-repo",
        ] {
            let d = decide(&git_task(r), &s);
            assert!(
                matches!(
                    d,
                    Err(Skip::RemoteNotAllowed(_)) | Err(Skip::RemoteRefused(_))
                ),
                "{r}: {d:?}"
            );
        }
        // Local and absent workspaces keep matching the checkout.
        let mut lt = task();
        lt.workspace = Some("local".into());
        assert_eq!(decide(&lt, &s).unwrap().remote, None);
        // `none` and unknown kinds are not taken; git too old: none taken.
        for w in ["none", "GIT", "s3"] {
            let mut t = git_task(REMOTE);
            t.workspace = Some(w.into());
            assert!(
                matches!(
                    decide(&t, &s),
                    Err(Skip::WorkspaceNotServed(_) | Skip::NoneTurnedOff)
                ),
                "{w}"
            );
        }
        let mut old = serves();
        old.git_ok = false;
        assert_eq!(decide(&git_task(REMOTE), &old), Err(Skip::GitTooOld));
        let mut nr = git_task(REMOTE);
        nr.repository = None;
        assert_eq!(decide(&nr, &s), Err(Skip::NoRepositoryNamed));
    }

    const FORK: &str = "https://git.example.com/me/example-repo.git";

    fn fork_task(repo: &str) -> TaskView {
        TaskView {
            workspace: Some("fork".into()),
            ..git_task(repo)
        }
    }

    /// The one `[[remote]]` entry has a `push_url`.
    fn serves_fork() -> Serves {
        let mut s = serves();
        s.remotes[0].push_url = Some(FORK.into());
        s
    }

    #[test]
    fn a_fork_task_is_taken_only_by_an_entry_with_a_push_url_and_a_git_task_only_without() {
        let (git, fork) = (serves(), serves_fork());
        let mut t = fork_task(REMOTE);
        t.base_ref = Some("release/1.0".into());
        let take = decide(&t, &fork).unwrap();
        assert_eq!(take.workspace, Workspace::Fork);
        assert_eq!(take.workspace.name(), "fork");
        assert_eq!(take.repository, REMOTE);
        assert_eq!(take.path, PathBuf::new());
        let g = take.remote.unwrap();
        assert_eq!(g.entry.push_url.as_deref(), Some(FORK));
        assert_eq!(g.base_ref.as_deref(), Some("release/1.0"));
        let take = decide(&git_task(REMOTE), &git).unwrap();
        assert_eq!(take.workspace, Workspace::Git);

        // Listed, but for the other kind: a reason of its own.
        let e = decide(&fork_task(REMOTE), &git).unwrap_err();
        assert!(matches!(e, Skip::RemoteNotFork(_)), "{e:?}");
        assert_eq!(
            e.to_string(),
            format!("a fork workspace for {REMOTE:?}, whose [[remote]] entry has no push_url: it serves git workspaces only")
        );
        let e = decide(&git_task(REMOTE), &fork).unwrap_err();
        assert!(matches!(e, Skip::RemoteIsFork(_)), "{e:?}");
        assert_eq!(
            e.to_string(),
            format!("a git workspace for {REMOTE:?}, whose [[remote]] entry has a push_url: it serves fork workspaces only")
        );
    }

    #[test]
    fn a_fork_task_follows_the_rules_of_a_git_task() {
        let s = serves_fork();
        // Exact text only: another spelling and the fork's own address are not listed.
        for r in [
            "https://git.example.com/example-org/example-repo",
            "https://Git.Example.com/example-org/example-repo.git",
            "git@git.example.com:example-org/example-repo.git",
            FORK,
        ] {
            let e = decide(&fork_task(r), &s).unwrap_err();
            assert!(matches!(e, Skip::ForkNotAllowed(_)), "{r}: {e:?}");
            assert_eq!(
                e.to_string(),
                format!("a fork workspace for {r:?}, which is not the url of a [[remote]] of this runner's settings (exact URL)")
            );
        }
        assert!(matches!(
            decide(&fork_task("example-repo"), &s),
            Err(Skip::RemoteRefused(_))
        ));
        let mut nr = fork_task(REMOTE);
        nr.repository = None;
        assert_eq!(decide(&nr, &s), Err(Skip::NoRepositoryNamed));
        let mut b = fork_task(REMOTE);
        b.base_ref = Some("--output=/tmp/x".into());
        assert!(matches!(decide(&b, &s), Err(Skip::BadBaseRef(_))));
        let mut old = serves_fork();
        old.git_ok = false;
        assert_eq!(decide(&fork_task(REMOTE), &old), Err(Skip::GitTooOld));
        // The entry's rule holds for the push address at the match as well.
        for p in ["https://localhost/me/r.git", "--upload-pack=x"] {
            let mut s = serves_fork();
            s.remotes[0].push_url = Some(p.into());
            assert!(
                matches!(decide(&fork_task(REMOTE), &s), Err(Skip::RemoteRefused(_))),
                "{p}"
            );
        }
    }

    #[test]
    fn another_accounts_fork_task_is_refused_in_every_class() {
        let s = serves_fork();
        let all = Foreign {
            read: true,
            code: true,
            ..Foreign::default()
        };
        for class in [None, Some("read"), Some("code"), Some("secrets"), Some("x")] {
            let mut t = fork_task(REMOTE);
            t.issuer = Some(OTHER.into());
            t.scope = Some("any".into());
            t.capability = class.map(String::from);
            t.base_ready = true;
            t.needs_review = Some(true);
            assert_eq!(decide(&t, &s), Err(Skip::NotOwnTask), "{class:?}");
            let d = decide_with(&t, &s, &all, true);
            assert!(matches!(d, Err(Skip::Foreign(_))), "{class:?}: {d:?}");
        }
    }

    #[test]
    fn a_none_task_is_taken_without_a_repository_unless_turned_off() {
        let mut s = serves();
        s.none_ok = true;
        s.types.insert("research".into());
        let mut t = task();
        t.kind = "research".into();
        t.repository = None;
        t.workspace = Some("none".into());
        let take = decide(&t, &s).unwrap();
        assert_eq!(take.workspace, Workspace::None);
        assert_eq!(take.remote, None);
        assert!(take.repository.is_empty() && take.path.as_os_str().is_empty());
        assert_eq!(take.policy, Default::default(), "no commands: no shell");
        assert!(take.reason("research").contains("workspace none"));
        // Nothing else of the order changes: own tasks only, types, products.
        let mut other = t.clone();
        other.issuer = Some(OTHER.into());
        assert_eq!(decide(&other, &s), Err(Skip::NotOwnTask));
        let mut ty = t.clone();
        ty.kind = "ops".into();
        assert!(matches!(decide(&ty, &s), Err(Skip::TypeNotServed(_))));
        // A `none` task naming a repository or a base ref is refused (the board does too).
        let mut r = t.clone();
        r.repository = Some("example-repo".into());
        assert_eq!(decide(&r, &s), Err(Skip::NoneWithRepository));
        let mut b = t.clone();
        b.base_ref = Some("main".into());
        assert_eq!(decide(&b, &s), Err(Skip::NoneWithRepository));
        // Not git: a computer whose git is too old still takes it.
        s.git_ok = false;
        assert!(decide(&t, &s).is_ok());
        // Turned off: not taken, and the reason says so.
        s.none_ok = false;
        let d = decide(&t, &s);
        assert_eq!(d, Err(Skip::NoneTurnedOff));
        assert!(d
            .unwrap_err()
            .to_string()
            .contains("none_workspace = false"));
        // The other kinds are unchanged.
        let mut lt = task();
        lt.workspace = None;
        assert_eq!(decide(&lt, &s).unwrap().workspace, Workspace::Local);
    }

    #[test]
    fn hostile_board_values_are_refused_before_any_lookup() {
        let mut s = serves();
        // Even an allowlist that (wrongly) held these never lets them reach git.
        let hostile = [
            "--upload-pack=touch /tmp/x",
            "-oProxyCommand=x",
            "ext::sh -c x",
            "fd::3",
            "file:///etc",
            "/etc/passwd",
            "../other",
            "https://h.example/r?x=1",
            "ssh://-oProxyCommand=x/repo",
        ];
        for h in hostile {
            s.remotes.push(super::super::remote::RemoteEntry {
                url: h.into(),
                ..s.remotes[0].clone()
            });
        }
        for h in hostile {
            assert!(
                matches!(decide(&git_task(h), &s), Err(Skip::RemoteRefused(_))),
                "{h}"
            );
        }
        // Internal hosts in an entry without allow_internal: refused at the match as well.
        for h in [
            "https://localhost/o/r.git",
            "https://127.0.0.1/o/r.git",
            "https://0x7f.1/o/r.git",
            "https://2130706433/o/r.git",
            "https://[::1]/o/r.git",
            "https://169.254.169.254/o/r.git",
            "https://metadata.google.internal/o/r.git",
        ] {
            s.remotes.push(super::super::remote::RemoteEntry {
                url: h.into(),
                ..s.remotes[0].clone()
            });
            assert!(
                matches!(decide(&git_task(h), &s), Err(Skip::RemoteRefused(_))),
                "{h}"
            );
        }
        for b in [
            "-x",
            "--output=/tmp/x",
            "a..b",
            "HEAD",
            "main^{tree}",
            "refs/remotes/o/x",
            "a b",
        ] {
            let mut t = git_task(REMOTE);
            t.base_ref = Some(b.into());
            assert!(matches!(decide(&t, &s), Err(Skip::BadBaseRef(_))), "{b}");
        }
    }

    #[test]
    fn a_remotes_products_limit_the_choice() {
        let mut s = serves();
        s.remotes[0].products = ["codex".to_string()].into();
        assert_eq!(decide(&git_task(REMOTE), &s).unwrap().product, "codex");
        let mut t = git_task(REMOTE);
        t.product = Some("claude".into());
        assert!(matches!(decide(&t, &s), Err(Skip::ProductNotForRemote(_))));
        s.limited.insert("codex".into());
        assert!(matches!(
            decide(&git_task(REMOTE), &s),
            Err(Skip::ProductNotForRemote(_))
        ));
    }

    fn task() -> TaskView {
        TaskView {
            team: "example-team".into(),
            seq: 3,
            state: "open".into(),
            waiting_on: vec![],
            waiting: false,
            kind: "implement".into(),
            product: None,
            repository: Some("example-repo".into()),
            issuer: Some(ME.into()),
            workspace: None,
            base_ref: None,
            scope: None,
            capability: None,
            base_ready: false,
            same_company: None,
            needs_review: None,
        }
    }

    /// Another account's bundle task whose view says it has no review
    /// is skipped with a fixed reason (the server would refuse the claim with
    /// `review_required`); with review, or not said, it is taken.
    #[test]
    fn a_foreign_bundle_task_without_review_is_skipped() {
        let s = serves();
        let mut t = foreign_task("code", Some("bundle"));
        t.base_ready = true;
        t.needs_review = Some(false);
        assert_eq!(
            decide_with(&t, &s, &open_policy(true), true),
            Err(Skip::Foreign(ForeignSkip::NoReview))
        );
        for r in [Some(true), None] {
            t.needs_review = r;
            assert!(
                decide_with(&t, &s, &open_policy(true), true).is_ok(),
                "{r:?}"
            );
        }
        let v = serde_json::json!({ "seq": 4, "needsReview": false });
        assert_eq!(
            TaskView::from_json("t", &v).unwrap().needs_review,
            Some(false)
        );
        // Own and `read`/none tasks do not look at it.
        let mut own = task();
        own.needs_review = Some(false);
        assert!(decide(&own, &s).is_ok());
    }

    #[test]
    fn an_open_own_task_of_a_served_type_in_a_local_repository_is_taken() {
        let t = decide(&task(), &serves()).unwrap();
        assert_eq!(t.product, "claude");
        assert_eq!(t.path, PathBuf::from("/src/example-repo"));
        assert_eq!(
            t.reason("implement"),
            "implement task, product claude, repository example-repo (issued by this account)"
        );
    }

    #[test]
    fn each_condition_refuses_on_its_own() {
        let s = serves();
        type Change = Box<dyn Fn(&mut TaskView)>;
        let cases: Vec<(Change, Skip)> = vec![
            (
                Box::new(|t| t.state = "claimed".into()),
                Skip::NotOpen("claimed".into()),
            ),
            (
                Box::new(|t| {
                    t.waiting = true;
                    t.waiting_on = vec![1, 2]
                }),
                Skip::WaitingOn(vec![1, 2]),
            ),
            (
                Box::new(|t| t.issuer = Some(OTHER.into())),
                Skip::NotOwnTask,
            ),
            (Box::new(|t| t.issuer = None), Skip::NotOwnTask),
            (
                Box::new(|t| t.kind = "review".into()),
                Skip::TypeNotServed("review".into()),
            ),
            (
                Box::new(|t| t.product = Some("gemini".into())),
                Skip::ProductNotServed("gemini".into()),
            ),
            (Box::new(|t| t.repository = None), Skip::NoRepositoryNamed),
            (
                Box::new(|t| t.repository = Some("other-repo".into())),
                Skip::RepositoryNotHere("other-repo".into()),
            ),
            (
                Box::new(|t| t.repository = Some("gone".into())),
                Skip::RepositoryNotHere("gone".into()),
            ),
        ];
        for (change, want) in cases {
            let mut t = task();
            change(&mut t);
            assert_eq!(decide(&t, &s), Err(want));
        }
    }

    #[test]
    fn the_own_tasks_only_rule_comes_before_everything_but_state() {
        let mut t = task();
        t.issuer = Some(OTHER.into());
        t.kind = "review".into();
        t.repository = None;
        assert_eq!(decide(&t, &serves()), Err(Skip::NotOwnTask));
        assert!(Skip::NotOwnTask.to_string().contains(OWN_TASKS_ONLY));
    }

    #[test]
    fn usage_limits_move_to_another_product_or_refuse() {
        let mut s = serves();
        s.limited.insert("claude".into());
        assert_eq!(decide(&task(), &s).unwrap().product, "codex");
        let mut t = task();
        t.product = Some("claude".into());
        assert_eq!(decide(&t, &s), Err(Skip::ProductLimited("claude".into())));
        s.limited.insert("codex".into());
        assert_eq!(decide(&task(), &s), Err(Skip::NoProductAvailable));
    }

    #[test]
    fn repositories_match_by_name_or_any_spelling_of_the_remote() {
        let s = serves();
        for r in [
            "example-repo",
            "https://git.example.com/example-org/example-repo.git",
            "https://Git.Example.com/example-org/example-repo/",
            "git@git.example.com:example-org/example-repo.git",
            "ssh://git@git.example.com/example-org/example-repo",
        ] {
            let mut t = task();
            t.repository = Some(r.into());
            assert!(decide(&t, &s).is_ok(), "{r}");
        }
        assert_eq!(
            normalize_repository("git@git.example.com:org/repo.git"),
            "git.example.com/org/repo"
        );
    }

    #[test]
    fn a_task_from_the_api_reads_its_fields() {
        let v = serde_json::json!({
            "seq": 7, "state": "open", "waiting": true, "waitingOn": [2],
            "type": "test", "product": null, "repository": "example-repo", "issuer": ME,
            "workspace": "git", "baseRef": "main",
        });
        let t = TaskView::from_json("example-team", &v).unwrap();
        assert_eq!(t.seq, 7);
        assert!(t.waiting);
        assert_eq!(t.waiting_on, vec![2]);
        assert_eq!(t.product, None);
        assert_eq!(t.workspace.as_deref(), Some("git"));
        assert_eq!(t.base_ref.as_deref(), Some("main"));
        assert!(TaskView::from_json("x", &serde_json::json!({})).is_none());
    }

    // ── Other accounts' tasks ──────────────

    use super::super::plan::PlanKind;
    use super::super::settings::Accept;

    fn opt_in(read: bool, code: bool, same_company: bool) -> Accept {
        Accept {
            any: true,
            read,
            code,
            same_company,
            ..Accept::default()
        }
    }

    fn foreign_task(capability: &str, workspace: Option<&str>) -> TaskView {
        TaskView {
            issuer: Some(OTHER.into()),
            scope: Some("any".into()),
            capability: Some(capability.into()),
            workspace: workspace.map(String::from),
            repository: None,
            ..task()
        }
    }

    fn open_policy(built: bool) -> Foreign {
        foreign_policy(
            &opt_in(true, true, false),
            Some(PlanKind::ApiKey),
            false,
            built,
            false,
        )
    }

    #[test]
    fn the_default_refuses_every_foreign_task() {
        let s = serves();
        let none = Foreign::default();
        for built in [false, true] {
            for (c, w) in [
                ("read", Some("none")),
                ("read", None),
                ("code", Some("bundle")),
                ("code", Some("git")),
                ("secrets", Some("none")),
            ] {
                let mut t = foreign_task(c, w);
                t.base_ready = true;
                assert_eq!(
                    decide_with(&t, &s, &none, built),
                    Err(Skip::NotOwnTask),
                    "{c} {w:?}"
                );
                assert_eq!(decide(&t, &s), Err(Skip::NotOwnTask));
            }
        }
        // `[accept]` absent or `scope = "own"`: the default, whatever the plan.
        for plan in [None, Some(PlanKind::ApiKey), Some(PlanKind::Company)] {
            for co in [false, true] {
                assert_eq!(
                    foreign_policy(&Accept::default(), plan, co, true, false),
                    none
                );
            }
        }
        // A task without an issuer is never another account's to take.
        let mut t = foreign_task("read", Some("none"));
        t.issuer = None;
        assert_eq!(
            decide_with(&t, &s, &open_policy(true), true),
            Err(Skip::NotOwnTask)
        );
    }

    /// A container runner neither takes nor declares other
    /// accounts' code tasks (it would claim and release them in a loop); `read` stays.
    #[test]
    fn a_container_runner_takes_and_declares_no_foreign_code_task() {
        let mut a = opt_in(true, true, false);
        a.container = true;
        let f = foreign_policy(&a, Some(PlanKind::ApiKey), true, true, false);
        assert!(f.read && !f.code, "{f:?}");
        assert_eq!(f.notes, vec![CONTAINER_NO_CODE.to_string()]);
        let (acc, _) = super::super::presence::accepts_of(&f, Some(PlanKind::ApiKey), true);
        let acc = acc.unwrap();
        assert_eq!(acc["classes"], serde_json::json!(["read"]), "{acc}");
        assert_ne!(acc["writeOnly"], serde_json::json!(true), "{acc}");
        let mut t = foreign_task("code", Some("bundle"));
        t.base_ready = true;
        assert!(decide_with(&t, &serves(), &f, true).is_err());
        // Code only: nothing is taken, and the reason says why.
        let mut a = opt_in(false, true, false);
        a.container = true;
        let f = foreign_policy(&a, Some(PlanKind::ApiKey), true, true, false);
        assert!(!f.any());
        assert_eq!(f.refused.as_deref(), Some(CONTAINER_NO_CODE));
        // On the host the same settings take code.
        a.container = false;
        assert!(foreign_policy(&a, Some(PlanKind::ApiKey), true, true, false).code);
    }

    #[test]
    fn the_plan_kind_and_the_switch_decide_what_is_offered() {
        let both = opt_in(true, false, false);
        let company = opt_in(true, false, true);
        for kind in [PlanKind::ApiKey, PlanKind::Cloud, PlanKind::Company] {
            let f = foreign_policy(&both, Some(kind), false, false, false);
            assert!(f.read && !f.company_only && f.refused.is_none(), "{kind:?}");
        }
        // Consumer (or not read) without the switch: nothing, whatever the server knows.
        for plan in [Some(PlanKind::Consumer), None] {
            for co in [false, true] {
                let f = foreign_policy(&both, plan, co, true, false);
                assert!(!f.any(), "{plan:?}");
                assert!(f
                    .refused
                    .unwrap()
                    .starts_with("consumer plan: other accounts' tasks refused"));
            }
        }
        // Consumer (or not read) with the switch: nothing, whatever the server knows.
        for plan in [Some(PlanKind::Consumer), None] {
            for co in [false, true] {
                let f = foreign_policy(&company, plan, co, true, false);
                assert!(!f.any(), "{plan:?}");
                assert_eq!(
                    f.refused.as_deref(),
                    Some(SAME_COMPANY_PERSONAL),
                    "{plan:?}"
                );
            }
        }
        // The switch on another plan narrows to the same company; refused while the server
        // cannot filter by company.
        for kind in [PlanKind::ApiKey, PlanKind::Cloud, PlanKind::Company] {
            let f = foreign_policy(&company, Some(kind), true, true, false);
            assert!(f.read && f.company_only && f.refused.is_none(), "{kind:?}");
            let f = foreign_policy(&company, Some(kind), false, true, false);
            assert!(!f.any());
            assert!(f
                .refused
                .unwrap()
                .contains("cannot offer same-company tasks only yet"));
        }
        // Windows: refused with a fixed reason.
        let f = foreign_policy(&both, Some(PlanKind::ApiKey), true, true, true);
        assert_eq!(
            f.refused.as_deref(),
            Some("other accounts' tasks are not taken on Windows (not verified there)")
        );
        // Code only while write-only jobs are not built: nothing, with the reason.
        let code = opt_in(false, true, false);
        let f = foreign_policy(&code, Some(PlanKind::ApiKey), false, false, false);
        assert!(!f.any());
        assert!(f
            .refused
            .unwrap()
            .contains("write-only jobs are not built yet"));
        let f = foreign_policy(
            &opt_in(true, true, false),
            Some(PlanKind::ApiKey),
            false,
            false,
            false,
        );
        assert!(f.read && !f.code);
        assert_eq!(
            f.notes,
            vec!["class code: write-only jobs are not built yet".to_string()]
        );
        assert!(foreign_policy(&code, Some(PlanKind::ApiKey), false, true, false).code);
    }

    #[test]
    fn a_foreign_read_task_is_taken_only_with_workspace_none() {
        let mut s = serves();
        s.types.insert("research".into());
        // Own `none` tasks are turned off here: the foreign opt-in is its own.
        assert!(!s.none_ok);
        for built in [false, true] {
            let f = open_policy(built);
            let mut t = foreign_task("read", Some("none"));
            t.kind = "research".into();
            let take = decide_with(&t, &s, &f, built).unwrap();
            assert_eq!(take.workspace, Workspace::None);
            assert!(take.foreign);
            assert_eq!(take.remote, None, "never a [[remote]]");
            assert_eq!(take.policy, Default::default());
            assert!(take
                .reason("research")
                .contains("(issued by another account)"));
            for w in [None, Some("local"), Some("git"), Some("bundle")] {
                let mut t2 = t.clone();
                t2.workspace = w.map(String::from);
                t2.repository = Some("example-repo".into());
                let d = decide_with(&t2, &s, &f, built);
                assert!(
                    matches!(&d, Err(Skip::Foreign(why)) if why.contains("taken only with workspace none")),
                    "{w:?}: {d:?}"
                );
            }
            // A `none` task naming a repository is still refused.
            let mut r = t.clone();
            r.repository = Some("example-repo".into());
            assert_eq!(
                decide_with(&r, &s, &f, built),
                Err(Skip::NoneWithRepository)
            );
            // Not opted in for read: skipped.
            let codeonly = Foreign {
                read: false,
                ..f.clone()
            };
            if codeonly.any() {
                let d = decide_with(&t, &s, &codeonly, built);
                assert!(
                    matches!(&d, Err(Skip::Foreign(w)) if w.contains("class read is not accepted")),
                    "{d:?}"
                );
            }
            // Scope own (or absent): only its issuer's runners.
            for sc in [None, Some("own")] {
                let mut o = t.clone();
                o.scope = sc.map(String::from);
                assert!(
                    matches!(decide_with(&o, &s, &f, built), Err(Skip::Foreign(w)) if w.contains("its scope is"))
                );
            }
            // Type and product still apply first.
            let mut ty = t.clone();
            ty.kind = "ops".into();
            assert!(matches!(
                decide_with(&ty, &s, &f, built),
                Err(Skip::TypeNotServed(_))
            ));
        }
    }

    #[test]
    fn a_foreign_code_task_needs_write_only_a_stored_base_and_built_jobs() {
        let s = serves();
        let mut t = foreign_task("code", Some("bundle"));
        t.base_ready = true;
        // Not built: skipped with the reason, even with a hand-made policy that says code.
        let forced = Foreign {
            code: true,
            ..open_policy(false)
        };
        let d = decide_with(&t, &s, &forced, false);
        assert_eq!(d, Err(Skip::Foreign(ForeignSkip::CodeNotBuilt)));
        let d = decide_with(&t, &s, &open_policy(false), false);
        assert!(d
            .unwrap_err()
            .to_string()
            .contains("write-only jobs are not built yet"));
        // A policy of code only, not built: refused before anything else, with the reason.
        let only = foreign_policy(
            &opt_in(false, true, false),
            Some(PlanKind::ApiKey),
            false,
            false,
            false,
        );
        let d = decide_with(&t, &s, &only, false);
        assert!(
            matches!(&d, Err(Skip::ForeignRefused(w)) if w.contains("write-only jobs are not built yet")),
            "{d:?}"
        );
        // Built: a Bundle take.
        let f = open_policy(true);
        let take = decide_with(&t, &s, &f, true).unwrap();
        assert_eq!(take.workspace, Workspace::Bundle);
        assert_eq!(Workspace::Bundle.name(), "bundle");
        assert!(take.foreign && take.remote.is_none());
        assert!(take
            .reason("implement")
            .contains("write-only, no shell (issued by another account)"));
        // No base yet: skipped.
        let mut nb = t.clone();
        nb.base_ready = false;
        let d = decide_with(&nb, &s, &f, true);
        assert!(
            matches!(&d, Err(Skip::Foreign(w)) if w.contains("baseReady false")),
            "{d:?}"
        );
        // git, local, none or absent workspace: skipped with the reason.
        for w in [Some("git"), Some("local"), Some("none"), None] {
            let mut g = t.clone();
            g.workspace = w.map(String::from);
            g.repository = Some(REMOTE.into());
            let d = decide_with(&g, &s, &f, true);
            assert!(
                matches!(&d, Err(Skip::Foreign(why)) if why.contains("only in write-only mode (workspace bundle)")),
                "{w:?}: {d:?}"
            );
        }
        // Absent capability means code.
        let mut absent = t.clone();
        absent.capability = None;
        assert_eq!(
            decide_with(&absent, &s, &f, true).unwrap().workspace,
            Workspace::Bundle
        );
        // Not opted in for code.
        let readonly = Foreign {
            code: false,
            ..f.clone()
        };
        assert!(
            matches!(decide_with(&t, &s, &readonly, true), Err(Skip::Foreign(w)) if w.contains("class code is not accepted"))
        );
    }

    #[test]
    fn secrets_never_and_company_only_needs_the_mark() {
        let mut s = serves();
        s.types.insert("research".into());
        for built in [false, true] {
            let f = open_policy(built);
            for w in [Some("none"), Some("bundle"), None] {
                let mut t = foreign_task("secrets", w);
                t.base_ready = true;
                let d = decide_with(&t, &s, &f, built);
                assert_eq!(d, Err(Skip::Foreign(ForeignSkip::Secrets)));
            }
            let mut odd = foreign_task("admin", Some("none"));
            odd.base_ready = true;
            assert!(
                matches!(decide_with(&odd, &s, &f, built), Err(Skip::Foreign(w)) if w.contains("not known"))
            );
        }
        let co = Foreign {
            company_only: true,
            ..open_policy(true)
        };
        let mut t = foreign_task("read", Some("none"));
        t.kind = "research".into();
        for (mark, ok) in [(Some(true), true), (Some(false), false), (None, false)] {
            t.same_company = mark;
            assert_eq!(decide_with(&t, &s, &co, true).is_ok(), ok, "{mark:?}");
        }
        t.same_company = Some(false);
        assert!(decide_with(&t, &s, &co, true)
            .unwrap_err()
            .to_string()
            .contains("not the same company"));
        // A refused policy names its reason on another account's task.
        let refused = foreign_policy(
            &opt_in(true, false, false),
            Some(PlanKind::Consumer),
            false,
            true,
            false,
        );
        let d = decide_with(&t, &s, &refused, true);
        assert!(d
            .unwrap_err()
            .to_string()
            .contains("consumer plan: other accounts' tasks refused"));
        // Own tasks are unchanged by any policy.
        let own = decide_with(&task(), &s, &co, true).unwrap();
        assert!(!own.foreign);
        assert_eq!(own, decide(&task(), &s).unwrap());
    }

    /// `same_company = true` is not available with a personal subscription: such a runner
    /// takes no other account's task, even one the board marks as the same company; a plan
    /// kind that could not be read counts as a personal subscription. Own tasks and the other
    /// plan kinds are unchanged.
    #[test]
    fn same_company_takes_nothing_on_a_personal_subscription() {
        let mut s = serves();
        s.types.insert("research".into());
        let company = opt_in(true, true, true);
        let mut t = foreign_task("read", Some("none"));
        t.kind = "research".into();
        t.same_company = Some(true);
        for plan in [Some(PlanKind::Consumer), None] {
            for co in [false, true] {
                let f = foreign_policy(&company, plan, co, true, false);
                assert!(!f.any() && !f.company_only, "{plan:?} {co}: {f:?}");
                let why = decide_with(&t, &s, &f, true).unwrap_err().to_string();
                assert!(why.contains(SAME_COMPANY_PERSONAL), "{plan:?} {co}: {why}");
                // Not offered to the server either: no `accepts`.
                let (acc, _) = super::super::presence::accepts_of(&f, plan, co);
                assert!(acc.is_none(), "{plan:?} {co}");
                // The same account's own task is still taken.
                let own = decide_with(&task(), &s, &f, true).unwrap();
                assert!(!own.foreign);
            }
        }
        // An API key, cloud credentials or a company plan: same-company tasks as before.
        for kind in [PlanKind::ApiKey, PlanKind::Cloud, PlanKind::Company] {
            let f = foreign_policy(&company, Some(kind), true, true, false);
            assert!(f.read && f.company_only && f.refused.is_none(), "{kind:?}");
            assert!(decide_with(&t, &s, &f, true).unwrap().foreign, "{kind:?}");
        }
    }

    #[test]
    fn the_board_fields_of_a_foreign_task_are_read() {
        let v = serde_json::json!({
            "seq": 9, "state": "open", "type": "implement", "issuer": OTHER, "workspace": "bundle",
            "scope": "any", "capability": "code", "baseReady": true, "sameCompany": false,
        });
        let t = TaskView::from_json("example-team", &v).unwrap();
        assert_eq!(
            (t.scope.as_deref(), t.capability.as_deref()),
            (Some("any"), Some("code"))
        );
        assert!(t.base_ready);
        assert_eq!(t.same_company, Some(false));
        let t = TaskView::from_json("x", &serde_json::json!({"seq": 1})).unwrap();
        assert!(!t.base_ready && t.same_company.is_none() && t.scope.is_none());
    }

    #[test]
    fn a_refused_consumer_policy_gives_the_foreign_refusal_for_a_read_none_task() {
        let mut s = serves();
        s.types.insert("research".into());
        let mut t = foreign_task("read", Some("none"));
        t.kind = "research".into();
        let f = foreign_policy(
            &opt_in(true, false, false),
            Some(PlanKind::Consumer),
            false,
            false,
            false,
        );
        for built in [false, true] {
            let d = decide_with(&t, &s, &f, built);
            assert!(
                matches!(&d, Err(Skip::ForeignRefused(w)) if w.starts_with("consumer plan: other accounts' tasks refused")),
                "{d:?}"
            );
        }
    }
}
