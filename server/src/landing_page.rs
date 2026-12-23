//! Step M4l, the landing page: a signed-in person sees a task and, when another account's
//! bundle work came back for it, the "Returned work" section with the landing record the
//! issuer's runner posted (landing page design notes, not in this repository). A person of
//! the task's issuer account confirms or rejects a `held` record here.
//!
//! - `GET /teams/{team}/tasks/{seq}`: the task (team, number, title, state) and the newest
//!   landing record. What the record shows is decided by the API's own rule
//!   (`landing::details_shown`, read through the same `Landings` job as `GET …/landing`): the
//!   issuer's account and the named decider see paths, findings and the reason; everybody
//!   else (the executor's account included) sees the state and the mark counts only. A check's
//!   output is shown (collapsed) only when the API's rule (`checks::output_shown`) shows it.
//! - `POST /landing/decide`: the Confirm and Reject forms (CSRF, origin, the record's
//!   `revision` as a hidden field) run the job of `POST …/landing/{id}/confirm|reject`
//!   ([`crate::board::decide_landing_as_person`]); no rule is repeated here. Confirm also needs
//!   the "I looked at these changes" checkbox (works without JavaScript). Success redirects
//!   back to the task page (POST-redirect-GET); `landing_changed` re-renders the page with the
//!   new record and a plain message.
//!
//! Everything in a record except fixed labels is hostile text. It goes through [`hostile`]
//! (HTML escaping, plus every control, bidirectional, zero-width or other invisible character
//! shown as a visible `[U+XXXX]` code), sits in a monospace block between visible quotes, and
//! is never put in a URL attribute, a style or a script, nor made into a link.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Router};
use serde_json::Value;

use crate::board::{self, BoardError, Job};
use crate::http::AppState;
use crate::pages::{notice, person, posted, signed_in, tag, view_time, Signed};
use crate::strings as s;
use crate::ui::{self, csrf_field, esc, redirect};
use crate::web::{query_map, SignIn};

/// Most paths (marks, or paths outside the allowed ones) listed in full; the rest are counted.
pub const LIST_CAP: usize = 50;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/teams/{team}/tasks/{seq}", get(task_page))
        .route("/landing/decide", post(decide))
}

/// The task page's path (the team name percent-encoded; used for redirects only).
pub fn task_path(team: &str, seq: i64) -> String {
    format!("/teams/{}/tasks/{seq}", ui::url_encode(team))
}

/// Whether a character is shown as a `[U+XXXX]` code instead of itself: control characters,
/// everything the board text rules refuse (bidirectional controls, Unicode tags), and the
/// zero-width, invisible and formatting characters the rules let through (zero-width joiner,
/// variation selectors, soft hyphen, word joiner, byte order mark, Hangul fillers, …). The
/// board text rules run at write time; the page does not rely on them.
pub fn shown_as_code(c: char) -> bool {
    c.is_control()
        || crate::board_text::refused_class(c).is_some()
        // The store's own list of Unicode format characters (U+0600-0605, U+1BCA0-1BCA3, …).
        || board_store::is_format_char(c)
        || matches!(
            c as u32,
            0x00AD
                | 0x034F
                | 0x061C
                | 0x115F
                | 0x1160
                | 0x17B4
                | 0x17B5
                | 0x180B..=0x180F
                | 0x200B..=0x200F
                | 0x2028..=0x202E
                | 0x2060..=0x206F
                | 0x3164
                | 0xFE00..=0xFE0F
                | 0xFEFF
                | 0xFFA0
                | 0xFFF0..=0xFFFB
                | 0xE0000..=0xE0FFF
        )
}

/// Hostile text for HTML element content: escaped like [`esc`], and every character of
/// [`shown_as_code`] shown as `<span class="ctl">[U+XXXX]</span>`. In a `block` (a `<pre>`)
/// newline and tab stay as they are; inline (a path) they are codes too.
pub fn hostile(t: &str, block: bool) -> String {
    let mut out = String::with_capacity(t.len() + 16);
    for c in t.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\n' | '\t' if block => out.push(c),
            c if shown_as_code(c) => {
                out.push_str(&format!("<span class=\"ctl\">[U+{:04X}]</span>", c as u32))
            }
            c => out.push(c),
        }
    }
    out
}

