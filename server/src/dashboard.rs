//! Stage M4g: the score dashboard, read-only HTML for signed-in members
//! (stage M4g design notes, not in this repository). It shows the gravity scores of stage
//! M4e, computed by the same functions as `GET /v1/gravity/scores` ([`gravity::load`] and
//! [`gravity::score`]); nothing is counted again here and the formula is not touched.
//!
//! - `GET /scores`: the caveat, a notice when the read was truncated, top 10 accounts all time
//!   and this week, rising names, top accounts per task type, top profiles per product and
//!   model (under their account's name), runner reliability, and the full list with filters
//!   (`kind`, `type`, `product`, `model`, `period=week|all`, `page`) as plain links.
//! - `GET /scores/{subject}`: one listed subject with every event behind its score (tasks by
//!   type only). Below the minimum, or with a suspended or revoked account, it answers the same
//!   404 as an unknown subject, except to the subject's own account.
//!
//! Who is shown: subjects with at least `[gravity] min_events` scored events (the API's own
//! listing rule), whose account is neither suspended nor revoked. Paused accounts and computers
//! (stage M4f) stay listed. Names are nicknames; an email is never read. Every value from the
//! ledger or an account goes through [`hostile`] (escaped, invisible characters as codes), and
//! every link is built from a percent-encoded subject id or query value, then escaped.
//!
//! There are no forms and no POST routes; the pages sit behind the page rate limit.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{Extension, Router};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::board::db_err;
use crate::db::Db;
use crate::gravity::{self, Score, Subject};
use crate::http::AppState;
use crate::landing_page::hostile;
use crate::pages::{signed_in, tag, Signed};
use crate::strings as s;
use crate::ui::{self, esc};
use crate::web::{query_map, SignIn};
use board_store::StoreError;

/// Rows per page of the full list.
pub const PAGE: usize = 50;
/// Rows of a top list.
pub const TOP: usize = 10;
/// Rows per group (task type, product and model).
pub const GROUP_TOP: usize = 3;
/// Groups shown at most (task types, product and model pairs); the full list has the rest.
pub const GROUPS_MAX: usize = 20;
/// Longest text filter, in characters (the longest model a runner may report).
pub const FILTER_MAX: usize = 128;
/// Highest page number accepted.
pub const PAGE_MAX: usize = 10_000;
/// Events per page of a profile.
pub const EVENTS_PAGE: usize = 200;
/// "This week": the last 7 days, in microseconds.
pub const WEEK_US: i64 = 7 * 86_400 * 1_000_000;
/// Rules that count against a computer's reliability (the discard is an extra penalty on top
/// of the failure that caused it, so it is not counted twice).
const UNRELIABLE: [&str; 3] = ["failed", "failed_release", "lease_expired"];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/scores", get(dashboard))
        .route("/scores/{subject}", get(profile))
}

/// A subject id as one path segment: everything but unreserved characters and `:` is `%XX`.
pub fn path_segment(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b':') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn profile_href(s: &Subject) -> String {
    esc(&format!("/scores/{}", path_segment(&s.id())))
}

// ── Filters ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Account,
    Runner,
    Profile,
}

impl Kind {
    fn key(self) -> &'static str {
        match self {
            Kind::Account => "account",
            Kind::Runner => "runner",
            Kind::Profile => "profile",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Kind::Account => s::SC_KIND_ACCOUNT,
            Kind::Runner => s::SC_KIND_RUNNER,
            Kind::Profile => s::SC_KIND_PROFILE,
        }
    }

    fn of(s: &Subject) -> Kind {
        match s {
            Subject::Account(_) => Kind::Account,
            Subject::Runner(_) => Kind::Runner,
            Subject::Profile(..) => Kind::Profile,
        }
    }
}

/// The full list's filters (query parameters).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub kind: Kind,
    pub task_type: Option<String>,
    pub product: Option<String>,
    pub model: Option<String>,
    pub week: bool,
    /// From 1.
    pub page: usize,
}

impl Filter {
    /// The parameters (unknown ones are ignored). None: a value is not valid. Text is taken as
    /// it is (not trimmed: it must match the ledger's text exactly). `product=` / `model=`
    /// present but empty is a filter for the empty product or model (what an attempt that ended
    /// before its first usage report has); absent is no filter. An empty `type` is no filter
    /// (a task always has a type).
    pub fn parse(q: &HashMap<String, String>) -> Option<Filter> {
        let text = |k: &str, empty_is_value: bool| -> Result<Option<String>, ()> {
            match q.get(k).map(String::as_str) {
                None => Ok(None),
                Some("") if !empty_is_value => Ok(None),
                Some(v) if v.chars().count() > FILTER_MAX => Err(()),
                Some(v) => Ok(Some(v.to_string())),
            }
        };
        let task_type = text("type", false).ok()?;
        let product = text("product", true).ok()?;
        let model = text("model", true).ok()?;
        let kind = match q.get("kind").map(String::as_str) {
            None | Some("") if product.is_some() || model.is_some() => Kind::Profile,
            None | Some("") | Some("account") => Kind::Account,
            Some("runner") => Kind::Runner,
            Some("profile") => Kind::Profile,
            Some(_) => return None,
        };
        if kind != Kind::Profile && (product.is_some() || model.is_some()) {
            return None;
        }
        let week = match q.get("period").map(String::as_str) {
            None | Some("") | Some("all") => false,
            Some("week") => true,
            Some(_) => return None,
        };
        let page = match q.get("page").map(String::as_str) {
            None | Some("") => 1,
            Some(p) => p
                .parse::<usize>()
                .ok()
                .filter(|p| (1..=PAGE_MAX).contains(p))?,
        };
        Some(Filter {
            kind,
            task_type,
            product,
            model,
            week,
            page,
        })
    }

