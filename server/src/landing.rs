//! Step S-R2 (M4l): allowed paths on a task, the landing record of another account's bundle
//! result, and the approve gate. Rules: step S-R2 design notes (not in this repository).
//!
//! - **Allowed paths** (`task_meta.allowed_paths`): at most [`MAX_ALLOWED`] simple globs, set at
//!   add and edit; only the issuer widens them ([`paths_widen`], used by
//!   `board_meta::trust_edit_gate`).
//! - **Post** (`POST …/landing`): a runner of the task's issuer account reports what it did
//!   with the stored result of the task's current review attempt: `landed`, `refused` or
//!   `held`. One record per result artifact; a `held` one is replaced by a later post,
//!   `landed` and `refused` are final, a `confirmed` one takes only `landed` or `refused`.
//!   `landed` without a person's confirmation only with no marks, nothing outside the allowed
//!   paths, a `pass` verdict and checks passed or absent ([`lands_alone`]).
//! - **Confirm / reject** (`POST …/landing/{id}/confirm|reject`): only a person's browser
//!   session (cookie + CSRF) of the issuer's account.
//! - **Reads** (`GET …/landing`): every member sees states, mark kinds, counts and the verdict;
//!   paths and findings (the executor's content) only the issuer's account and the task's
//!   named decider, who may already read the result itself.
//! - **Approve gate** ([`approve_gate`]): approving another account's bundle result needs its
//!   record `landed`; a no-changes result needs none.

use board_store::pg::PgConnection;
use board_store::StoreError;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::board::{db_err, Audit, BoardError, Who};
use crate::board_meta as meta;
use crate::board_text;
use crate::clock;
use crate::db::Db;
use crate::supervision::locked_target;

/// Most allowed-path patterns on one task.
pub const MAX_ALLOWED: usize = 64;
/// Longest allowed-path pattern (bytes).
pub const MAX_PATTERN_BYTES: usize = 256;
/// Most marks, and most paths outside the allowed ones, in one landing record.
pub const MAX_MARKS: usize = 500;
/// Most review findings in one landing record.
pub const MAX_FINDINGS: usize = 50;
/// Longest path in a mark or in `outsideAllowed` (characters).
pub const MAX_PATH_CHARS: usize = 1024;
/// Longest review finding (characters).
pub const MAX_FINDING_CHARS: usize = 2000;
/// Longest reason (characters).
pub const MAX_REASON_CHARS: usize = 500;
/// The states a runner may post.
pub const POST_STATES: [&str; 3] = ["landed", "refused", "held"];
/// Review verdicts.
pub const VERDICTS: [&str; 3] = ["pass", "doubt", "fail"];
/// Check states a landing record may name.
pub const CHECK_STATES: [&str; 6] = ["passed", "failed", "error", "refused", "expired", "closed"];

type R<T> = Result<T, BoardError>;

fn dberr(db: &Db) -> impl Fn(sqlx::Error) -> BoardError + '_ {
    move |e| BoardError::Store(db_err(db, e))
}

fn not_found(m: String) -> BoardError {
    BoardError::Store(StoreError::NotFound(m))
}

// ── Allowed paths ────────────────────────────────────────────────────────

