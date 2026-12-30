//! What Barycenter keeps beside the store's tasks and posts (schema v6): task type
//! and decider, decision rights, attempts with the lease epoch, lifecycle times, the gravity
//! ledger and the origin of every post and task. Everything here runs inside the request's one
//! transaction (`board::once`), keyed by the store's task id; the store itself is unchanged.

use board_store::pg::PgConnection;
use board_store::{StoreError, TaskFacts, TaskOpInput};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::board::{db_err, BOARD_HOST};
use crate::board_text;
use crate::clock;
use crate::db::Db;

type R<T> = Result<T, StoreError>;

// ── Type and decider ─────────────────────────────────────────────────────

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

/// A task type from the API (422 text on anything else).
pub fn parse_type(raw: &str) -> Result<String, String> {
    let t = raw.trim().to_ascii_lowercase();
    if TASK_TYPES.contains(&t.as_str()) {
        Ok(t)
    } else {
        Err(format!("invalid type: {raw} ({})", TASK_TYPES.join("|")))
    }
}

// ── Trust scope and capability class ─────────────────────────────────────

/// Who may run a task: `own` (only runners of the issuer's account; the default) or `any`
/// (any member's runner that accepts other accounts' tasks of its class).
pub const SCOPES: [&str; 2] = ["own", "any"];

/// What running a task needs: `read` (research, no writes), `code` (changes in a worktree;
/// the default), `secrets` (needs credentials; never runs on another account's runner).
pub const CAPABILITIES: [&str; 3] = ["read", "code", "secrets"];

/// The classes a runner may accept for other accounts' tasks (`secrets` never).
pub const FOREIGN_CLASSES: [&str; 2] = ["read", "code"];

/// The isolation a runner declares: `none` (the default) or `container` (each task in its own
/// container). Another account's `code` task needs a `bundle` workspace and a runner that
/// declares `container` or write-only mode (`accepts.writeOnly`).
pub const ISOLATIONS: [&str; 2] = ["none", "container"];

/// A task's scope (trimmed, exact lower case). `group:<name>` is refused until groups exist.
pub fn parse_scope(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if SCOPES.contains(&s) {
        return Ok(s.to_string());
    }
    if s.starts_with("group:") {
        return Err(
            "scope group:<name> is not available yet (groups come in a later stage): use own or any"
                .to_string(),
        );
    }
    Err(format!(
        "invalid scope: {} ({})",
        s.chars().take(20).collect::<String>().escape_debug(),
        SCOPES.join("|")
    ))
}

/// A task's capability class (trimmed, exact lower case).
pub fn parse_capability(raw: &str) -> Result<String, String> {
    let c = raw.trim();
    if CAPABILITIES.contains(&c) {
        return Ok(c.to_string());
    }
    Err(format!(
        "invalid capability: {} ({})",
        c.chars().take(20).collect::<String>().escape_debug(),
        CAPABILITIES.join("|")
    ))
}

/// What a runner declared in its latest presence report about other accounts' tasks. A
/// runner that never reported, or a client that sends none of these fields, is own-only with
/// no isolation; `pool_max` is None only when the runner never reported.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunnerTrust {
    pub accepts_any: bool,
    pub classes: Vec<String>,
    pub container: bool,
    /// Presence `accepts.writeOnly`.
    pub write_only: bool,
    /// Presence `accepts.companyOnly`.
    pub company_only: bool,
    pub pool_max: Option<i32>,
}

impl RunnerTrust {
    /// The runner's declaration (its presence row, locked: one runner's claims in different
    /// teams are serialized here, so the pool cap holds), or the defaults when it has none.
    pub async fn load(db: &Db, c: &mut PgConnection, runner: Option<Uuid>) -> R<RunnerTrust> {
        let Some(runner) = runner else {
            return Ok(RunnerTrust::default());
        };
        let row: Option<(String, Vec<String>, String, i32, bool, bool)> = sqlx::query_as(&db.s(
            "SELECT accepts_scope, accepts_classes, isolation, pool_max, accepts_write_only, accepts_company_only FROM @@.runner_presence WHERE runner_uid = $1 FOR UPDATE",
        ))
        .bind(runner)
        .fetch_optional(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
        Ok(match row {
            Some((scope, classes, isolation, pool_max, write_only, company_only)) => RunnerTrust {
                accepts_any: scope == "any",
                classes,
                container: isolation == "container",
                write_only,
                company_only,
                pool_max: Some(pool_max),
            },
            None => RunnerTrust::default(),
        })
    }
}

/// Why a runner may not run another account's task (None: it may). The rule: the
/// task's scope is `any`, its workspace is not `fork` ([`FORK_OWN_ONLY`], whatever the class),
/// the runner accepts `any`, the runner accepts the task's class, the
/// class is not `secrets`. A `code` task goes only with `workspace = bundle` (the runner never
/// holds the issuer's repository credentials) and only to a runner that declares
/// `isolation = container` or write-only mode (`accepts.writeOnly`). `workspace` is the task's
/// stored value (None: `local`). The issuer's own runners are never asked this.
///
/// A runner that declares `accepts.companyOnly` takes it only when its account and the
/// issuer are the same company (`same_company`, [`crate::company`]; callers may pass anything
/// when the runner does not declare it). The reason is the fixed [`NOT_SAME_COMPANY`] (it
/// reveals only the runner's own setting).
pub fn foreign_refusal(
    scope: &str,
    capability: &str,
    workspace: Option<&str>,
    r: &RunnerTrust,
    same_company: bool,
) -> Option<String> {
    if scope != "any" {
        return Some(format!(
            "its scope is {scope}: only runners of the issuer's account run it"
        ));
    }
    if workspace == Some("fork") {
        return Some(FORK_OWN_ONLY.to_string());
    }
    if capability == "secrets" {
        return Some(
            "its capability is secrets: it never runs on another account's runner".to_string(),
        );
    }
    if !r.accepts_any {
        return Some(
            "this runner accepts only its own account's tasks (presence accepts.scope is own)"
                .to_string(),
        );
    }
    if !r.classes.iter().any(|c| c == capability) {
        return Some(format!(
            "this runner does not accept other accounts' {capability} tasks (presence accepts.classes)"
        ));
    }
    if capability == "code" {
        let ws = workspace.unwrap_or("local");
        if ws != "bundle" {
            return Some(format!(
                "another account's code task runs only with workspace bundle (this task's is {ws})"
            ));
        }
        if !r.container && !r.write_only {
            return Some(
                "another account's code task needs a runner with isolation container or accepts.writeOnly"
                    .to_string(),
            );
        }
    }
    if r.company_only && !same_company {
        return Some(NOT_SAME_COMPANY.to_string());
    }
    None
}

/// The refusal of a `fork` task to every other account's runner, whatever its capability: its
/// branches are pushed to an address in the settings of the issuer's own runner.
pub const FORK_OWN_ONLY: &str =
    "its workspace is fork: only runners of the issuer's account run it";

/// The refusal of a `companyOnly` runner for an issuer of another company.
pub const NOT_SAME_COMPANY: &str = "not the same company";

/// Whether a claim of another account's task is granted through write-only
/// mode (stored as `task_attempts.write_only`): a `code` task (its `bundle` workspace is
/// checked by [`foreign_refusal`]) taken by a runner that declares write-only and no container.
/// A runner that declares both runs it in its container.
pub fn granted_write_only(capability: &str, r: &RunnerTrust) -> bool {
    capability == "code" && r.write_only && !r.container
}

/// How protected a capability class is (higher: fewer runners may take it).
fn protection(capability: &str) -> u8 {
    match capability {
        "read" => 0,
        "code" => 1,
        _ => 2,
    }
}

/// Whether an edit widens who may run the task: scope `own` → `any`,
/// or the class moves toward less protection (`secrets` → `code`/`read`, `code` → `read`).
/// Narrowing (`any` → `own`, toward `secrets`) and leaving a value as it is never widen.
pub fn widens(t: &Target, ext: &TaskExt) -> bool {
    let scope = ext
        .scope
        .as_deref()
        .is_some_and(|s| s == "any" && t.scope != "any");
    let class = ext
        .capability
        .as_deref()
        .is_some_and(|c| protection(c) < protection(&t.capability));
    // Adding a pattern to a non-empty list, or clearing it, widens.
    let paths = ext
        .allowed_paths
        .as_ref()
        .is_some_and(|p| crate::landing::paths_widen(&t.allowed_paths, p));
    scope || class || paths
}

/// Only the issuer account widens a task's trust fields (the decider rule of [`rights`] alone
/// would let every member widen an `any_lead` task, and a named lead could first set
/// `any_lead`). A decider who is not the issuer may only narrow. A task with no issuer account
/// is widened only from a person's browser session (`person`), never through a token (a
/// runner, a worker or a lead agent). Moving a task away from `secrets` needs a person's
/// session even for the issuer (a prompt-injected worker on the issuer's own runner must not
/// unlock it).
pub fn trust_edit_gate(t: &Target, ext: &TaskExt, account: Uuid, person: bool) -> R<()> {
    if !ext.trust_fields() || !widens(t, ext) {
        return Ok(());
    }
    let n = t.seq;
    let from_secrets =
        t.capability == "secrets" && ext.capability.as_deref().is_some_and(|c| c != "secrets");
    if from_secrets && !person {
        return Err(StoreError::Forbidden(format!(
            "#{n}: moving it away from capability secrets needs a person's browser session, not a token"
        )));
    }
    match t.issuer {
        Some(i) if i == account => Ok(()),
        Some(_) => Err(StoreError::Forbidden(format!(
            "#{n}: only its issuer can widen who may run it (scope any, a less protected capability); its decider may only narrow it"
        ))),
        None if person => Ok(()),
        None => Err(StoreError::Forbidden(format!(
            "#{n} has no issuer account: widening who may run it needs a person's browser session, not a token"
        ))),
    }
}

/// Base fields: on a task with an issuer account, `repository`,
/// `workspace` and `baseRef` are changed only by that account. The issuer's runner exports the
/// base of a bundle task from the remote the task names at its `baseRef` and hands it to
/// whichever account claims it, so another account's decider must not repoint it (in any
/// direction: none of these is a narrowing). A field sent with its stored value changes
/// nothing and passes. A task with no issuer account keeps the decider rule of [`rights`].
pub fn base_fields_gate(t: &Target, ext: &TaskExt, account: Uuid) -> R<()> {
    let Some(issuer) = t.issuer else {
        return Ok(());
    };
    if issuer == account {
        return Ok(());
    }
    // An empty value on edit means none (NULL), as the update stores it.
    let changes = |new: &Option<String>, old: &Option<String>| {
        new.as_ref()
            .is_some_and(|v| Some(v.as_str()).filter(|v| !v.is_empty()) != old.as_deref())
    };
    let n = t.seq;
    for (field, new, old) in [
        ("repository", &ext.repository, &t.repository),
        ("workspace", &ext.workspace, &t.workspace),
        ("baseRef", &ext.base_ref, &t.base_ref),
    ] {
        if changes(new, old) {
            return Err(StoreError::Forbidden(format!(
                "#{n}: only its issuer's account can change its {field} (its base is exported from it)"
            )));
        }
    }
    Ok(())
}

/// Who decides on a task's outcome (approve, reject, reopen, …).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decider {
    /// The account that added the task (the default).
    Issuer,
    /// Any account (every account is a lead for now).
    AnyLead,
    /// One named account.
    Lead(Uuid),
}

impl Decider {
    pub fn parse(raw: &str) -> Result<Decider, String> {
        let s = raw.trim();
        match s {
            "issuer" => Ok(Decider::Issuer),
            "any_lead" => Ok(Decider::AnyLead),
            _ if s.starts_with("lead:") => Uuid::parse_str(&s[5..])
                .map(Decider::Lead)
                .map_err(|_| format!("invalid decider: {raw} (lead:<account uid>)")),
            _ if s.starts_with("group:") => Err(
                "decider group:<name> is not available yet (groups come in a later stage): use issuer, any_lead or lead:<account uid>"
                    .to_string(),
            ),
            _ => Err(format!(
                "invalid decider: {raw} (issuer|any_lead|lead:<account uid>)"
            )),
        }
    }

    pub fn as_db(&self) -> String {
        match self {
            Decider::Issuer => "issuer".into(),
            Decider::AnyLead => "any_lead".into(),
            Decider::Lead(u) => format!("lead:{u}"),
        }
    }

    /// Stored text back to a decider (an unreadable value decides nothing: `Lead(nil)`).
    fn from_db(s: &str) -> Decider {
        Decider::parse(s).unwrap_or(Decider::Lead(Uuid::nil()))
    }
}

/// Barycenter's extra fields of a task write (from the body; never an actor).
#[derive(Debug, Clone, Default)]
pub struct TaskExt {
    /// add / edit: the task's type; claim-next: only tasks of this type.
    pub kind: Option<String>,
    pub decider: Option<Decider>,
    /// Worker operations: the epoch the claim returned.
    pub lease_epoch: Option<i64>,
    /// add / edit: the product the task wants (`Some("")` on edit: any product again).
    pub product: Option<String>,
    /// add / edit: the repository the task works in, a name or a remote URL (`Some("")` on
    /// edit: none again).
    pub repository: Option<String>,
    /// approve / reject: the supervision epoch the caller holds; a stale one is
    /// refused.
    pub supervisor_epoch: Option<i64>,
    /// add / edit: the workspace kind (`local`, `git`, `none`; `Some("")` on edit:
    /// none set again, shown as `local`).
    pub workspace: Option<String>,
    /// add / edit: the ref the work starts from (`Some("")` on edit: none again).
    pub base_ref: Option<String>,
    /// add / edit: the task's own budget; on edit it replaces the stored one
    /// (`{}`: no budget again).
    pub budget: Option<TaskBudget>,
    /// add / edit: who may run the task (`own`, `any`).
    pub scope: Option<String>,
    /// add / edit: the task's capability class (`read`, `code`, `secrets`).
    pub capability: Option<String>,
    /// add / edit: the lowest account score (micro-points) for another account's
    /// runner; `Some(None)` on edit clears it.
    pub min_gravity: Option<Option<i64>>,
    /// submit: `result.noChanges`, the attempt ends with nothing to land
    /// (another account's bundle attempt only; see [`no_changes_refusal`]).
    pub no_changes: bool,
    /// done / submit: `result.remote`, where the result's branch was pushed (a `fork` task
    /// only; checked with [`check_git_remote`]). Kept in `task_meta`: the store's result has no
    /// such field.
    pub result_remote: Option<String>,
    /// add / edit: where another account's work may write (checked patterns; `[]`
    /// on edit clears the list, which means no restriction).
    pub allowed_paths: Option<Vec<String>>,
}

impl TaskExt {
    /// Whether the write changes the trust fields: scope, capability class or the
    /// allowed paths (same rights: issuer or decider, not while held, only the issuer widens).
    pub fn trust_fields(&self) -> bool {
        self.scope.is_some() || self.capability.is_some() || self.allowed_paths.is_some()
    }

    /// Whether the write changes where the work happens: workspace, repository or base
    /// ref.
    pub fn workspace_fields(&self) -> bool {
        self.workspace.is_some() || self.repository.is_some() || self.base_ref.is_some()
    }

    /// Whether the write changes Barycenter's issuer-controlled fields that route or bound the
    /// work: product, repository, workspace, base ref and budget.
    pub fn routing(&self) -> bool {
        self.product.is_some()
            || self.repository.is_some()
            || self.workspace.is_some()
            || self.base_ref.is_some()
            || self.budget.is_some()
            || self.min_gravity.is_some()
    }
}

// ── Workspaces, base refs and budgets ────────────────────────────────────

/// The workspace kinds a task may name. A task without one (NULL) is `local`, today's meaning:
/// a worktree of a repository already on the runner's computer.
/// `bundle`: the issuer's runner uploads the base as a git bundle to the artifact store; no
/// remote is kept on the board.
/// `fork`: fetched from the repository like `git`; its branches are pushed to another address,
/// which only the runner's own settings name. Only the issuer account's runners take it.
pub const WORKSPACES: [&str; 5] = ["local", "git", "none", "bundle", "fork"];

/// Longest ref name accepted (`baseRef`, a checkpoint branch).
pub const REF_MAX: usize = 200;

/// Names git gives its own meaning; never a part of a ref the board hands out (any case: a
/// case-insensitive file system would mix them up).
const SYMBOLIC_REFS: [&str; 4] = ["HEAD", "FETCH_HEAD", "ORIG_HEAD", "MERGE_HEAD"];

/// A workspace kind (trimmed, exact lower case).
pub fn parse_workspace(raw: &str) -> Result<String, String> {
    let w = raw.trim();
    if WORKSPACES.contains(&w) {
        Ok(w.to_string())
    } else {
        Err(format!(
            "invalid workspace: {} ({})",
            w.chars().take(20).collect::<String>().escape_debug(),
            WORKSPACES.join("|")
        ))
    }
}

/// A ref name that other computers will hand to git, so stricter than `git check-ref-format`:
/// 1 to [`REF_MAX`] bytes of printable ASCII (no space, no control character, nothing else),
/// none of `~ ^ : ? * [ \ @`, no `..` and no `//`, not starting with `-` or `/`, not ending
/// with `/` or `.`, no part (between `/`) starting with `.` or ending with `.lock`, and the
/// credential checks of a repository (a well-known token prefix anywhere is refused).
pub fn check_ref_name(field: &str, raw: &str) -> Result<String, String> {
    let r = raw;
    let bad = |why: &str| Err(format!("{field}: not a well-formed ref name ({why})"));
    if r.is_empty() || r.len() > REF_MAX {
        return bad(&format!("1 to {REF_MAX} characters"));
    }
    if !r.bytes().all(|b| b.is_ascii_graphic()) {
        return bad("printable ASCII only, no spaces or control characters");
    }
    if let Some(c) = r.chars().find(|c| "~^:?*[\\@".contains(*c)) {
        return bad(&format!("no {c}"));
    }
    if r.contains("..") || r.contains("//") {
        return bad("no .. or //");
    }
    if r.starts_with('-') || r.starts_with('/') {
        return bad("must not start with - or /");
    }
    if r.ends_with('/') || r.ends_with('.') {
        return bad("must not end with / or .");
    }
    if r.split('/')
        .any(|p| p.starts_with('.') || p.ends_with(".lock"))
    {
        return bad("no part may start with . or end with .lock");
    }
    // Every part is plain: letters, digits, `.`, `_` and `-` (no shell or git syntax), not
    // starting with `-` (an option) or `.`, and never one of git's own names.
    for part in r.split('/') {
        if part.starts_with('-') {
            return bad("no part may start with -");
        }
        if !part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return bad("each part is letters, digits, . _ and - only");
        }
        if SYMBOLIC_REFS.iter().any(|h| part.eq_ignore_ascii_case(h)) {
            return bad("not HEAD, FETCH_HEAD, ORIG_HEAD or MERGE_HEAD");
        }
    }
    let lower = r.to_ascii_lowercase();
    if TOKEN_PREFIXES.iter().any(|p| lower.contains(p)) {
        return Err(format!(
            "{field} contains what looks like an access token: never put a credential on the board"
        ));
    }
    Ok(r.to_string())
}

/// Longest remote of a `git` workspace or a checkpoint.
pub const GIT_REMOTE_MAX: usize = 512;

/// A remote that a runner's git on another computer will fetch from or push to: the
/// repository of a `git` task and a checkpoint's remote. Only three forms, so that nothing in
/// it can become a git option, a transport helper or a local path there:
/// `https://[user@]host[:port]/path`, `ssh://[user@]host[:port]/path` and scp-like
/// `user@host:path`. Refused: a leading `-` at the start of the value, the user, the host or
/// any path part; any other scheme (`file:`, `git:` (unauthenticated), plain `http:`, a
/// `<transport>::` helper like `ext::` or `fd::`); local paths (absolute or relative); `.`,
/// `..` and empty path parts; `%`-encoding anywhere; a query or a fragment; whitespace,
/// control and non-ASCII characters; a password in the user part; an empty host. Hosts are
/// letters, digits, dots and dashes, or a bracketed IPv6 address; ports 1-65535. The
/// credential rules of [`check_repository`] apply first. This is the server's first line only:
/// the runner checks every value again before it gives it to git.
pub fn check_git_remote(field: &str, raw: &str) -> Result<String, String> {
    if !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "{field}: not a remote a runner may use (printable ASCII only, no spaces)"
        ));
    }
    let r = check_repository(field, raw)?;
    let bad = |why: &str| -> Result<String, String> {
        Err(format!(
            "{field}: not a remote a runner may use ({why}): use https://host/path, ssh://[user@]host[:port]/path or user@host:path"
        ))
    };
    if r.len() > GIT_REMOTE_MAX {
        return bad(&format!("at most {GIT_REMOTE_MAX} characters"));
    }
    if !r.bytes().all(|b| b.is_ascii_graphic()) {
        return bad("printable ASCII only");
    }
    if r.starts_with('-') {
        return bad("must not start with -");
    }
    if r.contains('%') {
        return bad("no %-encoding");
    }
    let (user, hostport, path, scp) = if let Some(rest) = r
        .strip_prefix("https://")
        .or_else(|| r.strip_prefix("ssh://"))
    {
        let Some((authority, path)) = rest.split_once('/') else {
            return bad("no path");
        };
        match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h, path, false),
            None => (None, authority, path, false),
        }
    } else {
        // scp-like `user@host:path`; anything else (a scheme, a `::` helper, a path) is refused.
        let form = r.split_once('@').and_then(|(u, rest)| {
            rest.split_once(':')
                .map(|(h, p)| (u, h, p))
                .filter(|(u, h, _)| !u.contains(['/', ':']) && !h.contains('/'))
        });
        let Some((u, h, p)) = form else {
            return bad("only https://, ssh:// or user@host:path");
        };
        (Some(u), h, p, true)
    };
    if let Some(u) = user {
        if u.contains(':') {
            return bad("no password in the user part");
        }
        let ok = !u.is_empty()
            && !u.starts_with('-')
            && !token_like_user(u)
            && u.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !ok {
            return bad("the user is letters, digits, . _ and -, not starting with -");
        }
    }
    let (host, port) = if let Some(inner) = hostport.strip_prefix('[') {
        let Some((v6, after)) = inner.split_once(']') else {
            return bad("unclosed [");
        };
        let ok = !v6.is_empty()
            && v6.len() <= 45
            && v6.contains(':')
            && v6
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.');
        if !ok {
            return bad("not an IPv6 address in [ ]");
        }
        match after {
            "" => (None, None),
            p => match p.strip_prefix(':') {
                Some(p) => (None, Some(p)),
                None => return bad("unexpected text after ]"),
            },
        }
    } else {
        match hostport.split_once(':') {
            Some((h, p)) => (Some(h), Some(p)),
            None => (Some(hostport), None),
        }
    };
    if let Some(host) = host {
        let ok = !host.is_empty()
            && host.len() <= 253
            && !host.starts_with(['-', '.'])
            && !host.contains("..")
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
        if !ok {
            return bad("the host is letters, digits, dots and dashes, not starting with - or .");
        }
    }
    if let Some(p) = port {
        let ok = !scp
            && (1..=5).contains(&p.len())
            && p.bytes().all(|b| b.is_ascii_digit())
            && p.parse::<u32>().is_ok_and(|n| (1..=65535).contains(&n));
        if !ok {
            return bad("port 1-65535");
        }
    }
    if path.is_empty() {
        return bad("no path");
    }
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.starts_with('-') {
            return bad("path parts are not empty, . or .., and do not start with -");
        }
        if !part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'~' | b'+'))
        {
            return bad("path parts are letters, digits, . _ - ~ and +");
        }
    }
    Ok(r)
}

/// The workspace fields of a task together: `git` and `fork` need a repository (a remote that
/// passes [`check_git_remote`]); `none` carries neither a repository nor a base ref. `local`
/// (or none set) may carry a base ref (the runner ignores it).
pub fn check_workspace(
    workspace: Option<&str>,
    repository: Option<&str>,
    base_ref: Option<&str>,
) -> Result<(), String> {
    match workspace {
        Some(kind @ ("git" | "fork")) => match repository {
            None => Err(format!(
                "workspace {kind} needs a repository (the remote the runner clones or fetches)"
            )),
            // The strict rule: the runner hands it to git. A `local` (or unset) workspace keeps
            // the lenient rule of `check_repository`: its repository is only a name matched
            // against the runner's own settings and is never passed to git.
            Some(r) => check_git_remote("repository", r).map(|_| ()),
        },
        Some("none") if repository.is_some() => {
            Err("workspace none works without a repository: leave repository out".into())
        }
        Some("none") if base_ref.is_some() => {
            Err("workspace none works without a repository: leave baseRef out".into())
        }
        // The board keeps no remote for a bundle task. Its repository may only be
        // a name the issuer's own runner maps to its remote (never a URL or an scp-like path).
        Some("bundle") if repository.is_some_and(|r| r.contains(':') || r.contains('@')) => Err(
            "workspace bundle keeps no remote on the board: name the repository (the issuer's runner maps the name to its remote), not a URL"
                .into(),
        ),
        _ => Ok(()),
    }
}

/// The largest task cost budget, in micro-dollars ([`MAX_COST_USD`]).
pub const MAX_COST_MICROS: i64 = 1_000_000_000_000;

/// A task's own budget: positive limits, tokens counted over every kind (cache reads
/// included, as the runner counts them) and cost in micro-dollars (never a float in the
/// database). Neither set: no budget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskBudget {
    pub max_tokens: Option<i64>,
    pub max_cost_micros: Option<i64>,
}

impl TaskBudget {
    /// `{maxTokens?, maxCostUsd?}` as a body sends it (null or absent: no limit of that kind).
    pub fn parse(v: &Value) -> Result<TaskBudget, String> {
        let Some(o) = v.as_object() else {
            return Err("budget must be an object: {maxTokens, maxCostUsd}".into());
        };
        if let Some(k) = o
            .keys()
            .find(|k| !matches!(k.as_str(), "maxTokens" | "maxCostUsd"))
        {
            return Err(format!(
                "budget: unknown field {} (maxTokens, maxCostUsd)",
                k.chars().take(40).collect::<String>().escape_debug()
            ));
        }
        let max_tokens = match o.get("maxTokens") {
            None | Some(Value::Null) => None,
            Some(n) => match n.as_i64() {
                Some(n) if (1..=MAX_TOKENS).contains(&n) => Some(n),
                _ => {
                    return Err(format!(
                        "budget.maxTokens must be a whole number 1-{MAX_TOKENS}"
                    ))
                }
            },
        };
        let max_cost_micros = match o.get("maxCostUsd") {
            None | Some(Value::Null) => None,
            Some(n) => {
                let micros = n
                    .as_f64()
                    .filter(|c| c.is_finite() && *c > 0.0 && *c <= MAX_COST_USD)
                    // Whole micro-dollars only: the value must come back exactly from the
                    // stored integer (no rounding 5e-7 up, no 1.5e-6 → 2e-6).
                    .map(|c| (c, (c * 1e6).round() as i64))
                    .filter(|(c, m)| (1..=MAX_COST_MICROS).contains(m) && *m as f64 / 1e6 == *c)
                    .map(|(_, m)| m);
                match micros {
                    Some(m) => Some(m),
                    None => {
                        return Err(format!(
                            "budget.maxCostUsd must be dollars, 0.000001-{MAX_COST_USD}, at most 6 decimal places"
                        ))
                    }
                }
            }
        };
        Ok(TaskBudget {
            max_tokens,
            max_cost_micros,
        })
    }

    pub fn is_none(&self) -> bool {
        self.max_tokens.is_none() && self.max_cost_micros.is_none()
    }

    /// The task view's `budget`: the keys the runner reads (`maxTokens` a whole number,
    /// `maxCostUsd` dollars as a JSON number), null when there is none.
    pub fn view(&self) -> Value {
        if self.is_none() {
            return Value::Null;
        }
        json!({
            "maxTokens": self.max_tokens,
            "maxCostUsd": self.max_cost_micros.map(|m| m as f64 / 1e6),
        })
    }
}

/// Whether an attempt's reported use is above the task's own budget (the runner's rule: above,
/// not equal). `tokens` is every kind together; `cost_usd` the attempt's estimate, if any.
pub fn budget_crossed(b: &TaskBudget, tokens: i64, cost_usd: Option<f64>) -> bool {
    if b.max_tokens.is_some_and(|m| tokens > m) {
        return true;
    }
    match (b.max_cost_micros, cost_usd) {
        (Some(m), Some(c)) if c.is_finite() => c * 1e6 > m as f64,
        _ => false,
    }
}

/// Longest repository name or remote URL on a task or in a runner's presence.
pub const REPOSITORY_MAX: usize = 512;

/// A product name (`claude`, `codex`, …): 1-32 of `a-z 0-9 _ -`, starting with a letter or a
/// digit. The same rule is the CHECK of `task_meta.product` (v8).
pub fn check_product(raw: &str) -> Result<String, String> {
    let p = raw.trim();
    let ok = !p.is_empty()
        && p.len() <= 32
        && p.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && p.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if ok {
        Ok(p.to_string())
    } else {
        Err(format!(
            "invalid product: {} (1-32 of a-z, 0-9, _ and -, like claude)",
            p.chars().take(40).collect::<String>().escape_debug()
        ))
    }
}

