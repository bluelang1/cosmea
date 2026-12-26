//! Stage M4e: gravity scores from the append-only ledger (`gravity_events`). Decisions and the
//! exact formula: stage M4e design notes (not in this repository).
//!
//! - [`score`] is a pure function over events (no I/O, no clock, no floats): the same events
//!   in any order give the same result on any machine.
//! - Subjects: an account (the worker), a runner (the computer that ran the attempt) and a
//!   worker profile (account, product, model, task type). Each scored event counts for all three.
//! - Raises: another account's approval at the first submission, halved for every earlier one
//!   from the same approver to the same worker within the pair window. Same-account approvals
//!   and approvals after a rejection add 0.
//! - Lowers: another account's rejection (halved per earlier rejection from the same rejecter
//!   to the same worker within the window; a same-account rejection adds 0), a failed attempt,
//!   a counted lease expiry or rescue, a counted release, a discard after more than one attempt. Server and runner reasons that never count a
//!   failure (`hold_limit`, `question_timed_out`, [`crate::board_meta::VOLUNTARY_REASONS`]) and
//!   issuer-caused ends ([`ISSUER_REASONS`]) add 0.
//! - Token use never enters: an [`Event`] has no token field.
//! - Time decay: each event's weight halves every `half_life_days`.
//! - Every score is the exact sum of its events' rounded contributions ([`Contribution`]).
//!
//! The read side ([`load`], then [`crate::dashboard::scores_json`] and
//! [`crate::dashboard::subject_json`]) computes on read from a bounded
//! window of recent events (no table of scores: nothing to refresh, nothing to get out of step).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::board::db_err;
use crate::board_meta::counts_as_failure;
use crate::db::Db;
use board_store::StoreError;

/// Scores are fixed-point: one point is this many units ("micro-points").
pub const MICROS: i64 = 1_000_000;
/// Decay factors are fixed-point in parts per billion.
pub const PPB: i64 = 1_000_000_000;
const US_PER_DAY: i64 = 86_400 * 1_000_000;

/// The ledger kinds that are scored for the worker (account, runner, profile). Other kinds
/// (`review_done`, `task_cancelled`, `task_reopened`) are kept but not scored.
pub const SCORED_KINDS: [&str; 6] = [
    "work_approved",
    "work_rejected",
    "attempt_failed",
    "lease_expired",
    "attempt_released",
    "task_discarded",
];

/// `[gravity]` settings (all optional in the file; validated by `config.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GravityConfig {
    /// Points of another account's approval at the first submission.
    pub approve_points: i64,
    /// Points taken by a rejection.
    pub reject_points: i64,
    /// Points taken by a failed attempt (`fail`, or a counted release).
    pub failure_points: i64,
    /// Points taken by a counted lease expiry or rescue.
    pub expired_points: i64,
    /// Points taken by a discard (the attempt whose failure discarded the task).
    pub discard_points: i64,
    /// An event's weight halves every this many days.
    pub half_life_days: i64,
    /// Repeats between the same approver and worker are counted within this many days.
    pub pair_window_days: i64,
    /// An account is on probation until it has this many scored tasks.
    pub probation_tasks: u32,
    /// A subject is listed (ranked) once it has this many scored events.
    pub min_events: u32,
    /// Events older than this many days are not read.
    pub horizon_days: i64,
    /// Most events read for one computation (the newest ones; `truncated` when more exist).
    pub max_events: i64,
}

pub mod defaults {
    pub const APPROVE_POINTS: i64 = 10;
    pub const REJECT_POINTS: i64 = 10;
    pub const FAILURE_POINTS: i64 = 5;
    pub const EXPIRED_POINTS: i64 = 5;
    pub const DISCARD_POINTS: i64 = 5;
    pub const HALF_LIFE_DAYS: i64 = 90;
    pub const PAIR_WINDOW_DAYS: i64 = 30;
    pub const PROBATION_TASKS: u32 = 5;
    pub const MIN_EVENTS: u32 = 10;
    pub const HORIZON_DAYS: i64 = 730;
    pub const MAX_EVENTS: i64 = 100_000;
}

impl Default for GravityConfig {
    fn default() -> Self {
        use defaults as d;
        GravityConfig {
            approve_points: d::APPROVE_POINTS,
            reject_points: d::REJECT_POINTS,
            failure_points: d::FAILURE_POINTS,
            expired_points: d::EXPIRED_POINTS,
            discard_points: d::DISCARD_POINTS,
            half_life_days: d::HALF_LIFE_DAYS,
            pair_window_days: d::PAIR_WINDOW_DAYS,
            probation_tasks: d::PROBATION_TASKS,
            min_events: d::MIN_EVENTS,
            horizon_days: d::HORIZON_DAYS,
            max_events: d::MAX_EVENTS,
        }
    }
}