/// Check one allowed-path pattern (the rules of the client's `marks.rs` `AllowedPaths::parse`,
/// notes-m4l-cr1.md): not empty, at most [`MAX_PATTERN_BYTES`], not absolute (`/`, `\`, a
/// drive), no `..` or `.` part and no empty part, only `*`, `?` (inside a part) and `**` (a
/// whole part) as wildcards, none of `[ ] { } ! \ :`, no control character and no non-ASCII
/// character that is not a letter or digit (full-width punctuation folds to `*`, `/`, `.`).
/// A trailing `/` means everything below.
pub fn check_pattern(p: &str) -> Result<(), String> {
    let shown = || {
        p.chars()
            .take(60)
            .collect::<String>()
            .escape_debug()
            .to_string()
    };
    if p.is_empty() {
        return Err("allowedPaths: an empty pattern is not allowed".into());
    }
    if p.len() > MAX_PATTERN_BYTES {
        return Err(format!(
            "allowedPaths: a pattern is at most {MAX_PATTERN_BYTES} bytes ({})",
            shown()
        ));
    }
    board_text::check("allowedPaths", p)?;
    for c in p.chars() {
        let bad = c.is_control()
            || matches!(c, '[' | ']' | '{' | '}' | '!' | '\\' | ':')
            || (!c.is_ascii() && !c.is_alphanumeric());
        if bad {
            return Err(format!(
                "allowedPaths: {} contains {:?}: only plain path characters and the wildcards * ? ** are allowed",
                shown(),
                c
            ));
        }
    }
    if p.starts_with('/') {
        return Err(format!(
            "allowedPaths: {} is absolute: patterns are relative to the repository",
            shown()
        ));
    }
    let body = p.strip_suffix('/').unwrap_or(p);
    for part in body.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!(
                "allowedPaths: {} has an empty, . or .. part",
                shown()
            ));
        }
        if part.contains("**") && part != "**" {
            return Err(format!(
                "allowedPaths: {}: ** stands only as a whole part (a/**/b)",
                shown()
            ));
        }
    }
    Ok(())
}

/// Check a whole list (at most [`MAX_ALLOWED`]); duplicates are dropped, the order is kept.
pub fn parse_allowed(list: &[String]) -> Result<Vec<String>, String> {
    if list.len() > MAX_ALLOWED {
        return Err(format!(
            "allowedPaths: at most {MAX_ALLOWED} patterns ({} given)",
            list.len()
        ));
    }
    let mut out: Vec<String> = Vec::with_capacity(list.len());
    for p in list {
        check_pattern(p)?;
        if !out.contains(p) {
            out.push(p.clone());
        }
    }
    Ok(out)
}

/// Whether replacing `old` with `new` widens where the work may write: an empty list means no
/// restriction, so clearing a non-empty list widens, and so does adding a pattern to a
/// non-empty list. Removing patterns (a non-empty subset) narrows; setting a list where none
/// was narrows.
pub fn paths_widen(old: &[String], new: &[String]) -> bool {
    !old.is_empty() && (new.is_empty() || new.iter().any(|p| !old.contains(p)))
}

// ── The landing record ───────────────────────────────────────────────────

/// One mark of the issuer's runner (a change to a file that grants execution).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mark {
    pub kind: String,
    pub path: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub verdict: String,
    #[serde(default)]
    pub findings: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChecksRef {
    pub state: String,
    pub check_id: Option<i64>,
}

/// `POST …/landing`, checked by [`check_post`] before the transaction.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LandingPost {
    pub result_artifact: String,
    pub sha256: String,
    pub state: String,
    pub reason: Option<String>,
    #[serde(default)]
    pub marks: Vec<Mark>,
    #[serde(default)]
    pub outside_allowed: Vec<String>,
    pub review: Option<Review>,
    pub checks: Option<ChecksRef>,
    pub branch: Option<String>,
    pub commit: Option<String>,
}

/// `POST …/landing/{id}/confirm|reject`: the revision of the record the person looked at.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecideBody {
    pub revision: Option<i64>,
}

fn text(field: &str, v: &str, max: usize) -> Result<(), String> {
    if v.chars().count() > max {
        return Err(format!("{field}: at most {max} characters"));
    }
    board_text::check(field, v)
}