    /// This filter as a link to the full list.
    pub fn href(&self) -> String {
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        if self.kind != Kind::Account {
            q.append_pair("kind", self.kind.key());
        }
        for (k, v) in [
            ("type", &self.task_type),
            ("product", &self.product),
            ("model", &self.model),
        ] {
            if let Some(v) = v {
                q.append_pair(k, v);
            }
        }
        if self.week {
            q.append_pair("period", "week");
        }
        if self.page > 1 {
            q.append_pair("page", &self.page.to_string());
        }
        let q = q.finish();
        let path = if q.is_empty() {
            "/scores".to_string()
        } else {
            format!("/scores?{q}")
        };
        esc(&path)
    }
}

// ── The read ─────────────────────────────────────────────────────────

/// How long one computation of the scores is shared by every request.
pub const CACHE_TTL: Duration = Duration::from_secs(30);

/// A value computed at most once per `ttl`, shared by every caller; while it is being computed,
/// the other callers wait for it and take it (single-flight). A failed computation is not kept.
pub struct Cache<T> {
    ttl: Duration,
    slot: tokio::sync::Mutex<Option<(Instant, Arc<T>)>>,
}

impl<T> Cache<T> {
    pub fn new(ttl: Duration) -> Self {
        Cache {
            ttl,
            slot: tokio::sync::Mutex::new(None),
        }
    }

    /// The shared value, computed by `f` when there is none younger than `ttl`.
    pub async fn get<E, F, Fut>(&self, f: F) -> Result<Arc<T>, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let mut slot = self.slot.lock().await;
        if let Some((at, v)) = &*slot {
            if at.elapsed() < self.ttl {
                return Ok(v.clone());
            }
        }
        let v = Arc::new(f().await?);
        *slot = Some((Instant::now(), v.clone()));
        Ok(v)
    }
}

impl<T> std::fmt::Debug for Cache<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache").field("ttl", &self.ttl).finish()
    }
}

/// The score pages' cache on [`crate::db::Db`].
pub struct ScoresCache(Cache<Scored>);

impl Default for ScoresCache {
    fn default() -> Self {
        ScoresCache(Cache::new(CACHE_TTL))
    }
}

impl std::fmt::Debug for ScoresCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// One computation of every score with the names the pages need (what is cached). Filters are
/// applied when a page is drawn, so one computation serves every filter.
pub struct Scored {
    now: DateTime<Utc>,
    truncated: bool,
    min: u32,
    cfg: gravity::GravityConfig,
    all: BTreeMap<Subject, Score>,
    /// Every score as it was 7 days ago (for rising names).
    before: BTreeMap<Subject, Score>,
    nick: HashMap<Uuid, String>,
    /// Runner → its account.
    owner: HashMap<Uuid, Uuid>,
    /// The accounts and runners named above (whose state is read again for every page).
    accounts: Vec<Uuid>,
    runners: Vec<Uuid>,
}

/// A cached computation and the states read for this page: suspension and revocation are never
/// taken from the cache, so they hide a subject at once.
struct Board {
    data: Arc<Scored>,
    /// Suspended or revoked accounts.
    hidden: HashSet<Uuid>,
    /// Revoked runners.
    revoked: HashSet<Uuid>,
}

impl std::ops::Deref for Board {
    type Target = Scored;
    fn deref(&self) -> &Scored {
        &self.data
    }
}

/// One row of a list.
struct Row<'a> {
    s: &'a Subject,
    account: Uuid,
    micros: i64,
    events: u32,
}

/// The shared computation (at most one per [`CACHE_TTL`]) and this page's account and runner
/// states, read now.
async fn read(st: &AppState) -> Result<Board, StoreError> {
    let db = &st.db;
    let data = db.scores_cache.0.get(|| compute(db)).await?;
    let mut c = db.pool.acquire().await.map_err(|e| db_err(db, e))?;
    states(db, &mut c, data).await
}

/// The rule itself, as an SQL condition on the accounts row `alias`: suspended or revoked now
/// (never NULL). Every query that hides accounts uses this text.
pub(crate) fn hidden_account_sql(alias: &str) -> String {
    format!(
        "(({alias}.suspended_until IS NOT NULL AND {alias}.suspended_until > clock_timestamp())
          OR {alias}.revoked_at IS NOT NULL)"
    )
}

/// Of these accounts, the suspended or revoked ones (read now, never cached).
pub(crate) async fn hidden_accounts(
    db: &Db,
    c: &mut PgConnection,
    ids: &[Uuid],
) -> Result<HashSet<Uuid>, StoreError> {
    let hidden: Vec<Uuid> = sqlx::query_scalar(&db.s(&format!(
        "SELECT a.uid FROM @@.accounts a WHERE a.uid = ANY($1) AND {}",
        hidden_account_sql("a")
    )))
    .bind(ids)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(hidden.into_iter().collect())
}

/// The account and runner states of a computation, read now (never cached).
async fn states(db: &Db, c: &mut PgConnection, data: Arc<Scored>) -> Result<Board, StoreError> {
    let hidden = hidden_accounts(db, c, &data.accounts).await?;
    let revoked: Vec<Uuid> = sqlx::query_scalar(
        &db.s("SELECT uid FROM @@.runners WHERE uid = ANY($1) AND revoked_at IS NOT NULL"),
    )
    .bind(&data.runners)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(Board {
        data,
        hidden,
        revoked: revoked.into_iter().collect(),
    })
}

/// The pages' computation (at most one per [`CACHE_TTL`]): [`score_at`] with rising names, in
/// a transaction that writes nothing and is rolled back.
async fn compute(db: &Db) -> Result<Scored, StoreError> {
    let mut tx = db.pool.begin().await.map_err(|e| db_err(db, e))?;
    let now = crate::clock::db_now(&mut tx)
        .await
        .map_err(|e| db_err(db, e))?;
    let data = score_at(db, &mut tx, now, true).await?;
    tx.rollback().await.map_err(|e| db_err(db, e))?;
    Ok(data)
}