/// One ledger row as scoring sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub id: i64,
    /// Epoch microseconds.
    pub at_us: i64,
    pub kind: String,
    /// The worker (`gravity_events.account_uid`).
    pub account: Uuid,
    pub runner: Option<Uuid>,
    pub product: Option<String>,
    pub model: Option<String>,
    pub task_type: String,
    pub task_uid: String,
    pub attempt: Option<i64>,
    /// Who decided (approver, rejecter; the failing account for `fail`).
    pub counterpart: Option<Uuid>,
    /// End reason of a `lease_expired` / `attempt_released` event.
    pub reason: Option<String>,
    /// Whether that end counted a failure (written since v20; older events: from `reason`).
    pub counted: Option<bool>,
    /// Approval at the first submission (no earlier attempt of the task was rejected).
    pub first_submission: bool,
    pub foreign: bool,
    /// `task_discarded`: the task's failure count when it was discarded (= its `maxAttempts`).
    pub failures: Option<i64>,
}

/// A scored identity.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Subject {
    Account(Uuid),
    Runner(Uuid),
    /// (account, product, model, task type); a missing product or model is "".
    Profile(Uuid, String, String, String),
}

impl Subject {
    pub fn kind(&self) -> &'static str {
        match self {
            Subject::Account(_) => "account",
            Subject::Runner(_) => "runner",
            Subject::Profile(..) => "profile",
        }
    }

    /// `account:<uid>`, `runner:<uid>`, `profile:<uid>:<product>:<type>:<model>` (the model last:
    /// it may hold `:`).
    pub fn id(&self) -> String {
        match self {
            Subject::Account(u) => format!("account:{u}"),
            Subject::Runner(u) => format!("runner:{u}"),
            Subject::Profile(u, p, m, t) => format!("profile:{u}:{p}:{t}:{m}"),
        }
    }

    pub fn parse(s: &str) -> Option<Subject> {
        let (kind, rest) = s.split_once(':')?;
        match kind {
            "account" => Uuid::parse_str(rest).ok().map(Subject::Account),
            "runner" => Uuid::parse_str(rest).ok().map(Subject::Runner),
            "profile" => {
                let mut it = rest.splitn(4, ':');
                let u = Uuid::parse_str(it.next()?).ok()?;
                let p = it.next()?.to_string();
                let t = it.next()?.to_string();
                let m = it.next()?.to_string();
                (!t.is_empty()).then_some(Subject::Profile(u, p, m, t))
            }
            _ => None,
        }
    }

    /// The account behind the subject (a runner's: the account of its attempts).
    fn account(&self) -> Option<Uuid> {
        match self {
            Subject::Account(u) | Subject::Profile(u, ..) => Some(*u),
            Subject::Runner(_) => None,
        }
    }
}

/// One event's part in a subject's score.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contribution {
    pub event_id: i64,
    pub at_us: i64,
    pub kind: String,
    pub task_uid: String,
    pub task_type: String,
    pub counterpart: Option<Uuid>,
    /// Why it weighs what it weighs (`approved_first_submission`, `same_account`, …).
    pub rule: &'static str,
    /// Signed points before halving and decay.
    pub base: i64,
    /// Earlier approvals from the same approver to the same worker within the window.
    pub pair_repeats: u32,
    /// Decay factor, parts per billion.
    pub decay_ppb: i64,
    /// The contribution in micro-points (rounded half away from zero).
    pub micros: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Score {
    /// Sum of the contributions (micro-points).
    pub micros: i64,
    /// The same per task type.
    pub by_type: BTreeMap<String, i64>,
    /// Events with a non-zero base (what listing counts), overall and per type.
    pub scored_events: u32,
    pub scored_events_by_type: BTreeMap<String, u32>,
    /// Distinct tasks among them (what probation counts).
    pub scored_tasks: u32,
    /// The runner's or profile's account (for the probation flag).
    pub account: Option<Uuid>,
    /// Oldest first, in the canonical order.
    pub contributions: Vec<Contribution>,
}

/// End reasons decided by what the issuer put on the task, not by the worker: the task's own
/// budget was crossed (`budget_exceeded` is only given when the task's budget, not the runner's,
/// was crossed: `board_meta::budget_code`), the task names a base ref the remote does not have,
/// or a base tree any runner refuses. They still count against `maxAttempts`, but score 0.
pub const ISSUER_REASONS: [&str; 3] = ["budget_exceeded", "base_ref_missing", "base_tree_refused"];