/// The shape and text rules of a post (everything in it comes from hostile input).
pub fn check_post(b: &LandingPost) -> Result<(), String> {
    if !POST_STATES.contains(&b.state.as_str()) {
        return Err("state must be landed, refused or held".into());
    }
    if Uuid::parse_str(b.result_artifact.trim()).is_err() {
        return Err("resultArtifact must be an artifact id".into());
    }
    let sha_ok = b.sha256.len() == 64
        && b.sha256
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c));
    if !sha_ok {
        return Err("sha256 must be 64 lowercase hex characters".into());
    }
    if let Some(r) = &b.reason {
        text("reason", r, MAX_REASON_CHARS)?;
    }
    if b.marks.len() > MAX_MARKS {
        return Err(format!("marks: at most {MAX_MARKS}"));
    }
    for m in &b.marks {
        let kind_ok = !m.kind.is_empty()
            && m.kind.len() <= 32
            && m.kind.starts_with(|c: char| c.is_ascii_lowercase())
            && m.kind
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if !kind_ok {
            return Err("marks: a kind is 1-32 characters a-z, 0-9, - or _".into());
        }
        if m.path.is_empty() {
            return Err("marks: a path is not empty".into());
        }
        text("marks.path", &m.path, MAX_PATH_CHARS)?;
    }
    if b.outside_allowed.len() > MAX_MARKS {
        return Err(format!("outsideAllowed: at most {MAX_MARKS}"));
    }
    for p in &b.outside_allowed {
        if p.is_empty() {
            return Err("outsideAllowed: a path is not empty".into());
        }
        text("outsideAllowed", p, MAX_PATH_CHARS)?;
    }
    if let Some(r) = &b.review {
        if !VERDICTS.contains(&r.verdict.as_str()) {
            return Err("review.verdict must be pass, doubt or fail".into());
        }
        if r.findings.len() > MAX_FINDINGS {
            return Err(format!("review.findings: at most {MAX_FINDINGS}"));
        }
        for f in &r.findings {
            text("review.findings", f, MAX_FINDING_CHARS)?;
        }
    }
    if let Some(c) = &b.checks {
        if !CHECK_STATES.contains(&c.state.as_str()) {
            return Err(format!(
                "checks.state must be one of {}",
                CHECK_STATES.join(", ")
            ));
        }
    }
    if let Some(br) = &b.branch {
        meta::check_ref_name("branch", br)?;
    }
    if let Some(c) = &b.commit {
        let ok = (7..=64).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_hexdigit());
        if !ok {
            return Err("commit must be 7-64 hex characters".into());
        }
    }
    Ok(())
}

/// Whether a record may be `landed` without a person's confirmation: no marks, nothing
/// outside the allowed paths, a `pass` review, and checks passed or absent.
pub fn lands_alone(b: &LandingPost) -> bool {
    b.marks.is_empty()
        && b.outside_allowed.is_empty()
        && b.review.as_ref().is_some_and(|r| r.verdict == "pass")
        && b.checks.as_ref().is_none_or(|c| c.state == "passed")
}

fn landing_err(code: &'static str, m: String) -> BoardError {
    BoardError::Landing(code, m)
}

/// The latest handed-in attempt of a task still in review: (id, account, no_changes).
async fn review_attempt(
    db: &Db,
    c: &mut PgConnection,
    task_uid: &str,
) -> R<Option<(i64, Uuid, bool, bool)>> {
    sqlx::query_as(&db.s(
        "SELECT id, account_uid, no_changes, is_foreign FROM @@.task_attempts
         WHERE task_uid = $1 AND outcome = 'submitted' ORDER BY n DESC LIMIT 1",
    ))
    .bind(task_uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))
}

/// Whether the task is another account's bundle work: its stored workspace is `bundle` and it
/// has an issuer account.
fn foreign_bundle(t: &meta::Target) -> bool {
    t.workspace.as_deref() == Some("bundle") && t.issuer.is_some()
}

