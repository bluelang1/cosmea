//! Stage M3c: the supervision lease of a task and the decider's force-release, inside the
//! request's one transaction (`board::once`). Rules (who may take, the holder-only decisions,
//! the orphan fallback, what counts as lead activity): stage M3c design notes (not in this
//! repository).
//!
//! - **Supervise** (`take | renew | release`): only an account the task's decider rule makes
//!   eligible to decide it takes the lease (never the account that did the work), and only
//!   while no lease is held; a take raises `supervisor_epoch`. Renew and release need the
//!   holder and the current epoch; an admin may lift another account's lease. The lease runs
//!   for `supervise_lease_secs` on the database clock; an expired lease is simply free.
//! - **Force-release**: the decider (or the supervision holder) ends the task's open attempt
//!   with `force_released` through the store's own `release`, as the holder
//!   ([`board::release_as_holder`]), and the task is open again. It never counts as a failure.
//!
//! Lock order as everywhere (M3a): the team row first, then the task row (the store's write),
//! then Barycenter's rows (attempt, meta), then the account row (lead activity).

use board_store::model::MAX_REASON_CHARS;
use board_store::pg::PgConnection;
use board_store::{Actor, StoreError};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::board::{self, db_err, Audit, BoardError, Who};
use crate::board_meta::{self as meta, Granted, Held};
use crate::clock;
use crate::db::Db;

/// What a supervise request does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Take,
    Renew,
    Release,
}