/// A path or other short hostile value: monospace, between visible quotes.
fn quoted(t: &str) -> String {
    format!("“<code class=\"hostile\">{}</code>”", hostile(t, false))
}

/// A longer hostile text (a finding, the reason, check output): a monospace block.
fn block(t: &str) -> String {
    format!("<pre class=\"hostile\">{}</pre>", hostile(t, true))
}

/// The order of a mark kind (most severe first); a kind the page does not know comes just
/// before `dependencies`.
fn kind_rank(kind: &str) -> usize {
    match s::LP_KINDS.iter().position(|(k, _)| *k == kind) {
        Some(i) if kind == "dependencies" => 2 * i + 2,
        Some(i) => 2 * i,
        None => 2 * (s::LP_KINDS.len() - 1) + 1,
    }
}

fn kind_why(kind: &str) -> &'static str {
    s::LP_KINDS
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or(s::LP_KIND_UNKNOWN, |(_, why)| why)
}

fn txt<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn strings(v: &Value) -> Vec<&str> {
    v.as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// What the section needs besides the record.
struct View<'a> {
    /// The session's account is the task's issuer (forms, the runner's name).
    issuer: bool,
    runner_name: Option<String>,
    /// The record's check (the API's view), when it names one this session may read.
    check: Option<Value>,
    csrf: &'a str,
    team: &'a str,
    seq: i64,
}

/// A list of hostile paths, at most `cap` of them, the rest counted.
fn path_list(paths: &[&str], cap: usize, all: usize) -> String {
    let mut out = String::from("<ul class=\"paths\">");
    for p in paths.iter().take(cap) {
        out.push_str(&format!("<li>{}</li>", quoted(p)));
    }
    if paths.len() > cap {
        out.push_str(&format!(
            "<li class=\"muted\">{}</li>",
            esc(&s::lp_more(paths.len() - cap, all))
        ));
    }
    out.push_str("</ul>");
    out
}

/// Marks grouped by kind, most severe kind first, each kind with its fixed sentence. At most
/// [`LIST_CAP`] paths in all are listed; every kind is named with its count.
fn marks_html(marks: &[(String, String)]) -> String {
    let mut by_kind: BTreeMap<(usize, &str), Vec<&str>> = BTreeMap::new();
    for (k, p) in marks {
        by_kind
            .entry((kind_rank(k), k.as_str()))
            .or_default()
            .push(p.as_str());
    }
    let mut out = String::from("<ul class=\"marks\">");
    let mut budget = LIST_CAP;
    for ((_, kind), paths) in &by_kind {
        out.push_str(&format!(
            "<li><strong><code>{}</code></strong> ({}): {}",
            hostile(kind, false),
            paths.len(),
            esc(kind_why(kind))
        ));
        out.push_str(&path_list(paths, budget, paths.len()));
        budget = budget.saturating_sub(paths.len());
        out.push_str("</li>");
    }
    out.push_str("</ul>");
    out
}