/// A repository as a task or a runner names it: a short name (`cosmea`) or a remote URL
/// (`https://git.example.com/org/repo.git`, `git@git.example.com:org/repo.git`). At most
/// [`REPOSITORY_MAX`] characters, one word, the board text rules, and never a credential
/// ([`check_remote`]: no password, no token-like user, no token in the query).
pub fn check_repository(field: &str, raw: &str) -> Result<String, String> {
    let r = raw.trim();
    if r.is_empty() || r.chars().count() > REPOSITORY_MAX {
        return Err(format!("{field}: 1 to {REPOSITORY_MAX} characters"));
    }
    crate::board_text::check(field, r)?;
    if r.chars().any(char::is_whitespace) {
        return Err(format!("{field}: one word, without spaces"));
    }
    check_remote(r).map_err(|e| e.replace("result.remote", field))?;
    Ok(r.to_string())
}

/// Why an attempt ended, when the server or the runner said (`task_attempts.end_reason`,
/// schema v10; the column checks only the shape). Server: `lease_ran_out` (store expiry),
/// `runner_gone` (rescue by the sweeper), `not_held` (left out of a complete tick),
/// `force_released`, `question_timed_out` (the sweeper released a task whose worker's question
/// had no answer in time), `hold_limit` (the sweeper ended another account's attempt held past
/// `foreign_hold_max_secs`), `account_suspended` (the sweeper released an attempt of a
/// suspended account). Runner: `runner_restarted` and the runner's release codes
/// (`client/src/runner/job.rs` `Reason`; [`M3I_RELEASE_TEXTS`] for the git workspace),
/// `released` for any other release text.
pub const END_REASONS: [&str; 35] = [
    "lease_ran_out",
    "runner_gone",
    "not_held",
    "force_released",
    "question_timed_out",
    "hold_limit",
    "account_suspended",
    "runner_restarted",
    "released",
    "workspace_not_prepared",
    "task_unreadable",
    "worker_not_started",
    "worker_crashed",
    "worker_timed_out",
    "turn_failed",
    "worker_output_unreadable",
    "lease_not_renewed",
    "commit_failed",
    "submit_refused",
    "runner_stopping",
    "workspace_tampered",
    "commit_timed_out",
    "work_too_large",
    "repository_uses_filters",
    "usage_limit_reached",
    "budget_exceeded",
    "runner_budget_exceeded",
    "no_price",
    "runner_error",
    "base_ref_missing",
    "base_tree_refused",
    "push_failed",
    "push_withheld",
    "remote_rewritten",
    "mirror_busy",
];

/// How many of [`END_REASONS`] (the first ones) only the server gives.
pub const SERVER_REASONS: usize = 7;

/// The end reason of a release, from its `reason` text: the runner's texts (and the codes
/// themselves) map to their code, anything else is `released`. The text itself stays the
/// store's event note.
pub fn release_code(reason: Option<&str>) -> &'static str {
    let r = reason.unwrap_or("").trim().to_ascii_lowercase();
    let r = r.trim_end_matches('.');
    let text = [
        ("workspace could not be prepared", "workspace_not_prepared"),
        ("task could not be read", "task_unreadable"),
        ("worker could not start", "worker_not_started"),
        ("worker crashed", "worker_crashed"),
        ("worker timed out", "worker_timed_out"),
        ("worker turn failed", "turn_failed"),
        ("worker output unreadable", "worker_output_unreadable"),
        ("lease could not be renewed", "lease_not_renewed"),
        ("work could not be committed", "commit_failed"),
        ("submit was refused", "submit_refused"),
        ("runner stopping", "runner_stopping"),
        ("runner restarted", "runner_restarted"),
        ("product usage limit reached", "usage_limit_reached"),
        ("budget exceeded", "budget_exceeded"),
        ("no price for the model", "no_price"),
        ("workspace was tampered with", "workspace_tampered"),
        ("commit timed out", "commit_timed_out"),
        ("work too large to commit", "work_too_large"),
        (
            "repository uses git filters (not supported yet)",
            "repository_uses_filters",
        ),
        ("runner error", "runner_error"),
    ];
    if let Some((_, code)) = text
        .iter()
        .chain(M3I_RELEASE_TEXTS.iter())
        .find(|(t, _)| *t == r)
    {
        return code;
    }
    // Server reasons are never taken from a client's text.
    END_REASONS[SERVER_REASONS..]
        .iter()
        .find(|c| **c == r)
        .copied()
        .unwrap_or("released")
}

/// The release texts of the runner's git workspace (`client/src/runner/job.rs` `Reason`) and
/// their codes. A unit test reads the client's source and checks that it names the same texts.
/// Classified in [`FAILURE_REASONS`] / [`VOLUNTARY_REASONS`].
pub const M3I_RELEASE_TEXTS: [(&str, &str); 6] = [
    // `Reason::BaseRefMissing`: the task names a base ref the remote does not have.
    ("base ref not found on the remote", "base_ref_missing"),
    // `Reason::CheckoutRefused`: the base tree is over the runner's size limit, has
    // submodules or a link leaving the tree.
    (
        "base tree refused (too large, submodules or links leaving it)",
        "base_tree_refused",
    ),
    // `Reason::PushFailed`: the push of the runner's commit was refused or failed.
    ("work could not be pushed", "push_failed"),
    // `Reason::PushWithheld`: the work holds what looks like a secret; not pushed.
    (
        "push withheld: possible secret in the work",
        "push_withheld",
    ),
    // `Reason::RemoteRewritten`: git configuration on the runner's computer would send the
    // fetch or push elsewhere.
    ("git configuration rewrites the remote", "remote_rewritten"),
    // `Reason::MirrorBusy`: another task held the remote's mirror longer than the wait.
    ("mirror busy for too long", "mirror_busy"),
];

// ── Failed attempts and the discarded mark ───────────────────────────────

/// End reasons that count as a failed attempt against the task's `maxAttempts`: the server
/// ended the lease (`lease_ran_out`, `runner_gone`, `not_held`), or the worker ran on the task
/// and crashed or misbehaved. An attempt that ends `failed` counts too (its reason column
/// stays NULL; the discard reason is `failed`). Every code is in exactly one of this list and
/// [`VOLUNTARY_REASONS`] (a unit test checks it). `base_ref_missing` and `base_tree_refused`
/// count too: the task names a base anyone would fail on.
pub const FAILURE_REASONS: [&str; 14] = [
    "lease_ran_out",
    "runner_gone",
    "not_held",
    "worker_crashed",
    "worker_timed_out",
    "turn_failed",
    "worker_output_unreadable",
    "commit_failed",
    "workspace_tampered",
    "commit_timed_out",
    "work_too_large",
    "budget_exceeded",
    "base_ref_missing",
    "base_tree_refused",
];

/// The release codes of a crossed budget. The runner says only `budget exceeded`
/// (`client/src/runner/job.rs` `Reason::BudgetExceeded`; which limit it was is only in the note
/// it posts afterwards, board text the server does not parse), so the server decides by
/// comparing the attempt's reported usage with the task's own budget ([`budget_crossed`]):
/// crossed, `budget_exceeded` (a failure: anyone would cross it again); not crossed (a runner's
/// own or its product's limit was lower), `runner_budget_exceeded` (voluntary: another runner
/// may have more). A runner sending either code is decided the same way.
pub const BUDGET_CODES: [&str; 2] = ["budget_exceeded", "runner_budget_exceeded"];

/// End reasons that never count: this runner could not start or finish the work for reasons
/// of its own computer, not of the task (`workspace_not_prepared`, `task_unreadable`,
/// `worker_not_started`, `repository_uses_filters`, `usage_limit_reached`,
/// `lease_not_renewed`: it could not reach the server, and a lease really lost is counted by
/// the server's expiry or rescue; `submit_refused`: the server or the network refused the
/// submit, a lost lease again counted by the server), it gave the task back for its own sake
/// (`runner_stopping`, `runner_restarted`), an ordinary release by a person or lead
/// (`released`), a decider's `force_released`, `question_timed_out` (nobody answered the
/// worker's question in time; the task is not at fault), `hold_limit` (another account's
/// runner held the task past the hold limit; counting it would let a foreign runner use up the
/// task's attempts on purpose), `account_suspended` (an admin suspended the runner's account;
/// the task is not at fault), `runner_budget_exceeded` (a runner's own limit, see
/// [`BUDGET_CODES`]) and `no_price` (the runner has no price for a model while a cost limit is
/// set: its own settings), and the runner's side: `runner_error` (the run stopped
/// unexpectedly), `push_failed`, `push_withheld`, `remote_rewritten`, `mirror_busy`.
pub const VOLUNTARY_REASONS: [&str; 21] = [
    "workspace_not_prepared",
    "task_unreadable",
    "worker_not_started",
    "repository_uses_filters",
    "usage_limit_reached",
    "lease_not_renewed",
    "submit_refused",
    "runner_stopping",
    "runner_restarted",
    "released",
    "force_released",
    "question_timed_out",
    "hold_limit",
    "account_suspended",
    "runner_budget_exceeded",
    "no_price",
    "runner_error",
    "push_failed",
    "push_withheld",
    "remote_rewritten",
    "mirror_busy",
];

/// The discard reason of an attempt that ended `failed`.
pub const FAILED: &str = "failed";

pub fn counts_as_failure(reason: &str) -> bool {
    FAILURE_REASONS.contains(&reason)
}

/// The operations that need the caller's current `leaseEpoch`.
pub const EPOCH_OPS: [&str; 6] = ["block", "unblock", "release", "done", "submit", "fail"];

pub fn needs_epoch(op: &str) -> bool {
    EPOCH_OPS.contains(&op)
}

// ── The task as the rules see it ─────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Target {
    pub uid: String,
    pub seq: i64,
    pub state: String,
    pub owner_id: Option<String>,
    pub created_by_id: Option<String>,
    pub needs_review: bool,
    pub attempt: i64,
    pub max_attempts: i64,
    pub version: i64,
    /// The store's lease end (ms), for the report's lease check.
    pub lease_until: Option<i64>,
    /// From `task_meta`, or the pre-v6 defaults when the task has no row.
    pub kind: String,
    pub decider: Decider,
    pub issuer: Option<Uuid>,
    pub lease_epoch: i64,
    pub has_meta: bool,
    pub reopens: i32,
    /// The discarded mark is set (shown only while the store's state is open or
    /// failed, see [`Target::discarded`]).
    pub discard_mark: bool,
    /// The supervision lease, when one is held and has not run out (at the
    /// request's database time).
    pub supervisor: Option<Supervisor>,
    /// The task's supervision epoch (raised by every take; 0: never taken).
    pub supervisor_epoch: i64,
    /// The last supervision lease as stored, live or not (`holder`, its end, the
    /// start of its hold): a release keeps it (ended at once) for the hold limit.
    pub last_lease: Option<(Uuid, OffsetDateTime, Option<OffsetDateTime>)>,
    /// The decider is `issuer` and the issuer has shown no lead activity for
    /// `orphan_after` (the orphan fallback lets any other lead decide).
    pub issuer_silent: bool,
    /// Who may run the task (`own` for a task without a meta row).
    pub scope: String,
    /// The capability class (`code` for a task without a meta row).
    pub capability: String,
    /// The stored workspace kind (None: unset, which means `local`).
    pub workspace: Option<String>,
    /// Where another account's work may write (empty: no restriction).
    pub allowed_paths: Vec<String>,
    /// The stored repository (None: none set).
    pub repository: Option<String>,
    /// The stored base ref (None: none set).
    pub base_ref: Option<String>,
}

/// A supervision lease that is held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Supervisor {
    pub account: Uuid,
    /// The holder's nickname (never its email).
    pub name: String,
    pub until: OffsetDateTime,
    pub epoch: i64,
    /// Taken through the orphan fallback: the decider by right pre-empts it.
    pub fallback: bool,
    /// The start of this account's hold (renewals do not move it; the hold limit counts
    /// from it).
    pub taken_at: Option<OffsetDateTime>,
}

impl Target {
    /// The task is discarded: marked, and the store's state is open or failed (a task
    /// cancelled after it was discarded shows cancelled).
    pub fn discarded(&self) -> bool {
        self.discard_mark && matches!(self.state.as_str(), "open" | "failed")
    }

    pub fn facts(&self) -> TaskFacts<'_> {
        TaskFacts {
            seq: self.seq,
            state: &self.state,
            owner_id: self.owner_id.as_deref(),
            owner_name: None,
            created_by_id: self.created_by_id.as_deref(),
            needs_review: self.needs_review,
            attempt: self.attempt,
            max_attempts: self.max_attempts,
        }
    }

    /// `account` is not the task's issuer account. A task with no issuer account (a legacy task
    /// whose store creator is not an account here) is foreign to nobody: any member's runner
    /// may claim it.
    pub fn foreign_to(&self, account: Uuid) -> bool {
        self.issuer.is_some_and(|i| i != account)
    }

    pub fn owner_is(&self, account: Uuid) -> bool {
        self.owner_id.as_deref() == Some(account.to_string().as_str())
    }

    fn creator_is(&self, account: Uuid) -> bool {
        self.created_by_id.as_deref() == Some(account.to_string().as_str())
    }

    /// The orphan fallback: the task is decided by its issuer, the issuer has been
    /// silent (no lead activity) for `orphan_after`, and the caller is another account that
    /// did not do the work.
    fn orphan_for(&self, account: Uuid) -> bool {
        self.decider == Decider::Issuer
            && self.issuer_silent
            && self.issuer.is_some_and(|i| i != account)
            && !self.owner_is(account)
    }

    /// The requester decides on its own account's work: the caller is the task's issuer, is
    /// its decider (`issuer`, `any_lead`, or `lead:` naming the issuer's own account), and is
    /// the account whose work is judged (the task's owner). An account that is not the issuer
    /// never decides on its own work.
    ///
    /// `lead_channel` ([`crate::board::Who::lead_channel`]): only a person's browser session
    /// or a call through the MCP endpoint qualifies, never a runner's token on the plain
    /// `/v1/...` API (the same channel rule as the issuer's answer, [`judge_answer`]). The MCP
    /// endpoint accepts the runner's token too: this keeps runner programs out by default, it
    /// is not a boundary against a stolen token.
    pub fn issuer_decides_own(&self, account: Uuid, lead_channel: bool) -> bool {
        lead_channel
            && self.issuer == Some(account)
            && self.is_decider(account)
            && self.owner_is(account)
    }

    pub fn is_decider(&self, account: Uuid) -> bool {
        match &self.decider {
            Decider::Issuer => self.issuer == Some(account),
            Decider::AnyLead => true,
            Decider::Lead(u) => *u == account,
        }
    }

    /// The one account the decider names (None for any_lead).
    pub fn decider_account(&self) -> Option<Uuid> {
        match &self.decider {
            Decider::Issuer => self.issuer,
            Decider::AnyLead => None,
            Decider::Lead(u) => Some(*u),
        }
    }

    /// The decider is the account whose submitted work is in review.
    pub fn decider_is_worker(&self) -> bool {
        self.state == "review" && self.decider_account().is_some_and(|d| self.owner_is(d))
    }

    pub fn decider_text(&self) -> String {
        self.decider.as_db()
    }

    pub fn describe_decider(&self) -> String {
        match &self.decider {
            Decider::Issuer => "its issuer".into(),
            Decider::AnyLead => "any lead".into(),
            Decider::Lead(u) => format!("lead {u}"),
        }
    }
}

/// Lock the team row first (the store's own order), so the checks below and the store call
/// see one state. None: no such team on this server (the store answers for it).
pub async fn lock_team(db: &Db, c: &mut PgConnection, team: &str) -> R<Option<String>> {
    sqlx::query_scalar(
        &db.s("SELECT uid FROM @@.teams WHERE team = $1 AND home_host = $2 FOR UPDATE"),
    )
    .bind(team)
    .bind(BOARD_HOST)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))
}

const TARGET_SQL: &str =
    "SELECT t.id, t.seq, t.state, t.owner_id, t.created_by_id, t.needs_review, t.attempt,
   t.max_attempts, t.version, m.type, m.decider, m.issuer_account_uid, m.lease_epoch, t.lease_until,
   ca.uid, m.reopen_count, m.discarded_at IS NOT NULL,
   m.supervisor_uid, m.supervisor_lease_until, m.supervisor_epoch, sa.nickname,
   coalesce(ia.last_lead_activity_at, ia.created_at), m.supervisor_by_fallback, m.supervisor_taken_at,
   m.scope, m.capability, m.workspace, m.allowed_paths, m.repository, m.base_ref
 FROM @@.tasks t LEFT JOIN @@.task_meta m ON m.task_uid = t.id
 LEFT JOIN @@.accounts ca ON ca.uid::text = t.created_by_id
 LEFT JOIN @@.accounts sa ON sa.uid = m.supervisor_uid
 LEFT JOIN @@.accounts ia ON ia.uid = CASE WHEN m.task_uid IS NULL THEN ca.uid ELSE m.issuer_account_uid END";

fn target_of(
    r: &sqlx::postgres::PgRow,
    now: OffsetDateTime,
    orphan_after: std::time::Duration,
) -> Result<Target, sqlx::Error> {
    let kind: Option<String> = r.try_get(9)?;
    let has_meta = kind.is_some();
    let decider: Option<String> = r.try_get(10)?;
    let issuer: Option<Uuid> = r.try_get(11)?;
    let creator_account: Option<Uuid> = r.try_get(14)?;
    // Tasks from before v6: the store's creator decides when it is an account here
    // (decider issuer); otherwise any lead.
    let (decider, issuer) = match (has_meta, decider) {
        (true, Some(d)) => (Decider::from_db(&d), issuer),
        _ => match creator_account {
            Some(a) => (Decider::Issuer, Some(a)),
            None => (Decider::AnyLead, None),
        },
    };
    Ok(Target {
        uid: r.try_get(0)?,
        seq: r.try_get(1)?,
        state: r.try_get(2)?,
        owner_id: r.try_get(3)?,
        created_by_id: r.try_get(4)?,
        needs_review: r.try_get::<i64, _>(5)? != 0,
        attempt: r.try_get(6)?,
        max_attempts: r.try_get(7)?,
        version: r.try_get(8)?,
        kind: kind.unwrap_or_else(|| "other".into()),
        decider,
        issuer,
        lease_epoch: r.try_get::<Option<i64>, _>(12)?.unwrap_or(0),
        lease_until: r.try_get(13)?,
        has_meta,
        reopens: r.try_get::<Option<i32>, _>(15)?.unwrap_or(0),
        discard_mark: r.try_get::<Option<bool>, _>(16)?.unwrap_or(false),
        supervisor: match (
            r.try_get::<Option<Uuid>, _>(17)?,
            r.try_get::<Option<OffsetDateTime>, _>(18)?,
        ) {
            (Some(account), Some(until)) if until > now => Some(Supervisor {
                account,
                name: r.try_get::<Option<String>, _>(20)?.unwrap_or_default(),
                until,
                epoch: r.try_get::<Option<i64>, _>(19)?.unwrap_or(0),
                fallback: r.try_get::<Option<bool>, _>(22)?.unwrap_or(false),
                taken_at: r.try_get(23)?,
            }),
            _ => None,
        },
        last_lease: match (
            r.try_get::<Option<Uuid>, _>(17)?,
            r.try_get::<Option<OffsetDateTime>, _>(18)?,
        ) {
            (Some(u), Some(until)) => Some((u, until, r.try_get(23)?)),
            _ => None,
        },
        supervisor_epoch: r.try_get::<Option<i64>, _>(19)?.unwrap_or(0),
        issuer_silent: r
            .try_get::<Option<OffsetDateTime>, _>(21)?
            .zip(time::Duration::try_from(orphan_after).ok())
            .is_some_and(|(at, after)| at < now - after),
        scope: r
            .try_get::<Option<String>, _>(24)?
            .unwrap_or_else(|| "own".into()),
        capability: r
            .try_get::<Option<String>, _>(25)?
            .unwrap_or_else(|| "code".into()),
        workspace: r.try_get(26)?,
        allowed_paths: r.try_get::<Option<Vec<String>>, _>(27)?.unwrap_or_default(),
        repository: r.try_get(28)?,
        base_ref: r.try_get(29)?,
    })
}

/// The task as the rules see it at `now` (the request's database time: whether a supervision
/// lease is still held, whether the issuer is silent).
pub async fn load_target(
    db: &Db,
    c: &mut PgConnection,
    team_uid: &str,
    seq: i64,
    now: OffsetDateTime,
) -> R<Option<Target>> {
    let row = sqlx::query(&db.s(&format!(
        "{TARGET_SQL} WHERE t.team_uid = $1 AND t.seq = $2 AND t.deleted_at IS NULL"
    )))
    .bind(team_uid)
    .bind(seq)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    row.as_ref()
        .map(|r| target_of(r, now, db.orphan_after))
        .transpose()
        .map_err(|e| db_err(db, e))
}

// ── Decision rights ──────────────────────────────────────────────────────

/// What the decision check granted for one store call.
#[derive(Debug, Clone, Copy, Default)]
pub struct Granted {
    /// The store is told `root` for this one call.
    pub root: bool,
    /// Approve or reject by another account because the decider is the worker.
    pub fallback: bool,
    /// Decided by another lead because the issuer is silent (orphan fallback).
    pub orphan: bool,
    /// A claim granted through write-only mode (stored on the attempt).
    pub write_only: bool,
    /// The issuer decided on its own account's work ([`Target::issuer_decides_own`]): marked as
    /// `selfDecided` in the audit entry, the ledger and the answer; it earns nobody points.
    pub self_decided: bool,
}

const fn root(root: bool) -> Granted {
    Granted {
        root,
        fallback: false,
        orphan: false,
        write_only: false,
        self_decided: false,
    }
}

const ORPHAN: Granted = Granted {
    root: false,
    fallback: false,
    orphan: true,
    write_only: false,
    self_decided: false,
};

const SELF_DECIDED: Granted = Granted {
    root: false,
    fallback: false,
    orphan: false,
    write_only: false,
    self_decided: true,
};

fn own_work(n: i64) -> StoreError {
    StoreError::Forbidden(format!(
        "#{n} is your own work: someone else decides on it (no self-approval, from any runner or session)"
    ))
}

/// The decider rule: the caller must be the task's decider and must not be the account whose
/// work is judged (the task's owner). Suspended accounts never get here (auth refuses them).
fn judge(t: &Target, account: Uuid, verb: &str) -> R<()> {
    let n = t.seq;
    if !t.is_decider(account) {
        return Err(StoreError::Forbidden(format!(
            "#{n}: only its decider ({}) can {verb} it",
            t.describe_decider()
        )));
    }
    if t.owner_is(account) {
        return Err(own_work(n));
    }
    Ok(())
}

/// The decider rule for an outcome decision (reopen, retry of a discarded task or past its
/// limit, force-release), with the orphan fallback: a task decided by its issuer may be
/// decided by any other lead once the issuer is silent. The issuer also decides on its own
/// account's work ([`Target::issuer_decides_own`], on the lead channel only): reopening or
/// retrying it.
fn judge_outcome(t: &Target, account: Uuid, verb: &str, lead_channel: bool) -> R<Granted> {
    if t.issuer_decides_own(account, lead_channel) {
        return Ok(SELF_DECIDED);
    }
    if !t.is_decider(account) && t.orphan_for(account) {
        return Ok(ORPHAN);
    }
    judge(t, account, verb).map(|_| Granted::default())
}

/// Approve and reject (and taking their supervision): the decider rule, and two
/// widenings: when the decider (the issuer or the named lead) is the account whose submitted
/// work is in review, any other account may approve or reject that submission; and when the
/// issuer decides and is silent, any other lead (the orphan fallback). Never the worker, except
/// the issuer deciding on its own account's work ([`Target::issuer_decides_own`]), and that only
/// on the lead channel (`lead_channel`: a browser session or an MCP call, never a runner's token
/// on the plain API, which gets the "your own work" refusal).
pub fn judge_review(t: &Target, account: Uuid, verb: &str, lead_channel: bool) -> R<Granted> {
    if t.owner_is(account) {
        if t.issuer_decides_own(account, lead_channel) {
            return Ok(SELF_DECIDED);
        }
        return Err(own_work(t.seq));
    }
    if t.is_decider(account) {
        return Ok(Granted::default());
    }
    if t.decider_is_worker() {
        return Ok(Granted {
            fallback: true,
            ..Granted::default()
        });
    }
    if t.orphan_for(account) {
        return Ok(ORPHAN);
    }
    judge(t, account, verb).map(|_| Granted::default())
}

/// Force-release: the decider rule with the orphan fallback; the account that
/// holds the task is told to release it itself.
pub fn judge_force_release(t: &Target, account: Uuid) -> R<Granted> {
    if t.owner_is(account) {
        return Err(StoreError::Forbidden(format!(
            "#{} is held by your own account: release it with its leaseEpoch",
            t.seq
        )));
    }
    // The owner was refused above, so the issuer exception never applies here.
    judge_outcome(t, account, "force-release", false)
}

/// Who may answer a worker's question about the task: its decider (with the
/// orphan fallback), never the account doing the work, except when that account is the
/// task's issuer (a requester clarifying its own task is not self-approval). A supervision
/// lease only excludes others ([`supervision_gate`]); it never grants this right.
/// `issuer_ok`: the issuer exception applies only to a person's session or a lead agent's MCP
/// call, never to a runner's own token (the caller also refuses the runner that asked).
pub fn judge_answer(t: &Target, account: Uuid, issuer_ok: bool) -> R<Granted> {
    let n = t.seq;
    if t.owner_is(account) {
        if issuer_ok && t.issuer == Some(account) {
            return Ok(Granted::default());
        }
        return Err(StoreError::Forbidden(format!(
            "#{n}: your account is doing this work: it cannot answer its own question"
        )));
    }
    if t.is_decider(account) {
        return Ok(Granted::default());
    }
    if t.orphan_for(account) {
        return Ok(ORPHAN);
    }
    Err(StoreError::Forbidden(format!(
        "#{n}: only its decider ({}) can answer its questions",
        t.describe_decider()
    )))
}

// ── Supervision ──────────────────────────────────────────────────────────

/// Why a decision under supervision is refused (409 in both cases).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisionRefusal {
    /// `supervised_by_other`: another account holds the lease (named by its nickname).
    Other(String),
    /// `supervision_lost`: the `supervisorEpoch` sent is not a lease the caller holds now.
    Lost(String),
}

pub fn supervised_by_other(n: i64, s: &Supervisor, verb: &str) -> SupervisionRefusal {
    SupervisionRefusal::Other(format!(
        "#{n} is supervised by {} until {}: only {} can {verb} it until the lease is released or runs out",
        s.name,
        clock::rfc3339_us(&s.until),
        s.name
    ))
}

pub fn supervision_lost(n: i64, epoch: i64, held: Option<&Supervisor>) -> SupervisionRefusal {
    SupervisionRefusal::Lost(match held {
        Some(s) => format!(
            "#{n}: supervisorEpoch {epoch} is stale (now {}): take the supervision again",
            s.epoch
        ),
        None => format!(
            "#{n}: no supervision lease is held at supervisorEpoch {epoch} (it ran out or was released): take it again"
        ),
    })
}

/// The supervision check of a decision (approve, reject, force-release; later answer): while
/// a lease is held only its holder decides, and a `supervisorEpoch` sent must be the lease the
/// caller holds now. Without a lease and without an epoch, nothing changes (today's rules).
/// The lease only excludes others: the caller must pass the decision's own rights check too.
/// One exception: a lease taken through the orphan fallback is pre-empted by the decider by
/// right (the issuer came back); `Ok(Some(lease))` names the lease the caller must end.
pub fn supervision_gate(
    t: &Target,
    account: Uuid,
    epoch: Option<i64>,
    verb: &str,
) -> Result<Option<Supervisor>, SupervisionRefusal> {
    match (&t.supervisor, epoch) {
        (Some(s), None) if s.account != account && s.fallback && t.is_decider(account) => {
            Ok(Some(s.clone()))
        }
        (Some(s), _) if s.account != account => Err(supervised_by_other(t.seq, s, verb)),
        (Some(s), Some(e)) if s.epoch != e => Err(supervision_lost(t.seq, e, Some(s))),
        (None, Some(e)) => Err(supervision_lost(t.seq, e, None)),
        _ => Ok(None),
    }
}

/// The live lease's holder can no longer take it (the decider changed, the issuer came back
/// so the orphan fallback no longer applies, the holder now does the work, …): the lease is
/// void and should be ended. Never true without a live lease.
pub fn holder_ineligible(t: &Target) -> bool {
    t.supervisor
        .as_ref()
        // The holder took the lease through its own rights check, the channel included; here
        // only the task's facts can have changed. The channel is not stored with the lease,
        // and passing `true` is still exact: an account becomes the task's owner only by
        // claiming it (the store sets an owner on no other write), and that claim ends the
        // account's own lease in the same transaction (`holder_claimed` in [`after_write`]).
        // So a live lease whose holder owns the task was taken, and renewed, while it owned
        // the task: through [`Target::issuer_decides_own`], on the lead channel. A lease
        // taken off that channel on another account's work never turns into an own-work
        // lease. Should any other write ever set an owner, it must end the lease the same way.
        .is_some_and(|s| judge_review(t, s.account, "supervise", true).is_err())
}

/// The note the store records with a decision made through the orphan fallback: the caller's
/// reason (cut to fit the store's limit), then why.
pub fn orphan_note(reason: Option<&str>, after: std::time::Duration) -> String {
    let secs = after.as_secs();
    let span = if secs >= 3600 && secs.is_multiple_of(3600) {
        format!("{} h", secs / 3600)
    } else {
        format!("{secs} s")
    };
    let why = format!(
        "decided by another lead: the issuer has shown no lead activity for {span} (orphan fallback)"
    );
    match reason.map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) => {
            let room = board_store::model::MAX_REASON_CHARS.saturating_sub(why.chars().count() + 3);
            let r: String = r.chars().take(room).collect();
            format!("{r} | {why}")
        }
        None => why,
    }
}