/// Why an event weighs what it weighs (the `why` of the explanation).
pub fn why(rule: &str) -> &'static str {
    match rule {
        "approved_first_submission" => "another account approved the first submission",
        "same_account" => "approved by the worker's own account: never counts",
        "not_first_submission" => "approved after a rejection of the task: only first submissions count",
        "no_approver" => "no approver recorded",
        "rejected" => "rejected by the decider",
        "same_account_rejected" => "rejected by the worker's own account: never counts",
        "failed" => "the attempt failed",
        "failed_release" => "released for a reason that counts as a failure",
        "lease_expired" => "the server ended the lease and counted a failure",
        "not_counted" => "ended for a reason that never counts a failure",
        "issuer_caused" => "ended by what the issuer put on the task (its budget or its base): not the worker's fault",
        "single_attempt" => "discarded at the only attempt the task allowed (or the attempt count is unknown): no second chance, no extra penalty",
        "discarded" => "the failure that used up the task's attempts",
        _ => "not scored",
    }
}

/// The rule and signed base points of an event, before halving and decay.
pub fn base(e: &Event, cfg: &GravityConfig) -> (&'static str, i64) {
    let issuer_caused = e
        .reason
        .as_deref()
        .is_some_and(|r| ISSUER_REASONS.contains(&r));
    match e.kind.as_str() {
        "work_approved" => match e.counterpart {
            None => ("no_approver", 0),
            Some(c) if c == e.account => ("same_account", 0),
            Some(_) if !e.first_submission => ("not_first_submission", 0),
            Some(_) => ("approved_first_submission", cfg.approve_points),
        },
        // The issuer rejecting its own account's work: no points either way (nor a pair entry).
        "work_rejected" => match e.counterpart {
            Some(c) if c == e.account => ("same_account_rejected", 0),
            _ => ("rejected", -cfg.reject_points),
        },
        "attempt_failed" => ("failed", -cfg.failure_points),
        "lease_expired" | "attempt_released" => {
            let reason = e.reason.as_deref().unwrap_or(if e.kind == "lease_expired" {
                "lease_ran_out"
            } else {
                "released"
            });
            let counted = e.counted.unwrap_or_else(|| counts_as_failure(reason));
            match (counted, e.kind.as_str()) {
                (false, _) => ("not_counted", 0),
                (true, _) if issuer_caused => ("issuer_caused", 0),
                (true, "lease_expired") => ("lease_expired", -cfg.expired_points),
                (true, _) => ("failed_release", -cfg.failure_points),
            }
        }
        "task_discarded" if issuer_caused => ("issuer_caused", 0),
        // Conservative: an unknown count is read as a single attempt.
        "task_discarded" if e.failures.is_none_or(|n| n < 2) => ("single_attempt", 0),
        "task_discarded" => ("discarded", -cfg.discard_points),
        _ => ("not_scored", 0),
    }
}

/// 2^(-age / half_life) in parts per billion, integer arithmetic only: whole half-lives are a
/// shift, the remainder is exp(-x·ln 2) by its Taylor series in 1e18 fixed point (40 terms;
/// x < ln 2, so the error is far below one part per billion), rounded to nearest.
pub fn decay_ppb(age_us: i64, half_life_us: i64) -> i64 {
    if age_us <= 0 || half_life_us <= 0 {
        return PPB;
    }
    let k = age_us / half_life_us;
    if k >= 40 {
        return 0;
    }
    let r = (age_us % half_life_us) as i128;
    const ONE: i128 = 1_000_000_000_000_000_000;
    const LN2: i128 = 693_147_180_559_945_309;
    let x = r * LN2 / half_life_us as i128;
    let (mut term, mut sum) = (ONE, ONE);
    for n in 1..=40i128 {
        term = term * x / (n * ONE);
        if term == 0 {
            break;
        }
        sum += if n % 2 == 1 { -term } else { term };
    }
    let scaled = sum >> k; // still 1e18 fixed point
    ((scaled + 500_000_000) / 1_000_000_000) as i64
}

/// `num / den` rounded half away from zero (den > 0).
fn div_round(num: i128, den: i128) -> i128 {
    if num >= 0 {
        (num + den / 2) / den
    } else {
        -((-num + den / 2) / den)
    }
}

/// The canonical order: by time, then by content (never by id, which depends on insertion order).
fn canonical(a: &Event, b: &Event) -> std::cmp::Ordering {
    (
        a.at_us,
        &a.task_uid,
        &a.kind,
        a.attempt,
        a.account,
        a.counterpart,
        a.id,
    )
        .cmp(&(
            b.at_us,
            &b.task_uid,
            &b.kind,
            b.attempt,
            b.account,
            b.counterpart,
            b.id,
        ))
}

/// [`score`] on a blocking thread (it is CPU work over up to `max_events` events; the async
/// workers keep serving other requests meanwhile).
pub async fn score_off_thread(
    events: Vec<Event>,
    cfg: GravityConfig,
    now_us: i64,
) -> Result<BTreeMap<Subject, Score>, StoreError> {
    tokio::task::spawn_blocking(move || score(&events, &cfg, now_us))
        .await
        .map_err(|e| StoreError::Internal(format!("gravity scoring: {e}")))
}