/// "agent 1, ci 2" from kinds, ordered like the marks.
fn kind_counts(kinds: &[&str]) -> String {
    let mut by: BTreeMap<(usize, &str), usize> = BTreeMap::new();
    for k in kinds {
        *by.entry((kind_rank(k), k)).or_default() += 1;
    }
    by.iter()
        .map(|((_, k), n)| format!("<code>{}</code> {n}", hostile(k, false)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn state_html(l: &Value) -> String {
    let state = txt(l, "state");
    let mut out = tag(state, matches!(state, "held" | "refused"));
    if l["wasHeld"] == true && state != "held" {
        out.push(' ');
        out.push_str(&tag(s::LP_WAS_HELD, false));
    }
    if l["superseded"] == true {
        out.push(' ');
        out.push_str(&tag(s::LP_SUPERSEDED, true));
    }
    out
}

/// The "Returned work" section for the newest record `l` (`earlier`: older records).
fn returned_work(l: &Value, earlier: usize, v: &View) -> String {
    let state = txt(l, "state");
    let superseded = l["superseded"] == true;
    let mut out = format!(
        "<section class=\"card\" id=\"returned-work\"><h2>{}</h2>\n",
        esc(s::LP_SECTION)
    );
    if l["detailsShown"] != true {
        // The API's rule: states, kinds and counts only.
        let kinds = strings(&l["markKinds"]);
        let counts = if kinds.is_empty() {
            esc(s::LP_NO_MARKS)
        } else {
            format!("{} ({})", kinds.len(), kind_counts(&kinds))
        };
        out.push_str(&format!(
            "<p class=\"muted\">{}</p>\n<dl class=\"facts\"><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd></dl>\n</section>\n",
            esc(s::LP_COUNTS_ONLY),
            esc(s::LP_STATE),
            state_html(l),
            esc(s::LP_MARKS),
            counts,
            esc(s::LP_OUTSIDE),
            l["outsideAllowedCount"].as_u64().unwrap_or(0),
        ));
        return out;
    }
    out.push_str(&format!(
        "<p>{}</p>\n<p class=\"warn\">{}</p>\n",
        esc(s::LP_INTRO),
        esc(s::LP_DATA)
    ));
    if state == "held" && !superseded {
        out.push_str(&format!(
            "<p><strong>{}</strong></p>\n",
            esc(s::LP_HELD_NOTE)
        ));
    }
    if superseded {
        out.push_str(&format!(
            "<p class=\"muted\">{}</p>\n",
            esc(s::LP_SUPERSEDED_NOTE)
        ));
    }
    // Facts.
    let mut facts = format!(
        "<dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd>",
        esc(s::LP_STATE),
        state_html(l),
        esc(s::LP_POSTED),
        view_time(&l["updatedAt"]),
        esc(s::LP_FIRST),
        view_time(&l["createdAt"]),
    );
    if let Some(name) = &v.runner_name {
        facts.push_str(&format!(
            "<dt>{}</dt><dd><code>{}</code></dd>",
            esc(s::LP_POSTED_BY),
            hostile(name, false)
        ));
    }
    facts.push_str(&format!(
        "<dt>{}</dt><dd><code>{}</code></dd><dt>{}</dt><dd><code class=\"hostile\">{}</code></dd>",
        esc(s::LP_RESULT),
        hostile(txt(l, "resultArtifact"), false),
        esc(s::LP_SHA),
        hostile(txt(l, "sha256"), false),
    ));
    if state == "landed" {
        if let Some(b) = l["branch"].as_str() {
            facts.push_str(&format!(
                "<dt>{}</dt><dd>{}</dd>",
                esc(s::LP_BRANCH),
                quoted(b)
            ));
        }
        if let Some(c) = l["commit"].as_str() {
            facts.push_str(&format!(
                "<dt>{}</dt><dd><code class=\"hostile\">{}</code></dd>",
                esc(s::LP_COMMIT),
                hostile(c, false)
            ));
        }
    }
    if l["decidedAt"].is_string() {
        facts.push_str(&format!(
            "<dt>{}</dt><dd>{}</dd>",
            esc(s::LP_DECIDED),
            view_time(&l["decidedAt"])
        ));
    }
    facts.push_str(&format!(
        "<dt>{}</dt><dd>{}</dd>",
        esc(s::LP_REVISION),
        l["revision"].as_i64().unwrap_or(0)
    ));
    out.push_str(&format!("<dl class=\"facts\">{facts}</dl>\n"));
    // Marks.
    let marks: Vec<(String, String)> = l["marks"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|m| (txt(m, "kind").to_string(), txt(m, "path").to_string()))
                .collect()
        })
        .unwrap_or_default();
    out.push_str(&format!(
        "<h3>{} ({})</h3>\n",
        esc(s::LP_MARKS),
        marks.len()
    ));
    if marks.is_empty() {
        out.push_str(&format!("<p class=\"muted\">{}</p>\n", esc(s::LP_NO_MARKS)));
    } else {
        out.push_str(&format!(
            "<p class=\"muted\">{}</p>\n{}\n",
            esc(s::LP_MARKS_NOTE),
            marks_html(&marks)
        ));
    }
    // Outside the allowed paths.
    let outside = strings(&l["outsideAllowed"]);
    out.push_str(&format!(
        "<h3>{} ({})</h3>\n",
        esc(s::LP_OUTSIDE),
        outside.len()
    ));
    if outside.is_empty() {
        out.push_str(&format!(
            "<p class=\"muted\">{}</p>\n",
            esc(s::LP_NO_OUTSIDE)
        ));
    } else {
        out.push_str(&path_list(&outside, LIST_CAP, outside.len()));
        out.push('\n');
    }
    // Review.
    out.push_str(&format!("<h3>{}</h3>\n", esc(s::LP_REVIEW)));
    match l["verdict"].as_str() {
        None => out.push_str(&format!(
            "<p class=\"muted\">{}</p>\n",
            esc(s::LP_NO_REVIEW)
        )),
        Some(verdict) => {
            out.push_str(&format!(
                "<p>{}: {}</p>\n",
                esc(s::LP_VERDICT),
                tag(verdict, verdict != "pass")
            ));
            let findings = strings(&l["findings"]);
            if findings.is_empty() {
                out.push_str(&format!(
                    "<p class=\"muted\">{}</p>\n",
                    esc(s::LP_NO_FINDINGS)
                ));
            } else {
                out.push_str("<ol class=\"findings\">");
                for f in &findings {
                    out.push_str(&format!("<li>{}</li>", block(f)));
                }
                out.push_str("</ol>\n");
            }
        }
    }
    // Reason.
    if let Some(r) = l["reason"].as_str() {
        out.push_str(&format!("<h3>{}</h3>\n{}\n", esc(s::LP_REASON), block(r)));
    }
    // Checks.
    out.push_str(&format!("<h3>{}</h3>\n", esc(s::LP_CHECKS)));
    match l["checks"]["state"].as_str() {
        None => out.push_str(&format!(
            "<p class=\"muted\">{}</p>\n",
            esc(s::LP_NO_CHECKS)
        )),
        Some(cs) => {
            let id = l["checks"]["checkId"]
                .as_i64()
                .map(|k| format!(" <code>{}</code>", k))
                .unwrap_or_default();
            out.push_str(&format!(
                "<p>{}{id}: {}</p>\n",
                esc(s::LP_CHECK),
                tag(cs, cs != "passed")
            ));
            let output = v
                .check
                .as_ref()
                .filter(|c| c["outputShown"] == true)
                .and_then(|c| c["output"].as_str().map(|o| (o, c["truncated"] == true)));
            if let Some((o, cut)) = output {
                let cut = if cut {
                    format!("<p class=\"muted\">{}</p>", esc(s::LP_CHECK_TRUNCATED))
                } else {
                    String::new()
                };
                out.push_str(&format!(
                    "<details><summary>{}</summary>{cut}{}</details>\n",
                    esc(s::LP_CHECK_OUTPUT),
                    block(o)
                ));
            }
        }
    }
    if earlier > 0 {
        out.push_str(&format!(
            "<p class=\"muted\">{}</p>\n",
            esc(&s::lp_earlier(earlier))
        ));
    }
    // The forms: a person of the issuer's account, a record that is still current. A held
    // record gets Confirm and Reject; a confirmed one (not landed yet) only Reject, which takes
    // the confirmation back (the JSON route allows it).
    if v.issuer && matches!(state, "held" | "confirmed") && !superseded {
        let hidden = |decision: &str| {
            format!(
                "{}<input type=\"hidden\" name=\"team\" value=\"{}\"><input type=\"hidden\" name=\"seq\" value=\"{}\"><input type=\"hidden\" name=\"landing\" value=\"{}\"><input type=\"hidden\" name=\"revision\" value=\"{}\"><input type=\"hidden\" name=\"decision\" value=\"{decision}\">",
                csrf_field(v.csrf),
                esc(v.team),
                v.seq,
                l["id"].as_i64().unwrap_or(0),
                l["revision"].as_i64().unwrap_or(0),
            )
        };
        let confirm_form = if state == "held" {
            format!(
                "<form method=\"post\" action=\"/landing/decide\" class=\"stack\">{}<p class=\"warn\">{}</p><label class=\"check\"><input type=\"checkbox\" name=\"looked\" value=\"yes\" required> {}</label><div class=\"buttons\"><button type=\"submit\" class=\"danger\">{}</button></div></form>\n",
                hidden("confirm"),
                esc(s::LP_CONFIRM_WARN),
                esc(s::LP_LOOKED),
                esc(s::LP_CONFIRM),
            )
        } else {
            String::new()
        };
        out.push_str(&format!(
            "<div class=\"decide\">{confirm_form}<form method=\"post\" action=\"/landing/decide\" class=\"stack\">{}<p>{}</p><div class=\"buttons\"><button type=\"submit\" class=\"plain\">{}</button></div></form></div>\n",
            hidden("reject"),
            esc(if state == "held" {
                s::LP_REJECT_NOTE
            } else {
                s::LP_REJECT_CONFIRMED_NOTE
            }),
            esc(s::LP_REJECT),
        ));
    }
    out.push_str("</section>\n");
    out
}

/// A board refusal as a page (its status and the API's plain message, escaped).
fn refusal(me: &Signed, e: BoardError) -> Response {
    let (status, body) = e.answer();
    let msg = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(String::from))
        .unwrap_or_default();
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    me.error(status, s::T_TASK, "", &msg)
}