/// `POST …/landing`: a runner of the task's issuer account reports what it did with the
/// stored result of the current review attempt.
pub(crate) async fn post(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
    b: &LandingPost,
) -> R<(Value, Option<Audit>)> {
    let (_, t) = locked_target(db, c, ctx, team, seq).await?;
    let n = t.seq;
    let Some(runner) = who.runner.filter(|_| t.issuer == Some(who.account)) else {
        return Err(BoardError::forbidden(format!(
            "#{n}: only a runner of the task's issuer account posts its landing record"
        )));
    };
    if !foreign_bundle(&t) {
        return Err(landing_err(
            "landing_artifact",
            format!("#{n} is not a bundle task: it has no landing record"),
        ));
    }
    let attempt = match review_attempt(db, c, &t.uid).await? {
        Some(a) if t.state == "review" && a.3 && !a.2 => a,
        _ => {
            return Err(landing_err(
                "landing_artifact",
                format!("#{n} has no result of another account in review to land"),
            ))
        }
    };
    let id = Uuid::parse_str(b.result_artifact.trim()).unwrap_or_default();
    let sha: Option<String> = sqlx::query_scalar(&db.s(
        "SELECT sha256 FROM @@.artifacts WHERE id = $1 AND task_uid = $2 AND kind = 'result'
           AND state = 'stored' AND attempt_id = $3",
    ))
    .bind(id)
    .bind(&t.uid)
    .bind(attempt.0)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    match sha {
        None => {
            return Err(landing_err(
                "landing_artifact",
                format!("#{n}: resultArtifact is not the stored result of the attempt in review"),
            ))
        }
        Some(s) if s != b.sha256 => {
            return Err(landing_err(
                "landing_artifact",
                format!("#{n}: sha256 is not the stored result's"),
            ))
        }
        Some(_) => {}
    }
    let existing: Option<(i64, String)> = sqlx::query_as(
        &db.s("SELECT id, state FROM @@.task_landings WHERE result_id = $1 FOR UPDATE"),
    )
    .bind(id)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    let prior = existing.as_ref().map(|(_, s)| s.as_str());
    // Review fix: a record that was held never lands without a person. From `held` only
    // `held` (an update) or `refused`; `landed` only on a first post (clean by the rule) or a
    // confirmed record. The row stays (one per result), so its held past is never hidden.
    match (prior, b.state.as_str()) {
        (Some(s @ ("landed" | "refused")), _) => {
            return Err(landing_err(
                "landing_final",
                format!("#{n}: the landing record of this result is already {s}"),
            ))
        }
        (Some("confirmed"), "held") => {
            return Err(landing_err(
                "landing_final",
                format!("#{n}: a person confirmed this landing: post landed or refused"),
            ))
        }
        (Some("held"), "landed") => {
            return Err(landing_err(
                "landing_held",
                format!("#{n}: this landing is held: it lands only after a person of the issuer's account confirms it"),
            ))
        }
        _ => {}
    }
    let confirmed = prior == Some("confirmed");
    if b.state == "landed" && !confirmed && !lands_alone(b) {
        return Err(landing_err(
            "landing_rule",
            format!(
                "#{n}: landed needs no marks, nothing outside the allowed paths, a pass review and checks passed or absent; post held so a person confirms it"
            ),
        ));
    }
    let landed_at = (b.state == "landed").then_some(ctx.now);
    let row_id: i64 = if let (Some((lid, _)), true) = (&existing, confirmed) {
        // A confirmed record keeps what the person confirmed; only the outcome changes.
        sqlx::query_scalar(&db.s(
            "UPDATE @@.task_landings SET state = $2, reason = $3, branch = $4, commit_sha = $5,
               updated_at = $6, landed_at = $7, posted_by_runner = $8, revision = revision + 1
             WHERE id = $1 RETURNING id",
        ))
        .bind(lid)
        .bind(&b.state)
        .bind(&b.reason)
        .bind(&b.branch)
        .bind(&b.commit)
        .bind(ctx.now)
        .bind(landed_at)
        .bind(runner)
        .fetch_one(&mut *c)
        .await
        .map_err(dberr(db))?
    } else {
        let marks = json!(b
            .marks
            .iter()
            .map(|m| json!({ "kind": m.kind, "path": m.path }))
            .collect::<Vec<_>>());
        let (verdict, findings) = match &b.review {
            Some(r) => (Some(r.verdict.clone()), json!(r.findings)),
            None => (None, json!([])),
        };
        sqlx::query_scalar(&db.s(
            "INSERT INTO @@.task_landings AS l (task_uid, team, seq, attempt_id, result_id, sha256,
               issuer_uid, state, reason, marks, outside_allowed, verdict, findings, checks_state,
               check_id, branch, commit_sha, posted_by_account, posted_by_runner, created_at,
               updated_at, landed_at, was_held)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17,
               $18, $19, $20, $20, $21, $8 = 'held')
             ON CONFLICT (result_id) DO UPDATE SET state = $8, reason = $9, marks = $10,
               outside_allowed = $11, verdict = $12, findings = $13, checks_state = $14,
               check_id = $15, branch = $16, commit_sha = $17, posted_by_runner = $19,
               updated_at = $20, landed_at = $21, revision = l.revision + 1,
               was_held = l.was_held OR $8 = 'held'
             RETURNING l.id",
        ))
        .bind(&t.uid)
        .bind(team)
        .bind(n)
        .bind(attempt.0)
        .bind(id)
        .bind(&b.sha256)
        .bind(who.account)
        .bind(&b.state)
        .bind(&b.reason)
        .bind(marks)
        .bind(json!(b.outside_allowed))
        .bind(verdict)
        .bind(findings)
        .bind(b.checks.as_ref().map(|c| c.state.clone()))
        .bind(b.checks.as_ref().and_then(|c| c.check_id))
        .bind(&b.branch)
        .bind(&b.commit)
        .bind(who.account)
        .bind(runner)
        .bind(ctx.now)
        .bind(landed_at)
        .fetch_one(&mut *c)
        .await
        .map_err(dberr(db))?
    };
    let out = json!({ "action": "landing", "landing": one(db, c, who, &t, row_id).await? });
    let audit = Audit {
        action: "board.task.landing".into(),
        target: format!("task:{team}#{n}"),
        detail: json!({ "team": team, "task": n, "landing": row_id, "state": b.state,
                        "marks": b.marks.len(), "outsideAllowed": b.outside_allowed.len() }),
    };
    Ok((out, Some(audit)))
}