/// Record the first orphan-fallback decision on a task (`orphan_fallback_at`); true when this
/// was the first.
pub async fn note_orphan(db: &Db, c: &mut PgConnection, uid: &str, now: OffsetDateTime) -> R<bool> {
    let first: Option<i32> = sqlx::query_scalar(&db.s(
        "UPDATE @@.task_meta SET orphan_fallback_at = $2 WHERE task_uid = $1 AND orphan_fallback_at IS NULL RETURNING 1",
    ))
    .bind(uid)
    .bind(now)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(first.is_some())
}

/// End the task's supervision lease (`reason`: `decided`, `decider_changed`,
/// `holder_claimed`, `not_eligible`, `preempted`). Returns `{supervisor, name, epoch, reason}`
/// for the `task.supervision_released` change row when a lease was live at `now`.
pub async fn end_lease(
    db: &Db,
    c: &mut PgConnection,
    uid: &str,
    now: OffsetDateTime,
    reason: &str,
) -> R<Option<Value>> {
    let row: Option<(Uuid, bool, i64, Option<String>)> = sqlx::query_as(&db.s(
        "UPDATE @@.task_meta m SET supervisor_uid = NULL, supervisor_lease_until = NULL, supervisor_by_fallback = false
         FROM (SELECT task_uid, supervisor_uid AS holder, supervisor_lease_until AS until FROM @@.task_meta
               WHERE task_uid = $1 FOR UPDATE) old
         WHERE m.task_uid = old.task_uid AND old.holder IS NOT NULL
         RETURNING old.holder, old.until > $2, m.supervisor_epoch,
           (SELECT nickname FROM @@.accounts WHERE uid = old.holder)",
    ))
    .bind(uid)
    .bind(now)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(row.filter(|r| r.1).map(|(holder, _, epoch, name)| {
        json!({ "supervisor": holder.to_string(), "name": name, "epoch": epoch, "reason": reason })
    }))
}

/// Put an ended lease in the answer (`supervisionEnded`, for the change row); the first one
/// a request ends wins (one request ends at most one live lease).
pub fn note_lease_ended(v: &mut Value, ended: Option<Value>) {
    if let Some(e) = ended {
        if v.is_object() && v.get("supervisionEnded").is_none() {
            v["supervisionEnded"] = e;
        }
    }
}

/// Lead activity is written at most this often per account (seconds).
pub const LEAD_ACTIVITY_EVERY_SECS: f64 = 60.0;

/// Move the account's `last_lead_activity_at` to `now`: called for lead acts only
/// (board::Job::lead_act). Skipped when it moved within the last minute, so busy leads do not
/// lock their account row on every write.
pub async fn lead_activity(
    db: &Db,
    c: &mut PgConnection,
    account: Uuid,
    now: OffsetDateTime,
) -> R<()> {
    sqlx::query(&db.s(
        "UPDATE @@.accounts SET last_lead_activity_at = $2
         WHERE uid = $1 AND (last_lead_activity_at IS NULL OR last_lead_activity_at < $2 - make_interval(secs => $3))",
    ))
    .bind(account)
    .bind(now)
    .bind(LEAD_ACTIVITY_EVERY_SECS)
    .execute(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(())
}

/// The server's decision check for one task write, before the store call. Returns what the
/// store is told for this one call (`root` only after the rule passed, never from the
/// client, only for the operations matched below).
pub fn rights(
    op: &str,
    input: &TaskOpInput,
    ext: &TaskExt,
    t: &Target,
    account: Uuid,
    lead_channel: bool,
) -> R<Granted> {
    let n = t.seq;
    let finished = matches!(t.state.as_str(), "done" | "failed" | "cancelled");
    let held = matches!(t.state.as_str(), "claimed" | "blocked");
    let creator = t.creator_is(account);
    let owner_held = t.owner_is(account) && held;
    match op {
        "approve" => judge_review(t, account, "approve", lead_channel),
        "reject" => judge_review(t, account, "reject", lead_channel),
        "reopen" if t.state == "done" => {
            judge_outcome(t, account, "reopen", lead_channel).map(|g| Granted { root: true, ..g })
        }
        // A discarded task opens again only by its decider's retry. Recovery: when
        // the decider is the account whose work failed (the store's owner after `fail`), the
        // decider rule refuses everybody (the decider as its own work, the rest as not the
        // decider); then the task's issuer or creator may retry it. No team admin exists in
        // the board's rights, so nobody else.
        "retry" if t.discarded() => {
            let decider_failed = t.decider_account().is_some_and(|d| t.owner_is(d));
            if decider_failed && (t.issuer == Some(account) || t.creator_is(account)) {
                return Ok(Granted {
                    root: true,
                    fallback: true,
                    ..Granted::default()
                });
            }
            // With decider `any_lead` (no one account named, so the recovery above does not
            // apply) the issuer whose own runner failed it retries through the issuer exception
            // (lead channel only); before it, nobody could.
            judge_outcome(t, account, "retry a discarded task like", lead_channel)
                .map(|g| Granted { root: true, ..g })
        }
        "retry" if t.state == "failed" && t.attempt >= t.max_attempts => {
            judge_outcome(t, account, "retry past its attempt limit", lead_channel)
                .map(|g| Granted { root: true, ..g })
        }
        "cancel" if !creator && !matches!(t.state.as_str(), "done" | "cancelled") => {
            judge(t, account, "cancel").map(|_| root(true))
        }
        "edit" => {
            let mut granted = false;
            if ext.decider.is_some() {
                // Who decides is changed only by the issuer or the lead it names, never by
                // the account whose work it is.
                if t.owner_is(account) {
                    return Err(own_work(n));
                }
                if !(t.issuer == Some(account) || t.decider == Decider::Lead(account)) {
                    return Err(StoreError::Forbidden(format!(
                        "#{n}: only its issuer or the lead it names can change its decider"
                    )));
                }
                granted = true;
            }
            if ext.kind.is_some() {
                if owner_held {
                    return Err(StoreError::Forbidden(format!(
                        "#{n} is yours while you hold it: its owner cannot change its type"
                    )));
                }
                if !(t.issuer == Some(account) || t.is_decider(account)) {
                    return Err(StoreError::Forbidden(format!(
                        "#{n}: only its issuer or its decider can change its type"
                    )));
                }
                granted = true;
            }
            // Product and repository route the task to runners: the same rule as its type.
            if ext.routing() {
                if owner_held {
                    return Err(StoreError::Forbidden(format!(
                        "#{n} is yours while you hold it: its owner cannot change its product or repository, workspace or budget"
                    )));
                }
                if !(t.issuer == Some(account) || t.is_decider(account)) {
                    return Err(StoreError::Forbidden(format!(
                        "#{n}: only its issuer or its decider can change its product or repository, workspace or budget"
                    )));
                }
                // The working runner read these when it claimed; they stay put until
                // the task is open again. A budget may change (the runner reads the smaller
                // limit from its next read of the task).
                if held && ext.workspace_fields() {
                    return Err(StoreError::Conflict(format!(
                        "#{n} is being worked on: its workspace, repository and baseRef cannot change while it is claimed or blocked; release it or wait until it is open"
                    )));
                }
                granted = true;
            }
            // Scope and capability decide who may run the task: its issuer or its
            // decider change them, never the account working on it, and never while it is held.
            if ext.trust_fields() {
                if owner_held {
                    return Err(StoreError::Forbidden(format!(
                        "#{n} is yours while you hold it: its owner cannot change its scope or capability"
                    )));
                }
                if !(t.issuer == Some(account) || t.is_decider(account)) {
                    return Err(StoreError::Forbidden(format!(
                        "#{n}: only its issuer or its decider can change its scope or capability"
                    )));
                }
                if held {
                    return Err(StoreError::Conflict(format!(
                        "#{n} is being worked on: its scope and capability cannot change while it is claimed or blocked; release it or wait until it is open"
                    )));
                }
                granted = true;
            }
            let store_fields = input.title.is_some()
                || input.body.is_some()
                || input.priority.is_some()
                || input.labels.is_some()
                || input.review.is_some();
            let need =
                input.review.is_some() || (store_fields && (finished || !(creator || owner_held)));
            if need {
                let verb = if input.review.is_some() {
                    "change whether it needs review for"
                } else if finished {
                    "edit a finished task like"
                } else {
                    "edit"
                };
                judge(t, account, verb)?;
                granted = true;
            }
            Ok(root(granted))
        }
        "dep_add" | "dep_remove" if !(creator || owner_held) => {
            judge(t, account, "change the dependencies of").map(|_| root(true))
        }
        _ => Ok(Granted::default()),
    }
}

// ── Lease epoch ──────────────────────────────────────────────────────────

fn lost(n: i64, msg: &str) -> StoreError {
    StoreError::LeaseLost(format!("#{n}: {msg}"))
}

/// The epoch check of a worker write: the given epoch must be the task's current
/// one, its attempt still open, that attempt's runner the caller's runner and the caller's
/// account the store's owner; anything else is 409 `lease_lost` before the store is called.
/// A task claimed before v6 has no attempt: epoch 0 is accepted for it while it has none (the
/// store still checks the owner). Returns the open attempt's id.
pub async fn check_epoch(
    db: &Db,
    c: &mut PgConnection,
    t: &Target,
    given: Option<i64>,
    w: Writer,
) -> R<Option<i64>> {
    let n = t.seq;
    let Some(e) = given else {
        return Err(lost(
            n,
            "leaseEpoch is required: send the leaseEpoch your claim returned",
        ));
    };
    if t.lease_epoch == 0 {
        let any: bool = sqlx::query_scalar(
            &db.s("SELECT EXISTS (SELECT 1 FROM @@.task_attempts WHERE task_uid = $1)"),
        )
        .bind(&t.uid)
        .fetch_one(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
        if e == 0 && !any {
            return Ok(None);
        }
        return Err(lost(n, &format!("lease epoch {e} is not this task's")));
    }
    if e != t.lease_epoch {
        return Err(lost(
            n,
            &format!(
                "lease epoch {e} is stale (now {}): the task was claimed again; stop and discard this work",
                t.lease_epoch
            ),
        ));
    }
    let open: Option<(i64, Option<Uuid>, Uuid)> = sqlx::query_as(
        &db.s("SELECT id, runner_uid, account_uid FROM @@.task_attempts
         WHERE task_uid = $1 AND lease_epoch = $2 AND ended_at IS NULL"),
    )
    .bind(&t.uid)
    .bind(e)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    match open {
        Some((id, runner, account)) => {
            if runner.is_none() || runner != w.runner {
                return Err(lost(
                    n,
                    &format!("the attempt of lease epoch {e} is held by another runner: only the runner that claimed it writes as its worker"),
                ));
            }
            if account != w.account || !t.owner_is(w.account) {
                return Err(lost(
                    n,
                    &format!("the attempt of lease epoch {e} is another account's"),
                ));
            }
            Ok(Some(id))
        }
        None => Err(lost(
            n,
            &format!("the attempt of lease epoch {e} has ended (its lease ran out or it finished)"),
        )),
    }
}

// ── claim-next by type ───────────────────────────────────────────────────

/// The task `t` (aliased `t`) has a stored base artifact.
pub const BASE_STORED: &str = "EXISTS (SELECT 1 FROM @@.artifacts ba WHERE ba.task_uid = t.id AND ba.kind = 'base' AND ba.state = 'stored')";

/// The task `claim-next` with `type` takes: like the store's pick (open, ready, labels,
/// priority, then number), of the given type (tasks without a meta row are `other`). The
/// caller expires the team's ran-out leases first (as the store's claim-next does, the
/// caller's own included), so only open tasks are candidates.
///
/// Only tasks this caller may run are candidates (the same rule as a direct claim,
/// [`foreign_refusal`], in SQL): the caller's account is the task's issuer account (for a task
/// without a meta row, its store creator when that is an account here), or the task's scope
/// is `any`, its workspace is not `fork`, its class is not `secrets`, the runner accepts `any`
/// and the class, a `code`
/// task needs `workspace = bundle` and a runner with `isolation = container` or write-only
/// mode, and its base artifact must be stored (a foreign runner never takes a bundle task it
/// cannot start), and the caller's account has no `hold_limit` end on the task within
/// `foreign_hold_cooldown`. A runner that declares `companyOnly` also needs the issuer to be
/// its account's company ([`crate::company::issuer_in_company_sql`], right after the workspace
/// clause as in [`foreign_refusal`]), and is never given a task with no issuer account (no
/// company; as `board::claim_gate`). The filter is in the query, so `FOR UPDATE SKIP LOCKED`
/// still takes the first task in order among those.
#[allow(clippy::too_many_arguments)]
pub async fn pick(
    db: &Db,
    c: &mut PgConnection,
    team_uid: &str,
    kind: Option<&str>,
    labels: &[String],
    account: Uuid,
    trust: &RunnerTrust,
    foreign_spent: bool,
    prio: &crate::blocks::Gate,
) -> R<Option<i64>> {
    // The issuer account's daily limit (its own runners against their own usage, other
    // accounts' runners against its total), and the runner's cap for other accounts' work
    // (`foreign_spent`: the foreign branch is closed).
    let issuer = "(CASE WHEN m.task_uid IS NULL THEN ca.uid ELSE m.issuer_account_uid END)";
    let exhausted = crate::budget::issuer_exhausted_sql(issuer, "$4", "$10", "$11");
    // A blocked pair (either direction) never matches.
    let blocked = crate::blocks::blocked_sql(issuer, "$4");
    // `min_gravity`, probation and the priority window (only when enabled).
    let priority = crate::blocks::priority_sql("$12", "$13", "$14", "$15", "$16", "$17");
    // The caller's company (only looked up for a `companyOnly` runner; None
    // then matches no issuer).
    let company = crate::company::issuer_in_company_sql(issuer, "$20");
    let caller_company = if trust.company_only {
        crate::company::company_of_account(db, c, account).await?
    } else {
        None
    };
    sqlx::query_scalar(&db.s(&format!(
        "SELECT t.seq FROM @@.tasks t LEFT JOIN @@.task_meta m ON m.task_uid = t.id
         LEFT JOIN @@.accounts ca ON m.task_uid IS NULL AND ca.uid::text = t.created_by_id
         WHERE t.team_uid = $1 AND t.deleted_at IS NULL AND t.state = 'open'
           AND ($3::text IS NULL OR coalesce(m.type, 'other') = $3)
           AND (((CASE WHEN m.task_uid IS NULL THEN ca.uid ELSE m.issuer_account_uid END) IS NULL AND NOT $19)
             OR (CASE WHEN m.task_uid IS NULL THEN ca.uid ELSE m.issuer_account_uid END) = $4
             OR (m.scope = 'any' AND m.capability <> 'secrets' AND $5 AND NOT $9
                 AND m.workspace IS DISTINCT FROM 'fork'
                 AND m.capability = ANY($6::text[]) AND (m.capability <> 'code' OR (m.workspace = 'bundle' AND ($7 OR $18)))
                 AND (NOT $19 OR {company})
                 AND (m.workspace IS DISTINCT FROM 'bundle' OR ({BASE_STORED} AND t.needs_review <> 0))
                 AND NOT {blocked} AND {priority}
                 AND NOT EXISTS (SELECT 1 FROM @@.task_attempts h WHERE h.task_uid = t.id AND h.account_uid = $4
                   AND h.end_reason = 'hold_limit' AND h.ended_at > clock_timestamp() - make_interval(secs => $8))))
           AND m.discarded_at IS NULL
           AND ({issuer} IS NULL OR NOT {exhausted})
           AND NOT {UNMET_DEPS}
           AND (cardinality($2::text[]) = 0 OR EXISTS (SELECT 1 FROM jsonb_array_elements_text(t.labels::jsonb) l(v)
                WHERE l.v = ANY($2::text[])))
         ORDER BY t.priority DESC, t.seq LIMIT 1 FOR UPDATE OF t SKIP LOCKED"
    )))
    .bind(team_uid)
    .bind(labels)
    .bind(kind)
    .bind(account)
    .bind(trust.accepts_any)
    .bind(&trust.classes)
    .bind(trust.container)
    .bind(db.foreign_hold_cooldown.as_secs_f64())
    .bind(foreign_spent)
    .bind(db.issuer_daily_max_tokens)
    .bind(db.issuer_daily_max_cost_micros)
    .bind(prio.enabled)
    .bind(prio.micros)
    .bind(prio.probation)
    .bind(prio.probation_max_tokens)
    .bind(prio.in_window)
    .bind(prio.window_secs)
    .bind(trust.write_only)
    .bind(trust.company_only)
    .bind(caller_company)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))
}

/// The task has a stored base artifact.
pub async fn base_stored(db: &Db, c: &mut PgConnection, task_uid: &str) -> R<bool> {
    sqlx::query_scalar(&db.s(
        "SELECT EXISTS (SELECT 1 FROM @@.artifacts WHERE task_uid = $1 AND kind = 'base' AND state = 'stored')",
    ))
    .bind(task_uid)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| db_err(db, e))
}

/// Why the result of another account's `bundle` attempt is refused (None:
/// it is accepted). The result names the stored `result` artifact of the task's current open
/// attempt as `result.artifacts.result` (an artifact id), and no branch or commit (the work
/// comes back only as that artifact; the issuer's runner lands it).
pub async fn result_artifact_refusal(
    db: &Db,
    c: &mut PgConnection,
    t: &Target,
    result: Option<&board_store::model::ResultInput>,
) -> R<Option<String>> {
    let n = t.seq;
    // The lock an upload's finish takes (`artifacts.rs` `finish`, FOR UPDATE on the task's meta
    // row): a newer result that replaces the named one finishes either before this check (the
    // named one is then `deleting` and refused) or after this transaction commits. Held until
    // the submit commits; no reliance on the isolation level.
    sqlx::query(&db.s("SELECT 1 FROM @@.task_meta WHERE task_uid = $1 FOR UPDATE"))
        .bind(&t.uid)
        .fetch_optional(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
    let Some(result) = result else {
        return Ok(Some(format!(
            "#{n} is another account's bundle task: its result must name the stored result artifact of this attempt (result.artifacts.result)"
        )));
    };
    if result
        .branch
        .as_deref()
        .is_some_and(|b| !b.trim().is_empty())
        || result
            .commit
            .as_deref()
            .is_some_and(|b| !b.trim().is_empty())
    {
        return Ok(Some(format!(
            "#{n} is another account's bundle task: its result is the result artifact, not a branch or commit (leave result.branch and result.commit out)"
        )));
    }
    if result
        .worktree
        .as_deref()
        .is_some_and(|w| !w.trim().is_empty())
    {
        return Ok(Some(format!(
            "#{n} is another account's bundle task: its result is the result artifact, not a worktree (leave result.worktree out)"
        )));
    }
    if let Some(k) = result.artifacts.keys().find(|k| k.as_str() != "result") {
        return Ok(Some(format!(
            "#{n} is another account's bundle task: result.artifacts takes only the key result (not {})",
            k.chars().take(40).collect::<String>().escape_debug()
        )));
    }
    let Some(raw) = result.artifacts.get("result") else {
        return Ok(Some(format!(
            "#{n} is another account's bundle task: its result must name the stored result artifact of this attempt (result.artifacts.result)"
        )));
    };
    let not_this = || {
        Some(format!(
            "#{n}: result.artifacts.result is not a stored result artifact of this attempt (upload the result first, then submit its id)"
        ))
    };
    let Ok(id) = Uuid::parse_str(raw.trim()) else {
        return Ok(not_this());
    };
    let ok: bool = sqlx::query_scalar(&db.s(
        "SELECT EXISTS (SELECT 1 FROM @@.artifacts a JOIN @@.task_attempts x ON x.id = a.attempt_id
           WHERE a.id = $1 AND a.task_uid = $2 AND a.kind = 'result' AND a.state = 'stored'
             AND x.task_uid = $2 AND x.ended_at IS NULL AND x.lease_epoch = $3)",
    ))
    .bind(id)
    .bind(&t.uid)
    .bind(t.lease_epoch)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(if ok { None } else { not_this() })
}

/// Why a "no changes" submit of another account's bundle attempt is refused
/// (None: it is accepted). It carries a non-empty `result.summary` (why nothing needed
/// changing; the board text rules already ran) and nothing to land: no artifact, branch,
/// commit or worktree. The lease (epoch) check ran before, as for every submit.
pub fn no_changes_refusal(
    t: &Target,
    result: Option<&board_store::model::ResultInput>,
) -> Option<String> {
    let n = t.seq;
    let Some(r) = result else {
        return Some(format!(
            "#{n}: a no-changes result needs result.summary (say why nothing needed changing)"
        ));
    };
    let set = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
    if !r.artifacts.is_empty() || set(&r.branch) || set(&r.commit) || set(&r.worktree) {
        return Some(format!(
            "#{n}: a no-changes result carries no artifact, branch, commit or worktree (upload and submit the result instead, or leave them out)"
        ));
    }
    if !set(&r.summary) {
        return Some(format!(
            "#{n}: a no-changes result needs result.summary (say why nothing needed changing)"
        ));
    }
    None
}

/// Why a no-changes submit is refused because the open attempt already
/// uploaded a result (stored or still writing): it would stay stored and never be landed.
/// Takes the lock an upload's finish takes (FOR UPDATE on the task's meta row).
pub async fn no_changes_uploaded(db: &Db, c: &mut PgConnection, t: &Target) -> R<Option<String>> {
    sqlx::query(&db.s("SELECT 1 FROM @@.task_meta WHERE task_uid = $1 FOR UPDATE"))
        .bind(&t.uid)
        .fetch_optional(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
    let uploaded: bool = sqlx::query_scalar(&db.s(
        "SELECT EXISTS (SELECT 1 FROM @@.artifacts a JOIN @@.task_attempts x ON x.id = a.attempt_id
           WHERE a.task_uid = $1 AND a.kind = 'result' AND a.state IN ('writing','stored')
             AND x.task_uid = $1 AND x.ended_at IS NULL)",
    ))
    .bind(&t.uid)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(uploaded.then(|| {
        format!(
            "#{}: this attempt uploaded a result: submit it (result.artifacts.result) instead of no changes",
            t.seq
        )
    }))
}

/// `account`'s latest `hold_limit` end on this task, when it is younger
/// than `cooldown` (that account's runners may not take the task again until then).
pub async fn hold_cooldown_until(
    db: &Db,
    c: &mut PgConnection,
    task_uid: &str,
    account: Uuid,
    cooldown: std::time::Duration,
) -> R<Option<OffsetDateTime>> {
    sqlx::query_scalar(&db.s(
        "SELECT max(ended_at) + make_interval(secs => $3) FROM @@.task_attempts
         WHERE task_uid = $1 AND account_uid = $2 AND end_reason = 'hold_limit'
         HAVING max(ended_at) > clock_timestamp() - make_interval(secs => $3)",
    ))
    .bind(task_uid)
    .bind(account)
    .bind(cooldown.as_secs_f64())
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))
    .map(Option::flatten)
}

/// How many open attempts the runner holds (every team), for the cap at its
/// declared `poolMax`; the open attempt on `except` (a claim of a task this runner holds
/// already replaces it) is not counted, nor an attempt whose store lease already ran out (the
/// expiry or the sweeper ends it).
pub async fn open_attempts_of(
    db: &Db,
    c: &mut PgConnection,
    runner: Uuid,
    except: Option<&str>,
) -> R<i64> {
    sqlx::query_scalar(&db.s(
        "SELECT count(*) FROM @@.task_attempts x JOIN @@.tasks t ON t.id = x.task_uid
         WHERE x.runner_uid = $1 AND x.ended_at IS NULL AND x.task_uid IS DISTINCT FROM $2
           AND t.deleted_at IS NULL AND t.state IN ('claimed','blocked')
           AND (t.lease_until IS NULL OR t.lease_until >= (extract(epoch FROM clock_timestamp()) * 1000)::bigint)",
    ))
    .bind(runner)
    .bind(except)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| db_err(db, e))
}

/// An open task waits for a dependency that is neither done nor cancelled (the store's rule).
pub(crate) const UNMET_DEPS: &str =
    "EXISTS (SELECT 1 FROM @@.task_deps d JOIN @@.tasks x ON x.id = d.depends_on_id
    WHERE d.task_id = t.id AND d.deleted_at IS NULL AND x.deleted_at IS NULL
      AND x.state NOT IN ('done','cancelled'))";

/// The answer of an untyped `claim-next` that found nothing, in the store's shape (`open`,
/// `waiting`, `none`); discarded tasks are not counted as open.
pub async fn none_ready(
    db: &Db,
    c: &mut PgConnection,
    team_uid: &str,
    labels: &[String],
    expired: Vec<Value>,
) -> R<Value> {
    let (open, waiting): (i64, i64) = sqlx::query_as(&db.s(&format!(
        "SELECT count(*), count(*) FILTER (WHERE {UNMET_DEPS})
         FROM @@.tasks t LEFT JOIN @@.task_meta m ON m.task_uid = t.id
         WHERE t.team_uid = $1 AND t.deleted_at IS NULL AND t.state = 'open' AND m.discarded_at IS NULL
           AND (cardinality($2::text[]) = 0 OR EXISTS (SELECT 1 FROM jsonb_array_elements_text(t.labels::jsonb) l(v)
                WHERE l.v = ANY($2::text[])))"
    )))
    .bind(team_uid)
    .bind(labels)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let none = if open == 0 {
        "no open task to claim".to_string()
    } else {
        format!("no open task is ready: {waiting} wait for dependencies")
    };
    Ok(json!({
        "action": "claim", "task": Value::Null, "open": open, "waiting": waiting,
        "expired": expired, "none": none,
    }))
}