/// The API error code of a refusal (`landing_changed`, …).
fn code_of(e: &BoardError) -> (StatusCode, String, String) {
    let (status, body) = e.answer();
    let v = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        txt(&v, "error").to_string(),
        txt(&v, "message").to_string(),
    )
}

/// A message above the page (plain text, escaped).
enum Note<'a> {
    /// A refusal.
    Error(&'a str),
    /// `landing_changed` on this record: worded from the state it has now.
    Changed(i64),
    /// `?done=confirmed|rejected` (true: confirmed): shown only when the newest record's state
    /// agrees, so a crafted link cannot put "Rejected" above a held record.
    Done(bool),
}

/// The task page, read as the signed-in person.
async fn render(
    st: &AppState,
    me: &Signed,
    headers: &HeaderMap,
    team: &str,
    seq: i64,
    note: Option<Note<'_>>,
    status: StatusCode,
) -> Response {
    let caller = person(me, headers);
    let show = Job::TaskShow {
        team: team.to_string(),
        seq,
        history: false,
        stale: None,
    };
    let task = match board::read_as_person(st, &caller, &show).await {
        Ok(v) => v["task"].clone(),
        Err(e) => return refusal(me, e),
    };
    let landings = Job::Landings {
        team: team.to_string(),
        seq,
    };
    let list = match board::read_as_person(st, &caller, &landings).await {
        Ok(v) => v["landings"].as_array().cloned().unwrap_or_default(),
        Err(e) => return refusal(me, e),
    };
    let error = |t: &str| format!("<p class=\"error\" role=\"alert\">{}</p>\n", esc(t));
    let newest_state = list.first().map(|l| txt(l, "state")).unwrap_or("");
    let mut body = match note {
        Some(Note::Error(t)) => error(t),
        Some(Note::Changed(id)) => {
            let now = list
                .iter()
                .find(|l| l["id"].as_i64() == Some(id))
                .map(|l| txt(l, "state"))
                .unwrap_or("");
            error(&s::lp_changed(now))
        }
        Some(Note::Done(true)) if matches!(newest_state, "confirmed" | "landed") => {
            notice(Some(s::LP_DONE_CONFIRMED))
        }
        Some(Note::Done(false)) if newest_state == "refused" => notice(Some(s::LP_DONE_REJECTED)),
        _ => String::new(),
    };
    body.push_str(&format!(
        "<section class=\"card\"><dl class=\"facts\"><dt>{}</dt><dd><code>{}</code></dd><dt>{}</dt><dd>#{seq}</dd><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd></dl></section>\n",
        esc(s::LP_TEAM),
        hostile(team, false),
        esc(s::LP_TASK),
        esc(s::LP_TITLE),
        hostile(txt(&task, "title"), false),
        esc(s::LP_STATE),
        tag(txt(&task, "state"), false),
    ));
    if let Some(l) = list.first() {
        let issuer = task["issuer"].as_str() == Some(me.live.account.uid.to_string().as_str());
        let shown = l["detailsShown"] == true;
        let runner_name = if issuer && shown {
            match posted_by(st, l["id"].as_i64().unwrap_or(0)).await {
                Ok(n) => n,
                Err(e) => return crate::web::unavailable(st, e),
            }
        } else {
            None
        };
        let check = match l["checks"]["checkId"].as_i64() {
            Some(k) if shown => {
                let job = Job::Checks {
                    team: team.to_string(),
                    seq,
                    check: Some(k),
                };
                board::read_as_person(st, &caller, &job)
                    .await
                    .ok()
                    .map(|v| v["check"].clone())
            }
            _ => None,
        };
        let view = View {
            issuer,
            runner_name,
            check,
            csrf: &me.csrf,
            team,
            seq,
        };
        body.push_str(&returned_work(l, list.len() - 1, &view));
    }
    me.page(status, s::T_TASK, "", &body)
}