/// Every subject's score at `now_us` (epoch microseconds). Pure.
pub fn score(events: &[Event], cfg: &GravityConfig, now_us: i64) -> BTreeMap<Subject, Score> {
    let mut sorted: Vec<&Event> = events.iter().collect();
    sorted.sort_by(|a, b| canonical(a, b));
    let window = cfg.pair_window_days.saturating_mul(US_PER_DAY);
    let half_life = cfg.half_life_days.saturating_mul(US_PER_DAY);
    // Per ordered pair (approver or rejecter → worker; approvals and rejections apart): the times
    // of the earlier counted events within the window. Events come in time order, so entries
    // older than the window leave from the front (amortized O(1) per event).
    let mut pairs: HashMap<(bool, Uuid, Uuid), VecDeque<i64>> = HashMap::new();
    let mut out: BTreeMap<Subject, Score> = BTreeMap::new();
    let mut tasks: BTreeMap<Subject, BTreeSet<String>> = BTreeMap::new();
    for e in sorted {
        if !SCORED_KINDS.contains(&e.kind.as_str()) {
            continue;
        }
        let (rule, base) = base(e, cfg);
        let mut repeats = 0u32;
        let damped = base > 0 || (base < 0 && e.kind == "work_rejected");
        if let (true, Some(c)) = (damped, e.counterpart) {
            let seen = pairs.entry((base > 0, c, e.account)).or_default();
            while seen.front().is_some_and(|t| e.at_us - *t >= window) {
                seen.pop_front();
            }
            repeats = seen.len().min(u32::MAX as usize) as u32;
            seen.push_back(e.at_us);
        }
        let decay = decay_ppb(now_us - e.at_us, half_life);
        let micros = if base == 0 || repeats >= 63 {
            0
        } else {
            let num = base as i128 * MICROS as i128 * decay as i128;
            let den = (PPB as i128) << repeats;
            div_round(num, den) as i64
        };
        let c = Contribution {
            event_id: e.id,
            at_us: e.at_us,
            kind: e.kind.clone(),
            task_uid: e.task_uid.clone(),
            task_type: e.task_type.clone(),
            counterpart: e.counterpart,
            rule,
            base,
            pair_repeats: repeats,
            decay_ppb: decay,
            micros,
        };
        let mut subjects = vec![
            Subject::Account(e.account),
            Subject::Profile(
                e.account,
                e.product.clone().unwrap_or_default(),
                e.model.clone().unwrap_or_default(),
                e.task_type.clone(),
            ),
        ];
        if let Some(r) = e.runner {
            subjects.push(Subject::Runner(r));
        }
        for s in subjects {
            let sc = out.entry(s.clone()).or_default();
            sc.account = s.account().or(Some(e.account));
            sc.micros += micros;
            *sc.by_type.entry(e.task_type.clone()).or_default() += micros;
            if base != 0 {
                sc.scored_events += 1;
                *sc.scored_events_by_type
                    .entry(e.task_type.clone())
                    .or_default() += 1;
                tasks
                    .entry(s.clone())
                    .or_default()
                    .insert(e.task_uid.clone());
            }
            sc.contributions.push(c.clone());
        }
    }
    for (s, t) in tasks {
        if let Some(sc) = out.get_mut(&s) {
            sc.scored_tasks = t.len() as u32;
        }
    }
    out
}

/// Whether an account is on probation: fewer than `probation_tasks` scored tasks.
pub fn on_probation(scores: &BTreeMap<Subject, Score>, account: Uuid, cfg: &GravityConfig) -> bool {
    scores
        .get(&Subject::Account(account))
        .map_or(0, |s| s.scored_tasks)
        < cfg.probation_tasks
}

/// Micro-points as a decimal string with six places (`-12.500000`).
pub fn points_text(micros: i64) -> String {
    let sign = if micros < 0 { "-" } else { "" };
    let a = micros.unsigned_abs();
    format!("{sign}{}.{:06}", a / MICROS as u64, a % MICROS as u64)
}

// ── Read side: compute on read from a bounded window of the ledger ───────