/// Count one failed attempt of a task, in the transaction that ended it. When the
/// count reaches the store's `max_attempts` and the store's state is open or failed, the task
/// is marked discarded with `reason`; returns `{team, seq, reason, failures}` for the
/// `task.discarded` change row then. Called after the store's write, so the state is the new
/// one; the task's row is locked by that write already (lock order team, task, then meta).
pub async fn count_failure(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    uid: &str,
    reason: &str,
    attempt: i64,
) -> R<Option<Value>> {
    debug_assert!(reason == FAILED || counts_as_failure(reason));
    // Every counted failure is recorded against the attempt's account and runner (read-only
    // counts: these rows pause nobody). Counting a foreign account's failures once per task is
    // not done yet.
    let who: Option<(Uuid, Option<Uuid>, bool)> = sqlx::query_as(
        &db.s("SELECT account_uid, runner_uid, is_foreign FROM @@.task_attempts WHERE id = $1"),
    )
    .bind(attempt)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    // A foreign attempt's counted failure raises its runner's and account's pause
    // streak (and may pause them).
    crate::blocks::note_foreign_end(db, c, now, attempt, reason).await?;
    if let Some((account, runner, foreign)) = who {
        // Lock order of every `failure_counts` writer: the runner's row, then the account's.
        for (kind, subject) in [("runner", runner), ("account", Some(account))] {
            let Some(subject) = subject else { continue };
            sqlx::query(&db.s(
                "INSERT INTO @@.failure_counts (kind, subject, counted, foreign_counted) VALUES ($1, $2, 1, $3)
                 ON CONFLICT (kind, subject) DO UPDATE SET counted = @@.failure_counts.counted + 1,
                   foreign_counted = @@.failure_counts.foreign_counted + excluded.foreign_counted",
            ))
            .bind(kind)
            .bind(subject)
            .bind(i64::from(foreign))
            .execute(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
        }
    }
    // (team, seq, failures, already marked, the store's state, its max_attempts)
    let row: Option<(String, i64, i32, bool, String, i64)> = sqlx::query_as(&db.s(
        "UPDATE @@.task_meta m SET failures_since_reset = m.failures_since_reset + 1
         FROM @@.tasks t WHERE m.task_uid = $1 AND t.id = m.task_uid
         RETURNING m.team, m.seq, m.failures_since_reset, m.discarded_at IS NOT NULL, t.state, t.max_attempts",
    ))
    .bind(uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let Some((team, seq, failures, marked, state, max)) = row else {
        return Ok(None);
    };
    if marked || !matches!(state.as_str(), "open" | "failed") || i64::from(failures) < max.max(1) {
        return Ok(None);
    }
    sqlx::query(
        &db.s("UPDATE @@.task_meta SET discarded_at = $2, discard_reason = $3 WHERE task_uid = $1"),
    )
    .bind(uid)
    .bind(now)
    .bind(reason)
    .execute(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    // The discard is a gravity event about the account whose failure discarded it.
    if let Some((account, _, _)) = who {
        gravity(
            db,
            c,
            now,
            account,
            "task_discarded",
            &team,
            uid,
            Some(attempt),
            None,
            json!({ "reason": reason, "failures": failures }),
        )
        .await?;
    }
    Ok(Some(
        json!({ "team": team, "seq": seq, "reason": reason, "failures": failures }),
    ))
}

/// Clear the discarded mark and start the count again (the decider's retry, a reopen).
async fn reset_failures(db: &Db, c: &mut PgConnection, uid: &str) -> R<()> {
    sqlx::query(&db.s(
        "UPDATE @@.task_meta SET failures_since_reset = 0, discarded_at = NULL, discard_reason = NULL
         WHERE task_uid = $1",
    ))
    .bind(uid)
    .execute(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(())
}

/// Add discard entries to an answer's `discarded` list (the change rows are made from it).
pub fn note_discarded(v: &mut Value, list: Vec<Value>) {
    if list.is_empty() || !v.is_object() {
        return;
    }
    match v.get_mut("discarded").and_then(Value::as_array_mut) {
        Some(a) => a.extend(list),
        None => v["discarded"] = Value::Array(list),
    }
}

// ── Writes after the store call ──────────────────────────────────────────

/// Who writes, as Barycenter records it.
#[derive(Debug, Clone, Copy)]
pub struct Writer {
    pub account: Uuid,
    pub runner: Option<Uuid>,
}

impl Writer {
    fn written_by(&self) -> &'static str {
        if self.runner.is_some() {
            "agent"
        } else {
            "person"
        }
    }
}

/// The task's meta row; a pre-v6 task gets one with the pre-v6 defaults (type other; decider
/// issuer when the store's creator is an account here, any_lead otherwise; origin unknown).
pub(crate) async fn ensure_meta(db: &Db, c: &mut PgConnection, task_uid: &str) -> R<()> {
    sqlx::query(&db.s(
        "INSERT INTO @@.task_meta (task_uid, team, seq, type, decider, issuer_account_uid, written_by, legacy,
           created_at, lease_epoch)
         SELECT t.id, tm.team, t.seq, 'other', CASE WHEN ca.uid IS NULL THEN 'any_lead' ELSE 'issuer' END,
           ca.uid, 'unknown', true, to_timestamp(t.created_at / 1000.0), 0
         FROM @@.tasks t JOIN @@.teams tm ON tm.uid = t.team_uid
         LEFT JOIN @@.accounts ca ON ca.uid::text = t.created_by_id
         WHERE t.id = $1
         ON CONFLICT (task_uid) DO NOTHING",
    ))
    .bind(task_uid)
    .execute(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(())
}

const TIME_COLS: [&str; 14] = [
    "first_claimed_at",
    "started_at",
    "last_checkpoint_at",
    "submitted_at",
    "approved_at",
    "rejected_at",
    "cancelled_at",
    "failed_at",
    "finalized_at",
    "first_finalized_at",
    // The latest supervision take while in review; the first orphan-fallback
    // decision.
    "review_claimed_at",
    "orphan_fallback_at",
    // The last question asked about the task, and the last one answered.
    "question_asked_at",
    "question_answered_at",
];

/// How a lifecycle time changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Set {
    /// Set when still empty (first time only).
    Once,
    /// Set to now (the latest cycle).
    Latest,
    /// Cleared (reopen, retry).
    Clear,
}

async fn set_times(
    db: &Db,
    c: &mut PgConnection,
    task_uid: &str,
    cols: &[(&str, Set)],
    now: OffsetDateTime,
) -> R<()> {
    let sets: Vec<String> = cols
        .iter()
        .filter(|(c, _)| TIME_COLS.contains(c))
        .map(|(c, how)| match how {
            Set::Once => format!("{c} = coalesce({c}, $2)"),
            Set::Latest => format!("{c} = $2"),
            Set::Clear => format!("{c} = NULL"),
        })
        .collect();
    if sets.is_empty() {
        return Ok(());
    }
    let uses_now = cols.iter().any(|(_, h)| *h != Set::Clear);
    let sql = db.s(&format!(
        "UPDATE @@.task_meta SET {} WHERE task_uid = $1",
        sets.join(", ")
    ));
    let q = sqlx::query(&sql).bind(task_uid);
    let q = if uses_now { q.bind(now) } else { q };
    q.execute(&mut *c).await.map_err(|e| db_err(db, e))?;
    Ok(())
}

/// An attempt as the gravity events describe it.
struct AttemptFacts {
    id: i64,
    account: Uuid,
    claimed_at: OffsetDateTime,
    ended_at: Option<OffsetDateTime>,
    tokens: [i64; 4],
    n: i32,
}

const ATTEMPT_FACTS: &str = "id, account_uid, claimed_at, ended_at, tokens_input, tokens_output,
   tokens_cache_read, tokens_cache_write, n";

fn attempt_facts(r: &sqlx::postgres::PgRow) -> Result<AttemptFacts, sqlx::Error> {
    Ok(AttemptFacts {
        id: r.try_get(0)?,
        account: r.try_get(1)?,
        claimed_at: r.try_get(2)?,
        ended_at: r.try_get(3)?,
        tokens: [r.try_get(4)?, r.try_get(5)?, r.try_get(6)?, r.try_get(7)?],
        n: r.try_get(8)?,
    })
}

impl AttemptFacts {
    fn detail(&self) -> Value {
        let ms = self.ended_at.map(|e| {
            let ms = (e - self.claimed_at).whole_milliseconds();
            i64::try_from(ms).unwrap_or(if ms < 0 { i64::MIN } else { i64::MAX })
        });
        json!({
            "attempt": self.n,
            "durationMs": ms,
            "tokens": {
                "input": self.tokens[0],
                "output": self.tokens[1],
                "cacheRead": self.tokens[2],
                "cacheWrite": self.tokens[3],
                "total": self.tokens.iter().sum::<i64>(),
            },
        })
    }
}

/// Close the task's open attempt (if any) with `outcome` and, when given, why
/// (`end_reason`, one of [`END_REASONS`]).
async fn close_open(
    db: &Db,
    c: &mut PgConnection,
    task_uid: &str,
    outcome: &str,
    error: Option<&str>,
    end_reason: Option<&str>,
    now: OffsetDateTime,
) -> R<Option<AttemptFacts>> {
    close_open_streak(db, c, task_uid, outcome, error, end_reason, now, true).await
}

/// [`close_open`]; `ends_streak`: whether work handed in ends a foreign pause streak (false
/// only for a no-changes submit).
#[allow(clippy::too_many_arguments)]
async fn close_open_streak(
    db: &Db,
    c: &mut PgConnection,
    task_uid: &str,
    outcome: &str,
    error: Option<&str>,
    end_reason: Option<&str>,
    now: OffsetDateTime,
    ends_streak: bool,
) -> R<Option<AttemptFacts>> {
    debug_assert!(end_reason.is_none_or(|r| END_REASONS.contains(&r)));
    let row = sqlx::query(&db.s(&format!(
        "UPDATE @@.task_attempts SET ended_at = $3, outcome = $2, error = coalesce($4, error), end_reason = $5
         WHERE task_uid = $1 AND ended_at IS NULL RETURNING {ATTEMPT_FACTS}"
    )))
    .bind(task_uid)
    .bind(outcome)
    .bind(now)
    .bind(error)
    .bind(end_reason)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let facts = row
        .as_ref()
        .map(attempt_facts)
        .transpose()
        .map_err(|e| db_err(db, e))?;
    // Work handed in ends a foreign pause streak.
    if let (Some(a), true) = (
        &facts,
        ends_streak && matches!(outcome, "submitted" | "done"),
    ) {
        crate::blocks::note_foreign_success(db, c, a.id).await?;
    }
    Ok(facts)
}

/// Which budget a `budget exceeded` release crossed, from the open attempt's
/// reported totals (every kind of token; the cost estimate) and the task's own budget
/// ([`BUDGET_CODES`]). No open attempt or no task budget: the runner's own limit.
async fn budget_code(db: &Db, c: &mut PgConnection, uid: &str) -> R<&'static str> {
    // (task's token limit, its cost limit in micro-dollars, tokens used, cost estimate)
    // The server's own cost when it is known (the runner's estimate otherwise).
    type Use = (Option<i64>, Option<i64>, i64, Option<f64>, Option<i64>);
    let row: Option<Use> = sqlx::query_as(&db.s(
        "SELECT m.budget_max_tokens, m.budget_max_cost_micros,
           (x.tokens_input + x.tokens_output + x.tokens_cache_read + x.tokens_cache_write)::bigint,
           x.cost_usd_estimate, x.cost_server_micros
         FROM @@.task_meta m JOIN @@.task_attempts x ON x.task_uid = m.task_uid AND x.ended_at IS NULL
         WHERE m.task_uid = $1",
    ))
    .bind(uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let crossed = row.is_some_and(|(t, m, used, cost, server)| match server {
        Some(s) => t.is_some_and(|t| used > t) || m.is_some_and(|m| s > m),
        None => {
            let b = TaskBudget {
                max_tokens: t,
                max_cost_micros: m,
            };
            budget_crossed(&b, used, cost)
        }
    });
    Ok(if crossed {
        "budget_exceeded"
    } else {
        "runner_budget_exceeded"
    })
}

/// The latest submitted attempt becomes `outcome` (approve → done, reject → rejected).
async fn judge_submitted(
    db: &Db,
    c: &mut PgConnection,
    task_uid: &str,
    outcome: &str,
) -> R<Option<AttemptFacts>> {
    let row = sqlx::query(&db.s(&format!(
        "UPDATE @@.task_attempts SET outcome = $2
         WHERE id = (SELECT id FROM @@.task_attempts WHERE task_uid = $1 AND outcome = 'submitted'
                     ORDER BY n DESC LIMIT 1)
         RETURNING {ATTEMPT_FACTS}"
    )))
    .bind(task_uid)
    .bind(outcome)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    row.as_ref()
        .map(attempt_facts)
        .transpose()
        .map_err(|e| db_err(db, e))
}

async fn latest_attempt(db: &Db, c: &mut PgConnection, task_uid: &str) -> R<Option<AttemptFacts>> {
    let row = sqlx::query(&db.s(&format!(
        "SELECT {ATTEMPT_FACTS} FROM @@.task_attempts WHERE task_uid = $1 ORDER BY n DESC LIMIT 1"
    )))
    .bind(task_uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    row.as_ref()
        .map(attempt_facts)
        .transpose()
        .map_err(|e| db_err(db, e))
}

/// One gravity event (the server is the only writer; the table refuses UPDATE and DELETE).
/// An `about` that is not an account (a pre-v6 owner id) records nothing. The
/// attempt's runner, product, model and foreign mark are copied onto the event, and an
/// approval or rejection records whether it judged the task's first submission (no earlier
/// attempt of the task was rejected).
#[allow(clippy::too_many_arguments)]
async fn gravity(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    about: Uuid,
    kind: &str,
    team: &str,
    task_uid: &str,
    attempt: Option<i64>,
    actor: Option<Uuid>,
    detail: Value,
) -> R<()> {
    sqlx::query(&db.s(
        "INSERT INTO @@.gravity_events (at, account_uid, kind, team, task_uid, task_seq, task_type,
           attempt_id, actor_account_uid, detail, runner_uid, product, model, is_foreign,
           first_submission)
         SELECT $1, a.uid, $3, $4, m.task_uid, m.seq, coalesce(x.task_type, m.type), $6, $7, $8,
           x.runner_uid, x.product, x.model, x.is_foreign,
           CASE WHEN $3 IN ('work_approved', 'work_rejected') AND x.id IS NOT NULL THEN
             NOT EXISTS (SELECT 1 FROM @@.task_attempts y
                         WHERE y.task_uid = m.task_uid AND y.n < x.n AND y.outcome = 'rejected')
           END
         FROM @@.accounts a JOIN @@.task_meta m ON m.task_uid = $5
           LEFT JOIN @@.task_attempts x ON x.id = $6
         WHERE a.uid = $2",
    ))
    .bind(now)
    .bind(about)
    .bind(kind)
    .bind(team)
    .bind(task_uid)
    .bind(attempt)
    .bind(actor)
    .bind(detail)
    .execute(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(())
}

/// Leases the store expired in this transaction (`expired` of its answer): their open
/// attempts end as `expired` (`lease_ran_out`), each with a `lease_expired` event about the
/// worker.
/// Each such failure is counted; tasks it discards go to the answer's `discarded`.
async fn expired(db: &Db, c: &mut PgConnection, now: OffsetDateTime, v: &mut Value) -> R<()> {
    let Some(list) = v.get("expired").and_then(Value::as_array).cloned() else {
        return Ok(());
    };
    let reason = "lease_ran_out";
    let mut discarded = Vec::new();
    for e in &list {
        let (Some(team), Some(seq)) = (
            e.get("team").and_then(Value::as_str),
            e.get("seq").and_then(Value::as_i64),
        ) else {
            continue;
        };
        let uid: Option<String> = sqlx::query_scalar(&db.s(
            "SELECT t.id FROM @@.tasks t JOIN @@.teams tm ON tm.uid = t.team_uid
             WHERE tm.team = $1 AND tm.home_host = $2 AND t.seq = $3 AND t.deleted_at IS NULL",
        ))
        .bind(team)
        .bind(BOARD_HOST)
        .bind(seq)
        .fetch_optional(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
        let Some(uid) = uid else { continue };
        if let Some(d) = end_attempt(db, c, now, team, &uid, reason, true).await? {
            discarded.push(d);
        }
    }
    note_discarded(v, discarded);
    Ok(())
}

/// The server ended the task's open attempt (`reason`: `lease_ran_out`, `runner_gone`,
/// `not_held`): outcome `expired`, a `lease_expired` event about the worker, and, when
/// `count` (the server took the lease back from a holder), one failed attempt counted.
/// Returns the discard entry when this failure discarded the task (None: no attempt was open,
/// nothing counted, or the task is not discarded by it).
pub async fn end_attempt(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    team: &str,
    uid: &str,
    reason: &str,
    count: bool,
) -> R<Option<Value>> {
    // A lease of a suspended account that runs out, or is rescued or
    // left out of a tick, before the sweeper's suspended pass reached it, ends as
    // `account_suspended` and is never counted (its runners can no longer tick or release).
    let suspended: bool = sqlx::query_scalar(&db.s(
        "SELECT EXISTS (SELECT 1 FROM @@.task_attempts x JOIN @@.accounts a ON a.uid = x.account_uid
         WHERE x.task_uid = $1 AND x.ended_at IS NULL AND a.suspended_until > $2)",
    ))
    .bind(uid)
    .bind(now)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let (reason, count) = if suspended {
        ("account_suspended", false)
    } else {
        (reason, count)
    };
    let Some(a) = close_open(db, c, uid, "expired", None, Some(reason), now).await? else {
        return Ok(None);
    };
    let mut detail = a.detail();
    detail["reason"] = json!(reason);
    // Whether this end counted a failure (what the score reads).
    detail["counted"] = json!(count);
    gravity(
        db,
        c,
        now,
        a.account,
        "lease_expired",
        team,
        uid,
        Some(a.id),
        None,
        detail,
    )
    .await?;
    if !count {
        // A foreign attempt held past the hold limit is an abandoned lease for the
        // pause streak (still never a failure of the task).
        if reason == "hold_limit" {
            crate::blocks::note_foreign_end(db, c, now, a.id, reason).await?;
        }
        return Ok(None);
    }
    count_failure(db, c, now, uid, reason, a.id).await
}

/// A read (list, show) that expired leases: their attempts end in the read's transaction
/// (tasks discarded by it are listed in the answer's `discarded`).
pub async fn after_read(db: &Db, c: &mut PgConnection, ctx: &clock::Ctx, v: &mut Value) -> R<()> {
    expired(db, c, ctx.now, v).await
}

/// A task held through a runner, with its open attempt.
#[derive(Debug, Clone)]
pub struct Held {
    pub task_uid: String,
    pub team: String,
    pub seq: i64,
    pub epoch: i64,
    pub attempt: i64,
}

fn held_of(r: &sqlx::postgres::PgRow) -> Result<Held, sqlx::Error> {
    Ok(Held {
        task_uid: r.try_get(0)?,
        team: r.try_get(1)?,
        seq: r.try_get(2)?,
        epoch: r.try_get(3)?,
        attempt: r.try_get(4)?,
    })
}

/// The epochs a lease tick names: each must be the task's current epoch with its attempt open
/// on this runner, and the store must hold the task for this account through this runner.
/// Returns those (to renew and give a heartbeat) and the entries that are not (`lost`: the
/// runner should stop and discard that work).
pub async fn tick_check(
    db: &Db,
    c: &mut PgConnection,
    runner: Uuid,
    account: Uuid,
    tasks: &[(String, i64, i64)],
) -> R<(Vec<Held>, Vec<Value>)> {
    let mut held = Vec::new();
    let mut lost = Vec::new();
    // An entry listed twice is checked, renewed and counted once.
    let mut seen: Vec<&(String, i64, i64)> = Vec::new();
    for entry in tasks {
        if seen.contains(&entry) {
            continue;
        }
        seen.push(entry);
        let (team, seq, epoch) = entry;
        let row = sqlx::query(&db.s(
            "SELECT t.id, tm.team, t.seq, x.lease_epoch, x.id FROM @@.task_attempts x
               JOIN @@.task_meta m ON m.task_uid = x.task_uid
               JOIN @@.tasks t ON t.id = x.task_uid
               JOIN @@.teams tm ON tm.uid = t.team_uid
             WHERE tm.team = $1 AND tm.home_host = $2 AND t.seq = $3 AND t.deleted_at IS NULL
               AND x.lease_epoch = $4 AND m.lease_epoch = $4 AND x.ended_at IS NULL AND x.runner_uid = $5
               AND t.state IN ('claimed','blocked') AND t.owner_instance = $5::text AND t.owner_id = $6::text",
        ))
        .bind(team)
        .bind(BOARD_HOST)
        .bind(seq)
        .bind(epoch)
        .bind(runner)
        .bind(account)
        .fetch_optional(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
        match row {
            Some(r) => held.push(held_of(&r).map_err(|e| db_err(db, e))?),
            None => lost.push(json!({ "team": team, "seq": seq, "leaseEpoch": epoch })),
        }
    }
    Ok((held, lost))
}

/// Every task the store has held (claimed, blocked) by `account` through `runner` on this
/// server, with an open attempt of the current epoch on that runner (a read of the store's
/// rows; writes go through the store's operations).
pub async fn held_through(
    db: &Db,
    c: &mut PgConnection,
    runner: Uuid,
    account: Uuid,
) -> R<Vec<Held>> {
    let rows = sqlx::query(&db.s(
        "SELECT t.id, tm.team, t.seq, m.lease_epoch, x.id FROM @@.tasks t
           JOIN @@.teams tm ON tm.uid = t.team_uid
           JOIN @@.task_meta m ON m.task_uid = t.id
           JOIN @@.task_attempts x ON x.task_uid = t.id AND x.lease_epoch = m.lease_epoch AND x.ended_at IS NULL
         WHERE tm.home_host = $1 AND t.deleted_at IS NULL AND t.state IN ('claimed','blocked')
           AND t.owner_instance = $2::text AND t.owner_id = $3::text AND x.runner_uid = $2
         ORDER BY tm.team, t.seq",
    ))
    .bind(BOARD_HOST)
    .bind(runner)
    .bind(account)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    rows.iter()
        .map(held_of)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| db_err(db, e))
}

/// Under the team row lock: the task is still held through `instance` at `h.epoch` with that
/// attempt open, and its store lease has not run out (a lease that ran out is the store's
/// expiry's, not a release's: the store would expire it before releasing).
pub async fn still_held(
    db: &Db,
    c: &mut PgConnection,
    team_uid: &str,
    h: &Held,
    instance: &str,
) -> R<bool> {
    sqlx::query_scalar(&db.s(
        "SELECT EXISTS (SELECT 1 FROM @@.tasks t
           JOIN @@.task_meta m ON m.task_uid = t.id
           JOIN @@.task_attempts x ON x.id = $4 AND x.task_uid = t.id AND x.ended_at IS NULL
         WHERE t.id = $1 AND t.team_uid = $2 AND t.deleted_at IS NULL AND t.state IN ('claimed','blocked')
           AND t.owner_instance = $3 AND m.lease_epoch = $5 AND x.lease_epoch = $5
           AND (t.lease_until IS NULL OR t.lease_until >= (extract(epoch FROM clock_timestamp()) * 1000)::bigint)
         FOR UPDATE OF t)",
    ))
    .bind(&h.task_uid)
    .bind(team_uid)
    .bind(instance)
    .bind(h.attempt)
    .bind(h.epoch)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| db_err(db, e))
}

pub async fn tick_heartbeat(db: &Db, c: &mut PgConnection, ctx: &clock::Ctx, ids: &[i64]) -> R<()> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(&db.s(
        "UPDATE @@.task_attempts SET last_heartbeat_at = $2 WHERE id = ANY($1) AND ended_at IS NULL",
    ))
    .bind(ids)
    .bind(ctx.now)
    .execute(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(())
}

/// Longest attempt `error` kept (characters).
pub const MAX_ATTEMPT_ERROR: usize = 2000;

/// Everything Barycenter records for one successful task write, in the same transaction:
/// meta row, attempts, lifecycle times, gravity events. `v` is the store's answer (the claim's
/// `attemptId` and `leaseEpoch` are added to it). `target` is the task as it was before the
/// call (None for add; never None for a claim, direct or claim-next: [`crate::board`] picks
/// the task and loads it first, and refuses a claim it could not load).
#[allow(clippy::too_many_arguments)]
pub async fn after_write(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    w: Writer,
    team: &str,
    op: &str,
    input: &TaskOpInput,
    ext: &TaskExt,
    target: Option<&Target>,
    granted: Granted,
    v: &mut Value,
) -> R<()> {
    let now = ctx.now;
    expired(db, c, now, v).await?;
    let Some(task) = v.get("task").filter(|t| t.is_object()) else {
        return Ok(());
    };
    let Some(uid) = task.get("id").and_then(Value::as_str).map(String::from) else {
        return Ok(());
    };
    let seq = task.get("seq").and_then(Value::as_i64).unwrap_or(0);
    let to = v
        .get("to")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if op == "add" {
        sqlx::query(&db.s(
            "INSERT INTO @@.task_meta (task_uid, team, seq, type, decider, issuer_account_uid, issuer_runner_uid,
               written_by, created_at, lease_epoch, product, repository, workspace, base_ref,
               budget_max_tokens, budget_max_cost_micros, scope, capability, min_gravity_micros,
               allowed_paths)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 0, $10, $11, $12, $13, $14, $15, $16, $17, $18,
               coalesce($19, '{}'))",
        ))
        .bind(&uid)
        .bind(team)
        .bind(seq)
        .bind(ext.kind.as_deref().unwrap_or("other"))
        .bind(ext.decider.clone().unwrap_or(Decider::Issuer).as_db())
        .bind(w.account)
        .bind(w.runner)
        .bind(w.written_by())
        .bind(now)
        .bind(ext.product.as_deref().filter(|p| !p.is_empty()))
        .bind(ext.repository.as_deref().filter(|r| !r.is_empty()))
        .bind(ext.workspace.as_deref().filter(|w| !w.is_empty()))
        .bind(ext.base_ref.as_deref().filter(|b| !b.is_empty()))
        .bind(ext.budget.and_then(|b| b.max_tokens))
        .bind(ext.budget.and_then(|b| b.max_cost_micros))
        .bind(ext.scope.as_deref().unwrap_or("own"))
        .bind(ext.capability.as_deref().unwrap_or("code"))
        .bind(ext.min_gravity.flatten())
        .bind(ext.allowed_paths.as_ref())
        .execute(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
        return Ok(());
    }
    ensure_meta(db, c, &uid).await?;
    let error: Option<String> = input
        .error
        .as_deref()
        .map(|e| e.trim().chars().take(MAX_ATTEMPT_ERROR).collect());
    let fallback = |detail: &mut Value| {
        if granted.fallback {
            detail["deciderFallback"] = json!("decider_is_worker");
        }
        if granted.orphan {
            detail["deciderFallback"] = json!("issuer_silent");
        }
        if granted.self_decided {
            detail["selfDecided"] = json!(true);
        }
    };
    // Each result replaces the one before, its remote included (none given: none kept).
    if matches!(op, "done" | "submit") {
        sqlx::query(&db.s("UPDATE @@.task_meta SET result_remote = $2 WHERE task_uid = $1"))
            .bind(&uid)
            .bind(ext.result_remote.as_deref())
            .execute(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
    }
    match op {
        "claim" if to == "claimed" => {
            // Whatever was still open (a lease the store released without telling) ends here.
            close_open(db, c, &uid, "released", None, None, now).await?;
            let epoch: i64 = sqlx::query_scalar(&db.s(
                "UPDATE @@.task_meta SET lease_epoch = lease_epoch + 1,
                   first_claimed_at = coalesce(first_claimed_at, $2)
                 WHERE task_uid = $1 RETURNING lease_epoch",
            ))
            .bind(&uid)
            .bind(now)
            .fetch_one(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
            let id: i64 = sqlx::query_scalar(&db.s(
                "INSERT INTO @@.task_attempts (task_uid, n, account_uid, runner_uid, lease_epoch, claimed_at,
                   last_heartbeat_at, task_type, tokens_input, tokens_output, tokens_cache_read, tokens_cache_write,
                   is_foreign, write_only)
                 VALUES ($1, (SELECT coalesce(max(n), 0) + 1 FROM @@.task_attempts WHERE task_uid = $1),
                   $2, $3, $4, $5, $5, (SELECT type FROM @@.task_meta WHERE task_uid = $1), 0, 0, 0, 0,
                   (SELECT coalesce(issuer_account_uid <> $2, false) FROM @@.task_meta WHERE task_uid = $1),
                   coalesce((SELECT issuer_account_uid <> $2 FROM @@.task_meta WHERE task_uid = $1), false) AND $6)
                 RETURNING id",
            ))
            .bind(&uid)
            .bind(w.account)
            .bind(w.runner)
            .bind(epoch)
            .bind(now)
            .bind(granted.write_only)
            .fetch_one(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
            v["attemptId"] = json!(id);
            v["leaseEpoch"] = json!(epoch);
            // The runner learns that it was given the task in write-only
            // mode (only then: other answers are unchanged).
            if granted.write_only {
                v["writeOnly"] = json!(true);
            }
            // The supervisor now does the work itself; its lease would block
            // every decision until it ran out.
            let holder = target
                .and_then(|t| t.supervisor.as_ref())
                .is_some_and(|s| s.account == w.account);
            if holder {
                let ended = end_lease(db, c, &uid, now, "holder_claimed").await?;
                note_lease_ended(v, ended);
            }
        }
        "block" | "unblock" => {
            // Only the runner of the open attempt gets here (check_epoch), so the store's
            // owner_instance stays that runner: nothing moves, the attempt gets a heartbeat.
            sqlx::query(&db.s(
                "UPDATE @@.task_attempts SET last_heartbeat_at = $2 WHERE task_uid = $1 AND ended_at IS NULL",
            ))
            .bind(&uid)
            .bind(now)
            .execute(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
        }
        "release" => {
            let mut code = release_code(input.reason.as_deref());
            if BUDGET_CODES.contains(&code) {
                code = budget_code(db, c, &uid).await?;
            }
            let a = close_open(db, c, &uid, "released", None, Some(code), now).await?;
            if let Some(a) = a.as_ref().filter(|_| counts_as_failure(code)) {
                // A release that counts a failure is a gravity event about the worker.
                let mut detail = a.detail();
                detail["reason"] = json!(code);
                detail["counted"] = json!(true);
                gravity(
                    db,
                    c,
                    now,
                    a.account,
                    "attempt_released",
                    team,
                    &uid,
                    Some(a.id),
                    None,
                    detail,
                )
                .await?;
                if let Some(d) = count_failure(db, c, now, &uid, code, a.id).await? {
                    note_discarded(v, vec![d]);
                }
            }
        }
        "done" => {
            close_open(db, c, &uid, "done", None, None, now).await?;
        }
        "submit" if ext.no_changes => {
            // A no-changes ending goes to review like a submit, but it does not
            // end a foreign pause streak (a cheap answer must not wipe counted failures) and
            // the attempt is marked so the approve gate needs no landing for it.
            let a = close_open_streak(db, c, &uid, "submitted", None, None, now, false).await?;
            if let Some(a) = &a {
                sqlx::query(&db.s("UPDATE @@.task_attempts SET no_changes = true WHERE id = $1"))
                    .bind(a.id)
                    .execute(&mut *c)
                    .await
                    .map_err(|e| db_err(db, e))?;
            }
            set_times(db, c, &uid, &[("submitted_at", Set::Latest)], now).await?;
        }
        "submit" => {
            close_open(db, c, &uid, "submitted", None, None, now).await?;
            set_times(db, c, &uid, &[("submitted_at", Set::Latest)], now).await?;
        }
        "fail" => {
            let a = close_open(db, c, &uid, "failed", error.as_deref(), None, now).await?;
            set_times(db, c, &uid, &[("failed_at", Set::Latest)], now).await?;
            if let Some(a) = &a {
                if let Some(d) = count_failure(db, c, now, &uid, FAILED, a.id).await? {
                    note_discarded(v, vec![d]);
                }
            }
            let about = a
                .as_ref()
                .map(|a| a.account)
                .or_else(|| target.and_then(owner_uuid));
            if let Some(about) = about {
                let detail = a.as_ref().map(AttemptFacts::detail).unwrap_or(json!({}));
                let attempt = a.as_ref().map(|a| a.id);
                gravity(
                    db,
                    c,
                    now,
                    about,
                    "attempt_failed",
                    team,
                    &uid,
                    attempt,
                    Some(w.account),
                    detail,
                )
                .await?;
            }
        }
        "approve" | "reject" => {
            let (outcome, kind, time) = if op == "approve" {
                ("done", "work_approved", "approved_at")
            } else {
                ("rejected", "work_rejected", "rejected_at")
            };
            let a = judge_submitted(db, c, &uid, outcome).await?;
            set_times(db, c, &uid, &[(time, Set::Latest)], now).await?;
            // The decision ends the review its supervision lease covered.
            let ended = end_lease(db, c, &uid, now, "decided").await?;
            note_lease_ended(v, ended);
            let approver_is_issuer = target.and_then(|t| t.issuer) == Some(w.account);
            let mut detail = a.as_ref().map(AttemptFacts::detail).unwrap_or(json!({}));
            detail["approverIsIssuer"] = json!(approver_is_issuer);
            detail["storeAttempt"] = json!(target.map(|t| t.attempt));
            detail["reopens"] = json!(target.map(|t| t.reopens).unwrap_or(0));
            fallback(&mut detail);
            let attempt = a.as_ref().map(|a| a.id);
            let worker = a
                .as_ref()
                .map(|a| a.account)
                .or_else(|| target.and_then(owner_uuid));
            if let Some(worker) = worker {
                gravity(
                    db,
                    c,
                    now,
                    worker,
                    kind,
                    team,
                    &uid,
                    attempt,
                    Some(w.account),
                    detail.clone(),
                )
                .await?;
                detail["worker"] = json!(worker.to_string());
            }
            detail["decision"] = json!(op);
            gravity(
                db,
                c,
                now,
                w.account,
                "review_done",
                team,
                &uid,
                attempt,
                Some(w.account),
                detail,
            )
            .await?;
        }
        "cancel" => {
            close_open(db, c, &uid, "cancelled", None, None, now).await?;
            let ended = end_lease(db, c, &uid, now, "decided").await?;
            note_lease_ended(v, ended);
            if target.is_some_and(|t| t.state == "review") {
                judge_submitted(db, c, &uid, "cancelled").await?;
            }
            set_times(db, c, &uid, &[("cancelled_at", Set::Latest)], now).await?;
            // Cancelled after work started: an event about the latest worker.
            if let Some(a) = latest_attempt(db, c, &uid).await? {
                let mut detail = a.detail();
                detail["byIssuer"] = json!(target.and_then(|t| t.issuer) == Some(w.account));
                detail["byDecider"] =
                    json!(granted.root || target.is_some_and(|t| t.is_decider(w.account)));
                gravity(
                    db,
                    c,
                    now,
                    a.account,
                    "task_cancelled",
                    team,
                    &uid,
                    Some(a.id),
                    Some(w.account),
                    detail,
                )
                .await?;
            }
        }
        "retry" if to == "open" && target.is_some_and(Target::discarded) => {
            // The decider's retry of a discarded task: the mark goes, the count starts again.
            reset_failures(db, c, &uid).await?;
        }
        "reopen" if to == "open" => {
            // A reopened task starts a new cycle: its failures are counted from zero.
            reset_failures(db, c, &uid).await?;
            let reopens: i32 = sqlx::query_scalar(&db.s(
                "UPDATE @@.task_meta SET reopen_count = reopen_count + 1 WHERE task_uid = $1 RETURNING reopen_count",
            ))
            .bind(&uid)
            .fetch_one(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
            let a = latest_attempt(db, c, &uid).await?;
            let about = a
                .as_ref()
                .map(|a| a.account)
                .or_else(|| target.and_then(owner_uuid));
            if let Some(about) = about {
                let mut detail = a.as_ref().map(AttemptFacts::detail).unwrap_or(json!({}));
                detail["reopens"] = json!(reopens);
                detail["storeAttempt"] = json!(target.map(|t| t.attempt));
                if granted.self_decided {
                    detail["selfDecided"] = json!(true);
                }
                gravity(
                    db,
                    c,
                    now,
                    about,
                    "task_reopened",
                    team,
                    &uid,
                    a.as_ref().map(|a| a.id),
                    Some(w.account),
                    detail,
                )
                .await?;
            }
        }
        "edit" => {
            update_meta_fields(db, c, &uid, ext).await?;
            // The lease was taken under the old decider rule.
            let changed = match (&ext.decider, target) {
                (Some(d), Some(t)) => *d != t.decider,
                (Some(_), None) => true,
                _ => false,
            };
            if changed {
                let ended = end_lease(db, c, &uid, now, "decider_changed").await?;
                note_lease_ended(v, ended);
            }
        }
        _ => {}
    }
    if matches!(to.as_str(), "done" | "failed" | "cancelled") {
        let cols = [
            ("finalized_at", Set::Latest),
            ("first_finalized_at", Set::Once),
        ];
        set_times(db, c, &uid, &cols, now).await?;
    } else if matches!(op, "reopen" | "retry") && to == "open" {
        set_times(db, c, &uid, &[("finalized_at", Set::Clear)], now).await?;
    }
    Ok(())
}

fn owner_uuid(t: &Target) -> Option<Uuid> {
    t.owner_id.as_deref().and_then(|s| Uuid::parse_str(s).ok())
}

/// `edit` of Barycenter's fields (type, decider) on the meta row.
async fn update_meta_fields(db: &Db, c: &mut PgConnection, uid: &str, ext: &TaskExt) -> R<()> {
    if ext.kind.is_none() && ext.decider.is_none() && !ext.routing() && !ext.trust_fields() {
        return Ok(());
    }
    // The workspace fields are checked together, as they will be stored.
    if ext.workspace.is_some() || ext.repository.is_some() || ext.base_ref.is_some() {
        let (ws, repo, base): (Option<String>, Option<String>, Option<String>) = sqlx::query_as(
            &db.s("SELECT workspace, repository, base_ref FROM @@.task_meta WHERE task_uid = $1 FOR UPDATE"),
        )
        .bind(uid)
        .fetch_one(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
        let pick = |new: &Option<String>, old: Option<String>| match new {
            Some(v) if v.is_empty() => None,
            Some(v) => Some(v.clone()),
            None => old,
        };
        let (new_ws, new_repo, new_base) = (
            pick(&ext.workspace, ws.clone()),
            pick(&ext.repository, repo.clone()),
            pick(&ext.base_ref, base.clone()),
        );
        check_workspace(new_ws.as_deref(), new_repo.as_deref(), new_base.as_deref())
            .map_err(StoreError::Invalid)?;
        // Once a base is stored, the issuer's runner lands the result under
        // that repository name; nobody (a decider of another account included) may redirect it.
        // Base fields: the stored base was made from `baseRef`, so it is locked too.
        if (new_ws != ws || new_repo != repo || new_base != base) && ws.as_deref() == Some("bundle")
        {
            let based: bool = sqlx::query_scalar(&db.s(
                "SELECT EXISTS (SELECT 1 FROM @@.artifacts WHERE task_uid = $1 AND kind = 'base' AND state IN ('writing','stored'))",
            ))
            .bind(uid)
            .fetch_one(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
            if based {
                return Err(StoreError::Conflict(
                    "this bundle task has a stored base: its workspace, repository and baseRef are locked (base_stored)".into(),
                ));
            }
        }
    }
    // $4 / $6 / $8 / $10 / $12: whether product / repository / workspace / base ref / budget
    // change at all; an empty value clears them (a budget is replaced as a whole).
    sqlx::query(&db.s(
        "UPDATE @@.task_meta SET type = coalesce($2, type), decider = coalesce($3, decider),
           product = CASE WHEN $4 THEN nullif($5, '') ELSE product END,
           repository = CASE WHEN $6 THEN nullif($7, '') ELSE repository END,
           workspace = CASE WHEN $8 THEN nullif($9, '') ELSE workspace END,
           base_ref = CASE WHEN $10 THEN nullif($11, '') ELSE base_ref END,
           budget_max_tokens = CASE WHEN $12 THEN $13 ELSE budget_max_tokens END,
           budget_max_cost_micros = CASE WHEN $12 THEN $14 ELSE budget_max_cost_micros END,
           workspace_changed_at = CASE WHEN $15 THEN clock_timestamp() ELSE workspace_changed_at END,
           scope = coalesce($16, scope), capability = coalesce($17, capability),
           min_gravity_micros = CASE WHEN $18 THEN $19 ELSE min_gravity_micros END,
           allowed_paths = coalesce($20, allowed_paths)
         WHERE task_uid = $1",
    ))
    .bind(uid)
    .bind(ext.kind.as_deref())
    .bind(ext.decider.as_ref().map(Decider::as_db))
    .bind(ext.product.is_some())
    .bind(ext.product.as_deref())
    .bind(ext.repository.is_some())
    .bind(ext.repository.as_deref())
    .bind(ext.workspace.is_some())
    .bind(ext.workspace.as_deref())
    .bind(ext.base_ref.is_some())
    .bind(ext.base_ref.as_deref())
    .bind(ext.budget.is_some())
    .bind(ext.budget.and_then(|b| b.max_tokens))
    .bind(ext.budget.and_then(|b| b.max_cost_micros))
    .bind(ext.workspace_fields())
    .bind(ext.scope.as_deref())
    .bind(ext.capability.as_deref())
    .bind(ext.min_gravity.is_some())
    .bind(ext.min_gravity.flatten())
    .bind(ext.allowed_paths.as_ref())
    .execute(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(())
}

/// An `edit` that changes only Barycenter's fields (type, decider): the store's edit rule is
/// checked here (with the decision the server granted), the meta row changes, the store's
/// task row does not (its version stays).
pub async fn edit_meta_only(
    db: &Db,
    c: &mut PgConnection,
    t: &Target,
    actor: &board_store::Actor,
    input: &TaskOpInput,
    ext: &TaskExt,
) -> R<()> {
    board_store::check_edit_typed(&t.facts(), actor, false)?;
    if let Some(v) = input.expected_version {
        if v != t.version {
            return Err(StoreError::Conflict(format!(
                "#{} changed since you loaded it (version {v}, now {}): load it again",
                t.seq, t.version
            )));
        }
    }
    ensure_meta(db, c, &t.uid).await?;
    update_meta_fields(db, c, &t.uid, ext).await
}

/// Only Barycenter's fields in an edit (nothing for the store to change).
pub fn meta_only_edit(input: &TaskOpInput, ext: &TaskExt) -> bool {
    input.title.is_none()
        && input.body.is_none()
        && input.priority.is_none()
        && input.labels.is_none()
        && input.review.is_none()
        && (ext.kind.is_some() || ext.decider.is_some() || ext.routing() || ext.trust_fields())
}

/// The post's origin row (who wrote it: a runner's agent or a person in a browser).
pub async fn record_post(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    w: Writer,
    team: &str,
    v: &Value,
) -> R<()> {
    let (Some(uid), Some(seq)) = (
        v.get("id").and_then(Value::as_str),
        v.get("seq").and_then(Value::as_i64),
    ) else {
        return Ok(());
    };
    sqlx::query(&db.s(
        "INSERT INTO @@.post_meta (post_uid, team, seq, account_uid, runner_uid, written_by, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    ))
    .bind(uid)
    .bind(team)
    .bind(seq)
    .bind(w.account)
    .bind(w.runner)
    .bind(w.written_by())
    .bind(ctx.now)
    .execute(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(())
}

// ── The attempt report ───────────────────────────────────────────────────

/// Largest token count one attempt may report per field (10^12).
pub const MAX_TOKENS: i64 = 1_000_000_000_000;
/// Largest cost estimate (USD) one attempt may report.
pub const MAX_COST_USD: f64 = 1_000_000.0;
pub const USAGE_SOURCES: [&str; 4] = ["cli_json", "transcript", "otel", "unknown"];

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Tokens {
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub cache_read: Option<i64>,
    pub cache_write: Option<i64>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResultLocation {
    pub remote: Option<String>,
    pub branch: Option<String>,
    pub commit: Option<String>,
}

/// `POST /v1/teams/{team}/tasks/{seq}/attempt`: what the runner reports about its attempt.
/// Every report is also the attempt's heartbeat.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttemptBody {
    pub lease_epoch: Option<i64>,
    pub worker_name: Option<String>,
    pub product: Option<String>,
    pub model: Option<String>,
    /// The agent started working (sets `startedAt` once).
    #[serde(default)]
    pub started: bool,
    /// A checkpoint was written (sets `lastCheckpointAt`): `true`, or where it
    /// was pushed, `{remote, branch, commit}`.
    #[serde(default)]
    pub checkpoint: Checkpoint,
    pub tokens: Option<Tokens>,
    pub cost_usd_estimate: Option<f64>,
    pub usage_source: Option<String>,
    pub result: Option<ResultLocation>,
    /// Automatic permission decisions of the runner, appended to the attempt.
    pub permissions: Option<PermissionReport>,
    /// What the runner measured, replacing the attempt's earlier detail.
    pub usage: Option<UsageDetail>,
}

/// Where a checkpoint was pushed. The branch is the runner's own (`agent/…`).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckpointLocation {
    pub remote: Option<String>,
    pub branch: Option<String>,
    pub commit: Option<String>,
}

impl CheckpointLocation {
    /// The remote as a repository (no credential), the branch a well-formed ref under
    /// `agent/`, the commit 40 or 64 hex digits (SHA-1 or SHA-256 object names).
    pub fn check(&self) -> Result<(), String> {
        if let Some(r) = &self.remote {
            check_git_remote("checkpoint.remote", r)?;
        }
        let Some(branch) = &self.branch else {
            return Err("checkpoint.branch is required with a checkpoint location".into());
        };
        check_ref_name("checkpoint.branch", branch)?;
        if !branch.strip_prefix("agent/").is_some_and(|b| !b.is_empty()) {
            return Err("checkpoint.branch must be the runner's own branch under agent/".into());
        }
        let Some(commit) = &self.commit else {
            return Err("checkpoint.commit is required with a checkpoint location".into());
        };
        let hex = commit.bytes().all(|b| b.is_ascii_hexdigit());
        if !(hex && (commit.len() == 40 || commit.len() == 64)) {
            return Err("checkpoint.commit must be a full commit id (40 or 64 hex digits)".into());
        }
        Ok(())
    }
}

/// `checkpoint` in an attempt report: a mark (`true`/`false`) or a location (a mark too).
#[derive(Debug, Default, Clone)]
pub struct Checkpoint {
    pub mark: bool,
    pub location: Option<CheckpointLocation>,
}

impl<'de> Deserialize<'de> for Checkpoint {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match Value::deserialize(d)? {
            Value::Bool(mark) => Ok(Checkpoint {
                mark,
                location: None,
            }),
            v @ Value::Object(_) => Ok(Checkpoint {
                mark: true,
                location: Some(serde_json::from_value(v).map_err(D::Error::custom)?),
            }),
            _ => Err(D::Error::custom(
                "checkpoint must be true, false or {remote, branch, commit}",
            )),
        }
    }
}

/// Most models in a usage detail (the runner keeps 16 apart, plus `unknown` and `other`).
pub const MAX_USAGE_MODELS: usize = 32;
/// The longest duration a runner may report (seconds: ten years).
pub const MAX_DURATION_SECS: i64 = 315_360_000;
/// The largest serialised usage detail (bytes; the column's CHECK).
pub const MAX_USAGE_BYTES: usize = 16_384;
/// The most model calls a runner may report.
pub const MAX_REQUESTS: i64 = 1_000_000_000;

/// Token numbers of a usage detail (the runner's `Tokens`, with its `total`).
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageTokens {
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub cache_read: Option<i64>,
    pub cache_write: Option<i64>,
    pub total: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelUsage {
    pub model: String,
    #[serde(default)]
    pub tokens: UsageTokens,
}

/// `usage` in an attempt report: the runner's own measure, shaped exactly as the
/// runner's `TaskUsage` serialises (`client/src/runner/usage.rs`), so the runner can send it as
/// it is. Bounded and typed; shown on the attempt, and never used for a decision (the budget
/// classification reads the attempt's token columns and cost estimate, not this).
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageDetail {
    pub tokens: Option<UsageTokens>,
    #[serde(default)]
    pub models: Vec<ModelUsage>,
    pub cost_usd: Option<f64>,
    pub requests: Option<i64>,
    pub duration_secs: Option<i64>,
    /// The limits the runner ran this attempt under (the smallest of its own, its product's
    /// and the task's).
    pub max_tokens: Option<i64>,
    pub max_cost_usd: Option<f64>,
}

impl UsageTokens {
    fn check(&self, at: &str) -> Result<(), String> {
        for v in [
            self.input,
            self.output,
            self.cache_read,
            self.cache_write,
            self.total,
        ]
        .into_iter()
        .flatten()
        {
            if !(0..=MAX_TOKENS).contains(&v) {
                return Err(format!("{at}: token numbers must be 0-{MAX_TOKENS}"));
            }
        }
        Ok(())
    }
}

impl UsageDetail {
    pub fn check(&self) -> Result<(), String> {
        if let Some(t) = &self.tokens {
            t.check("usage.tokens")?;
        }
        if self.models.len() > MAX_USAGE_MODELS {
            return Err(format!("usage.models: at most {MAX_USAGE_MODELS}"));
        }
        for m in &self.models {
            // The runner's own set (client/src/runner/usage.rs `model_name`), 1-128 bytes.
            let ok = (1..=128).contains(&m.model.len())
                && m.model.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(b, b'.' | b'_' | b'-' | b':' | b'/' | b'@' | b'[' | b']')
                });
            if !ok {
                return Err("usage.models.model: 1-128 of A-Z a-z 0-9 . _ - : / @ [ ]".into());
            }
            m.tokens.check("usage.models.tokens")?;
        }
        let in_range = |name: &str, v: Option<i64>, max: i64| match v {
            Some(v) if !(0..=max).contains(&v) => Err(format!("usage.{name} must be 0-{max}")),
            _ => Ok(()),
        };
        in_range("requests", self.requests, MAX_REQUESTS)?;
        in_range("durationSecs", self.duration_secs, MAX_DURATION_SECS)?;
        in_range("maxTokens", self.max_tokens, MAX_TOKENS)?;
        for (name, v) in [
            ("costUsd", self.cost_usd),
            ("maxCostUsd", self.max_cost_usd),
        ] {
            if let Some(c) = v {
                if !(c.is_finite() && (0.0..=MAX_COST_USD).contains(&c)) {
                    return Err(format!("usage.{name} must be 0-{MAX_COST_USD}"));
                }
            }
        }
        // The column's bound, in bytes as stored (checked here: a 500 is not an answer).
        let bytes = serde_json::to_vec(self).map_or(usize::MAX, |v| v.len());
        if bytes > MAX_USAGE_BYTES {
            return Err(format!(
                "usage is too large ({bytes} bytes; at most {MAX_USAGE_BYTES})"
            ));
        }
        Ok(())
    }
}

/// Most refusals kept per attempt (and per report); more are counted in `refusedTotal`.
pub const MAX_REFUSALS: usize = 100;
/// The longest refusal summary (characters).
pub const MAX_REFUSAL_SUMMARY: usize = 160;
/// The longest refusal summary in bytes (the record's column is bounded in bytes).
pub const MAX_REFUSAL_SUMMARY_BYTES: usize = 320;
/// The stored record stays below this many bytes (the column allows 65536); a refusal that
/// would pass it is not kept, only counted.
pub const MAX_RECORD_BYTES: usize = 60_000;
/// The largest count of refusals or allowed calls.
pub const MAX_DECISIONS: i64 = 1_000_000_000;

/// `permissions` in an attempt report: refusals not reported before, and the running counts.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PermissionReport {
    #[serde(default)]
    pub refused: Vec<RefusalIn>,
    /// Refusals in all so far (kept or not).
    pub refused_total: Option<i64>,
    /// Calls let through so far (counted, not stored one by one).
    pub allowed: Option<i64>,
}

/// One automatic refusal as the runner reports it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefusalIn {
    /// The tool (`Bash`, `Read`, …).
    pub tool: String,
    /// The rule id (`never.push`, `profile.outside_worktree`, …).
    pub rule: String,
    /// When the runner decided (RFC 3339).
    pub at: String,
    /// What was asked, bounded and cleaned by the runner (never file contents).
    pub summary: String,
}

/// A rule id: `<group>.<name>`, lower case letters and `_`, at most 40 bytes.
pub fn rule_id_ok(r: &str) -> bool {
    r.len() <= 40
        && r.split_once('.').is_some_and(|(g, n)| {
            !g.is_empty()
                && !n.is_empty()
                && g.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                && n.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        })
}

impl PermissionReport {
    pub fn check(&self) -> Result<(), String> {
        if self.refused.len() > MAX_REFUSALS {
            return Err(format!(
                "permissions.refused: at most {MAX_REFUSALS} per report"
            ));
        }
        for (name, v) in [
            ("permissions.refusedTotal", self.refused_total),
            ("permissions.allowed", self.allowed),
        ] {
            if let Some(v) = v {
                if !(0..=MAX_DECISIONS).contains(&v) {
                    return Err(format!("{name} must be 0-{MAX_DECISIONS}"));
                }
            }
        }
        for r in &self.refused {
            if r.tool.is_empty()
                || r.tool.len() > 64
                || !r
                    .tool
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'?')
            {
                return Err("permissions.refused.tool: 1-64 of A-Z a-z 0-9 _ -".into());
            }
            if !rule_id_ok(&r.rule) {
                return Err(
                    "permissions.refused.rule: a rule id like never.push (a-z _ and one dot)"
                        .into(),
                );
            }
            if crate::clock::parse_rfc3339(&r.at).is_none() || r.at.len() > 40 {
                return Err("permissions.refused.at: an RFC 3339 time".into());
            }
            board_text::check("permissions.refused.summary", &r.summary)?;
            if r.summary.trim().is_empty()
                || r.summary.chars().count() > MAX_REFUSAL_SUMMARY
                || r.summary.len() > MAX_REFUSAL_SUMMARY_BYTES
                || r.summary.contains('\n')
                || r.summary.contains('\t')
            {
                return Err(format!(
                    "permissions.refused.summary: one line of 1-{MAX_REFUSAL_SUMMARY} characters and at most {MAX_REFUSAL_SUMMARY_BYTES} bytes"
                ));
            }
        }
        Ok(())
    }
}

/// The stored record with `add` appended: at most [`MAX_REFUSALS`] refusals kept, counts
/// never go down (and never below what is kept).
pub fn merge_permissions(old: &Value, add: &PermissionReport, recorded_at: &str) -> Value {
    let mut refused: Vec<Value> = old["refused"].as_array().cloned().unwrap_or_default();
    let before = refused.len() as i64;
    let mut size =
        json!({ "refused": refused, "refusedTotal": MAX_DECISIONS, "allowed": MAX_DECISIONS })
            .to_string()
            .len();
    for r in &add.refused {
        if refused.len() >= MAX_REFUSALS {
            break;
        }
        let entry = json!({
            "tool": r.tool,
            "rule": r.rule,
            "at": r.at,
            "summary": r.summary.trim(),
            "recordedAt": recorded_at,
        });
        // In bytes, as the column's bound (one more for the separator). Too big: counted only.
        let n = entry.to_string().len() + 1;
        if size + n > MAX_RECORD_BYTES {
            break;
        }
        size += n;
        refused.push(entry);
    }
    let old_total = old["refusedTotal"].as_i64().unwrap_or(0);
    let total = old_total
        .max(add.refused_total.unwrap_or(0))
        .max(before + add.refused.len() as i64)
        .min(MAX_DECISIONS);
    let allowed = old["allowed"]
        .as_i64()
        .unwrap_or(0)
        .max(add.allowed.unwrap_or(0))
        .min(MAX_DECISIONS);
    json!({ "refused": refused, "refusedTotal": total, "allowed": allowed })
}

/// The record as read (an attempt with none shows empty lists and zero counts).
pub fn permissions_view(stored: &Value) -> Value {
    json!({
        "refused": stored["refused"].as_array().cloned().unwrap_or_default(),
        "refusedTotal": stored["refusedTotal"].as_i64().unwrap_or(0),
        "allowed": stored["allowed"].as_i64().unwrap_or(0),
    })
}

fn plain(field: &str, v: &Option<String>, max: usize, no_space: bool) -> Result<(), String> {
    let Some(s) = v else { return Ok(()) };
    board_text::check(field, s)?;
    if s.trim().is_empty() {
        return Err(format!("{field} is empty"));
    }
    if s.chars().count() > max {
        return Err(format!("{field} is too long (max {max} characters)"));
    }
    if (no_space && s.chars().any(char::is_whitespace)) || s.contains('\n') || s.contains('\t') {
        return Err(format!(
            "{field} must be one word without spaces or line breaks"
        ));
    }
    Ok(())
}

/// Query and fragment keys that carry a credential.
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
/// Prefixes of well-known access tokens.
const TOKEN_PREFIXES: [&str; 9] = [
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

/// `%XX` decoded (invalid escapes stay as they are).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 3 <= b.len() {
            // On bytes: slicing the str here would panic inside a multibyte character.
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

/// A user part that is a credential rather than a plain account name (`git`, `deploy`).
fn token_like_user(user: &str) -> bool {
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

/// A result remote: plain text of bounded length, no credentials. Every form is checked: a
/// URL with a scheme, scp-like `user@host:path`, a bare `host/path`. Refused: userinfo with
/// `:`, a user part that looks like a token, a well-known token prefix anywhere, and a query
/// or fragment key (percent-decoded) that names a credential.
pub fn check_remote(remote: &str) -> Result<(), String> {
    plain("result.remote", &Some(remote.to_string()), 512, true)?;
    let lower = percent_decode(remote).to_ascii_lowercase();
    if TOKEN_PREFIXES.iter().any(|p| lower.contains(p)) {
        return Err("result.remote contains what looks like an access token: send the remote without credentials".into());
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
                return Err(format!(
                    "result.remote has a credential in its query or fragment ({key}=…): send the remote without it"
                ));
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
            return Err(
                "result.remote carries credentials (user:password@): send the remote without them"
                    .into(),
            );
        }
        if token_like_user(&user) {
            return Err("result.remote carries what looks like a token before @: send the remote without it".into());
        }
    }
    Ok(())
}

/// Free text from a runner (an approval request's action summary) that must carry
/// no credential: refused when it holds a well-known token prefix anywhere, a credential key
/// with a value (`token=…`, `password: …`; a value the runner masked as `***` passes), a
/// `Bearer`/`Authorization` word followed by anything but `***`, or `user:password@` in a URL.
/// The same lists as [`check_remote`].
pub fn check_secret_text(field: &str, text: &str) -> Result<(), String> {
    let lower = percent_decode(text).to_ascii_lowercase();
    if TOKEN_PREFIXES.iter().any(|p| lower.contains(p)) {
        return Err(format!(
            "{field} contains what looks like an access token: never put a credential on the board"
        ));
    }
    let masked = |v: &str| {
        let v = v.trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';'));
        v.is_empty() || v.starts_with("***")
    };
    let words: Vec<&str> = lower.split_whitespace().collect();
    for (i, w) in words.iter().enumerate() {
        let bare = w.trim_matches(|c| matches!(c, '"' | '\'' | ':' | ','));
        if matches!(bare, "bearer" | "authorization" | "basic")
            && words
                .get(i + 1)
                .is_some_and(|n| !masked(n) && *n != "bearer" && *n != "basic")
        {
            return Err(format!(
                "{field} carries an authorization value: the runner masks credentials as ***"
            ));
        }
        for part in w.split(['&', ';', '?', ',']) {
            if let Some((k, v)) = part.split_once('=') {
                let k = k.trim_start_matches('-');
                if secret_key(k).is_some() && !masked(v) {
                    return Err(format!(
                        "{field} has a credential ({k}=…): the runner masks credentials as ***"
                    ));
                }
            }
        }
        // `password: value` (the key as its own word, the value the next one).
        if let Some(k) = w.strip_suffix(':') {
            if secret_key(k.trim_start_matches('-')).is_some()
                && words.get(i + 1).is_some_and(|n| !masked(n))
            {
                return Err(format!(
                    "{field} has a credential ({k}: …): the runner masks credentials as ***"
                ));
            }
        }
        if let Some((_, rest)) = w.split_once("://") {
            let head = rest.split('/').next().unwrap_or("");
            if let Some((user, _)) = head.rsplit_once('@') {
                if user.contains(':') && !masked(user) {
                    return Err(format!(
                        "{field} carries credentials (user:password@): the runner masks them as ***"
                    ));
                }
            }
        }
    }
    Ok(())
}

impl AttemptBody {
    /// Everything that can be refused without the database (422).
    pub fn check(&self) -> Result<(), String> {
        plain("workerName", &self.worker_name, 128, false)?;
        plain("product", &self.product, 64, false)?;
        plain("model", &self.model, 128, false)?;
        if let Some(t) = &self.tokens {
            for (name, v) in [
                ("tokens.input", t.input),
                ("tokens.output", t.output),
                ("tokens.cacheRead", t.cache_read),
                ("tokens.cacheWrite", t.cache_write),
            ] {
                if let Some(v) = v {
                    if !(0..=MAX_TOKENS).contains(&v) {
                        return Err(format!("{name} must be 0-{MAX_TOKENS}"));
                    }
                }
            }
        }
        if let Some(c) = self.cost_usd_estimate {
            if !(c.is_finite() && (0.0..=MAX_COST_USD).contains(&c)) {
                return Err(format!("costUsdEstimate must be 0-{MAX_COST_USD}"));
            }
        }
        if let Some(s) = &self.usage_source {
            if !USAGE_SOURCES.contains(&s.as_str()) {
                return Err(format!(
                    "invalid usageSource: {s} ({})",
                    USAGE_SOURCES.join("|")
                ));
            }
        }
        if let Some(r) = &self.result {
            if let Some(remote) = &r.remote {
                check_remote(remote)?;
            }
            plain("result.branch", &r.branch, 255, true)?;
            plain("result.commit", &r.commit, 128, true)?;
        }
        if let Some(p) = &self.permissions {
            p.check()?;
        }
        if let Some(l) = &self.checkpoint.location {
            l.check()?;
        }
        if let Some(u) = &self.usage {
            u.check()?;
        }
        Ok(())
    }

    /// Nothing but the epoch: a heartbeat (no audit row).
    pub fn heartbeat_only(&self) -> bool {
        self.worker_name.is_none()
            && self.product.is_none()
            && self.model.is_none()
            && !self.started
            && !self.checkpoint.mark
            && self.tokens.is_none()
            && self.cost_usd_estimate.is_none()
            && self.usage_source.is_none()
            && self.result.is_none()
            && self.permissions.is_none()
            && self.usage.is_none()
    }
}

/// Apply an attempt report. The epoch must be the task's current one. While the attempt is
/// open everything is accepted; after it ended normally (done, submitted, failed, released)
/// the usage, names and result location may still be reported, `started` and `checkpoint`
/// may not; after it expired, was cancelled or rejected, nothing (409 `lease_lost`). Token
/// numbers never go down.
pub async fn report(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    t: &Target,
    w: Writer,
    b: &AttemptBody,
) -> R<(Value, Option<&'static str>)> {
    let account = w.account;
    let n = t.seq;
    let Some(e) = b.lease_epoch else {
        return Err(lost(
            n,
            "leaseEpoch is required: send the leaseEpoch your claim returned",
        ));
    };
    if t.lease_epoch == 0 || e != t.lease_epoch {
        return Err(lost(
            n,
            &format!(
                "lease epoch {e} is not the current one ({}): the task was claimed again; stop and discard this work",
                t.lease_epoch
            ),
        ));
    }
    let row = sqlx::query(&db.s(
        "SELECT id, outcome, tokens_input, tokens_output, tokens_cache_read, tokens_cache_write, account_uid,
           cost_usd_estimate, permissions, runner_uid
         FROM @@.task_attempts WHERE task_uid = $1 AND lease_epoch = $2 FOR UPDATE",
    ))
    .bind(&t.uid)
    .bind(e)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let Some(row) = row else {
        return Err(lost(n, &format!("no attempt has lease epoch {e}")));
    };
    let get = |i: usize| -> R<i64> { row.try_get(i).map_err(|e| db_err(db, e)) };
    let id = get(0)?;
    let outcome: Option<String> = row.try_get(1).map_err(|e| db_err(db, e))?;
    let old = [get(2)?, get(3)?, get(4)?, get(5)?];
    let owner: Uuid = row.try_get(6).map_err(|e| db_err(db, e))?;
    let runner: Option<Uuid> = row.try_get(9).map_err(|e| db_err(db, e))?;
    // Only the runner that holds the attempt reports on it (open or ended).
    if owner != account || runner.is_none() || runner != w.runner {
        return Err(lost(
            n,
            "this attempt is another runner's: only the runner that claimed it reports on it",
        ));
    }
    let old_cost: Option<f64> = row.try_get(7).map_err(|e| db_err(db, e))?;
    if let (Some(new), Some(old)) = (b.cost_usd_estimate, old_cost) {
        if new < old {
            return Err(StoreError::Invalid(format!(
                "costUsdEstimate went down ({new} < {old}): it is a total for the attempt and never decreases"
            )));
        }
    }
    match outcome.as_deref() {
        // Open, but the store's lease ran out: the report does not renew it (only the lease
        // tick does), so the attempt is as good as lost.
        None if t.lease_until.is_some_and(|l| l < ctx.now_ms()) => {
            return Err(lost(
                n,
                "the lease ran out (a report does not renew it; the lease tick does): stop and discard this work",
            ));
        }
        None => {}
        Some("done" | "submitted" | "failed" | "released") => {
            if b.started || b.checkpoint.mark {
                return Err(StoreError::Conflict(format!(
                    "#{n}: the attempt has ended ({}): started and checkpoint go with an open attempt",
                    outcome.as_deref().unwrap_or("")
                )));
            }
        }
        Some(o) => {
            return Err(lost(
                n,
                &format!("the attempt of lease epoch {e} ended as {o}"),
            ));
        }
    }
    let tk = b.tokens.clone().unwrap_or_default();
    let new = [tk.input, tk.output, tk.cache_read, tk.cache_write];
    for (i, name) in ["input", "output", "cacheRead", "cacheWrite"]
        .iter()
        .enumerate()
    {
        if let Some(v) = new[i] {
            if v < old[i] {
                return Err(StoreError::Invalid(format!(
                    "tokens.{name} went down ({v} < {}): token numbers are totals for the attempt and never decrease",
                    old[i]
                )));
            }
        }
    }
    // A checkpoint's remote is the task's own repository (a `git` workspace), the runner's
    // fork (a `fork` workspace) or nothing; a `local` or `none` workspace has no remote to
    // continue from.
    if let Some(remote) = b
        .checkpoint
        .location
        .as_ref()
        .and_then(|l| l.remote.as_deref())
    {
        let (ws, repo): (Option<String>, Option<String>) = sqlx::query_as(
            &db.s("SELECT workspace, repository FROM @@.task_meta WHERE task_uid = $1"),
        )
        .bind(&t.uid)
        .fetch_optional(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?
        .unwrap_or_default();
        // A `fork` task's checkpoint is on the runner's fork: any remote that passed the form
        // check. The task's repository is stored beside it (below), and the runner decides
        // whether it may use the remote.
        let fork = ws.as_deref() == Some("fork");
        if !fork && ws.as_deref() != Some("git") {
            return Err(StoreError::Invalid(format!(
                "#{n}: checkpoint.remote goes with a git or fork workspace only (this task's is {}): leave it out",
                ws.as_deref().unwrap_or("local")
            )));
        }
        if !fork && repo.as_deref() != Some(remote.trim()) {
            return Err(StoreError::Invalid(format!(
                "#{n}: checkpoint.remote must be the task's repository exactly (or left out)"
            )));
        }
    }
    let open = outcome.is_none();
    let r = b.result.clone().unwrap_or_default();
    let loc = b.checkpoint.location.as_ref();
    let usage: Option<Value> = match &b.usage {
        Some(u) => Some(serde_json::to_value(u).map_err(|e| StoreError::Invalid(e.to_string()))?),
        None => None,
    };
    let permissions: Option<Value> = match &b.permissions {
        Some(p) => {
            let old: Value = row.try_get(8).map_err(|e| db_err(db, e))?;
            Some(merge_permissions(&old, p, &clock::rfc3339_us(&ctx.now)))
        }
        None => None,
    };
    sqlx::query(&db.s(
        "UPDATE @@.task_attempts SET
           worker_name = coalesce($2, worker_name), product = coalesce($3, product), model = coalesce($4, model),
           started_at = CASE WHEN $5 THEN coalesce(started_at, $15) ELSE started_at END,
           last_checkpoint_at = CASE WHEN $6 THEN $15 ELSE last_checkpoint_at END,
           last_heartbeat_at = CASE WHEN $16 THEN $15 ELSE last_heartbeat_at END,
           tokens_input = coalesce($7, tokens_input), tokens_output = coalesce($8, tokens_output),
           tokens_cache_read = coalesce($9, tokens_cache_read), tokens_cache_write = coalesce($10, tokens_cache_write),
           cost_usd_estimate = coalesce($11, cost_usd_estimate), usage_source = coalesce($12, usage_source),
           result_remote = coalesce($13, result_remote), result_branch = coalesce($14, result_branch),
           result_commit = coalesce($17, result_commit),
           permissions = coalesce($18, permissions),
           checkpoint_remote = CASE WHEN $20 IS NULL THEN checkpoint_remote ELSE $19 END,
           checkpoint_repository = CASE WHEN $20 IS NULL THEN checkpoint_repository
             ELSE (SELECT m.repository FROM @@.task_meta m WHERE m.task_uid = task_attempts.task_uid) END,
           checkpoint_branch = coalesce($20, checkpoint_branch),
           checkpoint_commit = coalesce($21, checkpoint_commit),
           checkpoint_at = CASE WHEN $21 IS NULL THEN checkpoint_at ELSE $15 END,
           usage_detail = coalesce($22, usage_detail)
         WHERE id = $1",
    ))
    .bind(id)
    .bind(b.worker_name.as_deref().map(str::trim))
    .bind(b.product.as_deref().map(str::trim))
    .bind(b.model.as_deref().map(str::trim))
    .bind(b.started)
    .bind(b.checkpoint.mark)
    .bind(tk.input)
    .bind(tk.output)
    .bind(tk.cache_read)
    .bind(tk.cache_write)
    .bind(b.cost_usd_estimate)
    .bind(b.usage_source.as_deref())
    .bind(r.remote.as_deref())
    .bind(r.branch.as_deref())
    .bind(ctx.now)
    .bind(open)
    .bind(r.commit.as_deref())
    .bind(permissions)
    .bind(loc.and_then(|l| l.remote.as_deref()).map(str::trim))
    .bind(loc.and_then(|l| l.branch.as_deref()))
    .bind(loc.and_then(|l| l.commit.as_deref()).map(str::to_ascii_lowercase))
    .bind(usage)
    .execute(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let mut times = Vec::new();
    if b.started {
        times.push(("started_at", Set::Once));
    }
    set_times(db, c, &t.uid, &times, ctx.now).await?;
    if b.checkpoint.mark {
        sqlx::query(&db.s("UPDATE @@.task_meta SET last_checkpoint_at = $2 WHERE task_uid = $1"))
            .bind(&t.uid)
            .bind(ctx.now)
            .execute(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
    }
    let check = meter(db, c, ctx, t, id, old, open).await?;
    let mut list = attempts(db, c, &t.uid, Some(id)).await?;
    Ok((list.pop().unwrap_or(Value::Null), check))
}

/// After a report is stored: the server's own cost of the attempt's tokens
/// ([`crate::budget::Prices`]; NULL when a model with tokens has no price), the report's delta
/// added to the daily ledger (reports are cumulative: only what is new since the attempt's last
/// counted totals; a total that did not grow adds nothing), and, while the attempt is open, the
/// task's own budget: `budget_exceeded` when the reported tokens or the server's cost are above
/// it, `no_price` when the task has a cost budget the server cannot price.
async fn meter(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    t: &Target,
    id: i64,
    old: [i64; 4],
    open: bool,
) -> R<Option<&'static str>> {
    let r = sqlx::query(&db.s(
        "SELECT x.model, x.tokens_input, x.tokens_output, x.tokens_cache_read, x.tokens_cache_write,
           x.usage_detail, x.ledger_tokens, x.ledger_cost_micros, x.is_foreign, x.runner_uid,
           m.budget_max_tokens, m.budget_max_cost_micros, x.issuer_ledger_tokens, x.issuer_ledger_cost_micros
         FROM @@.task_attempts x JOIN @@.task_meta m ON m.task_uid = x.task_uid WHERE x.id = $1",
    ))
    .bind(id)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let get = |e: sqlx::Error| db_err(db, e);
    let model: Option<String> = r.try_get(0).map_err(get)?;
    let tokens: [i64; 4] = [
        r.try_get(1).map_err(get)?,
        r.try_get(2).map_err(get)?,
        r.try_get(3).map_err(get)?,
        r.try_get(4).map_err(get)?,
    ];
    let detail: Option<Value> = r.try_get(5).map_err(get)?;
    let ledger_tokens: i64 = r.try_get(6).map_err(get)?;
    let ledger_cost: Option<i64> = r.try_get(7).map_err(get)?;
    let foreign: bool = r.try_get(8).map_err(get)?;
    let runner: Option<Uuid> = r.try_get(9).map_err(get)?;
    let max_tokens: Option<i64> = r.try_get(10).map_err(get)?;
    let max_cost: Option<i64> = r.try_get(11).map_err(get)?;
    let issuer_tokens: i64 = r.try_get(12).map_err(get)?;
    let issuer_cost: Option<i64> = r.try_get(13).map_err(get)?;
    let detail = detail.unwrap_or(Value::Null);
    let total: i64 = tokens.iter().sum();
    let cost = db.prices.attempt_cost(model.as_deref(), tokens, &detail);
    // An attempt from before v18 has no cost baseline: what it had used is priced now and not
    // added (the ledger starts at the upgrade).
    let baseline = || {
        db.prices
            .attempt_cost(model.as_deref(), old, &Value::Null)
            .unwrap_or(0)
    };
    let counted = ledger_cost.unwrap_or_else(baseline);
    let delta_tokens = (total - ledger_tokens).max(0);
    let delta_cost = cost.map_or(0, |c| (c - counted).max(0));
    // A foreign attempt adds to its issuer's row at most the task's budget (else the
    // server's per-attempt cap), cumulatively; its own runner's row takes everything reported
    // (an over-report only uses up the liar's own cap). Own attempts add everything.
    let (issuer_target, issuer_target_cost) = if foreign {
        crate::budget::foreign_issuer_share(
            total,
            cost,
            max_tokens,
            max_cost,
            db.foreign_attempt_ledger_max_tokens,
        )
    } else {
        (total, cost)
    };
    let issuer_counted = issuer_cost.unwrap_or_else(baseline);
    let issuer_dt = (issuer_target - issuer_tokens).max(0);
    let issuer_dc = issuer_target_cost.map_or(0, |c| (c - issuer_counted).max(0));
    sqlx::query(&db.s(
        "UPDATE @@.task_attempts SET cost_server_micros = $2, ledger_tokens = ledger_tokens + $3,
           ledger_cost_micros = $4, issuer_ledger_tokens = issuer_ledger_tokens + $5,
           issuer_ledger_cost_micros = $6 WHERE id = $1",
    ))
    .bind(id)
    .bind(cost)
    .bind(delta_tokens)
    .bind(counted + delta_cost)
    .bind(issuer_dt)
    .bind(issuer_counted + issuer_dc)
    .execute(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let day = crate::budget::day_of(&ctx.now);
    crate::budget::add_usage(db, c, day, "issuer", t.issuer, issuer_dt, issuer_dc).await?;
    // The issuer's own runners' usage again, apart: their claims are refused only when it
    // reaches the issuer's limit, whatever other accounts' runners reported.
    let own_issuer = t.issuer.filter(|_| !foreign);
    crate::budget::add_usage(db, c, day, "issuer_own", own_issuer, issuer_dt, issuer_dc).await?;
    let foreign_runner = runner.filter(|_| foreign);
    crate::budget::add_usage(
        db,
        c,
        day,
        "runner",
        foreign_runner,
        delta_tokens,
        delta_cost,
    )
    .await?;
    if !open {
        return Ok(None);
    }
    let crossed = max_tokens.is_some_and(|m| total > m)
        || matches!((max_cost, cost), (Some(m), Some(c)) if c > m);
    Ok(if crossed {
        Some("budget_exceeded")
    } else if max_cost.is_some() && cost.is_none() {
        Some("no_price")
    } else {
        None
    })
}

// ── Reads: attempts, gravity, decoration ─────────────────────────────────

fn ts(v: Option<OffsetDateTime>) -> Value {
    v.map(|t| json!(clock::rfc3339_us(&t)))
        .unwrap_or(Value::Null)
}

/// The attempts of a task (one when `only` is given), oldest first.
pub async fn attempts(
    db: &Db,
    c: &mut PgConnection,
    task_uid: &str,
    only: Option<i64>,
) -> R<Vec<Value>> {
    let rows = sqlx::query(&db.s(
        "SELECT x.id, x.n, x.account_uid, a.nickname, x.runner_uid, r.name, x.worker_name, x.product, x.model,
           x.lease_epoch, x.claimed_at, x.started_at, x.last_heartbeat_at, x.last_checkpoint_at, x.ended_at,
           x.outcome, x.error, x.tokens_input, x.tokens_output, x.tokens_cache_read, x.tokens_cache_write,
           x.cost_usd_estimate, x.usage_source, x.result_remote, x.result_branch, x.result_commit,
           x.permissions, x.end_reason, x.checkpoint_remote, x.checkpoint_branch, x.checkpoint_commit,
           x.checkpoint_at, x.usage_detail, x.is_foreign, x.cost_server_micros
         FROM @@.task_attempts x JOIN @@.accounts a ON a.uid = x.account_uid
         LEFT JOIN @@.runners r ON r.uid = x.runner_uid
         WHERE x.task_uid = $1 AND ($2::bigint IS NULL OR x.id = $2) ORDER BY x.n",
    ))
    .bind(task_uid)
    .bind(only)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    rows.iter()
        .map(|r| -> Result<Value, sqlx::Error> {
            let runner: Option<Uuid> = r.try_get(4)?;
            Ok(json!({
                "id": r.try_get::<i64, _>(0)?,
                "n": r.try_get::<i32, _>(1)?,
                "account": { "uid": r.try_get::<Uuid, _>(2)?.to_string(), "nickname": r.try_get::<String, _>(3)? },
                "runner": runner.map(|u| json!({ "uid": u.to_string(), "name": r.try_get::<Option<String>, _>(5).ok().flatten() })),
                "workerName": r.try_get::<Option<String>, _>(6)?,
                "product": r.try_get::<Option<String>, _>(7)?,
                "model": r.try_get::<Option<String>, _>(8)?,
                "leaseEpoch": r.try_get::<i64, _>(9)?,
                "claimedAt": ts(Some(r.try_get(10)?)),
                "startedAt": ts(r.try_get(11)?),
                "lastHeartbeatAt": ts(r.try_get(12)?),
                "lastCheckpointAt": ts(r.try_get(13)?),
                "endedAt": ts(r.try_get(14)?),
                "outcome": r.try_get::<Option<String>, _>(15)?,
                "error": r.try_get::<Option<String>, _>(16)?,
                "endReason": r.try_get::<Option<String>, _>(27)?,
                "tokens": {
                    "input": r.try_get::<i64, _>(17)?,
                    "output": r.try_get::<i64, _>(18)?,
                    "cacheRead": r.try_get::<i64, _>(19)?,
                    "cacheWrite": r.try_get::<i64, _>(20)?,
                },
                "costUsdEstimate": r.try_get::<Option<f64>, _>(21)?,
                "usageSource": r.try_get::<Option<String>, _>(22)?,
                "result": {
                    "remote": r.try_get::<Option<String>, _>(23)?,
                    "branch": r.try_get::<Option<String>, _>(24)?,
                    "commit": r.try_get::<Option<String>, _>(25)?,
                },
                "permissions": permissions_view(&r.try_get::<Value, _>(26)?),
                // Where the last checkpoint was pushed, and the runner's measure.
                "checkpoint": match r.try_get::<Option<String>, _>(30)? {
                    Some(commit) => json!({
                        "remote": r.try_get::<Option<String>, _>(28)?,
                        "branch": r.try_get::<Option<String>, _>(29)?,
                        "commit": commit,
                        "at": ts(r.try_get(31)?),
                    }),
                    None => Value::Null,
                },
                "usage": usage_view(r.try_get::<Value, _>(32)?),
                // The attempt's account is not the task's issuer account.
                "foreign": r.try_get::<bool, _>(33)?,
                // The server's own cost of the reported tokens at the operator's
                // prices (null: unknown, a model without a price); the runner's estimate above
                // stays as it reported it.
                "costServerUsd": r.try_get::<Option<i64>, _>(34)?.map(crate::budget::micros_to_usd),
            }))
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| db_err(db, e))
}

/// The attempt's usage detail as shown: null when the runner sent none.
fn usage_view(stored: Value) -> Value {
    match stored {
        Value::Object(m) if m.is_empty() => Value::Null,
        v => v,
    }
}

/// A shown task (`task`) gets `permissions`: for every attempt whose runner recorded
/// automatic decisions, its number and the record (oldest first). Readers of the task read it.
pub async fn decorate_permissions(db: &Db, c: &mut PgConnection, v: &mut Value) -> R<()> {
    let Some(id) = v["task"]["id"].as_str().map(String::from) else {
        return Ok(());
    };
    let rows = sqlx::query(&db.s("SELECT n, permissions FROM @@.task_attempts
         WHERE task_uid = $1 AND permissions <> '{}'::jsonb ORDER BY n"))
    .bind(&id)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let mut list = Vec::new();
    for r in &rows {
        let n: i32 = r.try_get(0).map_err(|e| db_err(db, e))?;
        let p: Value = r.try_get(1).map_err(|e| db_err(db, e))?;
        let mut view = permissions_view(&p);
        view["attempt"] = json!(n);
        list.push(view);
    }
    if let Some(t) = v.get_mut("task").and_then(Value::as_object_mut) {
        t.insert("permissions".into(), Value::Array(list));
    }
    Ok(())
}

/// The task uid of `team#seq` on this server.
pub async fn task_uid(db: &Db, c: &mut PgConnection, team: &str, seq: i64) -> R<Option<String>> {
    sqlx::query_scalar(&db.s(
        "SELECT t.id FROM @@.tasks t JOIN @@.teams tm ON tm.uid = t.team_uid
         WHERE tm.team = $1 AND tm.home_host = $2 AND t.seq = $3 AND t.deleted_at IS NULL",
    ))
    .bind(team)
    .bind(BOARD_HOST)
    .bind(seq)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))
}

/// Gravity events about one account, newest first, `before` an event id (paging).
pub async fn gravity_events(
    db: &Db,
    c: &mut PgConnection,
    account: Uuid,
    before: Option<i64>,
    limit: i64,
) -> R<Vec<Value>> {
    let rows = sqlx::query(&db.s(
        "SELECT g.id, g.at, g.kind, g.team, g.task_uid, g.task_seq, g.task_type, g.attempt_id,
           g.actor_account_uid, act.nickname, g.detail, g.points, g.points_basis
         FROM @@.gravity_events g LEFT JOIN @@.accounts act ON act.uid = g.actor_account_uid
         WHERE g.account_uid = $1 AND ($2::bigint IS NULL OR g.id < $2)
         ORDER BY g.id DESC LIMIT $3",
    ))
    .bind(account)
    .bind(before)
    .bind(limit)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    rows.iter()
        .map(|r| -> Result<Value, sqlx::Error> {
            let actor: Option<Uuid> = r.try_get(8)?;
            Ok(json!({
                "id": r.try_get::<i64, _>(0)?,
                "at": ts(Some(r.try_get(1)?)),
                "kind": r.try_get::<String, _>(2)?,
                "team": r.try_get::<String, _>(3)?,
                "taskUid": r.try_get::<String, _>(4)?,
                "task": r.try_get::<i64, _>(5)?,
                "taskType": r.try_get::<String, _>(6)?,
                "attemptId": r.try_get::<Option<i64>, _>(7)?,
                "actor": actor.map(|u| json!({ "uid": u.to_string(), "nickname": r.try_get::<Option<String>, _>(9).ok().flatten() })),
                "detail": r.try_get::<Value, _>(10)?,
                "points": r.try_get::<Option<f64>, _>(11)?,
                "pointsBasis": r.try_get::<Option<String>, _>(12)?,
            }))
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| db_err(db, e))
}

fn origin(
    account: Option<Uuid>,
    nickname: Option<String>,
    runner: Option<(Uuid, Option<String>)>,
    written_by: &str,
) -> Value {
    if written_by == "unknown" {
        let account = account.map(|u| u.to_string());
        return json!({ "accountUid": account, "nickname": nickname, "runner": Value::Null, "writtenBy": "unknown" });
    }
    json!({
        "accountUid": account.map(|u| u.to_string()),
        "nickname": nickname,
        "runner": match runner {
            Some((u, name)) => json!({ "uid": u.to_string(), "name": name }),
            None => json!("session"),
        },
        "writtenBy": written_by,
    })
}

fn task_objects(v: &mut Value) -> Vec<&mut Map<String, Value>> {
    let mut out = Vec::new();
    if let Value::Object(m) = v {
        for (k, x) in m.iter_mut() {
            if k == "task" {
                if let Value::Object(t) = x {
                    out.push(t);
                }
            } else if k == "tasks" {
                if let Value::Array(a) = x {
                    out.extend(a.iter_mut().filter_map(Value::as_object_mut));
                }
            }
        }
    }
    out
}

/// The fields that depend on who reads, after [`decorate_tasks`]. For a
/// runner caller (`runner` true), every task whose issuer account is another account's gets
/// `sameCompany: bool` (the caller's account and the issuer are the same company now,
/// [`crate::company`]). Own tasks, tasks with no issuer account and every task read by a
/// browser session get no such field.
pub async fn decorate_for_caller(
    db: &Db,
    c: &mut PgConnection,
    v: &mut Value,
    account: Uuid,
    runner: bool,
) -> R<()> {
    if !runner {
        return Ok(());
    }
    let mut tasks = task_objects(v);
    let issuer_of = |t: &Map<String, Value>| {
        t.get("issuer")
            .and_then(Value::as_str)
            .and_then(|u| Uuid::parse_str(u).ok())
            .filter(|u| *u != account)
    };
    let mut ids: Vec<Uuid> = tasks.iter().filter_map(|t| issuer_of(t)).collect();
    if ids.is_empty() {
        return Ok(());
    }
    ids.push(account);
    ids.sort();
    ids.dedup();
    let companies = crate::company::companies_of(db, c, &ids).await?;
    let mine = companies.get(&account);
    for t in tasks.iter_mut() {
        if let Some(issuer) = issuer_of(t) {
            let same = mine.is_some() && companies.get(&issuer) == mine;
            t.insert("sameCompany".into(), json!(same));
        }
    }
    Ok(())
}

/// Add Barycenter's fields to every task in a store answer (`task`, `tasks[]`): `type`,
/// `decider`, `issuer`, `leaseEpoch`, `times` (lifecycle, RFC 3339), `origin`,
/// `failuresSinceReset`, `discarded` (`{at, reason}` or null) and `state: "discarded"`.
pub async fn decorate_tasks(
    db: &Db,
    c: &mut PgConnection,
    v: &mut Value,
    now: OffsetDateTime,
) -> R<()> {
    let mut tasks = task_objects(v);
    let ids: Vec<String> = tasks
        .iter()
        .filter_map(|t| t.get("id").and_then(Value::as_str).map(String::from))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let rows = sqlx::query(&db.s(&format!(
        "SELECT m.task_uid, m.type, m.decider, m.issuer_account_uid, a.nickname, m.issuer_runner_uid, r.name,
           m.written_by, m.lease_epoch, m.product, m.repository, {},
           m.failures_since_reset, m.discarded_at, m.discard_reason,
           m.supervisor_uid, m.supervisor_lease_until, m.supervisor_epoch, sa.nickname,
           m.supervisor_lease_until > $2, oq.id, oq.asked_at, oq.timeout_at,
           m.workspace, m.base_ref, m.budget_max_tokens, m.budget_max_cost_micros,
           lc.n, lc.checkpoint_at, lc.checkpoint_remote, lc.checkpoint_branch, lc.checkpoint_commit,
           oa.id, oa.risk, oa.requested_at, oa.expires_at, m.scope, m.capability,
           EXISTS (SELECT 1 FROM @@.artifacts ba WHERE ba.task_uid = m.task_uid AND ba.kind = 'base' AND ba.state = 'stored'),
           (SELECT nx.no_changes FROM @@.task_attempts nx WHERE nx.task_uid = m.task_uid
              AND nx.outcome IN ('submitted','done','rejected') ORDER BY nx.n DESC LIMIT 1),
           m.allowed_paths, CASE WHEN m.workspace = 'fork' THEN m.result_remote END AS result_remote
         FROM @@.task_meta m LEFT JOIN @@.accounts a ON a.uid = m.issuer_account_uid
         LEFT JOIN @@.runners r ON r.uid = m.issuer_runner_uid
         LEFT JOIN @@.accounts sa ON sa.uid = m.supervisor_uid
         LEFT JOIN @@.task_questions oq ON oq.task_uid = m.task_uid AND oq.state = 'open'
         LEFT JOIN @@.approval_requests oa ON oa.task_uid = m.task_uid AND oa.state = 'open'
         LEFT JOIN LATERAL (
           SELECT x.n, x.checkpoint_at, x.checkpoint_remote, x.checkpoint_branch, x.checkpoint_commit
           FROM @@.task_attempts x WHERE x.task_uid = m.task_uid AND x.checkpoint_commit IS NOT NULL
             AND ((x.checkpoint_remote = m.repository AND m.workspace = 'git')
                  OR (x.checkpoint_remote IS NOT NULL AND x.checkpoint_repository = m.repository
                      AND m.workspace = 'fork')
                  OR (x.checkpoint_remote IS NULL
                      AND (m.workspace_changed_at IS NULL OR x.checkpoint_at > m.workspace_changed_at)))
           ORDER BY x.checkpoint_at DESC, x.n DESC LIMIT 1
         ) lc ON true
         WHERE m.task_uid = ANY($1)",
        TIME_COLS
            .iter()
            .map(|c| format!("m.{c}"))
            .collect::<Vec<_>>()
            .join(", ")
    )))
    .bind(&ids)
    .bind(now)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let mut by_id = std::collections::HashMap::new();
    // Where a `fork` task's result was pushed, shown inside `result` beside branch and commit
    // (not selected for another workspace: an edit may have left one behind).
    let mut result_remotes = std::collections::HashMap::new();
    for r in &rows {
        let f = || -> Result<(String, Map<String, Value>), sqlx::Error> {
            let mut m = Map::new();
            m.insert("type".into(), json!(r.try_get::<String, _>(1)?));
            m.insert("decider".into(), json!(r.try_get::<String, _>(2)?));
            let issuer: Option<Uuid> = r.try_get(3)?;
            m.insert("issuer".into(), json!(issuer.map(|u| u.to_string())));
            m.insert("leaseEpoch".into(), json!(r.try_get::<i64, _>(8)?));
            m.insert("product".into(), json!(r.try_get::<Option<String>, _>(9)?));
            m.insert(
                "repository".into(),
                json!(r.try_get::<Option<String>, _>(10)?),
            );
            let mut times = Map::new();
            for (i, col) in TIME_COLS.iter().enumerate() {
                let key = camel(col);
                times.insert(key, ts(r.try_get(11 + i)?));
            }
            m.insert("times".into(), Value::Object(times));
            let at = 11 + TIME_COLS.len();
            m.insert("failuresSinceReset".into(), json!(r.try_get::<i32, _>(at)?));
            let discarded_at: Option<OffsetDateTime> = r.try_get(at + 1)?;
            let reason: Option<String> = r.try_get(at + 2)?;
            m.insert(
                "discarded".into(),
                match discarded_at {
                    Some(d) => json!({ "at": ts(Some(d)), "reason": reason }),
                    None => Value::Null,
                },
            );
            // The supervision lease while it is held (names only, never an email).
            let holder: Option<Uuid> = r.try_get(at + 3)?;
            let live = r.try_get::<Option<bool>, _>(at + 7)?.unwrap_or(false);
            m.insert(
                "supervisor".into(),
                match holder.filter(|_| live) {
                    Some(u) => json!({
                        "account": u.to_string(),
                        "name": r.try_get::<Option<String>, _>(at + 6)?,
                        "until": ts(r.try_get(at + 4)?),
                        "epoch": r.try_get::<i64, _>(at + 5)?,
                    }),
                    None => Value::Null,
                },
            );
            // The open question (at most one per task), ids and times only.
            let question: Option<i64> = r.try_get(at + 8)?;
            m.insert(
                "question".into(),
                match question {
                    Some(id) => json!({
                        "id": id,
                        "askedAt": ts(r.try_get(at + 9)?),
                        "timeoutAt": ts(r.try_get(at + 10)?),
                    }),
                    None => Value::Null,
                },
            );
            // The open approval request (at most one per task): id, risk, times.
            let approval: Option<i64> = r.try_get(at + 20)?;
            m.insert(
                "approval".into(),
                match approval {
                    Some(id) => json!({
                        "id": id,
                        "risk": r.try_get::<String, _>(at + 21)?,
                        "requestedAt": ts(r.try_get(at + 22)?),
                        "expiresAt": ts(r.try_get(at + 23)?),
                    }),
                    None => Value::Null,
                },
            );
            // The workspace (NULL is today's `local`), the base ref, the task's own
            // budget, and the most recent checkpoint location among its attempts.
            let ws: Option<String> = r.try_get(at + 11)?;
            m.insert("workspace".into(), json!(ws.as_deref().unwrap_or("local")));
            m.insert(
                "baseRef".into(),
                json!(r.try_get::<Option<String>, _>(at + 12)?),
            );
            let budget = TaskBudget {
                max_tokens: r.try_get(at + 13)?,
                max_cost_micros: r.try_get(at + 14)?,
            };
            m.insert("budget".into(), budget.view());
            let cp: Option<i32> = r.try_get(at + 15)?;
            m.insert(
                "lastCheckpoint".into(),
                match cp {
                    Some(n) => json!({
                        "attempt": n,
                        "at": ts(r.try_get(at + 16)?),
                        "remote": r.try_get::<Option<String>, _>(at + 17)?,
                        "branch": r.try_get::<Option<String>, _>(at + 18)?,
                        "commit": r.try_get::<Option<String>, _>(at + 19)?,
                    }),
                    None => Value::Null,
                },
            );
            // Who may run it and its capability class.
            m.insert("scope".into(), json!(r.try_get::<String, _>(at + 24)?));
            m.insert("capability".into(), json!(r.try_get::<String, _>(at + 25)?));
            // Where another account's work may write (empty: no restriction).
            m.insert(
                "allowedPaths".into(),
                json!(r.try_get::<Vec<String>, _>(at + 28)?),
            );
            // A bundle task says whether its base is stored (another
            // account's runner can claim it only then).
            if ws.as_deref() == Some("bundle") {
                m.insert("baseReady".into(), json!(r.try_get::<bool, _>(at + 26)?));
                // The latest handed-in attempt ended "no changes" (nothing
                // to land); shown only then.
                if r.try_get::<Option<bool>, _>(at + 27)? == Some(true) {
                    m.insert("noChanges".into(), json!(true));
                }
            }
            let runner: Option<Uuid> = r.try_get(5)?;
            let written_by: String = r.try_get(7)?;
            m.insert(
                "origin".into(),
                origin(
                    issuer.filter(|_| written_by != "unknown"),
                    r.try_get::<Option<String>, _>(4)?
                        .filter(|_| written_by != "unknown"),
                    runner.map(|u| (u, r.try_get::<Option<String>, _>(6).ok().flatten())),
                    &written_by,
                ),
            );
            Ok((r.try_get(0)?, m))
        };
        let (id, m) = f().map_err(|e| db_err(db, e))?;
        let remote: Option<String> = r.try_get("result_remote").map_err(|e| db_err(db, e))?;
        if let Some(remote) = remote {
            result_remotes.insert(id.clone(), remote);
        }
        by_id.insert(id, m);
    }
    // Tasks without a meta row: decider issuer when their store creator is an account here.
    let creators: Vec<String> = tasks
        .iter()
        .filter(|t| {
            !t.get("id")
                .and_then(Value::as_str)
                .is_some_and(|i| by_id.contains_key(i))
        })
        .filter_map(|t| {
            t.get("createdBy")
                .and_then(|c| c.get("id"))
                .and_then(Value::as_str)
                .map(String::from)
        })
        .collect();
    let accounts: std::collections::HashSet<String> = if creators.is_empty() {
        Default::default()
    } else {
        sqlx::query_scalar::<_, String>(
            &db.s("SELECT uid::text FROM @@.accounts WHERE uid::text = ANY($1)"),
        )
        .bind(&creators)
        .fetch_all(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?
        .into_iter()
        .collect()
    };
    for t in tasks.iter_mut() {
        let id = t
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let creator = t
            .get("createdBy")
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str)
            .filter(|c| accounts.contains(*c))
            .map(String::from);
        let mut extra = by_id.remove(&id).unwrap_or_else(|| legacy_fields(creator));
        // A discarded task shows `state: "discarded"` while the store's state is
        // open or failed (the store's state itself never changes); otherwise no mark is shown.
        let store_state = t.get("state").and_then(Value::as_str).unwrap_or("");
        let shown = matches!(store_state, "open" | "failed")
            && extra.get("discarded").is_some_and(Value::is_object);
        if shown {
            t.insert("state".into(), json!("discarded"));
        } else {
            extra.insert("discarded".into(), Value::Null);
        }
        for (k, x) in extra {
            t.insert(k, x);
        }
        if let (Some(remote), Some(result)) = (
            result_remotes.remove(&id),
            t.get_mut("result").and_then(Value::as_object_mut),
        ) {
            result.insert("remote".into(), json!(remote));
        }
    }
    Ok(())
}

fn legacy_fields(issuer: Option<String>) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("type".into(), json!("other"));
    m.insert(
        "decider".into(),
        json!(if issuer.is_some() {
            "issuer"
        } else {
            "any_lead"
        }),
    );
    m.insert("issuer".into(), json!(issuer));
    m.insert("leaseEpoch".into(), json!(0));
    m.insert("product".into(), Value::Null);
    m.insert("repository".into(), Value::Null);
    let times: Map<String, Value> = TIME_COLS.iter().map(|c| (camel(c), Value::Null)).collect();
    m.insert("times".into(), Value::Object(times));
    m.insert("failuresSinceReset".into(), json!(0));
    m.insert("discarded".into(), Value::Null);
    m.insert("supervisor".into(), Value::Null);
    m.insert("question".into(), Value::Null);
    m.insert("approval".into(), Value::Null);
    m.insert("workspace".into(), json!("local"));
    m.insert("baseRef".into(), Value::Null);
    m.insert("budget".into(), Value::Null);
    m.insert("lastCheckpoint".into(), Value::Null);
    m.insert("scope".into(), json!("own"));
    m.insert("capability".into(), json!("code"));
    m.insert("origin".into(), origin(None, None, None, "unknown"));
    m
}

fn camel(col: &str) -> String {
    let mut out = String::new();
    let mut up = false;
    for ch in col.chars() {
        if ch == '_' {
            up = true;
        } else if up {
            out.extend(ch.to_uppercase());
            up = false;
        } else {
            out.push(ch);
        }
    }
    out
}

/// Add `origin` to every post in a store answer (the post itself, `posts[]`,
/// `announcements[]`).
pub async fn decorate_posts(db: &Db, c: &mut PgConnection, v: &mut Value) -> R<()> {
    let mut posts: Vec<&mut Map<String, Value>> = Vec::new();
    if let Value::Object(m) = v {
        if m.contains_key("author") && m.contains_key("kind") {
            posts.push(m);
        } else {
            for (k, x) in m.iter_mut() {
                if let ("posts" | "announcements", Value::Array(a)) = (k.as_str(), x) {
                    posts.extend(a.iter_mut().filter_map(Value::as_object_mut));
                }
            }
        }
    }
    let ids: Vec<String> = posts
        .iter()
        .filter_map(|p| p.get("id").and_then(Value::as_str).map(String::from))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let rows = sqlx::query(&db.s(
        "SELECT p.post_uid, p.account_uid, a.nickname, p.runner_uid, r.name, p.written_by
         FROM @@.post_meta p JOIN @@.accounts a ON a.uid = p.account_uid
         LEFT JOIN @@.runners r ON r.uid = p.runner_uid WHERE p.post_uid = ANY($1)",
    ))
    .bind(&ids)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let mut by_id = std::collections::HashMap::new();
    for r in &rows {
        let f = || -> Result<(String, Value), sqlx::Error> {
            let runner: Option<Uuid> = r.try_get(3)?;
            Ok((
                r.try_get(0)?,
                origin(
                    Some(r.try_get(1)?),
                    Some(r.try_get(2)?),
                    runner.map(|u| (u, r.try_get::<Option<String>, _>(4).ok().flatten())),
                    &r.try_get::<String, _>(5)?,
                ),
            ))
        };
        let (id, o) = f().map_err(|e| db_err(db, e))?;
        by_id.insert(id, o);
    }
    for p in posts {
        let id = p
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let o = by_id
            .remove(&id)
            .unwrap_or_else(|| origin(None, None, None, "unknown"));
        p.insert("origin".into(), o);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn foreign_refusal_needs_every_condition_and_never_gives_secrets() {
        let trust = |any: bool, classes: &[&str], container: bool| RunnerTrust {
            accepts_any: any,
            classes: classes.iter().map(|c| c.to_string()).collect(),
            container,
            write_only: false,
            company_only: false,
            pool_max: Some(4),
        };
        let b = Some("bundle");
        let all = trust(true, &["read", "code", "secrets"], true);
        assert!(foreign_refusal("any", "read", None, &all, true).is_none());
        assert!(foreign_refusal("any", "code", b, &all, true).is_none());
        // Even a runner whose declaration names secrets (validation refuses it; this checks
        // the rule itself) never gets a secrets task, whatever its workspace or mode.
        let wo_all = RunnerTrust {
            write_only: true,
            ..all.clone()
        };
        for ws in [None, Some("git"), b, Some("none")] {
            assert!(foreign_refusal("any", "secrets", ws, &wo_all, true)
                .unwrap()
                .contains("secrets"));
        }
        assert!(foreign_refusal("own", "read", None, &all, true).is_some());
        assert!(
            foreign_refusal("any", "read", None, &trust(false, &["read"], true), true).is_some()
        );
        assert!(
            foreign_refusal("any", "read", None, &trust(true, &["code"], true), true).is_some()
        );
        assert!(foreign_refusal("any", "read", None, &RunnerTrust::default(), true).is_some());
    }

    #[test]
    fn foreign_code_needs_a_bundle_and_a_container_or_write_only() {
        let t = |container: bool, write_only: bool| RunnerTrust {
            accepts_any: true,
            classes: vec!["code".into()],
            container,
            write_only,
            company_only: false,
            pool_max: Some(4),
        };
        // git, local (and unset, which is local) are refused for every runner.
        for ws in [None, Some("local"), Some("git"), Some("none")] {
            for r in [t(true, false), t(false, true), t(true, true)] {
                let why = foreign_refusal("any", "code", ws, &r, true).unwrap();
                assert!(why.contains("workspace bundle"), "{ws:?}: {why}");
            }
        }
        // fork is refused for every class and every runner, with its own sentence.
        for cap in CAPABILITIES {
            for mut r in [t(true, false), t(false, true), t(true, true)] {
                r.classes = CAPABILITIES.map(String::from).to_vec();
                assert_eq!(
                    foreign_refusal("any", cap, Some("fork"), &r, true).as_deref(),
                    Some(FORK_OWN_ONLY),
                    "{cap}"
                );
            }
        }
        // bundle: container or write-only.
        assert!(foreign_refusal("any", "code", Some("bundle"), &t(true, false), true).is_none());
        assert!(foreign_refusal("any", "code", Some("bundle"), &t(false, true), true).is_none());
        assert!(
            foreign_refusal("any", "code", Some("bundle"), &t(false, false), true)
                .unwrap()
                .contains("writeOnly")
        );
        // Write-only is what granted it only without a container, and only for code.
        assert!(granted_write_only("code", &t(false, true)));
        assert!(!granted_write_only("code", &t(true, true)));
        assert!(!granted_write_only("code", &t(true, false)));
        assert!(!granted_write_only("read", &t(false, true)));
    }

    #[test]
    fn company_only_refuses_another_company_after_every_other_rule() {
        let t = |company_only: bool| RunnerTrust {
            accepts_any: true,
            classes: vec!["read".into(), "code".into()],
            container: false,
            write_only: true,
            company_only,
            pool_max: Some(4),
        };
        let b = Some("bundle");
        // Not declared: the company does not matter.
        assert!(foreign_refusal("any", "read", None, &t(false), false).is_none());
        assert!(foreign_refusal("any", "code", b, &t(false), false).is_none());
        // Declared: only the same company, for every class it otherwise accepts.
        for (cap, ws) in [("read", None), ("read", b), ("code", b)] {
            assert!(foreign_refusal("any", cap, ws, &t(true), true).is_none());
            assert_eq!(
                foreign_refusal("any", cap, ws, &t(true), false).as_deref(),
                Some(NOT_SAME_COMPANY)
            );
        }
        // The other rules still answer first, with their own reasons.
        let why = foreign_refusal("own", "read", None, &t(true), false).unwrap();
        assert!(why.contains("scope is own"), "{why}");
        let why = foreign_refusal("any", "secrets", b, &t(true), true).unwrap();
        assert!(why.contains("secrets"), "{why}");
        let why = foreign_refusal("any", "code", Some("git"), &t(true), true).unwrap();
        assert!(why.contains("workspace bundle"), "{why}");
    }

    #[test]
    fn widening_is_scope_to_any_or_a_less_protected_class() {
        let ext = |s: Option<&str>, c: Option<&str>| TaskExt {
            scope: s.map(String::from),
            capability: c.map(String::from),
            ..Default::default()
        };
        let p = protection;
        assert!(p("read") < p("code") && p("code") < p("secrets"));
        let cases = [
            ("own", "code", Some("any"), None, true),
            ("any", "code", Some("any"), None, false),
            ("any", "code", Some("own"), None, false),
            ("own", "secrets", None, Some("code"), true),
            ("own", "secrets", None, Some("read"), true),
            ("own", "code", None, Some("read"), true),
            ("own", "read", None, Some("secrets"), false),
            ("own", "code", None, Some("code"), false),
            ("any", "read", Some("own"), Some("secrets"), false),
            ("own", "secrets", Some("own"), Some("read"), true),
        ];
        for (scope, cap, s, c, want) in cases {
            let t = Target {
                scope: scope.into(),
                capability: cap.into(),
                ..test_target()
            };
            assert_eq!(widens(&t, &ext(s, c)), want, "{scope} {cap} {s:?} {c:?}");
        }
    }

    #[test]
    fn a_task_with_no_issuer_account_is_foreign_to_nobody_and_widened_only_by_a_person() {
        let t = Target {
            issuer: None,
            ..test_target()
        };
        assert!(!t.foreign_to(Uuid::nil()));
        assert!(!t.foreign_to(Uuid::new_v4()));
        let a = Uuid::new_v4();
        let mine = Target {
            issuer: Some(a),
            ..test_target()
        };
        assert!(!mine.foreign_to(a));
        assert!(mine.foreign_to(Uuid::new_v4()));
        // And only a person's session widens it; a token never does.
        let w = TaskExt {
            scope: Some("any".into()),
            ..Default::default()
        };
        assert!(trust_edit_gate(&t, &w, a, true).is_ok());
        assert!(trust_edit_gate(&t, &w, a, false).is_err());
        assert!(trust_edit_gate(&mine, &w, a, false).is_ok());
        assert!(trust_edit_gate(&mine, &w, Uuid::new_v4(), true).is_err());
        // Away from secrets: a person only, even the issuer.
        let secret = Target {
            capability: "secrets".into(),
            ..mine.clone()
        };
        let read = TaskExt {
            capability: Some("read".into()),
            ..Default::default()
        };
        assert!(trust_edit_gate(&secret, &read, a, false).is_err());
        assert!(trust_edit_gate(&secret, &read, a, true).is_ok());
        let code = Target {
            capability: "code".into(),
            ..mine.clone()
        };
        assert!(trust_edit_gate(&code, &read, a, false).is_ok());
    }

    #[test]
    fn only_the_issuers_account_changes_the_base_fields() {
        let a = Uuid::new_v4();
        let other = Uuid::new_v4();
        let mine = Target {
            issuer: Some(a),
            repository: Some("cosmea".into()),
            workspace: Some("bundle".into()),
            base_ref: Some("main".into()),
            ..test_target()
        };
        let edit = |r: Option<&str>, w: Option<&str>, b: Option<&str>| TaskExt {
            repository: r.map(String::from),
            workspace: w.map(String::from),
            base_ref: b.map(String::from),
            ..Default::default()
        };
        for (ext, field) in [
            (edit(Some("x"), None, None), "repository"),
            (edit(Some(""), None, None), "repository"),
            (edit(None, Some("git"), None), "workspace"),
            (edit(None, None, Some("dev")), "baseRef"),
            (edit(None, None, Some("")), "baseRef"),
        ] {
            let e = base_fields_gate(&mine, &ext, other).unwrap_err();
            assert!(
                matches!(&e, StoreError::Forbidden(m) if m.contains(field)),
                "{e:?}"
            );
            assert!(base_fields_gate(&mine, &ext, a).is_ok());
        }
        // The stored values sent again change nothing.
        let same = edit(Some("cosmea"), Some("bundle"), Some("main"));
        assert!(base_fields_gate(&mine, &same, other).is_ok());
        // No issuer account: the decider rule alone, as before.
        let legacy = Target {
            issuer: None,
            ..mine.clone()
        };
        assert!(base_fields_gate(&legacy, &edit(Some("x"), None, Some("dev")), other).is_ok());
    }

    fn test_target() -> Target {
        Target {
            uid: "t".into(),
            seq: 1,
            state: "open".into(),
            owner_id: None,
            created_by_id: None,
            needs_review: false,
            attempt: 0,
            max_attempts: 3,
            version: 1,
            lease_until: None,
            kind: "other".into(),
            decider: Decider::AnyLead,
            issuer: None,
            lease_epoch: 0,
            has_meta: true,
            reopens: 0,
            discard_mark: false,
            supervisor: None,
            supervisor_epoch: 0,
            last_lease: None,
            issuer_silent: false,
            scope: "own".into(),
            capability: "code".into(),
            workspace: None,
            allowed_paths: vec![],
            repository: None,
            base_ref: None,
        }
    }

    use super::*;

    /// A task in review that `worker` submitted, issued by `issuer`, decided by `decider`.
    fn in_review(issuer: Uuid, worker: Uuid, decider: Decider) -> Target {
        Target {
            state: "review".into(),
            owner_id: Some(worker.to_string()),
            created_by_id: Some(issuer.to_string()),
            needs_review: true,
            attempt: 1,
            decider,
            issuer: Some(issuer),
            ..test_target()
        }
    }

    #[test]
    fn the_issuer_decides_on_its_own_accounts_work_and_nobody_else_on_theirs() {
        let me = Uuid::new_v4();
        let other = Uuid::new_v4();
        // One account: it issued the task and its runner did the work.
        for decider in [Decider::Issuer, Decider::Lead(me), Decider::AnyLead] {
            let t = in_review(me, me, decider.clone());
            for verb in ["approve", "reject", "supervise"] {
                let g = judge_review(&t, me, verb, true)
                    .unwrap_or_else(|e| panic!("{decider:?} {verb}: {e:?}"));
                assert!(
                    g.self_decided && !g.fallback && !g.orphan,
                    "{decider:?} {verb}"
                );
                // A runner's token on the plain API: the old refusal.
                let e = judge_review(&t, me, verb, false).unwrap_err();
                assert!(format!("{e:?}").contains("your own work"), "{e:?}");
            }
        }
        // Another account's worker never decides on what it did for the issuer, on any channel.
        for decider in [Decider::Issuer, Decider::Lead(other), Decider::AnyLead] {
            let t = in_review(me, other, decider.clone());
            for lead_channel in [true, false] {
                let e = judge_review(&t, other, "approve", lead_channel).unwrap_err();
                assert!(
                    format!("{e:?}").contains("your own work"),
                    "{decider:?}: {e:?}"
                );
            }
        }
        // A named lead that is not the issuer: the issuer did the work, the lead decides; the
        // issuer is not the decider, so it may not decide on its own work.
        let t = in_review(me, me, Decider::Lead(other));
        let e = judge_review(&t, me, "approve", true).unwrap_err();
        assert!(format!("{e:?}").contains("your own work"), "{e:?}");
        let g = judge_review(&t, other, "approve", false).unwrap();
        assert!(!g.self_decided);
        // A named lead that is not the issuer and did the work: the existing fallback (anyone
        // else, the issuer included), never the lead itself.
        let t = in_review(me, other, Decider::Lead(other));
        assert!(judge_review(&t, me, "approve", false).unwrap().fallback);
        assert!(judge_review(&t, other, "approve", true).is_err());
        // The orphan fallback when the silent issuer is also the owner: the issuer itself is
        // self-decided (lead channel only); another lead gets the decider-is-worker fallback,
        // never the orphan one.
        let t = Target {
            issuer_silent: true,
            ..in_review(me, me, Decider::Issuer)
        };
        assert!(judge_review(&t, me, "approve", true).unwrap().self_decided);
        assert!(judge_review(&t, me, "approve", false).is_err());
        let g = judge_review(&t, other, "approve", false).unwrap();
        assert!(g.fallback && !g.orphan && !g.self_decided);
    }

    #[test]
    fn a_lease_holder_is_judged_on_the_tasks_facts_not_the_channel() {
        let me = Uuid::new_v4();
        let other = Uuid::new_v4();
        let lease = |holder: Uuid| Supervisor {
            account: holder,
            name: "lead".into(),
            until: OffsetDateTime::now_utc() + time::Duration::minutes(5),
            epoch: 1,
            fallback: false,
            taken_at: None,
        };
        // No live lease: nothing to void.
        assert!(!holder_ineligible(&in_review(me, other, Decider::AnyLead)));
        // The issuer's own-work lease (only the lead channel takes and renews one) stays valid.
        for decider in [Decider::Issuer, Decider::Lead(me), Decider::AnyLead] {
            let t = Target {
                supervisor: Some(lease(me)),
                ..in_review(me, me, decider.clone())
            };
            assert!(!holder_ineligible(&t), "{decider:?}");
        }
        // The issuer's lease on another account's work (any channel may take that one) stays
        // valid while that account owns the task.
        let t = Target {
            supervisor: Some(lease(me)),
            ..in_review(me, other, Decider::AnyLead)
        };
        assert!(!holder_ineligible(&t));
        // The holder is now the account doing the work and is not the issuer: void.
        let t = Target {
            supervisor: Some(lease(other)),
            ..in_review(me, other, Decider::AnyLead)
        };
        assert!(holder_ineligible(&t));
        // The issuer's own work, but the issuer is no longer its decider: void.
        let t = Target {
            supervisor: Some(lease(me)),
            ..in_review(me, me, Decider::Lead(other))
        };
        assert!(holder_ineligible(&t));
        // The rule cannot tell which channel took a lease: an off-channel lease on another
        // account's work that turned into an own-work lease would count as valid. That state
        // never exists, because the holder's claim ends its own lease (`holder_claimed`,
        // pinned by the server's supervision tests).
    }

    #[test]
    fn the_issuer_reopens_and_retries_its_own_accounts_finished_work() {
        let me = Uuid::new_v4();
        let other = Uuid::new_v4();
        let op = |task| TaskOpInput {
            task: Some(task),
            ..Default::default()
        };
        let ext = TaskExt::default();
        let done = Target {
            state: "done".into(),
            ..in_review(me, me, Decider::Issuer)
        };
        let g = rights("reopen", &op(1), &ext, &done, me, true).unwrap();
        assert!(g.root && g.self_decided);
        assert!(rights("reopen", &op(1), &ext, &done, me, false).is_err());
        let failed = Target {
            state: "failed".into(),
            attempt: 3,
            max_attempts: 3,
            ..in_review(me, me, Decider::Issuer)
        };
        let g = rights("retry", &op(1), &ext, &failed, me, true).unwrap();
        assert!(g.root && g.self_decided);
        assert!(rights("retry", &op(1), &ext, &failed, me, false).is_err());
        // A discarded task its own runner failed, decider any_lead: the issuer retries it
        // through the exception (lead channel only).
        let discarded = Target {
            discard_mark: true,
            ..Target {
                decider: Decider::AnyLead,
                ..failed.clone()
            }
        };
        let g = rights("retry", &op(1), &ext, &discarded, me, true).unwrap();
        assert!(g.root && g.self_decided);
        assert!(rights("retry", &op(1), &ext, &discarded, me, false).is_err());
        // The issuer with decider lead:<other> may neither reopen nor retry past the limit
        // what its own account did, on any channel.
        for lead_channel in [true, false] {
            let done = Target {
                state: "done".into(),
                ..in_review(me, me, Decider::Lead(other))
            };
            assert!(rights("reopen", &op(1), &ext, &done, me, lead_channel).is_err());
            let failed = Target {
                decider: Decider::Lead(other),
                ..failed.clone()
            };
            assert!(rights("retry", &op(1), &ext, &failed, me, lead_channel).is_err());
        }
        // A foreign worker still cannot reopen or retry what it did for someone else.
        let done = Target {
            state: "done".into(),
            ..in_review(me, other, Decider::AnyLead)
        };
        assert!(rights("reopen", &op(1), &ext, &done, other, true).is_err());
        // Force-release keeps its own answer: the holder releases with its leaseEpoch.
        let held = Target {
            state: "claimed".into(),
            ..in_review(me, me, Decider::Issuer)
        };
        let e = judge_force_release(&held, me).unwrap_err();
        assert!(format!("{e:?}").contains("leaseEpoch"), "{e:?}");
    }

    #[test]
    fn deciders_parse_and_group_is_not_yet() {
        assert_eq!(Decider::parse("issuer").unwrap(), Decider::Issuer);
        assert_eq!(Decider::parse("any_lead").unwrap(), Decider::AnyLead);
        let u = Uuid::new_v4();
        assert_eq!(
            Decider::parse(&format!("lead:{u}")).unwrap(),
            Decider::Lead(u)
        );
        assert_eq!(
            Decider::parse(&format!("lead:{u}")).unwrap().as_db(),
            format!("lead:{u}")
        );
        assert!(Decider::parse("lead:nobody").is_err());
        assert!(Decider::parse("group:core")
            .unwrap_err()
            .contains("not available yet"));
        assert!(Decider::parse("root").is_err());
        assert!(parse_type("Implement").is_ok());
        assert!(parse_type("chore").is_err());
    }

    #[test]
    fn remotes_are_checked_in_every_form() {
        for bad in [
            // scp-like with a credential in the query
            "git@git.example.org:team/repo.git?private_token=abc",
            // percent-encoded key
            "https://git.example.org/team/repo.git?access%5Ftoken=abc",
            // fragment
            "https://git.example.org/team/repo.git#token=abc",
            // bare host/path with a query and a userinfo with ':'
            "git.example.org/team/repo.git?api_key=abc",
            "deploy:hunter2@git.example.org:team/repo.git",
            "https://deploy%3Ahunter2@git.example.org/r.git",
            "https://glpat-exampleexample@git.example.org/r.git",
        ] {
            assert!(check_remote(bad).is_err(), "{bad}");
        }
        for ok in [
            "git.example.org/team/repo.git",
            "deploy@git.example.org:team/repo.git",
            "https://git.example.org/team/repo.git#readme",
        ] {
            assert!(check_remote(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn remotes_with_credentials_are_refused() {
        for ok in [
            "https://git.example.org/team/repo.git",
            "git@git.example.org:team/repo.git",
            "ssh://git@git.example.org/team/repo.git",
            "https://git.example.org/team/repo.git?ref=main",
        ] {
            assert!(check_remote(ok).is_ok(), "{ok}");
        }
        for bad in [
            "https://user:pass@git.example.org/team/repo.git",
            "https://ghp_exampleexampleexample@git.example.org/r.git",
            "https://averyveryverylongusername@git.example.org/r.git",
            "https://git.example.org/r.git?access_token=abc",
            "https://git.example.org/r.git?private_token=abc",
            "https://git.example.org/r.git?x=1&auth=abc",
            "user:pass@git.example.org:team/repo.git",
            "https://git.example.org/team repo.git",
            "https://git.example.org/\u{202E}r.git",
        ] {
            assert!(check_remote(bad).is_err(), "{bad}");
        }
        assert!(check_remote(&format!("https://h/{}", "a".repeat(600))).is_err());
    }

    #[test]
    fn permission_reports_are_bounded_and_merge_without_going_down() {
        let one = |summary: &str, rule: &str| {
            serde_json::from_value::<AttemptBody>(json!({
                "leaseEpoch": 1,
                "permissions": { "refused": [{ "tool": "Bash", "rule": rule, "at": "2026-11-23T10:00:00Z", "summary": summary }], "refusedTotal": 1, "allowed": 2 }
            }))
            .unwrap()
        };
        assert!(one("Bash: git push origin main", "never.push")
            .check()
            .is_ok());
        assert!(!one("Bash: x", "never.push").heartbeat_only());
        for (summary, rule) in [
            ("", "never.push"),
            ("a\nb", "never.push"),
            (&"x".repeat(161) as &str, "never.push"),
            ("ok", "Never.push"),
            ("ok", "nopush"),
            ("ok", "never.push.x"),
            ("bidi \u{202e}", "never.push"),
        ] {
            assert!(one(summary, rule).check().is_err(), "{summary:?} {rule}");
        }
        assert!(serde_json::from_value::<AttemptBody>(
            json!({ "leaseEpoch": 1, "permissions": { "refused": [], "extra": 1 } })
        )
        .is_err());
        let many = PermissionReport {
            refused: (0..101)
                .map(|_| RefusalIn {
                    tool: "Read".into(),
                    rule: "never.credentials".into(),
                    at: "2026-11-23T10:00:00Z".into(),
                    summary: "Read: ~/.ssh".into(),
                })
                .collect(),
            ..Default::default()
        };
        assert!(many.check().is_err());
        // Merge: appended up to the cap, counts never down.
        let mut stored = json!({});
        let add = PermissionReport {
            refused: many.refused[..60].to_vec(),
            refused_total: Some(60),
            allowed: Some(5),
        };
        stored = merge_permissions(&stored, &add, "2026-11-23T10:00:01Z");
        stored = merge_permissions(&stored, &add, "2026-11-23T10:00:02Z");
        assert_eq!(stored["refused"].as_array().unwrap().len(), MAX_REFUSALS);
        assert_eq!(stored["refusedTotal"], 120);
        let lower = PermissionReport {
            refused: vec![],
            refused_total: Some(1),
            allowed: Some(1),
        };
        let s2 = merge_permissions(&stored, &lower, "x");
        assert_eq!(
            (s2["refusedTotal"].as_i64(), s2["allowed"].as_i64()),
            (Some(120), Some(5))
        );
        assert_eq!(
            permissions_view(&json!({})),
            json!({ "refused": [], "refusedTotal": 0, "allowed": 0 })
        );
        // Multibyte summaries: 160 characters of 4 bytes are refused (640 bytes); with the
        // longest accepted ones the record still fits the column and extras are counted.
        let wide = |s: String| PermissionReport {
            refused: (0..100)
                .map(|_| RefusalIn {
                    tool: "Bash".into(),
                    rule: "never.push".into(),
                    at: "2026-11-23T10:00:00.000Z".into(),
                    summary: s.clone(),
                })
                .collect(),
            refused_total: Some(100),
            allowed: Some(0),
        };
        assert!(wide("\u{1F600}".repeat(160)).check().is_err());
        let ok = wide("\u{1F600}".repeat(80));
        assert!(ok.check().is_ok());
        let m = merge_permissions(&json!({}), &ok, "2026-11-23T10:00:01.000000Z");
        assert!(
            m.to_string().len() <= MAX_RECORD_BYTES,
            "{}",
            m.to_string().len()
        );
        assert_eq!(m["refused"].as_array().unwrap().len(), 100);
        // A record already near the bound (as an older binary could have left it): new
        // refusals are counted, not kept, and the record stays below the column's bound.
        let big = json!({
            "refused": (0..95).map(|_| json!({ "summary": "x".repeat(640) })).collect::<Vec<_>>(),
            "refusedTotal": 95,
            "allowed": 0,
        });
        let after = merge_permissions(&big, &ok, "2026-11-23T10:00:02.000000Z");
        assert_eq!(after["refused"].as_array().unwrap().len(), 95);
        assert_eq!(after["refusedTotal"], 195);
    }

    #[test]
    fn release_reasons_map_to_closed_codes() {
        assert_eq!(release_code(Some("worker crashed")), "worker_crashed");
        assert_eq!(release_code(Some(" Runner stopping. ")), "runner_stopping");
        assert_eq!(release_code(Some("runner restarted")), "runner_restarted");
        assert_eq!(release_code(Some("worker_timed_out")), "worker_timed_out");
        assert_eq!(
            release_code(Some("repository uses git filters (not supported yet)")),
            "repository_uses_filters"
        );
        // Anything else, and the server's own reasons, are a plain release.
        for other in [
            None,
            Some(""),
            Some("lunch"),
            Some("runner_gone"),
            Some("not_held"),
            Some("lease_ran_out"),
            Some("force_released"),
            Some("question_timed_out"),
        ] {
            assert_eq!(release_code(other), "released", "{other:?}");
        }
        for r in END_REASONS {
            assert!(
                r.len() <= 40 && r.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{r}"
            );
        }
    }

    #[test]
    fn every_end_reason_is_either_a_failure_or_voluntary() {
        for r in END_REASONS {
            let failure = FAILURE_REASONS.contains(&r);
            let voluntary = VOLUNTARY_REASONS.contains(&r);
            assert!(failure != voluntary, "{r}: decide whether it counts");
        }
        assert_eq!(
            FAILURE_REASONS.len() + VOLUNTARY_REASONS.len(),
            END_REASONS.len()
        );
        for r in FAILURE_REASONS.iter().chain(VOLUNTARY_REASONS.iter()) {
            assert!(END_REASONS.contains(r), "{r}");
        }
        // Every release reason of the runner (client/src/runner/job.rs `Reason`), each
        // classified explicitly: the worker ran and broke counts; this runner could not start
        // or finish the work for its own reasons does not.
        let main_texts = [
            ("workspace could not be prepared", false),
            ("task could not be read", false),
            ("worker could not start", false),
            ("worker crashed", true),
            ("worker timed out", true),
            ("worker turn failed", true),
            ("worker output unreadable", true),
            ("lease could not be renewed", false),
            ("work could not be committed", true),
            ("submit was refused", false),
            ("runner stopping", false),
            ("workspace was tampered with", true),
            ("commit timed out", true),
            ("work too large to commit", true),
            ("repository uses git filters (not supported yet)", false),
            ("runner restarted", false),
            ("product usage limit reached", false),
            // A missing price is the runner's own settings, never the task's.
            ("no price for the model", false),
            ("budget exceeded", true),
            ("runner error", false),
        ];
        // The client's source names exactly these texts in `Reason::text`.
        let src = include_str!("../../client/src/runner/job.rs");
        let body = &src[src.find("pub fn text(self)").unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        let mut client: Vec<&str> = body.split('"').skip(1).step_by(2).collect();
        // A base the task names that anyone would fail on counts; the runner's
        // push, configuration and mirror wait do not.
        let m3i = [
            ("base ref not found on the remote", true),
            (
                "base tree refused (too large, submodules or links leaving it)",
                true,
            ),
            ("work could not be pushed", false),
            ("push withheld: possible secret in the work", false),
            ("git configuration rewrites the remote", false),
            ("mirror busy for too long", false),
        ];
        assert_eq!(m3i.len(), M3I_RELEASE_TEXTS.len());
        let mut pinned: Vec<&str> = main_texts.iter().chain(m3i.iter()).map(|t| t.0).collect();
        client.sort();
        pinned.sort();
        assert_eq!(client, pinned, "classify every text of the client's Reason");
        for (text, counts) in main_texts.into_iter().chain(m3i) {
            let code = release_code(Some(text));
            assert_ne!(code, "released", "{text}: has its own code");
            assert_eq!(counts_as_failure(code), counts, "{text} ({code})");
        }
        assert_eq!(
            release_code(Some("product usage limit reached")),
            "usage_limit_reached"
        );
        for code in ["lease_ran_out", "runner_gone", "not_held"] {
            assert!(counts_as_failure(code), "{code}");
        }
        // What the runner sends: a crash counts, stopping or restarting does not.
        assert!(counts_as_failure(release_code(Some("worker crashed"))));
        assert!(!counts_as_failure(release_code(Some("runner stopping"))));
        assert!(!counts_as_failure(release_code(Some("runner restarted"))));
        assert!(!counts_as_failure(release_code(None)));
        // A client's text never names a server reason, so it cannot be counted as one.
        assert!(!counts_as_failure(release_code(Some("runner_gone"))));
    }

    #[test]
    fn attempt_bodies_are_bounded() {
        let mut b = AttemptBody {
            tokens: Some(Tokens {
                input: Some(-1),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(b.check().is_err());
        b.tokens = Some(Tokens {
            input: Some(MAX_TOKENS + 1),
            ..Default::default()
        });
        assert!(b.check().is_err());
        b.tokens = Some(Tokens {
            input: Some(MAX_TOKENS),
            ..Default::default()
        });
        assert!(b.check().is_ok());
        b.cost_usd_estimate = Some(f64::NAN);
        assert!(b.check().is_err());
        b.cost_usd_estimate = Some(1.5);
        b.usage_source = Some("guess".into());
        assert!(b.check().is_err());
        b.usage_source = Some("cli_json".into());
        b.product = Some("claude\u{E0041}".into());
        assert!(b.check().is_err());
        b.product = Some("claude".into());
        assert!(b.check().is_ok());
        assert!(!b.heartbeat_only());
        assert!(AttemptBody::default().heartbeat_only());
    }

    #[test]
    fn time_columns_become_camel_case() {
        assert_eq!(camel("first_claimed_at"), "firstClaimedAt");
        assert_eq!(camel("finalized_at"), "finalizedAt");
    }

    // ── Budgets and workspaces ────────────────────────────────────────────

    #[test]
    fn budget_releases_have_codes_decided_by_the_tasks_own_budget() {
        assert_eq!(release_code(Some("budget exceeded")), "budget_exceeded");
        assert_eq!(release_code(Some("Budget exceeded.")), "budget_exceeded");
        assert_eq!(release_code(Some("no price for the model")), "no_price");
        assert_eq!(release_code(Some("no_price")), "no_price");
        assert!(!counts_as_failure("no_price"));
        // The text maps to `budget_exceeded`; the release decides between the two codes.
        assert!(counts_as_failure("budget_exceeded"));
        assert!(!counts_as_failure("runner_budget_exceeded"));
        for code in BUDGET_CODES {
            assert!(END_REASONS[SERVER_REASONS..].contains(&code), "{code}");
        }
        let b = TaskBudget {
            max_tokens: Some(1000),
            max_cost_micros: Some(250_000),
        };
        // Like the runner: crossed when the use is above the limit (equal is not crossed).
        assert!(!budget_crossed(&b, 1000, None));
        assert!(budget_crossed(&b, 1001, None));
        assert!(!budget_crossed(&b, 10, Some(0.25)));
        assert!(budget_crossed(&b, 10, Some(0.250001)));
        assert!(!budget_crossed(&TaskBudget::default(), i64::MAX, Some(1e6)));
        let tokens_only = TaskBudget {
            max_tokens: Some(5),
            max_cost_micros: None,
        };
        assert!(!budget_crossed(&tokens_only, 5, Some(1e6)));
    }

    #[test]
    fn ref_names_are_strict() {
        for ok in [
            "main",
            "release/1.2",
            "agent/alpha-7-e3",
            "feature_x-y.z",
            "v1.0.0",
            "refs/heads/main",
        ] {
            assert!(check_ref_name("baseRef", ok).is_ok(), "{ok}");
        }
        let long = "a".repeat(REF_MAX + 1);
        let ctl = "main\u{7}";
        for bad in [
            "",
            " ",
            "has space",
            "two..dots",
            "tilde~1",
            "caret^",
            "colon:x",
            "q?",
            "star*",
            "br[acket",
            "back\\slash",
            "-leading-dash",
            "/leading-slash",
            "trailing/",
            "name.lock",
            "dir/name.lock/x",
            "a//b",
            "a/.hidden",
            ".hidden",
            "trailing.",
            "at@{1}",
            "@",
            "has@at",
            "tab\tx",
            ctl,
            "unicode-é",
            long.as_str(),
        ] {
            assert!(check_ref_name("baseRef", bad).is_err(), "{bad:?}");
        }
        // A credential-looking ref is refused like a repository (built from parts: the
        // repository's secret scanner flags whole literals).
        let tok = concat!("gh", "p_", "abcdefghij0123456789");
        assert!(check_ref_name("baseRef", tok)
            .unwrap_err()
            .contains("token"));
    }

    #[test]
    fn workspaces_and_their_fields_go_together() {
        let ok =
            |w: Option<&str>, r: Option<&str>, b: Option<&str>| check_workspace(w, r, b).is_ok();
        assert!(ok(None, None, None));
        assert!(ok(Some("local"), Some("cosmea"), None));
        assert!(ok(Some("local"), Some("cosmea"), Some("main")));
        assert!(ok(
            Some("git"),
            Some("https://git.example.com/org/repo.git"),
            Some("main")
        ));
        assert!(ok(
            Some("git"),
            Some("git@git.example.com:org/repo.git"),
            None
        ));
        assert!(ok(Some("none"), None, None));
        assert!(check_workspace(Some("git"), None, Some("main"))
            .unwrap_err()
            .contains("repository"));
        assert!(check_workspace(Some("none"), Some("cosmea"), None)
            .unwrap_err()
            .contains("repository"));
        assert!(check_workspace(Some("none"), None, Some("main"))
            .unwrap_err()
            .contains("baseRef"));
        for w in ["LOCAL", "clone", "BUNDLE", "Fork", ""] {
            assert!(parse_workspace(w).is_err(), "{w}");
        }
        // Fork takes the fields git takes.
        assert_eq!(parse_workspace("fork").unwrap(), "fork");
        assert!(ok(Some("fork"), Some("git@example.com:o/r.git"), None));
        assert!(ok(
            Some("fork"),
            Some("https://example.com/r.git"),
            Some("main")
        ));
        assert!(check_workspace(Some("fork"), None, Some("main"))
            .unwrap_err()
            .contains("workspace fork needs a repository"));
        assert!(!ok(Some("fork"), Some("cosmea"), None));
        // Bundle is a kind; it keeps no remote on the board.
        assert_eq!(parse_workspace("bundle").unwrap(), "bundle");
        assert!(check_workspace(Some("bundle"), Some("cosmea"), Some("main")).is_ok());
        assert!(check_workspace(Some("bundle"), Some("git@example.com:o/r.git"), None).is_err());
        assert!(check_workspace(Some("bundle"), Some("https://example.com/r.git"), None).is_err());
        assert_eq!(parse_workspace(" git ").unwrap(), "git");
    }

    #[test]
    fn checkpoint_locations_are_checked() {
        let sha1 = "0123456789abcdef0123456789abcdef01234567";
        let sha256 = "0123456789abcdef".repeat(4);
        let loc = |remote: Option<&str>, branch: &str, commit: &str| CheckpointLocation {
            remote: remote.map(String::from),
            branch: Some(branch.to_string()),
            commit: Some(commit.to_string()),
        };
        let remote = "https://git.example.com/org/repo.git";
        assert!(loc(Some(remote), "agent/alpha-7-e3", sha1).check().is_ok());
        assert!(loc(Some(remote), "agent/alpha-7-e3", &sha256)
            .check()
            .is_ok());
        assert!(loc(None, "agent/alpha-7-e3", sha1).check().is_ok());
        assert!(loc(Some(remote), "main", sha1)
            .check()
            .unwrap_err()
            .contains("agent/"));
        assert!(loc(Some(remote), "agent/../main", sha1).check().is_err());
        assert!(loc(Some(remote), "agent/", sha1).check().is_err());
        for commit in [
            "0123456",
            "0123456789abcdef0123456789abcdef0123456",
            "0123456789abcdef0123456789abcdef0123456z",
            "",
        ] {
            assert!(
                loc(Some(remote), "agent/x", commit)
                    .check()
                    .unwrap_err()
                    .contains("commit"),
                "{commit}"
            );
        }
        // Credentials in the remote, in every form (split literals: see above).
        let pass = concat!("https://bob:", "hunter2", "@git.example.com/org/repo.git");
        let tok_user = concat!(
            "https://",
            "gh",
            "p_abcdefghij0123456789",
            "@git.example.com/r.git"
        );
        let query = concat!("https://git.example.com/r.git?private", "_token=abc");
        for bad in [pass, tok_user, query] {
            assert!(loc(Some(bad), "agent/x", sha1).check().is_err(), "{bad}");
        }
        // Both parts are required with a location.
        let mut l = loc(Some(remote), "agent/x", sha1);
        l.commit = None;
        assert!(l.check().is_err());
        let mut l = loc(Some(remote), "agent/x", sha1);
        l.branch = None;
        assert!(l.check().is_err());
        // In a report: `true`, `false` or a location.
        let b: AttemptBody =
            serde_json::from_value(json!({ "leaseEpoch": 1, "checkpoint": true })).unwrap();
        assert!(b.checkpoint.mark && b.checkpoint.location.is_none());
        let b: AttemptBody = serde_json::from_value(json!({ "leaseEpoch": 1 })).unwrap();
        assert!(!b.checkpoint.mark && b.heartbeat_only());
        let b: AttemptBody = serde_json::from_value(json!({ "leaseEpoch": 1,
            "checkpoint": { "remote": remote, "branch": "agent/x", "commit": sha1 } }))
        .unwrap();
        assert!(b.checkpoint.mark && b.checkpoint.location.is_some());
        assert!(b.check().is_ok());
        for bad in [
            json!({ "leaseEpoch": 1, "checkpoint": "yes" }),
            json!({ "leaseEpoch": 1, "checkpoint": { "branch": "agent/x", "commit": sha1, "extra": 1 } }),
        ] {
            assert!(
                serde_json::from_value::<AttemptBody>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn usage_details_are_bounded() {
        // The runner's `TaskUsage` as it serialises (client/src/runner/usage.rs).
        let good = json!({
            "tokens": { "input": 10, "output": 20, "cacheRead": 5, "cacheWrite": 1, "total": 36 },
            "models": [
                { "model": "claude-x-1", "tokens": { "input": 10, "output": 20, "cacheRead": 5, "cacheWrite": 1, "total": 36 } }
            ],
            "costUsd": 0.0251, "requests": 3, "durationSecs": 12, "maxTokens": 1000, "maxCostUsd": null
        });
        let u: UsageDetail = serde_json::from_value(good.clone()).unwrap();
        assert!(u.check().is_ok());
        assert_eq!(serde_json::to_value(&u).unwrap(), good);
        let mut many = good.clone();
        many["models"] = json!((0..MAX_USAGE_MODELS + 1)
            .map(|i| json!({ "model": format!("m{i}"), "tokens": {} }))
            .collect::<Vec<_>>());
        for (bad, what) in [
            (json!({ "requests": -1 }), "requests"),
            (
                json!({ "durationSecs": MAX_DURATION_SECS + 1 }),
                "durationSecs",
            ),
            (json!({ "tokens": { "input": MAX_TOKENS + 1 } }), "tokens"),
            (json!({ "costUsd": MAX_COST_USD * 2.0 }), "costUsd"),
            (json!({ "maxCostUsd": -0.5 }), "maxCostUsd"),
            (json!({ "maxTokens": -1 }), "maxTokens"),
            (
                json!({ "models": [{ "model": "has space", "tokens": {} }] }),
                "model",
            ),
            (
                json!({ "models": [{ "model": "", "tokens": {} }] }),
                "model",
            ),
            (many, "models"),
        ] {
            let u: UsageDetail = serde_json::from_value(bad.clone()).unwrap();
            let e = u.check().unwrap_err();
            assert!(e.contains(what), "{bad}: {e}");
        }
        for bad in [
            json!({ "secret": 1 }),
            json!({ "models": [{ "model": "m", "tokens": {}, "note": "x" }] }),
            json!({ "requests": "3" }),
        ] {
            assert!(
                serde_json::from_value::<UsageDetail>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn budgets_are_positive_bounded_and_kept_in_micro_dollars() {
        let p = |v: Value| TaskBudget::parse(&v);
        assert_eq!(
            p(json!({ "maxTokens": 500, "maxCostUsd": 0.25 })).unwrap(),
            TaskBudget {
                max_tokens: Some(500),
                max_cost_micros: Some(250_000)
            }
        );
        assert_eq!(
            p(json!({ "maxCostUsd": 1 })).unwrap().max_cost_micros,
            Some(1_000_000)
        );
        assert_eq!(p(json!({})).unwrap(), TaskBudget::default());
        assert_eq!(
            p(json!({ "maxTokens": null })).unwrap(),
            TaskBudget::default()
        );
        for bad in [
            json!({ "maxTokens": 0 }),
            json!({ "maxTokens": -5 }),
            json!({ "maxTokens": MAX_TOKENS + 1 }),
            json!({ "maxTokens": 1.5 }),
            json!({ "maxTokens": "500" }),
            json!({ "maxCostUsd": 0 }),
            json!({ "maxCostUsd": -1 }),
            json!({ "maxCostUsd": 0.0000001 }),
            json!({ "maxCostUsd": MAX_COST_USD + 1.0 }),
            json!({ "maxCostUsd": "0.25" }),
            json!({ "other": 1 }),
            json!(5),
        ] {
            assert!(p(bad.clone()).is_err(), "{bad}");
        }
        // The view, read the way the runner reads it (client/src/runner/usage.rs `task_budget`:
        // `maxTokens` as an unsigned integer, `maxCostUsd` as a number of dollars).
        let v = TaskBudget {
            max_tokens: Some(500),
            max_cost_micros: Some(250_000),
        }
        .view();
        assert_eq!(v, json!({ "maxTokens": 500, "maxCostUsd": 0.25 }));
        assert_eq!(v["maxTokens"].as_u64(), Some(500));
        assert_eq!(
            (v["maxCostUsd"].as_f64().unwrap() * 1e6).round() as u64,
            250_000
        );
        let top = TaskBudget {
            max_tokens: Some(MAX_TOKENS),
            max_cost_micros: Some(MAX_COST_MICROS),
        }
        .view();
        assert_eq!(
            (top["maxCostUsd"].as_f64().unwrap() * 1e6).round() as i64,
            MAX_COST_MICROS
        );
        assert_eq!(TaskBudget::default().view(), Value::Null);
    }

    #[test]
    fn git_remotes_are_only_https_ssh_or_scp_like() {
        for ok in [
            "https://git.example.com/org/repo.git",
            "https://git.example.com:8443/org/repo",
            "https://deploy@git.example.com/org/repo.git",
            "ssh://git@git.example.com/org/repo.git",
            "ssh://git.example.com:2222/org/repo.git",
            "ssh://git@[2001:db8::1]:22/org/repo.git",
            "git@git.example.com:org/repo.git",
            "git@git.example.com:repo",
        ] {
            assert_eq!(
                check_git_remote("repository", ok).as_deref(),
                Ok(ok),
                "{ok}"
            );
        }
        let pass = concat!("https://bob:", "hunter2", "@git.example.com/org/repo.git");
        let tok = concat!(
            "https://",
            "gh",
            "p_abcdefghij0123456789",
            "@h.example/r.git"
        );
        let long = format!("https://h.example/{}", "a".repeat(600));
        for bad in [
            "--upload-pack=touch",
            "-c",
            "-oProxyCommand=x",
            "ext::/tmp/evil",
            "ext::sh",
            "fd::3",
            "transport::x",
            "file:///etc",
            "file://host/etc",
            "git://git.example.com/org/repo.git",
            "http://git.example.com/org/repo.git",
            "/etc/passwd",
            "../../other",
            "./repo",
            ".",
            "cosmea",
            "git.example.com/org/repo",
            "ssh://-oProxyCommand=x/repo",
            "ssh://git@-oProxyCommand=x/repo",
            "ssh://-user@host/repo",
            "https://-host.example/repo",
            "git@-x:org/r.git",
            "-x@host:path",
            "git@host:-path",
            "git@host:org/-x",
            "https://h.example/org/../other",
            "https://h.example/org/..",
            "ssh://h.example/../etc",
            "git@host:../etc",
            "https://h.example/r.git%0a",
            "https://h.example/%2e%2e/r",
            "https://%2dhost/r",
            "https://h%2fx/r",
            "https://h.example/r .git",
            "https://h.example/r\t",
            "https://h.example/r\u{0}",
            "https://h.example/r\u{202e}",
            "https://hеst.example/r",
            "https:///r.git",
            "https://:443/r.git",
            "ssh://git@/r.git",
            "@host:path",
            "git@:path",
            "git@host:",
            "https://h.example",
            "https://h.example/",
            "https://h_x.example/r",
            "https://h.example:0/r",
            "https://h.example:99999/r",
            "https://h.example:x/r",
            "https://[zz::1]/r",
            "https://h.example/r?x=1",
            "https://h.example/r#frag",
            "host:path",
            pass,
            tok,
            long.as_str(),
        ] {
            assert!(check_git_remote("repository", bad).is_err(), "{bad:?}");
        }
        // A `git` workspace uses the strict rule; a `local` one keeps the lenient name rule.
        assert!(check_workspace(Some("git"), Some("cosmea"), None).is_err());
        assert!(check_workspace(Some("git"), Some("--upload-pack=x"), None).is_err());
        assert!(check_workspace(Some("local"), Some("cosmea"), None).is_ok());
        assert!(check_workspace(None, Some("cosmea"), None).is_ok());
        // A checkpoint remote too.
        let loc = CheckpointLocation {
            remote: Some("--upload-pack=touch".into()),
            branch: Some("agent/x".into()),
            commit: Some("0123456789abcdef0123456789abcdef01234567".into()),
        };
        assert!(loc.check().is_err());
    }

    #[test]
    fn usage_details_are_bounded_in_bytes_and_model_names_are_plain_ascii() {
        // 32 models with names of 4-byte characters pass a character count but not the column.
        let wide = UsageDetail {
            models: (0..MAX_USAGE_MODELS)
                .map(|i| ModelUsage {
                    model: format!("{}{i:02}", "\u{20000}".repeat(126)),
                    tokens: UsageTokens::default(),
                })
                .collect(),
            ..Default::default()
        };
        assert!(wide.check().unwrap_err().contains("model"));
        let quotes = UsageDetail {
            models: vec![ModelUsage {
                model: "\"".repeat(10),
                tokens: UsageTokens::default(),
            }],
            ..Default::default()
        };
        assert!(quotes.check().is_err());
        // The client's set: A-Z a-z 0-9 . _ - : / @ [ ]
        let ok = UsageDetail {
            models: vec![ModelUsage {
                model: "us.vendor.model-x_1:0/[1m]@v2".into(),
                tokens: UsageTokens::default(),
            }],
            ..Default::default()
        };
        assert!(ok.check().is_ok());
        // The largest allowed shape still fits the column (16384 bytes serialised).
        let n = Some(MAX_TOKENS);
        let full = UsageTokens {
            input: n,
            output: n,
            cache_read: n,
            cache_write: n,
            total: n,
        };
        let big = UsageDetail {
            tokens: Some(full.clone()),
            models: (0..MAX_USAGE_MODELS)
                .map(|i| ModelUsage {
                    model: format!("{}{i:02}", "m".repeat(126)),
                    tokens: full.clone(),
                })
                .collect(),
            cost_usd: Some(MAX_COST_USD),
            requests: Some(MAX_REQUESTS),
            duration_secs: Some(MAX_DURATION_SECS),
            max_tokens: n,
            max_cost_usd: Some(MAX_COST_USD),
        };
        match big.check() {
            Ok(()) => assert!(serde_json::to_vec(&big).unwrap().len() <= MAX_USAGE_BYTES),
            Err(e) => assert!(e.contains("bytes"), "{e}"),
        }
    }

    #[test]
    fn ref_names_are_plain_components_and_never_a_head() {
        for bad in [
            "$(id)",
            "`id`",
            "x;rm",
            "x|y",
            "x>y",
            "a{b}",
            "a,b",
            "a=b",
            "a+b",
            "refs/heads/-x",
            "agent/-x",
            "a/-b",
            "--",
            "-",
            "agent/.",
            "HEAD",
            "FETCH_HEAD",
            "ORIG_HEAD",
            "MERGE_HEAD",
            "refs/heads/HEAD",
            "agent/FETCH_HEAD",
            "head",
        ] {
            assert!(check_ref_name("baseRef", bad).is_err(), "{bad:?}");
        }
        for ok in [
            "main",
            "release/1.2",
            "agent/alpha-7-e3",
            "v1.0.0",
            "HEADS",
            "my-HEAD-x",
        ] {
            assert!(check_ref_name("baseRef", ok).is_ok(), "{ok}");
        }
        let loc = |b: &str| CheckpointLocation {
            remote: None,
            branch: Some(b.into()),
            commit: Some("0123456789abcdef0123456789abcdef01234567".into()),
        };
        assert!(loc("agent/-x").check().is_err());
        assert!(loc("agent/HEAD").check().is_err());
        assert!(loc("agent/$(id)").check().is_err());
    }

    #[test]
    fn budget_costs_round_trip_exactly_in_micro_dollars() {
        let p = |v: Value| TaskBudget::parse(&v);
        for bad in [0.0000005, 0.0000004, 0.0000015, 0.1234567, 1000000.0000004] {
            assert!(p(json!({ "maxCostUsd": bad })).is_err(), "{bad}");
        }
        for (ok, micros) in [
            (0.000001, 1),
            (0.000002, 2),
            (0.29, 290_000),
            (0.1, 100_000),
            (1.5, 1_500_000),
            (123.456789, 123_456_789),
            (1e6, 1_000_000_000_000),
        ] {
            let b = p(json!({ "maxCostUsd": ok })).unwrap();
            assert_eq!(b.max_cost_micros, Some(micros), "{ok}");
            assert_eq!(b.view()["maxCostUsd"].as_f64(), Some(ok), "{ok}");
        }
    }
}