/// The name of the issuer's computer that last posted the record.
async fn posted_by(st: &AppState, landing: i64) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(&st.db.s(
        "SELECT r.name FROM @@.task_landings l JOIN @@.runners r ON r.uid = l.posted_by_runner
         WHERE l.id = $1",
    ))
    .bind(landing)
    .fetch_optional(&st.db.pool)
    .await
}

fn positive(v: Option<&String>) -> Option<i64> {
    v.and_then(|x| x.trim().parse::<i64>().ok())
        .filter(|n| *n >= 1)
}

async fn task_page(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Path((team, seq)): Path<(String, String)>,
    RawQuery(q): RawQuery,
    headers: HeaderMap,
) -> Response {
    let here = format!(
        "/teams/{}/tasks/{}",
        ui::url_encode(&team),
        ui::url_encode(&seq)
    );
    let me = match signed_in(&st, &si, &headers, &here).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    // A suspended account reads nothing here, as the API refuses a suspended session.
    if let Err(r) = me.active(s::T_TASK, "") {
        return r;
    }
    let Some(seq) = positive(Some(&seq)) else {
        return me.error(StatusCode::NOT_FOUND, s::T_TASK, "", s::LP_NO_TASK);
    };
    let done = match query_map(q).get("done").map(String::as_str) {
        Some("confirmed") => Some(Note::Done(true)),
        Some("rejected") => Some(Note::Done(false)),
        _ => None,
    };
    render(&st, &me, &headers, &team, seq, done, StatusCode::OK).await
}