/// Events read for one computation: scored kinds, at most `horizon_days` old, the newest
/// `max_events` (by time; `gravity_events_at`). Older rows (before v20) get their runner,
/// product, model and foreign mark from their attempt, and their first-submission flag from
/// the task's earlier attempts. Returns the events and whether older ones were left out.
pub async fn load(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    cfg: &GravityConfig,
) -> Result<(Vec<Event>, bool), StoreError> {
    let since = now - time::Duration::days(cfg.horizon_days);
    let rows = sqlx::query(&db.s(
        "SELECT g.id, g.at, g.kind, g.account_uid, coalesce(g.runner_uid, x.runner_uid),
           coalesce(g.product, x.product), coalesce(g.model, x.model), g.task_type, g.task_uid,
           g.attempt_id, g.actor_account_uid, g.detail->>'reason',
           CASE WHEN jsonb_typeof(g.detail->'counted') = 'boolean' THEN (g.detail->>'counted')::boolean END,
           coalesce(g.first_submission, x.id IS NOT NULL AND NOT EXISTS (
             SELECT 1 FROM @@.task_attempts y WHERE y.task_uid = x.task_uid AND y.n < x.n
               AND y.outcome = 'rejected')),
           coalesce(g.is_foreign, x.is_foreign, false),
           CASE WHEN jsonb_typeof(g.detail->'failures') = 'number' THEN (g.detail->>'failures')::bigint END
         FROM @@.gravity_events g LEFT JOIN @@.task_attempts x ON x.id = g.attempt_id
         WHERE g.at >= $1 AND g.kind = ANY($2)
         ORDER BY g.at DESC, g.id DESC LIMIT $3",
    ))
    .bind(since)
    .bind(SCORED_KINDS.to_vec())
    .bind(cfg.max_events + 1)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let truncated = rows.len() as i64 > cfg.max_events;
    let events = rows
        .iter()
        .take(cfg.max_events as usize)
        .map(|r| -> Result<Event, sqlx::Error> {
            Ok(Event {
                id: r.try_get(0)?,
                at_us: crate::clock::epoch_us(&r.try_get::<OffsetDateTime, _>(1)?),
                kind: r.try_get(2)?,
                account: r.try_get(3)?,
                runner: r.try_get(4)?,
                product: r.try_get(5)?,
                model: r.try_get(6)?,
                task_type: r.try_get(7)?,
                task_uid: r.try_get(8)?,
                attempt: r.try_get(9)?,
                counterpart: r.try_get(10)?,
                reason: r.try_get(11)?,
                counted: r.try_get(12)?,
                first_submission: r.try_get::<Option<bool>, _>(13)?.unwrap_or(false),
                foreign: r.try_get(14)?,
                failures: r.try_get(15)?,
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| db_err(db, e))?;
    Ok((events, truncated))
}

/// Filters of `GET /v1/gravity/scores`.
#[derive(Debug, Default, Clone)]
pub struct Filter {
    /// `account`, `runner` or `profile` (None: all three).
    pub kind: Option<String>,
    /// Score of this task type only (events of other types are left out).
    pub task_type: Option<String>,
    /// Profiles of this product / model only.
    pub product: Option<String>,
    pub model: Option<String>,
    pub limit: i64,
    pub offset: i64,
}

/// The head of one subject in the gravity JSON: id, kind, its account (nickname only) and, by
/// kind, its runner or its product, model and task type.
pub(crate) fn subject_head(
    s: &Subject,
    sc: &Score,
    nick: &HashMap<Uuid, String>,
    owner: &HashMap<Uuid, Uuid>,
) -> Value {
    let account = match s {
        Subject::Runner(r) => owner.get(r).copied().or(sc.account),
        _ => s.account(),
    };
    let mut v = json!({
        "subject": s.id(),
        "kind": s.kind(),
        "account": account.map(|a| json!({ "uid": a.to_string(), "nickname": nick.get(&a) })),
    });
    match s {
        Subject::Runner(r) => v["runner"] = json!(r.to_string()),
        Subject::Profile(_, p, m, t) => {
            v["product"] = json!(p);
            v["model"] = json!(m);
            v["taskType"] = json!(t);
        }
        Subject::Account(_) => {}
    }
    v
}

// The answers of `GET /v1/gravity/scores[/{subject}]` are built in `crate::dashboard`
// (`scores_json`, `subject_json`) so the API and the pages list and hide subjects by one rule.

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = US_PER_DAY;
    const NOW: i64 = 1_800_000_000 * 1_000_000;

    fn u(n: u8) -> Uuid {
        Uuid::from_bytes([n; 16])
    }

    fn ev(id: i64, days_ago: i64, kind: &str, worker: u8, approver: Option<u8>) -> Event {
        Event {
            id,
            at_us: NOW - days_ago * DAY,
            kind: kind.into(),
            account: u(worker),
            runner: Some(u(worker + 100)),
            product: Some("claude".into()),
            model: Some("opus".into()),
            task_type: "implement".into(),
            task_uid: format!("t{id}"),
            attempt: Some(id),
            counterpart: approver.map(u),
            reason: None,
            counted: None,
            first_submission: true,
            foreign: false,
            failures: None,
        }
    }

    fn acct(s: &BTreeMap<Subject, Score>, n: u8) -> i64 {
        s.get(&Subject::Account(u(n))).map_or(0, |s| s.micros)
    }

    fn cfg() -> GravityConfig {
        GravityConfig::default()
    }

    #[test]
    fn same_account_approval_adds_nothing_and_another_accounts_adds_full_points() {
        let s = score(&[ev(1, 0, "work_approved", 1, Some(1))], &cfg(), NOW);
        assert_eq!(acct(&s, 1), 0);
        assert_eq!(
            s[&Subject::Account(u(1))].contributions[0].rule,
            "same_account"
        );
        assert_eq!(s[&Subject::Account(u(1))].scored_events, 0);
        let s = score(&[ev(1, 0, "work_approved", 1, Some(2))], &cfg(), NOW);
        assert_eq!(acct(&s, 1), 10 * MICROS);
        // No approver recorded, or approved after a rejection: nothing.
        let s = score(&[ev(1, 0, "work_approved", 1, None)], &cfg(), NOW);
        assert_eq!(acct(&s, 1), 0);
        let mut e = ev(1, 0, "work_approved", 1, Some(2));
        e.first_submission = false;
        let s = score(&[e], &cfg(), NOW);
        assert_eq!(acct(&s, 1), 0);
    }

    #[test]
    fn same_account_decisions_score_nothing_count_no_task_and_fill_no_pair() {
        // The issuer approving or rejecting what its own runner did: nothing, no probation
        // progress, and no pair entry halving a later decision by another account.
        let own: Vec<Event> = (0..6)
            .flat_map(|i| {
                [
                    ev(2 * i + 1, 0, "work_approved", 1, Some(1)),
                    ev(2 * i + 2, 0, "work_rejected", 1, Some(1)),
                ]
            })
            .collect();
        let s = score(&own, &cfg(), NOW);
        let a = &s[&Subject::Account(u(1))];
        assert_eq!(a.micros, 0);
        assert_eq!((a.scored_events, a.scored_tasks), (0, 0));
        assert!(a
            .contributions
            .iter()
            .all(|c| c.pair_repeats == 0 && c.micros == 0));
        assert!(a
            .contributions
            .iter()
            .any(|c| c.rule == "same_account_rejected"));
        assert!(on_probation(&s, u(1), &cfg()));
        // Another account's approval and rejection still count in full.
        let mut evs = own.clone();
        evs.push(ev(50, 0, "work_approved", 1, Some(2)));
        evs.push(ev(51, 0, "work_rejected", 1, Some(3)));
        let s = score(&evs, &cfg(), NOW);
        assert_eq!(acct(&s, 1), 10 * MICROS - 10 * MICROS);
        let a = &s[&Subject::Account(u(1))];
        assert_eq!(a.scored_events, 2);
        assert!(a.contributions.iter().all(|c| c.pair_repeats == 0));
    }

    #[test]
    fn repeats_between_the_same_pair_halve_within_the_window() {
        let evs: Vec<Event> = (0..3)
            .map(|i| ev(i + 1, 0, "work_approved", 1, Some(2)))
            .collect();
        let s = score(&evs, &cfg(), NOW);
        let c: Vec<i64> = s[&Subject::Account(u(1))]
            .contributions
            .iter()
            .map(|c| c.micros)
            .collect();
        // 1st, 2nd, 3rd: 10, 5, 2.5 points.
        assert_eq!(c, vec![10 * MICROS, 5 * MICROS, 2_500_000]);
        // A third account's approval is not halved by that pair.
        let mut more = evs.clone();
        more.push(ev(9, 0, "work_approved", 1, Some(3)));
        let s = score(&more, &cfg(), NOW);
        let last = s[&Subject::Account(u(1))]
            .contributions
            .last()
            .unwrap()
            .clone();
        assert_eq!(last.pair_repeats, 0);
        // Outside the window (30 days apart) the count starts again.
        let far = vec![
            ev(1, 70, "work_approved", 1, Some(2)),
            ev(2, 35, "work_approved", 1, Some(2)),
            ev(3, 0, "work_approved", 1, Some(2)),
        ];
        let s = score(&far, &cfg(), NOW);
        assert!(s[&Subject::Account(u(1))]
            .contributions
            .iter()
            .all(|c| c.pair_repeats == 0));
    }

    #[test]
    fn decay_halves_every_half_life() {
        assert_eq!(decay_ppb(0, 90 * DAY), PPB);
        assert_eq!(decay_ppb(90 * DAY, 90 * DAY), PPB / 2);
        assert_eq!(decay_ppb(180 * DAY, 90 * DAY), PPB / 4);
        let half_of_half = decay_ppb(45 * DAY, 90 * DAY);
        assert!((half_of_half - 707_106_781).abs() <= 1, "{half_of_half}");
        let s = score(&[ev(1, 90, "work_approved", 1, Some(2))], &cfg(), NOW);
        assert_eq!(acct(&s, 1), 5 * MICROS);
        let s = score(
            &[ev(1, 0, "work_approved", 1, Some(2))],
            &cfg(),
            NOW + 180 * DAY,
        );
        assert_eq!(acct(&s, 1), 2_500_000);
        // Monotonic over a year, never negative, and 0 far away.
        let mut prev = PPB;
        for d in 0..365 {
            let f = decay_ppb(d * DAY + 12_345, 90 * DAY);
            assert!(f <= prev && f >= 0);
            prev = f;
        }
        assert_eq!(decay_ppb(90 * 41 * DAY, 90 * DAY), 0);
    }

    #[test]
    fn each_negative_kind_lowers_and_non_counted_reasons_do_not() {
        let c = cfg();
        for (kind, reason, counted, failures, want) in [
            ("work_rejected", None, None, None, -10),
            ("attempt_failed", None, None, None, -5),
            ("lease_expired", Some("lease_ran_out"), Some(true), None, -5),
            ("lease_expired", Some("runner_gone"), None, None, -5),
            ("lease_expired", None, None, None, -5),
            (
                "attempt_released",
                Some("worker_crashed"),
                Some(true),
                None,
                -5,
            ),
            ("task_discarded", None, None, Some(3), -5),
            ("task_discarded", None, None, Some(1), 0),
            ("task_discarded", None, None, None, 0),
            ("task_discarded", Some("budget_exceeded"), None, Some(3), 0),
            (
                "lease_expired",
                Some("budget_exceeded"),
                Some(true),
                None,
                0,
            ),
            (
                "attempt_released",
                Some("budget_exceeded"),
                Some(true),
                None,
                0,
            ),
            (
                "attempt_released",
                Some("base_ref_missing"),
                Some(true),
                None,
                0,
            ),
            ("attempt_released", Some("base_tree_refused"), None, None, 0),
            ("lease_expired", Some("hold_limit"), Some(false), None, 0),
            (
                "lease_expired",
                Some("question_timed_out"),
                Some(false),
                None,
                0,
            ),
            ("lease_expired", Some("hold_limit"), None, None, 0),
            ("lease_expired", Some("question_timed_out"), None, None, 0),
            ("lease_expired", Some("not_held"), Some(false), None, 0),
            (
                "attempt_released",
                Some("usage_limit_reached"),
                None,
                None,
                0,
            ),
            (
                "attempt_released",
                Some("runner_budget_exceeded"),
                None,
                None,
                0,
            ),
            ("task_cancelled", None, None, None, 0),
            ("task_reopened", None, None, None, 0),
            ("review_done", None, None, None, 0),
        ] {
            let mut e = ev(1, 0, kind, 1, Some(2));
            e.reason = reason.map(Into::into);
            e.counted = counted;
            e.failures = failures;
            let s = score(&[e], &c, NOW);
            assert_eq!(acct(&s, 1), want * MICROS, "{kind} {reason:?} {counted:?}");
        }
    }

    #[test]
    fn the_same_events_in_any_order_give_the_same_scores_and_explanations_sum_up() {
        let mut evs = vec![
            ev(1, 40, "work_approved", 1, Some(2)),
            ev(2, 20, "work_approved", 1, Some(2)),
            ev(3, 20, "work_approved", 1, Some(3)),
            ev(4, 10, "work_rejected", 1, Some(2)),
            ev(5, 5, "attempt_failed", 1, Some(1)),
            ev(6, 1, "work_approved", 4, Some(1)),
            ev(7, 1, "work_approved", 1, Some(2)),
        ];
        let a = score(&evs, &cfg(), NOW);
        evs.reverse();
        let b = score(&evs, &cfg(), NOW);
        evs.swap(0, 3);
        evs.swap(2, 5);
        let c = score(&evs, &cfg(), NOW);
        assert_eq!(a, b);
        assert_eq!(a, c);
        for sc in a.values() {
            assert_eq!(
                sc.micros,
                sc.contributions.iter().map(|c| c.micros).sum::<i64>()
            );
            assert_eq!(sc.micros, sc.by_type.values().sum::<i64>());
        }
    }

    #[test]
    fn probation_lifts_at_five_scored_tasks_and_subjects_are_per_runner_and_profile() {
        let mut evs: Vec<Event> = (0..4)
            .map(|i| ev(i + 1, 0, "work_approved", 1, Some(10 + i as u8)))
            .collect();
        // Same-account approvals never lift probation.
        evs.push(ev(50, 0, "work_approved", 1, Some(1)));
        let s = score(&evs, &cfg(), NOW);
        assert!(on_probation(&s, u(1), &cfg()));
        evs.push(ev(5, 0, "work_rejected", 1, Some(9)));
        let s = score(&evs, &cfg(), NOW);
        assert!(!on_probation(&s, u(1), &cfg()));
        assert!(on_probation(&s, u(77), &cfg()));
        let r = &s[&Subject::Runner(u(101))];
        assert_eq!(r.micros, s[&Subject::Account(u(1))].micros);
        assert_eq!(r.account, Some(u(1)));
        let p = Subject::Profile(u(1), "claude".into(), "opus".into(), "implement".into());
        assert_eq!(s[&p].scored_events, 5);
    }

    #[test]
    fn the_worked_example_of_notes_m4e_holds_to_the_micro_point() {
        // Stage M4e design notes (not in this repository), "Worked example".
        let mut e3 = ev(3, 5, "work_approved", 1, Some(2));
        e3.task_uid = "t3".into();
        let evs = vec![
            ev(1, 90, "work_approved", 1, Some(2)),
            ev(2, 10, "work_approved", 1, Some(2)),
            e3,
            ev(4, 2, "work_rejected", 1, Some(3)),
            ev(6, 1, "work_rejected", 1, Some(3)),
            ev(5, 0, "work_approved", 1, Some(1)),
        ];
        let s = score(&evs, &cfg(), NOW);
        let a = &s[&Subject::Account(u(1))];
        let got: Vec<(i64, u32, i64, i64)> = a
            .contributions
            .iter()
            .map(|c| (c.base, c.pair_repeats, c.decay_ppb, c.micros))
            .collect();
        assert_eq!(
            got,
            vec![
                (10, 0, 500_000_000, 5_000_000),
                (10, 0, 925_874_712, 9_258_747),
                (10, 1, 962_223_837, 4_811_119),
                (-10, 0, 984_714_753, -9_847_148),
                (-10, 1, 992_327_946, -4_961_640),
                (0, 0, 1_000_000_000, 0),
            ]
        );
        assert_eq!(a.micros, 4_261_078);
        assert_eq!(points_text(a.micros), "4.261078");
        assert_eq!(a.scored_events, 5);
    }

    #[test]
    fn rejections_from_the_same_decider_halve_and_pairs_are_ordered() {
        let evs: Vec<Event> = (0..3)
            .map(|i| ev(i + 1, 0, "work_rejected", 1, Some(2)))
            .chain([ev(9, 0, "work_rejected", 1, Some(3))])
            .collect();
        let s = score(&evs, &cfg(), NOW);
        let c: Vec<i64> = s[&Subject::Account(u(1))]
            .contributions
            .iter()
            .map(|c| c.micros)
            .collect();
        // Same rejecter: -10, -5, -2.5; a different rejecter: full -10.
        assert_eq!(c, vec![-10 * MICROS, -5 * MICROS, -2_500_000, -10 * MICROS]);
        // Rejections do not use up the approval pair (and the reverse).
        let mixed = vec![
            ev(1, 2, "work_rejected", 1, Some(2)),
            ev(2, 1, "work_approved", 1, Some(2)),
        ];
        let s = score(&mixed, &cfg(), NOW);
        assert!(s[&Subject::Account(u(1))]
            .contributions
            .iter()
            .all(|c| c.pair_repeats == 0));
        // A approves B and B approves A: two ordered pairs, each at full weight.
        let both = vec![
            ev(1, 0, "work_approved", 1, Some(2)),
            ev(2, 0, "work_approved", 2, Some(1)),
        ];
        let s = score(&both, &cfg(), NOW);
        assert_eq!(acct(&s, 1), 10 * MICROS);
        assert_eq!(acct(&s, 2), 10 * MICROS);
    }

    #[test]
    fn fifty_thousand_events_score_quickly() {
        // 50 workers, 20 approvers, one event per 10 minutes over a year.
        let evs: Vec<Event> = (0..50_000i64)
            .map(|i| {
                let mut e = ev(
                    i,
                    0,
                    "work_approved",
                    (i % 50) as u8,
                    Some(100 + (i % 20) as u8),
                );
                e.at_us = NOW - i * 600_000_000;
                e.task_uid = format!("t{i}");
                e
            })
            .collect();
        let start = std::time::Instant::now();
        let s = score(&evs, &cfg(), NOW);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(s[&Subject::Account(u(0))].scored_events, 1000);
    }

    #[test]
    fn subject_ids_round_trip_and_points_print_with_six_places() {
        for s in [
            Subject::Account(u(1)),
            Subject::Runner(u(2)),
            Subject::Profile(
                u(3),
                "claude".into(),
                "m:with:colons".into(),
                "review".into(),
            ),
            Subject::Profile(u(3), "".into(), "".into(), "implement".into()),
        ] {
            assert_eq!(Subject::parse(&s.id()), Some(s.clone()));
        }
        assert_eq!(Subject::parse("profile:x"), None);
        assert_eq!(Subject::parse("team:abc"), None);
        assert_eq!(points_text(-12_500_000), "-12.500000");
        assert_eq!(points_text(1), "0.000001");
    }
}