/// `POST …/landing/{id}/confirm` (`confirm`) and `…/reject`: a person's browser session of
/// the task's issuer account (`person`: the caller came with a session cookie, not a token).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn decide(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
    id: i64,
    confirm: bool,
    person: bool,
    revision: Option<i64>,
) -> R<(Value, Option<Audit>)> {
    let (_, t) = locked_target(db, c, ctx, team, seq).await?;
    let n = t.seq;
    if !person || who.runner.is_some() || t.issuer != Some(who.account) {
        return Err(BoardError::forbidden(format!(
            "#{n}: only a person of the task's issuer account, in a browser session, confirms or rejects a landing"
        )));
    }
    let Some(revision) = revision else {
        return Err(BoardError::invalid(
            "revision is required: send the revision of the landing record you looked at",
        ));
    };
    let row: Option<(String, i64, bool)> = sqlx::query_as(&db.s(
        "SELECT state, revision, superseded FROM @@.task_landings WHERE id = $1 AND task_uid = $2 FOR UPDATE",
    ))
    .bind(id)
    .bind(&t.uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    let Some((state, now_rev, superseded)) = row else {
        return Err(not_found(format!("#{n}: no landing {id}")));
    };
    // Review fix: the person decides on what they saw; a re-post since then is a new record.
    if now_rev != revision {
        return Err(landing_err(
            "landing_changed",
            format!("#{n}: landing {id} changed since you loaded it (revision {revision}, now {now_rev}): load it again"),
        ));
    }
    // Landing-page review fix: a superseded record (its task was rejected or cancelled) is not
    // the accepted result, so it is never confirmed; rejecting it stays allowed.
    if confirm && superseded {
        return Err(landing_err(
            "landing_superseded",
            format!("#{n}: landing {id} is superseded (the task was rejected or cancelled): it cannot be confirmed"),
        ));
    }
    let ok = if confirm {
        state == "held"
    } else {
        matches!(state.as_str(), "held" | "confirmed")
    };
    if !ok {
        return Err(landing_err(
            "landing_final",
            format!("#{n}: landing {id} is {state}"),
        ));
    }
    let to = if confirm { "confirmed" } else { "refused" };
    sqlx::query(&db.s(
        "UPDATE @@.task_landings SET state = $2, decided_by_account = $3, decided_at = $4, updated_at = $4,
           revision = revision + 1
         WHERE id = $1",
    ))
    .bind(id)
    .bind(to)
    .bind(who.account)
    .bind(ctx.now)
    .execute(&mut *c)
    .await
    .map_err(dberr(db))?;
    let verb = if confirm { "confirm" } else { "reject" };
    let out = json!({ "action": verb, "landing": one(db, c, who, &t, id).await? });
    let audit = Audit {
        action: format!("board.task.landing.{verb}"),
        target: format!("task:{team}#{n}"),
        detail: json!({ "team": team, "task": n, "landing": id, "state": to }),
    };
    Ok((out, Some(audit)))
}

const VIEW_SQL: &str =
    "SELECT l.id, l.attempt_id, l.result_id, l.sha256, l.state, l.reason, l.marks,
   l.outside_allowed, l.verdict, l.findings, l.checks_state, l.check_id, l.branch, l.commit_sha,
   l.created_at, l.updated_at, l.landed_at, l.decided_at, l.decided_by_account,
   l.revision, l.was_held, l.superseded
 FROM @@.task_landings l";

fn ts(v: Option<DateTime<Utc>>) -> Value {
    json!(v.map(|t| clock::rfc3339_us(&t)))
}

/// Whether `who` sees the details (paths, findings, reason): the issuer's account and the
/// task's named decider, but never an account that worked on the task as another account
/// (`executor`: it held a foreign attempt on it), whatever its role, so the executor never
/// reads the issuer's reviewer's findings about its own work.
pub fn details_shown(t: &meta::Target, account: Uuid, executor: bool) -> bool {
    !executor && (t.issuer == Some(account) || t.decider_account() == Some(account))
}

/// Whether `account` held a foreign attempt on the task.
async fn is_executor(db: &Db, c: &mut PgConnection, task_uid: &str, account: Uuid) -> R<bool> {
    sqlx::query_scalar(&db.s(
        "SELECT EXISTS (SELECT 1 FROM @@.task_attempts WHERE task_uid = $1 AND account_uid = $2 AND is_foreign)",
    ))
    .bind(task_uid)
    .bind(account)
    .fetch_one(&mut *c)
    .await
    .map_err(dberr(db))
}

/// Mark every landing record of the task superseded (its attempt was rejected or the task
/// cancelled: that branch is not the accepted result). Called by `board::task_write`.
pub async fn supersede(db: &Db, c: &mut PgConnection, task_uid: &str) -> R<()> {
    sqlx::query(&db.s(
        "UPDATE @@.task_landings SET superseded = true, revision = revision + 1
         WHERE task_uid = $1 AND NOT superseded",
    ))
    .bind(task_uid)
    .execute(&mut *c)
    .await
    .map_err(dberr(db))?;
    Ok(())
}

fn view_of(r: &sqlx::postgres::PgRow, shown: bool) -> Result<Value, sqlx::Error> {
    let marks: Value = r.try_get(6)?;
    let outside: Value = r.try_get(7)?;
    let findings: Value = r.try_get(9)?;
    let kinds: Vec<Value> = marks
        .as_array()
        .map(|a| a.iter().map(|m| m["kind"].clone()).collect())
        .unwrap_or_default();
    let mut v = json!({
        "id": r.try_get::<i64, _>(0)?,
        "attempt": r.try_get::<i64, _>(1)?,
        "resultArtifact": r.try_get::<Uuid, _>(2)?.to_string(),
        "sha256": r.try_get::<String, _>(3)?,
        "state": r.try_get::<String, _>(4)?,
        "markKinds": kinds,
        "marksCount": marks.as_array().map_or(0, Vec::len),
        "outsideAllowedCount": outside.as_array().map_or(0, Vec::len),
        "verdict": r.try_get::<Option<String>, _>(8)?,
        "findingsCount": findings.as_array().map_or(0, Vec::len),
        "checks": match r.try_get::<Option<String>, _>(10)? {
            Some(s) => json!({ "state": s, "checkId": r.try_get::<Option<i64>, _>(11)? }),
            None => Value::Null,
        },
        "branch": r.try_get::<Option<String>, _>(12)?,
        "commit": r.try_get::<Option<String>, _>(13)?,
        "createdAt": ts(r.try_get(14)?),
        "updatedAt": ts(r.try_get(15)?),
        "landedAt": ts(r.try_get(16)?),
        "decidedAt": ts(r.try_get(17)?),
        "decidedBy": json!(r.try_get::<Option<Uuid>, _>(18)?.map(|u| u.to_string())),
        "revision": r.try_get::<i64, _>(19)?,
        "wasHeld": r.try_get::<bool, _>(20)?,
        "superseded": r.try_get::<bool, _>(21)?,
        "detailsShown": shown,
    });
    if shown {
        v["marks"] = marks;
        v["outsideAllowed"] = outside;
        v["findings"] = findings;
        v["reason"] = json!(r.try_get::<Option<String>, _>(5)?);
    }
    Ok(v)
}

async fn one(db: &Db, c: &mut PgConnection, who: &Who, t: &meta::Target, id: i64) -> R<Value> {
    let r = sqlx::query(&db.s(&format!("{VIEW_SQL} WHERE l.id = $1")))
        .bind(id)
        .fetch_one(&mut *c)
        .await
        .map_err(dberr(db))?;
    let executor = is_executor(db, c, &t.uid, who.account).await?;
    view_of(&r, details_shown(t, who.account, executor)).map_err(dberr(db))
}

/// `GET …/landing`: the task's landing records, newest first.
pub(crate) async fn of_task(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
) -> R<Value> {
    let missing = || not_found(format!("no task #{seq} in team {team}"));
    let uid = meta::task_uid(db, c, team, seq)
        .await?
        .ok_or_else(missing)?;
    let team_uid: String = sqlx::query_scalar(&db.s("SELECT team_uid FROM @@.tasks WHERE id = $1"))
        .bind(&uid)
        .fetch_one(&mut *c)
        .await
        .map_err(dberr(db))?;
    let t = meta::load_target(db, c, &team_uid, seq, ctx.now)
        .await?
        .ok_or_else(missing)?;
    let rows = sqlx::query(&db.s(&format!(
        "{VIEW_SQL} WHERE l.task_uid = $1 ORDER BY l.id DESC"
    )))
    .bind(&t.uid)
    .fetch_all(&mut *c)
    .await
    .map_err(dberr(db))?;
    let executor = is_executor(db, c, &t.uid, who.account).await?;
    let shown = details_shown(&t, who.account, executor);
    let list = rows
        .iter()
        .map(|r| view_of(r, shown))
        .collect::<Result<Vec<_>, _>>()
        .map_err(dberr(db))?;
    Ok(json!({ "team": team, "task": seq, "landings": list }))
}

/// The approve gate: approving another account's bundle result needs the newest result of the
/// attempt in review to have a `landed` record. A no-changes result needs none. Own work and
/// non-bundle tasks pass unchanged. Rejecting is never gated.
pub async fn approve_gate(db: &Db, c: &mut PgConnection, t: &meta::Target) -> R<()> {
    if !foreign_bundle(t) {
        return Ok(());
    }
    let Some((attempt, _, no_changes, foreign)) = review_attempt(db, c, &t.uid).await? else {
        return Ok(());
    };
    if !foreign || no_changes {
        return Ok(());
    }
    let landed: bool = sqlx::query_scalar(&db.s(
        "SELECT coalesce((SELECT l.state = 'landed' FROM @@.artifacts a
           LEFT JOIN @@.task_landings l ON l.result_id = a.id
           WHERE a.task_uid = $1 AND a.attempt_id = $2 AND a.kind = 'result' AND a.state = 'stored'
           ORDER BY a.created_at DESC LIMIT 1), false)",
    ))
    .bind(&t.uid)
    .bind(attempt)
    .fetch_one(&mut *c)
    .await
    .map_err(dberr(db))?;
    if landed {
        Ok(())
    } else {
        Err(landing_err(
            "not_landed",
            format!(
                "#{}: the result is not landed yet: the issuer's runner lands it (or a person confirms its held landing) before it can be approved",
                t.seq
            ),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn patterns_follow_the_client_rules() {
        for ok in [
            "src/**",
            "web/",
            "src/*.rs",
            "docs/a?.md",
            "**/test_*.py",
            "README.md",
            "한글/파일.txt",
        ] {
            assert!(check_pattern(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "\\x",
            "C:/x",
            "a/../b",
            "..",
            "./a",
            "a//b",
            "a/[ab]",
            "a/{x,y}",
            "!a",
            "a**",
            "**b/c",
            "a\u{0007}",
            "ｓrc／x",
            "a＊",
            "a．b",
            "a\u{200B}b",
        ] {
            assert!(check_pattern(bad).is_err(), "{bad:?}");
        }
        assert!(check_pattern(&"a".repeat(MAX_PATTERN_BYTES)).is_ok());
        assert!(check_pattern(&"a".repeat(MAX_PATTERN_BYTES + 1)).is_err());
        let many: Vec<String> = (0..=MAX_ALLOWED).map(|i| format!("p{i}")).collect();
        assert!(parse_allowed(&many).is_err());
        assert_eq!(parse_allowed(&s(&["a", "b", "a"])).unwrap(), s(&["a", "b"]));
    }

    #[test]
    fn widening_is_adding_to_or_clearing_a_list() {
        assert!(!paths_widen(&[], &s(&["a"])));
        assert!(!paths_widen(&[], &[]));
        assert!(!paths_widen(&s(&["a", "b"]), &s(&["a"])));
        assert!(!paths_widen(&s(&["a", "b"]), &s(&["b", "a"])));
        assert!(paths_widen(&s(&["a"]), &[]));
        assert!(paths_widen(&s(&["a"]), &s(&["a", "c"])));
        assert!(paths_widen(&s(&["a"]), &s(&["c"])));
    }

    fn post(state: &str) -> LandingPost {
        LandingPost {
            result_artifact: Uuid::new_v4().to_string(),
            sha256: "a".repeat(64),
            state: state.into(),
            reason: None,
            marks: vec![],
            outside_allowed: vec![],
            review: Some(Review {
                verdict: "pass".into(),
                findings: vec![],
            }),
            checks: None,
            branch: Some("agent/t-1-ab".into()),
            commit: Some("abcdef1".into()),
        }
    }

    #[test]
    fn landed_alone_needs_a_clean_record() {
        assert!(lands_alone(&post("landed")));
        let mut p = post("landed");
        p.marks.push(Mark {
            kind: "ci".into(),
            path: ".github/x.yml".into(),
        });
        assert!(!lands_alone(&p));
        let mut p = post("landed");
        p.outside_allowed.push("x".into());
        assert!(!lands_alone(&p));
        let mut p = post("landed");
        p.review = None;
        assert!(!lands_alone(&p));
        let mut p = post("landed");
        p.review.as_mut().unwrap().verdict = "doubt".into();
        assert!(!lands_alone(&p));
        let mut p = post("landed");
        p.checks = Some(ChecksRef {
            state: "failed".into(),
            check_id: None,
        });
        assert!(!lands_alone(&p));
        p.checks.as_mut().unwrap().state = "passed".into();
        assert!(lands_alone(&p));
    }

    #[test]
    fn posts_are_capped_and_pass_the_text_rules() {
        assert!(check_post(&post("held")).is_ok());
        assert!(check_post(&post("confirmed")).is_err());
        let mut p = post("held");
        p.sha256 = "A".repeat(64);
        assert!(check_post(&p).is_err());
        let mut p = post("held");
        p.marks = (0..=MAX_MARKS)
            .map(|i| Mark {
                kind: "ci".into(),
                path: format!("p{i}"),
            })
            .collect();
        assert!(check_post(&p).is_err());
        let mut p = post("held");
        p.marks = vec![Mark {
            kind: "ci".into(),
            path: "a\u{202E}b".into(),
        }];
        assert!(check_post(&p).is_err());
        let mut p = post("held");
        p.review.as_mut().unwrap().findings = vec!["x\u{1B}[31m".into()];
        assert!(check_post(&p).is_err());
        let mut p = post("held");
        p.review.as_mut().unwrap().findings = vec!["x".repeat(MAX_FINDING_CHARS + 1)];
        assert!(check_post(&p).is_err());
        let mut p = post("held");
        p.marks = vec![Mark {
            kind: "Bad Kind".into(),
            path: "x".into(),
        }];
        assert!(check_post(&p).is_err());
        let mut p = post("held");
        p.commit = Some("not-hex".into());
        assert!(check_post(&p).is_err());
    }
}