/// The Confirm and Reject forms.
async fn decide(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (me, form) = match posted(&st, &si, &headers, &body).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if let Err(r) = me.active(s::T_TASK, "") {
        return r;
    }
    let team = form.get("team").cloned().unwrap_or_default();
    let confirm = match form.get("decision").map(String::as_str) {
        Some("confirm") => Some(true),
        Some("reject") => Some(false),
        _ => None,
    };
    let (Some(confirm), Some(seq), Some(landing), false) = (
        confirm,
        positive(form.get("seq")),
        positive(form.get("landing")),
        team.is_empty(),
    ) else {
        return me.error(StatusCode::BAD_REQUEST, s::T_TASK, "", s::LP_BAD_FORM);
    };
    if confirm && form.get("looked").map(String::as_str) != Some("yes") {
        return render(
            &st,
            &me,
            &headers,
            &team,
            seq,
            Some(Note::Error(s::LP_NEED_LOOKED)),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    }
    let revision = form
        .get("revision")
        .and_then(|r| r.trim().parse::<i64>().ok());
    let caller = person(&me, &headers);
    let done = board::decide_landing_as_person(
        &st,
        &caller,
        team.clone(),
        seq,
        landing,
        confirm,
        revision,
    )
    .await;
    match done {
        Ok(_) => redirect(
            &format!(
                "{}?done={}",
                task_path(&team, seq),
                if confirm { "confirmed" } else { "rejected" }
            ),
            vec![],
        ),
        Err(e) => {
            let (status, code, msg) = code_of(&e);
            let note = if code == "landing_changed" {
                Note::Changed(landing)
            } else {
                Note::Error(&msg)
            };
            render(&st, &me, &headers, &team, seq, Some(note), status).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_text_is_escaped_and_invisible_characters_become_codes() {
        assert_eq!(
            hostile("\"><img src=x onerror=alert(1)>", false),
            "&quot;&gt;&lt;img src=x onerror=alert(1)&gt;"
        );
        assert_eq!(
            hostile("a\u{202E}b\u{200B}c\u{0007}", false),
            "a<span class=\"ctl\">[U+202E]</span>b<span class=\"ctl\">[U+200B]</span>c<span class=\"ctl\">[U+0007]</span>"
        );
        assert_eq!(hostile("x\ny\tz", true), "x\ny\tz");
        assert_eq!(
            hostile("x\ny", false),
            "x<span class=\"ctl\">[U+000A]</span>y"
        );
        assert_eq!(hostile("한글 ok", false), "한글 ok");
        // The store's format characters too: this name reads as src/main.rs otherwise.
        assert_eq!(
            hostile("src/ma\u{1BCA0}in.rs", false),
            "src/ma<span class=\"ctl\">[U+1BCA0]</span>in.rs"
        );
        for c in [
            '\u{0600}',
            '\u{06DD}',
            '\u{0890}',
            '\u{110BD}',
            '\u{13430}',
            '\u{1D173}',
        ] {
            assert!(shown_as_code(c), "{c:?}");
        }
        for c in ['\u{2066}', '\u{E0041}', '\u{FEFF}', '\u{00AD}', '\u{2060}'] {
            assert!(shown_as_code(c), "{c:?}");
        }
    }

    #[test]
    fn mark_kinds_are_ordered_by_severity_with_unknown_kinds_before_dependencies() {
        let mut kinds = vec![
            "dependencies",
            "weird",
            "ci",
            "link",
            "agent",
            "odd-path",
            "tool-settings",
        ];
        kinds.sort_by_key(|k| kind_rank(k));
        assert_eq!(
            kinds,
            [
                "agent",
                "ci",
                "tool-settings",
                "link",
                "odd-path",
                "weird",
                "dependencies"
            ]
        );
        assert_eq!(kind_why("weird"), s::LP_KIND_UNKNOWN);
    }

    #[test]
    fn long_lists_are_capped_and_counted() {
        let marks: Vec<(String, String)> = (0..LIST_CAP + 7)
            .map(|i| ("dependencies".to_string(), format!("p{i}/Cargo.toml")))
            .chain([("ci".to_string(), ".github/w.yml".to_string())])
            .collect();
        let h = marks_html(&marks);
        // CI first, then dependencies up to the cap, and the rest counted.
        assert!(h.find(".github/w.yml").unwrap() < h.find("p0/Cargo.toml").unwrap());
        assert!(h.contains(&format!("p{}/Cargo.toml", LIST_CAP - 2)));
        assert!(!h.contains(&format!("p{}/Cargo.toml", LIST_CAP - 1)));
        assert!(h.contains(&esc(&s::lp_more(8, LIST_CAP + 7))), "{h}");
    }
}