/// Every score at `now` (the bounded window of [`gravity::load`], the pure [`gravity::score`])
/// with the names behind it. With `rising`, the events older than 7 days are scored once more
/// as at 7 days ago (rising names); without, that map is empty.
async fn score_at(
    db: &Db,
    c: &mut PgConnection,
    now: DateTime<Utc>,
    rising: bool,
) -> Result<Scored, StoreError> {
    let cfg = db.gravity.clone();
    let (events, truncated) = gravity::load(db, c, now, &cfg).await?;
    let now_us = now.timestamp_micros();
    let older: Vec<gravity::Event> = if rising {
        events
            .iter()
            .filter(|e| e.at_us < now_us - WEEK_US)
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let all = gravity::score_off_thread(events, cfg.clone(), now_us).await?;
    let before = if rising {
        gravity::score_off_thread(older, cfg.clone(), now_us - WEEK_US).await?
    } else {
        BTreeMap::new()
    };
    let mut accounts: BTreeSet<Uuid> = BTreeSet::new();
    let mut runners: Vec<Uuid> = Vec::new();
    for (s, sc) in &all {
        match s {
            Subject::Account(u) | Subject::Profile(u, ..) => {
                accounts.insert(*u);
            }
            Subject::Runner(r) => runners.push(*r),
        }
        accounts.extend(sc.account);
        accounts.extend(sc.contributions.iter().filter_map(|c| c.counterpart));
    }
    let owners: Vec<(Uuid, Uuid)> =
        sqlx::query_as(&db.s("SELECT uid, account_uid FROM @@.runners WHERE uid = ANY($1)"))
            .bind(&runners)
            .fetch_all(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
    accounts.extend(owners.iter().map(|(_, a)| *a));
    let ids: Vec<Uuid> = accounts.into_iter().collect();
    // Nicknames only: the email column is never read.
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as(&db.s("SELECT uid, nickname FROM @@.accounts WHERE uid = ANY($1)"))
            .bind(&ids)
            .fetch_all(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
    Ok(Scored {
        now,
        truncated,
        min: cfg.min_events,
        cfg,
        all,
        before,
        nick: rows.into_iter().collect(),
        owner: owners.into_iter().collect(),
        accounts: ids,
        runners,
    })
}

/// Ties: more scored events, then the subject id (the API's order for listed subjects).
fn order(rows: &mut [Row]) {
    rows.sort_by(|a, b| {
        (b.micros, b.events)
            .cmp(&(a.micros, a.events))
            .then_with(|| a.s.id().cmp(&b.s.id()))
    });
}

impl Board {
    fn account_of(&self, s: &Subject, sc: &Score) -> Option<Uuid> {
        match s {
            Subject::Account(u) | Subject::Profile(u, ..) => Some(*u),
            Subject::Runner(r) => self.owner.get(r).copied().or(sc.account),
        }
    }

    /// The account of a subject that may be shown: known, neither suspended nor revoked (and
    /// for a runner: the runner not revoked).
    fn shown_account(&self, s: &Subject, sc: &Score) -> Option<Uuid> {
        if let Subject::Runner(r) = s {
            if self.revoked.contains(r) {
                return None;
            }
        }
        self.account_of(s, sc)
            .filter(|a| self.nick.contains_key(a) && !self.hidden.contains(a))
    }

    /// The listing rule of `GET /scores` and `GET /v1/gravity/scores`: a shown subject with at
    /// least `min_events` scored events (of one type when given). Its account, points and
    /// scored events; None: not listed.
    pub(crate) fn listed(
        &self,
        s: &Subject,
        sc: &Score,
        task_type: Option<&str>,
    ) -> Option<(Uuid, i64, u32)> {
        let account = self.shown_account(s, sc)?;
        let (micros, events) = match task_type {
            None => (sc.micros, sc.scored_events),
            Some(t) => (
                sc.by_type.get(t).copied().unwrap_or(0),
                *sc.scored_events_by_type.get(t)?,
            ),
        };
        // Below the minimum a subject is not listed at all.
        (events >= self.min).then_some((account, micros, events))
    }

    /// The rule of `GET /scores/{subject}` and `GET /v1/gravity/scores/{subject}`: a listed,
    /// shown subject to everyone, any known subject to its own account (a runner's: its owner's).
    /// Its score, account and whether it is listed; None: the answer to an unknown subject.
    pub(crate) fn visible_to(&self, viewer: Uuid, s: &Subject) -> Option<(&Score, Uuid, bool)> {
        let sc = self.all.get(s)?;
        let account = self.account_of(s, sc)?;
        let own = account == viewer;
        let listed = sc.scored_events >= self.min;
        // Below the minimum, or suspended or revoked: the same answer as an unknown subject,
        // except to the subject's own account.
        if !own && (!listed || self.shown_account(s, sc).is_none()) {
            return None;
        }
        Some((sc, account, listed))
    }

    fn name(&self, a: Uuid) -> String {
        self.nick
            .get(&a)
            .map(|n| hostile(n, false))
            .unwrap_or_default()
    }

    fn probation(&self, a: Uuid) -> bool {
        gravity::on_probation(&self.all, a, &self.cfg)
    }

    /// Points and scored events of the last 7 days (of one type when given).
    fn week(&self, sc: &Score, t: Option<&str>) -> (i64, u32) {
        let cutoff = self.now.timestamp_micros() - WEEK_US;
        sc.contributions
            .iter()
            .filter(|c| c.at_us >= cutoff && t.is_none_or(|t| c.task_type == t))
            .fold((0, 0), |(m, n), c| {
                (m + c.micros, n + u32::from(c.base != 0))
            })
    }

    /// The listed, shown subjects of a filter, ranked (the page number is not applied).
    fn rows(&self, f: &Filter) -> Vec<Row<'_>> {
        let mut out = Vec::new();
        for (s, sc) in &self.all {
            if Kind::of(s) != f.kind {
                continue;
            }
            if let Subject::Profile(_, p, m, _) = s {
                if f.product.as_deref().is_some_and(|x| x != p)
                    || f.model.as_deref().is_some_and(|x| x != m)
                {
                    continue;
                }
            }
            let Some((account, micros, events)) = self.listed(s, sc, f.task_type.as_deref()) else {
                continue;
            };
            let (micros, events) = if f.week {
                let w = self.week(sc, f.task_type.as_deref());
                if w.1 == 0 {
                    continue;
                }
                w
            } else {
                (micros, events)
            };
            out.push(Row {
                s,
                account,
                micros,
                events,
            });
        }
        order(&mut out);
        out
    }

    /// Listed accounts that gained over the last 7 days, largest gain first.
    fn rising(&self) -> Vec<Row<'_>> {
        let mut out: Vec<Row> = self
            .rows(&Filter::default())
            .into_iter()
            .filter_map(|r| {
                let now = self.all.get(r.s).map_or(0, |sc| sc.micros);
                let then = self.before.get(r.s).map_or(0, |sc| sc.micros);
                (now - then > 0).then_some(Row {
                    micros: now - then,
                    ..r
                })
            })
            .collect();
        order(&mut out);
        out.truncate(TOP);
        out
    }

    /// Listed computers with (approved, failed or expired) counts, at least `min` of them,
    /// most reliable first (ties: more events, then the id).
    fn reliability(&self) -> Vec<(Row<'_>, u32, u32)> {
        let mut out: Vec<(Row, u32, u32)> = self
            .rows(&Filter {
                kind: Kind::Runner,
                ..Filter::default()
            })
            .into_iter()
            .filter_map(|r| {
                let sc = self.all.get(r.s)?;
                let ok = sc
                    .contributions
                    .iter()
                    .filter(|c| c.rule == "approved_first_submission")
                    .count() as u32;
                let bad = sc
                    .contributions
                    .iter()
                    .filter(|c| UNRELIABLE.contains(&c.rule))
                    .count() as u32;
                (ok + bad >= self.min.max(1)).then_some((r, ok, bad))
            })
            .collect();
        out.sort_by(|a, b| {
            let (ta, tb) = (u64::from(a.1 + a.2), u64::from(b.1 + b.2));
            (u64::from(b.1) * ta)
                .cmp(&(u64::from(a.1) * tb))
                .then_with(|| tb.cmp(&ta))
                .then_with(|| a.0.s.id().cmp(&b.0.s.id()))
        });
        out.truncate(TOP);
        out
    }

    /// The name cell of a row: a link to the subject's profile.
    fn subject_cell(&self, r: &Row) -> String {
        let name = self.name(r.account);
        let pro = if self.probation(r.account) {
            format!(" {}", tag(s::SC_PROBATION, false))
        } else {
            String::new()
        };
        match r.s {
            Subject::Account(_) => format!("<a href=\"{}\">{name}</a>{pro}", profile_href(r.s)),
            Subject::Runner(u) => format!(
                "<a href=\"{}\"><code>{}</code></a> {name}{pro}",
                profile_href(r.s),
                esc(&u.to_string())
            ),
            Subject::Profile(_, p, m, t) => format!(
                "<a href=\"{}\">{name}</a>{pro}<br><code class=\"hostile\">{}</code> <code class=\"hostile\">{}</code> <code class=\"hostile\">{}</code>",
                profile_href(r.s),
                hostile(p, false),
                hostile(m, false),
                hostile(t, false)
            ),
        }
    }

    /// A ranked table (`first_rank` is the rank of the first row).
    fn table(&self, rows: &[Row], first_rank: usize, value_label: &str) -> String {
        if rows.is_empty() {
            return format!("<p class=\"muted\">{}</p>\n", esc(s::SC_NONE));
        }
        let mut out = format!(
            "<table class=\"scores\"><thead><tr><th class=\"num\">{}</th><th>{}</th><th class=\"num\">{}</th><th class=\"num\">{}</th></tr></thead><tbody>\n",
            esc(s::SC_RANK),
            esc(s::SC_NAME),
            esc(value_label),
            esc(s::SC_EVENTS)
        );
        for (i, r) in rows.iter().enumerate() {
            out.push_str(&format!(
                "<tr><td class=\"num\">{}</td><td>{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>\n",
                first_rank + i,
                self.subject_cell(r),
                esc(&gravity::points_text(r.micros)),
                r.events
            ));
        }
        out.push_str("</tbody></table>\n");
        out
    }
}

fn failed(e: StoreError) -> Response {
    tracing::warn!(error = ?e, "score pages: read failed");
    ui::message(
        StatusCode::SERVICE_UNAVAILABLE,
        s::T_UNAVAILABLE,
        s::MSG_UNAVAILABLE,
    )
}

fn head(b: &Board) -> String {
    let mut out = format!("<p class=\"muted\">{}</p>\n", esc(s::SC_CAVEAT));
    if b.truncated {
        out.push_str(&format!(
            "<p class=\"notice\" role=\"status\" id=\"truncated\">{}</p>\n",
            esc(s::SC_TRUNCATED)
        ));
    }
    out.push_str(&format!(
        "<p class=\"muted\">{} {}</p>\n",
        esc(s::SC_MIN_PREFIX),
        b.min
    ));
    out
}

// ── GET /scores ──────────────────────────────────────────────────────

async fn dashboard(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    RawQuery(q): RawQuery,
    headers: HeaderMap,
) -> Response {
    let me = match signed_in(&st, &si, &headers, "/scores").await {
        Ok(m) => m,
        Err(r) => return r,
    };
    if let Err(r) = me.active(s::T_SCORES, "/scores") {
        return r;
    }
    let Some(f) = Filter::parse(&query_map(q)) else {
        return me.error(
            StatusCode::BAD_REQUEST,
            s::T_SCORES,
            "/scores",
            s::SC_BAD_FILTER,
        );
    };
    let b = match read(&st).await {
        Ok(b) => b,
        Err(e) => return failed(e),
    };
    let mut body = head(&b);
    section(&mut body, "top-all", s::SC_TOP_ALL, None);
    let all = b.rows(&Filter::default());
    body.push_str(&b.table(&all[..all.len().min(TOP)], 1, s::SC_SCORE));
    section(&mut body, "top-week", s::SC_TOP_WEEK, Some(s::SC_WEEK_NOTE));
    let week = b.rows(&Filter {
        week: true,
        ..Filter::default()
    });
    body.push_str(&b.table(&week[..week.len().min(TOP)], 1, s::SC_SCORE));
    section(&mut body, "rising", s::SC_RISING, Some(s::SC_RISING_NOTE));
    body.push_str(&b.table(&b.rising(), 1, s::SC_GAIN));
    by_type(&b, &mut body);
    by_product(&b, &mut body);
    reliability(&b, &mut body);
    full_list(&b, &f, &mut body);
    me.page(StatusCode::OK, s::T_SCORES, "/scores", &body)
}

fn section(body: &mut String, id: &str, title: &str, note: Option<&str>) {
    body.push_str(&format!("<h2 id=\"{id}\">{}</h2>\n", esc(title)));
    if let Some(n) = note {
        body.push_str(&format!("<p class=\"muted\">{}</p>\n", esc(n)));
    }
}

fn group_head(body: &mut String, label: &str, f: &Filter) {
    body.push_str(&format!(
        "<h3>{label} <a href=\"{}\">{}</a></h3>\n",
        f.href(),
        esc(s::SC_FULL_LIST)
    ));
}

fn by_type(b: &Board, body: &mut String) {
    section(body, "by-type", s::SC_BY_TYPE, None);
    let types: BTreeSet<&String> = b
        .all
        .iter()
        .filter(|(s, sc)| matches!(s, Subject::Account(_)) && b.shown_account(s, sc).is_some())
        .flat_map(|(_, sc)| {
            sc.scored_events_by_type
                .iter()
                .filter(|(_, n)| **n >= b.min)
                .map(|(t, _)| t)
        })
        .collect();
    if types.is_empty() {
        body.push_str(&format!("<p class=\"muted\">{}</p>\n", esc(s::SC_NONE)));
    }
    for t in types.into_iter().take(GROUPS_MAX) {
        let f = Filter {
            task_type: Some(t.clone()),
            ..Filter::default()
        };
        let rows = b.rows(&f);
        group_head(body, &hostile(t, false), &f);
        body.push_str(&b.table(&rows[..rows.len().min(GROUP_TOP)], 1, s::SC_SCORE));
    }
}

fn by_product(b: &Board, body: &mut String) {
    section(
        body,
        "by-product",
        s::SC_BY_PRODUCT,
        Some(s::SC_PRODUCT_NOTE),
    );
    // Product and model are self-reported, so anyone can make up a new pair: only listed
    // profiles with a positive score form a group, and the groups with the best scores are
    // shown (not the first ones by name).
    let mut groups: BTreeMap<(&str, &str), Vec<Row>> = BTreeMap::new();
    for r in b.rows(&Filter {
        kind: Kind::Profile,
        ..Filter::default()
    }) {
        if let (Subject::Profile(_, p, m, _), true) = (r.s, r.micros > 0) {
            groups.entry((p.as_str(), m.as_str())).or_default().push(r);
        }
    }
    if groups.is_empty() {
        body.push_str(&format!("<p class=\"muted\">{}</p>\n", esc(s::SC_NONE)));
    }
    // Rows are ranked, so a group's first row is its best; ties: the pair's text.
    let mut groups: Vec<((&str, &str), Vec<Row>)> = groups.into_iter().collect();
    groups.sort_by(|a, b| {
        let best = |g: &[Row]| g.first().map_or((0, 0), |r| (r.micros, r.events));
        best(&b.1).cmp(&best(&a.1)).then_with(|| a.0.cmp(&b.0))
    });
    for ((p, m), rows) in groups.into_iter().take(GROUPS_MAX) {
        // An empty product or model stays a filter (`product=`), not "any product".
        let f = Filter {
            kind: Kind::Profile,
            product: Some(p.to_string()),
            model: Some(m.to_string()),
            ..Filter::default()
        };
        let label = format!(
            "<code class=\"hostile\">{}</code> <code class=\"hostile\">{}</code>",
            hostile(p, false),
            hostile(m, false)
        );
        group_head(body, &label, &f);
        body.push_str(&b.table(&rows[..rows.len().min(GROUP_TOP)], 1, s::SC_SCORE));
    }
}

fn reliability(b: &Board, body: &mut String) {
    section(
        body,
        "reliability",
        s::SC_RELIABILITY,
        Some(s::SC_RELIABILITY_NOTE),
    );
    let rows = b.reliability();
    if rows.is_empty() {
        body.push_str(&format!("<p class=\"muted\">{}</p>\n", esc(s::SC_NONE)));
        return;
    }
    body.push_str(&format!(
        "<table class=\"scores\"><thead><tr><th>{}</th><th class=\"num\">{}</th><th class=\"num\">{}</th><th class=\"num\">{}</th></tr></thead><tbody>\n",
        esc(s::SC_RUNNER),
        esc(s::SC_APPROVED),
        esc(s::SC_FAILED),
        esc(s::SC_RELIABLE)
    ));
    for (r, ok, bad) in &rows {
        let permille = u64::from(*ok) * 1000 / u64::from((ok + bad).max(1));
        body.push_str(&format!(
            "<tr><td>{}</td><td class=\"num\">{ok}</td><td class=\"num\">{bad}</td><td class=\"num\">{}.{}%</td></tr>\n",
            b.subject_cell(r),
            permille / 10,
            permille % 10
        ));
    }
    body.push_str("</tbody></table>\n");
}

fn full_list(b: &Board, f: &Filter, body: &mut String) {
    section(body, "full", s::SC_FULL, None);
    let mut caption = vec![esc(f.kind.label())];
    caption.push(match &f.task_type {
        Some(t) => format!("<code class=\"hostile\">{}</code>", hostile(t, false)),
        None => esc(s::SC_ALL_TYPES),
    });
    for v in [&f.product, &f.model].into_iter().flatten() {
        caption.push(format!(
            "<code class=\"hostile\">{}</code>",
            hostile(v, false)
        ));
    }
    caption.push(esc(if f.week {
        s::SC_WEEK_LINK
    } else {
        s::SC_ALL_TIME_LINK
    }));
    body.push_str(&format!(
        "<p>{}</p>\n<p class=\"actions\">",
        caption.join(" · ")
    ));
    for k in [Kind::Account, Kind::Runner, Kind::Profile] {
        let link = Filter {
            kind: k,
            week: f.week,
            task_type: f.task_type.clone(),
            ..Filter::default()
        };
        body.push_str(&format!(
            "<a href=\"{}\">{}</a>",
            link.href(),
            esc(k.label())
        ));
    }
    for (week, label) in [(false, s::SC_ALL_TIME_LINK), (true, s::SC_WEEK_LINK)] {
        let link = Filter {
            week,
            page: 1,
            ..f.clone()
        };
        body.push_str(&format!("<a href=\"{}\">{}</a>", link.href(), esc(label)));
    }
    body.push_str("</p>\n");
    let rows = b.rows(f);
    let start = (f.page - 1).saturating_mul(PAGE);
    let page: Vec<Row> = rows.into_iter().skip(start).take(PAGE + 1).collect();
    let more = page.len() > PAGE;
    let shown = &page[..page.len().min(PAGE)];
    body.push_str(&b.table(shown, start + 1, s::SC_SCORE));
    body.push_str("<p class=\"actions\">");
    if f.page > 1 {
        let prev = Filter {
            page: f.page - 1,
            ..f.clone()
        };
        body.push_str(&format!(
            "<a href=\"{}\" rel=\"prev\">{}</a>",
            prev.href(),
            esc(s::SC_PREV)
        ));
    }
    if more {
        let next = Filter {
            page: f.page + 1,
            ..f.clone()
        };
        body.push_str(&format!(
            "<a href=\"{}\" rel=\"next\">{}</a>",
            next.href(),
            esc(s::SC_NEXT)
        ));
    }
    body.push_str("</p>\n");
}

// ── GET /scores/{subject} ────────────────────────────────────────────

fn not_found(me: &Signed) -> Response {
    me.error(
        StatusCode::NOT_FOUND,
        s::T_SCORE_PROFILE,
        "/scores",
        s::SC_NOT_FOUND,
    )
}

async fn profile(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Path(raw): Path<String>,
    RawQuery(q): RawQuery,
    headers: HeaderMap,
) -> Response {
    let here = format!("/scores/{}", path_segment(&raw));
    let me = match signed_in(&st, &si, &headers, &here).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    if let Err(r) = me.active(s::T_SCORE_PROFILE, "/scores") {
        return r;
    }
    // Not trimmed: a product or model with outer spaces is part of the id.
    if raw.chars().count() > 8 * FILTER_MAX {
        return not_found(&me);
    }
    let Some(subject) = Subject::parse(&raw) else {
        return not_found(&me);
    };
    let page = match query_map(q).get("page").cloned() {
        None => 1,
        Some(p) => match p
            .parse::<usize>()
            .ok()
            .filter(|p| (1..=PAGE_MAX).contains(p))
        {
            Some(p) => p,
            None => return not_found(&me),
        },
    };
    let b = match read(&st).await {
        Ok(b) => b,
        Err(e) => return failed(e),
    };
    let Some((sc, account, listed)) = b.visible_to(me.live.account.uid, &subject) else {
        return not_found(&me);
    };
    me.page(
        StatusCode::OK,
        s::T_SCORE_PROFILE,
        "/scores",
        &profile_body(&b, &subject, sc, account, listed, page, &here),
    )
}

fn profile_body(
    b: &Board,
    subject: &Subject,
    sc: &Score,
    account: Uuid,
    listed: bool,
    page: usize,
    here: &str,
) -> String {
    let mut body = head(b);
    if !listed {
        body.push_str(&format!(
            "<p class=\"notice\" role=\"status\">{}</p>\n",
            esc(s::SC_OWN_UNLISTED)
        ));
    }
    let who = match subject {
        Subject::Account(_) => format!("{} {}", esc(s::SC_SUBJECT_ACCOUNT), b.name(account)),
        Subject::Runner(u) => format!(
            "{} {}: <code>{}</code>",
            esc(s::SC_SUBJECT_RUNNER),
            b.name(account),
            esc(&u.to_string())
        ),
        Subject::Profile(_, p, m, t) => format!(
            "{} {}: <code class=\"hostile\">{}</code> <code class=\"hostile\">{}</code> <code class=\"hostile\">{}</code>",
            esc(s::SC_SUBJECT_PROFILE),
            b.name(account),
            hostile(p, false),
            hostile(m, false),
            hostile(t, false)
        ),
    };
    let pro = if b.probation(account) {
        format!(" {}", tag(s::SC_PROBATION, false))
    } else {
        String::new()
    };
    body.push_str(&format!(
        "<h2>{who}{pro}</h2>\n<dl class=\"facts\"><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd></dl>\n",
        esc(s::SC_SCORE),
        esc(&gravity::points_text(sc.micros)),
        esc(s::SC_EVENTS),
        sc.scored_events,
        esc(s::SC_TASKS),
        sc.scored_tasks
    ));
    if !matches!(subject, Subject::Profile(..)) && !sc.by_type.is_empty() {
        body.push_str(&format!(
            "<table class=\"scores\"><thead><tr><th>{}</th><th class=\"num\">{}</th><th class=\"num\">{}</th></tr></thead><tbody>\n",
            esc(s::SC_TYPE),
            esc(s::SC_SCORE),
            esc(s::SC_EVENTS)
        ));
        for (t, m) in &sc.by_type {
            body.push_str(&format!(
                "<tr><td><code class=\"hostile\">{}</code></td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>\n",
                hostile(t, false),
                esc(&gravity::points_text(*m)),
                sc.scored_events_by_type.get(t).copied().unwrap_or(0)
            ));
        }
        body.push_str("</tbody></table>\n");
    }
    section(
        &mut body,
        "events",
        s::SC_EVENTS_BEHIND,
        Some(s::SC_EVENTS_NOTE),
    );
    body.push_str(&format!(
        "<table class=\"scores\"><thead><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th class=\"num\">{}</th></tr></thead><tbody>\n",
        esc(s::SC_WHEN),
        esc(s::SC_KIND),
        esc(s::SC_TYPE),
        esc(s::SC_BY),
        esc(s::SC_WHY),
        esc(s::SC_POINTS)
    ));
    let start = (page - 1).saturating_mul(EVENTS_PAGE);
    for c in sc.contributions.iter().skip(start).take(EVENTS_PAGE) {
        let when = DateTime::<Utc>::from_timestamp_micros(c.at_us)
            .map(|t| ui::time(&t))
            .unwrap_or_default();
        let by = c.counterpart.map(|u| b.name(u)).unwrap_or_default();
        body.push_str(&format!(
            "<tr><td>{when}</td><td><code>{}</code></td><td><code class=\"hostile\">{}</code></td><td>{by}</td><td>{}</td><td class=\"num\">{}</td></tr>\n",
            esc(&c.kind),
            hostile(&c.task_type, false),
            esc(gravity::why(c.rule)),
            esc(&gravity::points_text(c.micros))
        ));
    }
    body.push_str("</tbody></table>\n<p class=\"actions\">");
    let link = |p: usize| esc(&format!("{here}?page={p}"));
    if page > 1 {
        body.push_str(&format!(
            "<a href=\"{}\" rel=\"prev\">{}</a>",
            link(page - 1),
            esc(s::SC_PREV)
        ));
    }
    if start + EVENTS_PAGE < sc.contributions.len() {
        body.push_str(&format!(
            "<a href=\"{}\" rel=\"next\">{}</a>",
            link(page + 1),
            esc(s::SC_NEXT)
        ));
    }
    body.push_str(&format!(
        "<a href=\"/scores\">{}</a></p>\n",
        esc(s::SC_BACK)
    ));
    body
}

// ── GET /v1/gravity/scores[/{subject}] ───────────────────────────────

/// The scores and states of one API read, inside its transaction at its clock. Not the pages'
/// cache: a read sees every event written before it. No rising names (the API has none).
async fn fresh(db: &Db, c: &mut PgConnection, now: DateTime<Utc>) -> Result<Board, StoreError> {
    let data = Arc::new(score_at(db, c, now, false).await?);
    states(db, c, data).await
}

/// The answer of `GET /v1/gravity/scores`: the subjects the pages list ([`Board::listed`]),
/// ranked as the pages rank them (score, then more scored events, then the subject id).
/// `total` and `next` count only those subjects.
pub async fn scores_json(
    db: &Db,
    c: &mut PgConnection,
    now: DateTime<Utc>,
    f: &gravity::Filter,
) -> Result<Value, StoreError> {
    let b = fresh(db, c, now).await?;
    let mut rows: Vec<Row> = b
        .all
        .iter()
        .filter(|(s, _)| f.kind.as_deref().is_none_or(|k| k == s.kind()))
        .filter(|(s, _)| match s {
            Subject::Profile(_, p, m, t) => {
                f.product.as_deref().is_none_or(|x| x == p)
                    && f.model.as_deref().is_none_or(|x| x == m)
                    && f.task_type.as_deref().is_none_or(|x| x == t)
            }
            _ => f.product.is_none() && f.model.is_none(),
        })
        .filter_map(|(s, sc)| {
            let (account, micros, events) = b.listed(s, sc, f.task_type.as_deref())?;
            Some(Row {
                s,
                account,
                micros,
                events,
            })
        })
        .collect();
    order(&mut rows);
    let total = rows.len() as i64;
    let list: Vec<Value> = rows
        .iter()
        .enumerate()
        .skip(f.offset as usize)
        .take(f.limit as usize)
        .map(|(i, r)| {
            let sc = &b.all[r.s];
            let mut v = gravity::subject_head(r.s, sc, &b.nick, &b.owner);
            v["score"] = json!(gravity::points_text(r.micros));
            v["scoreMicros"] = json!(r.micros);
            v["scoredEvents"] = json!(r.events);
            v["listed"] = json!(true);
            v["rank"] = json!(i + 1);
            v["probation"] = json!(sc
                .account
                .is_some_and(|a| gravity::on_probation(&b.all, a, &b.cfg)));
            v
        })
        .collect();
    let next = (f.offset + f.limit < total).then_some(f.offset + f.limit);
    Ok(json!({
        "at": crate::clock::rfc3339_us(&now),
        "scores": list,
        "total": total,
        "next": next,
        "minEvents": b.min,
        "truncated": b.truncated,
    }))
}

/// The answer of `GET /v1/gravity/scores/{subject}`: its score and every contributing event
/// with its weight (the `micros` add up to `scoreMicros` exactly), tasks by type only (no task
/// or event id). None, the same answer as an unknown subject: what the profile page would not
/// show this viewer ([`Board::visible_to`]).
pub async fn subject_json(
    db: &Db,
    c: &mut PgConnection,
    now: DateTime<Utc>,
    viewer: Uuid,
    subject: &Subject,
) -> Result<Option<Value>, StoreError> {
    let b = fresh(db, c, now).await?;
    let Some((sc, _, listed)) = b.visible_to(viewer, subject) else {
        return Ok(None);
    };
    let cfg = &b.cfg;
    let mut v = gravity::subject_head(subject, sc, &b.nick, &b.owner);
    let at = |us: i64| {
        DateTime::<Utc>::from_timestamp_micros(us)
            .map(|t| crate::clock::rfc3339_us(&t))
            .unwrap_or_default()
    };
    v["score"] = json!(gravity::points_text(sc.micros));
    v["scoreMicros"] = json!(sc.micros);
    v["byType"] = sc
        .by_type
        .iter()
        .map(|(t, m)| {
            (
                t.clone(),
                json!({ "score": gravity::points_text(*m), "scoreMicros": m,
                        "scoredEvents": sc.scored_events_by_type.get(t).copied().unwrap_or(0) }),
            )
        })
        .collect::<serde_json::Map<_, _>>()
        .into();
    v["scoredEvents"] = json!(sc.scored_events);
    v["scoredTasks"] = json!(sc.scored_tasks);
    v["listed"] = json!(listed);
    v["minEvents"] = json!(b.min);
    v["probation"] = json!(sc
        .account
        .is_some_and(|a| gravity::on_probation(&b.all, a, cfg)));
    v["probationTasks"] = json!(cfg.probation_tasks);
    v["truncated"] = json!(b.truncated);
    v["at"] = json!(crate::clock::rfc3339_us(&now));
    // No `taskUid` and no event `id`: `GET /v1/gravity/events` gives the account itself each
    // event's id with its task, so an id here would name the task too.
    v["events"] = sc
        .contributions
        .iter()
        .map(|c| {
            json!({
                "at": at(c.at_us),
                "kind": c.kind,
                "taskType": c.task_type,
                // A suspended or revoked approver is not named.
                "counterpart": c.counterpart.filter(|u| !b.hidden.contains(u))
                    .map(|u| json!({ "uid": u.to_string(), "nickname": b.nick.get(&u) })),
                "rule": c.rule,
                "why": gravity::why(c.rule),
                "base": c.base,
                "pairRepeats": c.pair_repeats,
                "decayPpb": c.decay_ppb,
                "points": gravity::points_text(c.micros),
                "micros": c.micros,
            })
        })
        .collect::<Vec<_>>()
        .into();
    Ok(Some(v))
}

// ── GET /v1/gravity/events?account= ──────────────────────────────────

/// Whether `GET /v1/gravity/events?account=` answers `viewer` about another account (stage
/// M4g): what the profile page would show this viewer ([`Board::visible_to`]), from the pages'
/// shared computation (at most one per [`CACHE_TTL`], so a request does not score the whole
/// window) with the account and runner states read now in the request's transaction. False:
/// the same answer as an unknown account.
pub async fn account_visible(
    db: &Db,
    c: &mut PgConnection,
    viewer: Uuid,
    account: Uuid,
) -> Result<bool, StoreError> {
    let data = db.scores_cache.0.get(|| compute(db)).await?;
    let b = states(db, c, data).await?;
    Ok(b.visible_to(viewer, &Subject::Account(account)).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn filters_are_checked_and_links_round_trip() {
        assert_eq!(
            Filter::parse(&q(&[])),
            Some(Filter {
                page: 1,
                ..Filter::default()
            })
        );
        let f = Filter::parse(&q(&[
            ("product", "claude code"),
            ("period", "week"),
            ("page", "3"),
        ]))
        .unwrap();
        assert_eq!(f.kind, Kind::Profile);
        assert!(f.week);
        assert_eq!(f.page, 3);
        let href = f.href();
        assert!(href.contains("product=claude+code"), "{href}");
        for bad in [
            vec![("kind", "teams")],
            vec![("period", "month")],
            vec![("page", "0")],
            vec![("page", "x")],
            vec![("page", "10001")],
            vec![("kind", "account"), ("model", "opus")],
        ] {
            assert_eq!(Filter::parse(&q(&bad)), None, "{bad:?}");
        }
        let long = "t".repeat(FILTER_MAX + 1);
        assert_eq!(Filter::parse(&q(&[("type", &long)])), None);
        let ok = "t".repeat(FILTER_MAX);
        assert!(Filter::parse(&q(&[("type", &ok)])).is_some());
    }

    #[test]
    fn subject_ids_become_one_path_segment() {
        let id = "profile:00000000-0000-0000-0000-000000000000:a b/c:impl\"<>:m:x%";
        let seg = path_segment(id);
        assert!(
            !seg.contains('/') && !seg.contains(' ') && !seg.contains('"'),
            "{seg}"
        );
        assert!(seg.contains("a%20b%2Fc"), "{seg}");
        assert!(seg.ends_with("m:x%25"), "{seg}");
    }

    #[test]
    fn an_empty_product_is_a_filter_and_text_is_not_trimmed() {
        let f = Filter::parse(&q(&[("product", ""), ("model", " opus ")])).unwrap();
        assert_eq!(f.kind, Kind::Profile);
        assert_eq!(f.product.as_deref(), Some(""));
        assert_eq!(f.model.as_deref(), Some(" opus "));
        let href = f.href();
        assert!(href.contains("product=&amp;model=+opus+"), "{href}");
        assert_eq!(Filter::parse(&q(&[])).unwrap().product, None);
        assert_eq!(Filter::parse(&q(&[("type", "")])).unwrap().task_type, None);
    }

    #[tokio::test]
    async fn the_cache_computes_once_per_ttl_and_one_at_a_time() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let runs = Arc::new(AtomicU32::new(0));
        let cache: Arc<Cache<u32>> = Arc::new(Cache::new(Duration::from_secs(60)));
        let compute = |runs: Arc<AtomicU32>| async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok::<u32, ()>(runs.fetch_add(1, Ordering::SeqCst) + 1)
        };
        // Two in a row: one computation.
        let a = cache.get(|| compute(runs.clone())).await.unwrap();
        let b = cache.get(|| compute(runs.clone())).await.unwrap();
        assert_eq!((*a, *b, runs.load(Ordering::SeqCst)), (1, 1, 1));
        // Many at once on an empty cache: one computation, every caller gets it.
        let fresh: Arc<Cache<u32>> = Arc::new(Cache::new(Duration::from_secs(60)));
        let runs2 = Arc::new(AtomicU32::new(0));
        let mut joins = Vec::new();
        for _ in 0..8 {
            let (c, r) = (fresh.clone(), runs2.clone());
            joins.push(tokio::spawn(
                async move { *c.get(|| compute(r)).await.unwrap() },
            ));
        }
        for j in joins {
            assert_eq!(j.await.unwrap(), 1);
        }
        assert_eq!(runs2.load(Ordering::SeqCst), 1);
        // A failure is not kept; an expired value is computed again.
        let short: Cache<u32> = Cache::new(Duration::from_millis(0));
        assert!(short.get(|| async { Err::<u32, ()>(()) }).await.is_err());
        assert_eq!(*short.get(|| async { Ok::<u32, ()>(7) }).await.unwrap(), 7);
        assert_eq!(*short.get(|| async { Ok::<u32, ()>(8) }).await.unwrap(), 8);
    }
}