impl Action {
    pub fn parse(raw: &str) -> Result<Action, String> {
        match raw.trim() {
            "take" => Ok(Action::Take),
            "renew" => Ok(Action::Renew),
            "release" => Ok(Action::Release),
            other => Err(format!(
                "invalid action: {} (take|renew|release)",
                other.chars().take(40).collect::<String>().escape_debug()
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Action::Take => "take",
            Action::Renew => "renew",
            Action::Release => "release",
        }
    }
}

fn not_found(team: &str, seq: i64) -> BoardError {
    BoardError::Store(StoreError::NotFound(format!(
        "no task #{seq} in team {team}"
    )))
}

fn conflict(m: String) -> BoardError {
    BoardError::Store(StoreError::Conflict(m))
}

/// The team row (locked) and the task as the rules see it now.
pub(crate) async fn locked_target(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    team: &str,
    seq: i64,
) -> Result<(String, meta::Target), BoardError> {
    let Some(team_uid) = meta::lock_team(db, c, team).await? else {
        return Err(not_found(team, seq));
    };
    let Some(t) = meta::load_target(db, c, &team_uid, seq, ctx.now).await? else {
        return Err(not_found(team, seq));
    };
    // Lock order team row (above), task row, then Barycenter's rows: the task row is locked
    // before the meta row is written, as every store write does.
    sqlx::query(&db.s("SELECT 1 FROM @@.tasks WHERE id = $1 FOR UPDATE"))
        .bind(&t.uid)
        .execute(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
    Ok((team_uid, t))
}

/// The task as every answer shows it (the store's view, Barycenter's fields); leases the read
/// expired end here and go to `expired`.
pub(crate) async fn shown(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    sctx: &board_store::Ctx,
    team: &str,
    seq: i64,
) -> Result<Value, BoardError> {
    let ops = &db.board;
    let mut v = board_store::atomically!(&mut *c, |c| ops
        .task_show(c, team, seq, false, None, sctx))
    .await?;
    meta::after_read(db, c, ctx, &mut v).await?;
    meta::decorate_tasks(db, c, &mut v, ctx.now).await?;
    Ok(v)
}

fn lease_json(account: Uuid, name: &str, epoch: i64, until: Option<DateTime<Utc>>) -> Value {
    json!({
        "account": account.to_string(),
        "name": name,
        "epoch": epoch,
        "until": until.map(|u| clock::rfc3339_us(&u)),
    })
}

/// `POST /v1/teams/{team}/tasks/{seq}/supervise` (module notes). The answer: `action`
/// (`supervise`), `supervise` (the verb), `supervisorEpoch`, `until` (null after a release),
/// `supervisor` (the lease acted on: `{account, name, epoch, until}`), `lifted` (release by an
/// admin of another account's lease), `task`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn supervise(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    sctx: &board_store::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
    action: Action,
    epoch: Option<i64>,
) -> Result<(Value, Option<Audit>), BoardError> {
    let (_, mut t) = locked_target(db, c, ctx, team, seq).await?;
    let n = t.seq;
    let me = who.account;
    let my_name = who.actor.name.clone().unwrap_or_default();
    let verb = "decide";
    let need_epoch = || {
        epoch.ok_or_else(|| {
            BoardError::invalid(format!(
                "{} needs the supervisorEpoch your take returned",
                action.as_str()
            ))
        })
    };
    let mut granted = Granted::default();
    let mut lifted = false;
    let mut preempted = false;
    meta::ensure_meta(db, c, &t.uid).await?;
    // A live lease whose holder can no longer take it (the decider changed, the issuer came
    // back, the holder does the work) is void: it ends here and binds nobody.
    let mut lease_ended = None;
    if meta::holder_ineligible(&t) {
        lease_ended = meta::end_lease(db, c, &t.uid, ctx.now, "not_eligible").await?;
        t.supervisor = None;
    }
    let lease = chrono::Duration::from_std(db.supervise_lease).unwrap_or_default();
    let cap = chrono::Duration::from_std(db.supervise_hold_max).unwrap_or_default();
    let limit_reached = |until_cap: DateTime<Utc>| {
        conflict(format!(
            "#{n}: hold limit reached: you have supervised it for the longest one hold may last ({} s); others may take it now, you again after {}",
            cap.num_seconds(),
            clock::rfc3339_us(&(until_cap + lease))
        ))
    };
    let (lease_v, new_epoch, until) = match action {
        Action::Take => {
            if matches!(t.state.as_str(), "done" | "failed" | "cancelled") {
                return Err(conflict(format!(
                    "#{n} is {}: there is nothing to supervise",
                    t.state
                )));
            }
            granted = meta::judge_review(&t, me, "supervise", who.lead_channel)?;
            if let Some(s) = &t.supervisor {
                if s.account == me {
                    return Err(conflict(format!(
                        "#{n}: you already supervise it (supervisorEpoch {}): renew or release it",
                        s.epoch
                    )));
                }
                // The decider by right pre-empts a lease taken through the orphan fallback.
                if !(s.fallback && t.is_decider(me)) {
                    return Err(meta::supervised_by_other(n, s, verb).into());
                }
                lease_ended = meta::end_lease(db, c, &t.uid, ctx.now, "preempted").await?;
                preempted = true;
            }
            // The hold limit: a take by the account whose hold ended less than one lease
            // length ago continues that hold (releasing and taking again starts nothing new);
            // a hold that ran its full length waits one lease length.
            let taken_at = match &t.last_lease {
                Some((holder, end, start)) if *holder == me && *end + lease > ctx.now => {
                    start.unwrap_or(ctx.now)
                }
                _ => ctx.now,
            };
            let until = (ctx.now + lease).min(taken_at + cap);
            if until <= ctx.now {
                return Err(limit_reached(taken_at + cap));
            }
            let e: i64 = sqlx::query_scalar(&db.s(
                "UPDATE @@.task_meta SET supervisor_uid = $2, supervisor_lease_until = $3,
                   supervisor_epoch = supervisor_epoch + 1, supervisor_taken_at = $4,
                   supervisor_by_fallback = $5,
                   review_claimed_at = CASE WHEN $6 THEN $7 ELSE review_claimed_at END
                 WHERE task_uid = $1 RETURNING supervisor_epoch",
            ))
            .bind(&t.uid)
            .bind(me)
            .bind(until)
            .bind(taken_at)
            .bind(granted.orphan)
            .bind(t.state == "review")
            .bind(ctx.now)
            .fetch_one(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
            (lease_json(me, &my_name, e, Some(until)), e, Some(until))
        }
        Action::Renew => {
            let e = need_epoch()?;
            // The lease only excludes others: the holder still needs the right itself.
            granted = meta::judge_review(&t, me, "supervise", who.lead_channel)?;
            let s = match &t.supervisor {
                Some(s) if s.account != me => {
                    return Err(meta::supervised_by_other(n, s, verb).into())
                }
                Some(s) if s.epoch == e => s.clone(),
                held => return Err(meta::supervision_lost(n, e, held.as_ref()).into()),
            };
            let taken_at = s.taken_at.unwrap_or(ctx.now);
            let until = (ctx.now + lease).min(taken_at + cap);
            // At the limit already (or past it): nothing to extend.
            if until <= ctx.now || s.until >= taken_at + cap {
                return Err(limit_reached(taken_at + cap));
            }
            sqlx::query(&db.s(
                "UPDATE @@.task_meta SET supervisor_lease_until = $2, supervisor_taken_at = $3 WHERE task_uid = $1",
            ))
            .bind(&t.uid)
            .bind(until)
            .bind(taken_at)
            .execute(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
            (lease_json(me, &my_name, e, Some(until)), e, Some(until))
        }
        Action::Release => {
            let s = match &t.supervisor {
                Some(s) if s.account != me => {
                    if !who.admin {
                        return Err(meta::supervised_by_other(n, s, verb).into());
                    }
                    lifted = true;
                    s
                }
                Some(s) => s,
                None => {
                    let e = if who.admin {
                        epoch
                    } else {
                        Some(need_epoch()?)
                    };
                    return Err(match e {
                        Some(e) => meta::supervision_lost(n, e, None).into(),
                        None => conflict(format!("#{n} is not supervised: nothing to release")),
                    });
                }
            };
            let e = if who.admin {
                epoch
            } else {
                Some(need_epoch()?)
            };
            if let Some(e) = e.filter(|e| *e != s.epoch) {
                return Err(meta::supervision_lost(n, e, Some(s)).into());
            }
            // The lease ends now; the row keeps its holder and hold start for the hold
            // limit (a lease is live only while its end is in the future).
            sqlx::query(
                &db.s("UPDATE @@.task_meta SET supervisor_lease_until = $2 WHERE task_uid = $1"),
            )
            .bind(&t.uid)
            .bind(ctx.now)
            .execute(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
            (
                lease_json(s.account, &s.name, s.epoch, Some(s.until)),
                s.epoch,
                None,
            )
        }
    };
    let mut v = shown(db, c, ctx, sctx, team, n).await?;
    v["action"] = json!("supervise");
    v["supervise"] = json!(action.as_str());
    v["supervisorEpoch"] = json!(new_epoch);
    v["until"] = json!(until.map(|u| clock::rfc3339_us(&u)));
    v["supervisor"] = lease_v;
    meta::note_lease_ended(&mut v, lease_ended);
    if action == Action::Release {
        v["lifted"] = json!(lifted);
    }
    if granted.orphan {
        board::note_orphan(db, c, ctx, &t, "supervise", &mut v).await?;
    }
    let mut detail =
        json!({ "team": team, "task": n, "action": action.as_str(), "epoch": new_epoch });
    if lifted {
        detail["lifted"] = json!(true);
    }
    if preempted {
        detail["supervisionPreempted"] = json!(true);
    }
    if granted.fallback {
        detail["deciderFallback"] = json!("decider_is_worker");
    }
    if granted.orphan {
        detail["deciderFallback"] = json!("issuer_silent");
    }
    if granted.self_decided {
        detail["selfDecided"] = json!(true);
    }
    let audit = Audit {
        action: "board.task.supervise".into(),
        target: format!("task:{team}#{n}"),
        detail,
    };
    Ok((v, Some(audit)))
}

/// The open attempt of the task's current epoch and what releasing it as the holder needs:
/// (held, runner, account, nickname, runner name).
type OpenAttempt = (Held, Uuid, Uuid, String, String);

async fn open_attempt(
    db: &Db,
    c: &mut PgConnection,
    team: &str,
    t: &meta::Target,
) -> Result<Option<OpenAttempt>, BoardError> {
    let row: Option<(i64, Uuid, Uuid, String, String)> = sqlx::query_as(&db.s(
        "SELECT x.id, x.runner_uid, x.account_uid, a.nickname, r.name FROM @@.task_attempts x
           JOIN @@.accounts a ON a.uid = x.account_uid
           JOIN @@.runners r ON r.uid = x.runner_uid
         WHERE x.task_uid = $1 AND x.lease_epoch = $2 AND x.ended_at IS NULL",
    ))
    .bind(&t.uid)
    .bind(t.lease_epoch)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(row.map(|(id, runner, account, nick, rname)| {
        (
            Held {
                task_uid: t.uid.clone(),
                team: team.to_string(),
                seq: t.seq,
                epoch: t.lease_epoch,
                attempt: id,
            },
            runner,
            account,
            nick,
            rname,
        )
    }))
}

/// `POST /v1/teams/{team}/tasks/{seq}/force-release` (module notes). The answer: `action`
/// (`force-release`), `from`, `to` (`open`), `released` (false when the lease had already
/// run out and the read expired it), `leaseEpoch` and `attempt` of the ended attempt, `task`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn force_release(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    sctx: &board_store::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
    reason: Option<&str>,
    epoch: Option<i64>,
) -> Result<(Value, Option<Audit>), BoardError> {
    let (team_uid, mut t) = locked_target(db, c, ctx, team, seq).await?;
    let n = t.seq;
    let me = who.account;
    let from = t.state.clone();
    let held = |t: &meta::Target| matches!(t.state.as_str(), "claimed" | "blocked");
    // The rights first: a refusal writes nothing.
    if !held(&t) {
        return Err(conflict(format!(
            "#{n} is {}: it is not held, there is nothing to release",
            t.state
        )));
    }
    // A void lease (its holder can no longer decide) ends and binds nobody; a live one
    // excludes everybody else (the decider by right pre-empts one taken through the orphan
    // fallback). The lease never grants: the caller needs the right itself.
    let mut lease_ended = None;
    if meta::holder_ineligible(&t) {
        lease_ended = meta::end_lease(db, c, &t.uid, ctx.now, "not_eligible").await?;
        t.supervisor = None;
    }
    let preempt = meta::supervision_gate(&t, me, epoch, "force-release")?;
    let granted = meta::judge_force_release(&t, me)?;
    let by = if t.supervisor.as_ref().is_some_and(|s| s.account == me) {
        "supervisor"
    } else {
        "decider"
    };
    let preempted = preempt.is_some();
    if preempted {
        lease_ended = meta::end_lease(db, c, &t.uid, ctx.now, "preempted").await?;
    }
    // A lease that has already run out is the store's expiry's: expire it the way a reader
    // does (it ends as `lease_ran_out`), and answer with the open task.
    let mut expired = Vec::new();
    let mut discarded = Vec::new();
    if t.lease_until.is_some_and(|u| u < sctx.now) {
        board::expire_first(db, c, ctx, sctx, team, &mut expired, &mut discarded).await?;
        if let Some(again) = meta::load_target(db, c, &team_uid, n, ctx.now).await? {
            t = again;
        }
    }
    let mut out =
        json!({ "action": "force-release", "from": from, "to": t.state, "released": false });
    let mut detail = json!({ "team": team, "task": n, "by": by });
    if preempted {
        detail["supervisionPreempted"] = json!(true);
    }
    if held(&t) {
        let Some((h, runner, account, nick, rname)) = open_attempt(db, c, team, &t).await? else {
            return Err(conflict(format!(
                "#{n} has no open attempt to end (it was claimed before attempts were recorded): wait for its lease to run out"
            )));
        };
        let actor = Actor {
            id: account.to_string(),
            name: Some(nick),
            cli: None,
            host: Some(rname),
            root: false,
            human: false,
        };
        let by_name = who.actor.name.clone().unwrap_or_default();
        let mut note = format!("force_released by {by_name}");
        if let Some(r) = reason.map(str::trim).filter(|r| !r.is_empty()) {
            note.push_str(": ");
            note.push_str(r);
        }
        if granted.orphan {
            note = meta::orphan_note(Some(&note), db.orphan_after);
        }
        let note: String = note.chars().take(MAX_REASON_CHARS).collect();
        let r = board::release_as_holder(
            db,
            c,
            ctx,
            &h,
            &actor,
            &runner.to_string(),
            "force_released",
            &note,
        )
        .await?;
        expired.extend(r.expired);
        discarded.extend(r.discarded);
        if !r.released {
            return Err(conflict(format!(
                "#{n} could not be released: the store no longer holds it through its runner"
            )));
        }
        out["released"] = json!(true);
        out["to"] = json!("open");
        out["leaseEpoch"] = json!(h.epoch);
        out["attempt"] = json!(h.attempt);
        detail["leaseEpoch"] = json!(h.epoch);
        detail["attempt"] = json!(h.attempt);
        detail["worker"] = json!(account.to_string());
        detail["runner"] = json!(runner.to_string());
    }
    let mut v = shown(db, c, ctx, sctx, team, n).await?;
    if let Some(e) = v.get("expired").and_then(Value::as_array) {
        expired.extend(e.iter().cloned());
    }
    out["task"] = v["task"].take();
    out["expired"] = json!(expired);
    meta::note_discarded(&mut out, discarded);
    if let Some(d) = v.get("discarded").and_then(Value::as_array) {
        meta::note_discarded(&mut out, d.clone());
    }
    meta::note_lease_ended(&mut out, lease_ended);
    // Only a release through the fallback is a fallback decision (an expired lease was
    // released by nobody).
    if granted.orphan && out["released"] == json!(true) {
        board::note_orphan(db, c, ctx, &t, "force-release", &mut out).await?;
        detail["deciderFallback"] = json!("issuer_silent");
    }
    let audit = Audit {
        action: "board.task.force_release".into(),
        target: format!("task:{team}#{n}"),
        detail,
    };
    Ok((out, Some(audit)))
}
