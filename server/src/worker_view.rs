//! Piece O (M4g follow-up): who sees which account worked on a task.
//!
//! The score pages hide a suspended or revoked account from other members. This module applies
//! the same rule ([`dashboard::hidden_accounts`], read in the request, never cached) to the
//! board: in everything the board says about a task, an account that worked on it and is
//! suspended or revoked now is not named. States, times, token totals and texts stay; the
//! identifying fields are JSON `null` with their keys present.
//!
//! Full fields go to the worker account itself, the task's issuer account and an active admin
//! ([`accounts::check_active_admin`]).
//!
//! What a task says about its issuer (`issuer`, `createdBy`, `origin`) is not about its worker
//! and is left alone. An account below the score pages' minimum is not hidden here (every
//! member reads every team).
//!
//! The same rule covers what a masked field could be recovered from: the author filters of the
//! posts ([`author_filter`]) and the texts of refusals ([`refusal`]).

use std::collections::{HashMap, HashSet};

use board_store::pg::PgConnection;
use board_store::{ReadQuery, StoreError};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::accounts;
use crate::board::{db_err, BOARD_HOST};
use crate::clock;
use crate::dashboard;
use crate::db::Db;

/// An account named in connection with task `team#seq`.
pub(crate) struct Named {
    pub team: String,
    pub seq: i64,
    pub account: Uuid,
    /// The place names the task's worker by its meaning (its holder, an attempt's account).
    /// Otherwise (an event's actor, a post's author) the account counts only when it held an
    /// attempt of the task.
    pub worker: bool,
}

/// Whether `viewer` is an active admin now.
pub(crate) async fn is_active_admin(
    db: &Db,
    c: &mut PgConnection,
    viewer: Uuid,
) -> Result<bool, StoreError> {
    let row = sqlx::query(&db.s(&format!(
        "SELECT {} FROM @@.accounts a WHERE a.uid = $1",
        accounts::account_cols("a")
    )))
    .bind(viewer)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let Some(row) = row else { return Ok(false) };
    let a = accounts::account_from(&row).map_err(|e| db_err(db, e))?;
    let now = clock::db_now(c).await.map_err(|e| db_err(db, e))?;
    Ok(accounts::check_active_admin(&a, now).is_ok())
}

/// A task's issuer account and which of the asked accounts worked on it.
struct TaskFacts {
    issuer: Option<String>,
    workers: HashSet<Uuid>,
}

/// For each of `names`: whether it must not be shown to `viewer`. A task that cannot be read
/// any more hides its suspended or revoked accounts.
pub(crate) async fn hidden_from(
    db: &Db,
    c: &mut PgConnection,
    viewer: Uuid,
    names: &[Named],
) -> Result<Vec<bool>, StoreError> {
    let nobody = || vec![false; names.len()];
    let others: HashSet<Uuid> = names
        .iter()
        .map(|n| n.account)
        .filter(|a| *a != viewer)
        .collect();
    if others.is_empty() {
        return Ok(nobody());
    }
    let others: Vec<Uuid> = others.into_iter().collect();
    let hidden = dashboard::hidden_accounts(db, c, &others).await?;
    if hidden.is_empty() || is_active_admin(db, c, viewer).await? {
        return Ok(nobody());
    }
    let asked: HashSet<(&str, i64)> = names
        .iter()
        .filter(|n| hidden.contains(&n.account))
        .map(|n| (n.team.as_str(), n.seq))
        .collect();
    let (teams, seqs): (Vec<&str>, Vec<i64>) = asked.into_iter().unzip();
    let accounts: Vec<Uuid> = hidden.iter().copied().collect();
    // The issuer as the task shows it: its meta row's, or (a task without one) its creator.
    type FactRow = (String, i64, Option<String>, Vec<Uuid>);
    let rows: Vec<FactRow> = sqlx::query_as(&db.s("SELECT tm.team, t.seq,
           CASE WHEN m.task_uid IS NULL THEN t.created_by_id ELSE m.issuer_account_uid::text END,
           ARRAY(SELECT h.uid FROM unnest($4::uuid[]) AS h(uid)
                 WHERE t.owner_id = h.uid::text
                    OR EXISTS (SELECT 1 FROM @@.task_attempts x
                               WHERE x.task_uid = t.id AND x.account_uid = h.uid))
         FROM unnest($1::text[], $2::bigint[]) AS u(team, seq)
         JOIN @@.teams tm ON tm.team = u.team AND tm.home_host = $3
         JOIN @@.tasks t ON t.team_uid = tm.uid AND t.seq = u.seq
         LEFT JOIN @@.task_meta m ON m.task_uid = t.id"))
    .bind(&teams)
    .bind(&seqs)
    .bind(BOARD_HOST)
    .bind(&accounts)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let mut facts: HashMap<(String, i64), Vec<TaskFacts>> = HashMap::new();
    for (team, seq, issuer, workers) in rows {
        facts.entry((team, seq)).or_default().push(TaskFacts {
            issuer,
            workers: workers.into_iter().collect(),
        });
    }
    let me = viewer.to_string();
    Ok(names
        .iter()
        .map(|n| {
            if !hidden.contains(&n.account) {
                return false;
            }
            match facts.get(&(n.team.clone(), n.seq)) {
                None => true,
                Some(list) => list.iter().any(|f| {
                    f.issuer.as_deref() != Some(me.as_str())
                        && (n.worker || f.workers.contains(&n.account))
                }),
            }
        })
        .collect())
}

/// One place of a board answer that names an account: the object and its identifying keys.
struct Spot<'a> {
    named: Named,
    keys: &'static [&'static str],
    item: &'a mut Map<String, Value>,
}

/// The store's party (`owner`, an event's `actor`, a post's `author`).
const PARTY: &[&str] = &["id", "name", "host", "instance", "cliType"];
/// The parties of questions, approvals and checks (`kind` stays).
const ASKER: &[&str] = &["account", "name", "runner", "runnerName"];
/// `origin` of a post (`writtenBy` stays).
const ORIGIN: &[&str] = &["accountUid", "nickname", "runner"];
const UPLOADER: &[&str] = &["account", "nickname", "runner"];
/// An expired lease (`expired[]`, and the store's event data of one).
const LEASE_OWNER: &[&str] = &["ownerId", "ownerInstance"];
const ATTEMPT: &[&str] = &["account", "runner", "workerName", "product", "model"];
/// A supervision lease on the task (its epoch and times stay).
const SUPERVISOR: &[&str] = &["account", "name"];
/// A supervision lease that ended (`supervisionEnded`, and the detail of its change row).
const SUPERVISION_ENDED: &[&str] = &["supervisor", "name"];

/// Whether an ended supervision names the task's holder: it ended because the supervisor
/// claimed the task itself.
pub(crate) fn supervisor_is_holder(reason: Option<&Value>) -> bool {
    reason.and_then(Value::as_str) == Some("holder_claimed")
}

fn uid(v: Option<&Value>) -> Option<Uuid> {
    v.and_then(Value::as_str)
        .and_then(|u| Uuid::parse_str(u).ok())
}

/// The task a part of the answer is about; the answer's own when the part does not say.
#[derive(Clone)]
struct At {
    team: String,
    seq: Option<i64>,
}

impl At {
    fn of(&self, m: &Map<String, Value>, seq_key: &str) -> At {
        At {
            team: m
                .get("team")
                .and_then(Value::as_str)
                .map_or_else(|| self.team.clone(), String::from),
            seq: m.get(seq_key).and_then(Value::as_i64).or(self.seq),
        }
    }
}

/// Add `item` when it names an account (the uid at `id_key`) on a known task.
fn spot<'a>(
    at: &At,
    item: &'a mut Map<String, Value>,
    id: Option<Uuid>,
    keys: &'static [&'static str],
    worker: bool,
    out: &mut Vec<Spot<'a>>,
) {
    if let (Some(account), Some(seq)) = (id, at.seq) {
        out.push(Spot {
            named: Named {
                team: at.team.clone(),
                seq,
                account,
                worker,
            },
            keys,
            item,
        });
    }
}

/// The parties inside one object of the answer, by their key.
fn parties<'a>(at: &At, m: &'a mut Map<String, Value>, out: &mut Vec<Spot<'a>>) {
    for (k, x) in m.iter_mut() {
        let Value::Object(p) = x else { continue };
        let (id, keys, worker) = match k.as_str() {
            "owner" => ("id", PARTY, true),
            "actor" | "author" => ("id", PARTY, false),
            "data" => ("ownerId", LEASE_OWNER, true),
            "origin" => ("accountUid", ORIGIN, false),
            "uploader" => ("account", UPLOADER, false),
            "askedBy" | "requestedBy" => ("account", ASKER, true),
            "answeredBy" | "decidedBy" | "claimedBy" => ("account", ASKER, false),
            // The posts of a question: they do not name their task themselves.
            "question" | "answer" => {
                parties(at, p, out);
                continue;
            }
            _ => continue,
        };
        let id = uid(p.get(id));
        spot(at, p, id, keys, worker, out);
    }
}

/// The objects at `v`: itself, or the elements of a list.
fn objects(v: &mut Value) -> Vec<&mut Map<String, Value>> {
    match v {
        Value::Object(m) => vec![m],
        Value::Array(a) => a.iter_mut().filter_map(Value::as_object_mut).collect(),
        _ => Vec::new(),
    }
}

/// Every place of a board answer that names an account which may have worked on a task.
fn spots(v: &mut Value) -> Vec<Spot<'_>> {
    let mut out = Vec::new();
    let Value::Object(top) = v else { return out };
    let seq = match top.get("task") {
        Some(Value::Object(t)) => t.get("seq").and_then(Value::as_i64),
        Some(n) => n.as_i64(),
        None => None,
    };
    let team = top.get("team").and_then(Value::as_str).unwrap_or("");
    let here = At {
        team: team.to_string(),
        seq,
    };
    for (k, x) in top.iter_mut() {
        for m in objects(x) {
            match k.as_str() {
                "task" | "tasks" => {
                    let at = here.of(m, "seq");
                    // The holder and the supervisor only: `origin` here is the issuer's.
                    for (k, x) in m.iter_mut() {
                        let Value::Object(o) = x else { continue };
                        if k == "owner" {
                            let id = uid(o.get("id"));
                            spot(&at, o, id, PARTY, true, &mut out);
                        } else if k == "supervisor" {
                            let id = uid(o.get("account"));
                            spot(&at, o, id, SUPERVISOR, false, &mut out);
                        }
                    }
                }
                "supervisor" => {
                    let id = uid(m.get("account"));
                    spot(&here, m, id, SUPERVISOR, false, &mut out);
                }
                "supervisionEnded" => {
                    let id = uid(m.get("supervisor"));
                    let holder = supervisor_is_holder(m.get("reason"));
                    spot(&here, m, id, SUPERVISION_ENDED, holder, &mut out);
                }
                "attempt" | "attempts" => {
                    let id = uid(m.get("account").and_then(|a| a.get("uid")));
                    spot(&here, m, id, ATTEMPT, true, &mut out);
                }
                "expired" => {
                    let at = here.of(m, "seq");
                    let id = uid(m.get("ownerId"));
                    spot(&at, m, id, LEASE_OWNER, true, &mut out);
                }
                // A post that is not on a task says nothing about a task's worker.
                "posts" | "announcements" => {
                    let at = At {
                        seq: None,
                        ..here.clone()
                    }
                    .of(m, "task");
                    parties(&at, m, &mut out);
                }
                "events" | "question" | "questions" | "approval" | "approvals" | "check"
                | "checks" | "artifact" | "artifacts" => {
                    let at = here.of(m, "task");
                    parties(&at, m, &mut out);
                }
                _ => {}
            }
        }
    }
    out
}

/// Null the identifying keys that are there, and the model names of an attempt's usage (its
/// token counts stay).
fn blank(item: &mut Map<String, Value>, keys: &[&str]) {
    for k in keys {
        if let Some(x) = item.get_mut(*k) {
            *x = Value::Null;
        }
    }
    if let Some(models) = item
        .get_mut("usage")
        .and_then(|u| u.get_mut("models"))
        .and_then(Value::as_array_mut)
    {
        for m in models.iter_mut().filter_map(Value::as_object_mut) {
            if let Some(x) = m.get_mut("model") {
                *x = Value::Null;
            }
        }
    }
}

/// Null, in a board answer to `viewer`, what names a suspended or revoked worker (module
/// notes). The last step before the answer is sent: nothing on the server reads it after.
pub(crate) async fn mask(
    db: &Db,
    c: &mut PgConnection,
    viewer: Uuid,
    v: &mut Value,
) -> Result<(), StoreError> {
    let (names, places): (Vec<Named>, Vec<_>) = spots(v)
        .into_iter()
        .map(|s| (s.named, (s.keys, s.item)))
        .unzip();
    let hide = hidden_from(db, c, viewer, &names).await?;
    for ((keys, item), hide) in places.into_iter().zip(hide) {
        if hide {
            blank(item, keys);
        }
    }
    Ok(())
}

/// An author no post has: a nickname has neither spaces nor parentheses, and it is no uid.
const NO_AUTHOR: &str = "(not shown)";

/// The posts query as the store runs it for `viewer`. The store filters on the real author, so
/// `author=X` would tell which masked posts are X's, and `excludeAuthor=X` the same by
/// difference. When a value names an account hidden from `viewer`, the filter names nobody
/// instead: `author=` finds nothing (the shape of any filter without a match) and
/// `excludeAuthor=` leaves nothing out. The issuer of a task is not exempt here, although it
/// sees the author on that task: a filter spans the whole team, and this way it fails closed.
pub(crate) async fn author_filter(
    db: &Db,
    c: &mut PgConnection,
    viewer: Uuid,
    team: &str,
    q: &ReadQuery,
) -> Result<ReadQuery, StoreError> {
    let mut q = q.clone();
    for value in [&mut q.author, &mut q.exclude_author] {
        // As the store reads the value (trimmed; empty is no filter).
        let Some(v) = board_store::model::non_empty(value) else {
            continue;
        };
        // Every account it can mean: by uid, by nickname now, or by the name on a post.
        let ids: Vec<String> = sqlx::query_scalar(&db.s("SELECT a.uid::text FROM @@.accounts a
             WHERE a.uid::text = lower($1) OR lower(a.nickname) = lower($1)
             UNION
             SELECT p.author_id FROM @@.posts p JOIN @@.teams tm ON tm.uid = p.team_uid
             WHERE tm.team = $2 AND tm.home_host = $3 AND p.author_id IS NOT NULL
               AND lower(p.author_name) = lower($1)"))
        .bind(&v)
        .bind(team)
        .bind(BOARD_HOST)
        .fetch_all(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
        let ids: Vec<Uuid> = ids
            .iter()
            .filter_map(|u| Uuid::parse_str(u).ok())
            .filter(|u| *u != viewer)
            .collect();
        if !dashboard::hidden_accounts(db, c, &ids).await?.is_empty()
            && !is_active_admin(db, c, viewer).await?
        {
            *value = Some(NO_AUTHOR.into());
        }
    }
    Ok(q)
}

/// Who a refusal speaks of when it may not name them.
const SOMEBODY: &str = "another account";

/// The text of a refusal about task `team#seq` for `viewer`, when it must change: the store's
/// refusals name the task's holder ("#7 is already in review (submitted by <uid> (<name>))").
/// A hidden holder becomes "another account"; the rest of the text (the state, what would work
/// instead) stays. None: send it as it is.
pub(crate) async fn refusal(
    db: &Db,
    c: &mut PgConnection,
    viewer: Uuid,
    team: &str,
    seq: i64,
    text: &str,
) -> Result<Option<String>, StoreError> {
    // A uid is 36 ASCII characters. Without one there is nobody to hide (and a refusal made
    // from a database error may have left the transaction unusable).
    let names_an_account = text
        .as_bytes()
        .windows(36)
        .any(|w| Uuid::try_parse_ascii(w).is_ok_and(|u| u != viewer));
    if !names_an_account {
        return Ok(None);
    }
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(&db.s(
        "SELECT t.owner_id, t.owner_name FROM @@.tasks t JOIN @@.teams tm ON tm.uid = t.team_uid
         WHERE tm.team = $1 AND tm.home_host = $2 AND t.seq = $3 AND t.deleted_at IS NULL",
    ))
    .bind(team)
    .bind(BOARD_HOST)
    .bind(seq)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let Some((Some(id), name)) = row else {
        return Ok(None);
    };
    let Some(account) = Uuid::parse_str(&id).ok().filter(|_| text.contains(&id)) else {
        return Ok(None);
    };
    if !one_hidden(db, c, viewer, team, seq, account, true).await? {
        return Ok(None);
    }
    // The store writes `<uid> (<name>)`, or the uid alone.
    let named = format!("{id} ({})", name.unwrap_or_default());
    Ok(Some(text.replace(&named, SOMEBODY).replace(&id, SOMEBODY)))
}

/// The `supervised_by_other` text for `viewer` when the supervisor of `team#seq` is hidden
/// from it (that text names the supervisor by nickname only). None: send it as it is.
pub(crate) async fn supervised_refusal(
    db: &Db,
    c: &mut PgConnection,
    viewer: Uuid,
    team: &str,
    seq: i64,
) -> Result<Option<String>, StoreError> {
    let supervisor: Option<Option<Uuid>> =
        sqlx::query_scalar(&db.s("SELECT m.supervisor_uid FROM @@.task_meta m
         JOIN @@.tasks t ON t.id = m.task_uid JOIN @@.teams tm ON tm.uid = t.team_uid
         WHERE tm.team = $1 AND tm.home_host = $2 AND t.seq = $3 AND t.deleted_at IS NULL"))
        .bind(team)
        .bind(BOARD_HOST)
        .bind(seq)
        .fetch_optional(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
    let Some(account) = supervisor.flatten() else {
        return Ok(None);
    };
    let hidden = one_hidden(db, c, viewer, team, seq, account, false).await?;
    Ok(hidden.then(|| {
        format!(
            "#{seq} is supervised by {SOMEBODY}: only it can decide until the lease is released or runs out"
        )
    }))
}

async fn one_hidden(
    db: &Db,
    c: &mut PgConnection,
    viewer: Uuid,
    team: &str,
    seq: i64,
    account: Uuid,
    worker: bool,
) -> Result<bool, StoreError> {
    let named = Named {
        team: team.to_string(),
        seq,
        account,
        worker,
    };
    Ok(hidden_from(db, c, viewer, &[named]).await? == [true])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const W: &str = "00000000-0000-7000-8000-000000000001";

    fn found(v: &mut Value) -> Vec<(String, i64, bool)> {
        spots(v)
            .into_iter()
            .map(|s| {
                assert_eq!(s.named.account.to_string(), W);
                (s.named.team, s.named.seq, s.named.worker)
            })
            .collect()
    }

    #[test]
    fn every_shape_that_names_a_worker_is_found_with_its_task() {
        let party = json!({ "id": W, "name": "n", "host": "h" });
        let by = json!({ "account": W, "name": "n", "runner": "r", "runnerName": "h" });
        let mut show = json!({ "team": "t", "task": { "seq": 3, "owner": party, "origin": { "accountUid": W } },
            "events": [{ "seq": 1, "actor": party, "data": { "ownerId": W } }],
            "expired": [{ "team": "t", "seq": 9, "ownerId": W }] });
        let mut got = found(&mut show);
        got.sort();
        assert_eq!(
            got,
            vec![
                ("t".to_string(), 3, false),
                ("t".to_string(), 3, true),
                ("t".to_string(), 3, true),
                ("t".to_string(), 9, true),
            ],
            "the task's own origin is its issuer's"
        );
        let mut events =
            json!({ "team": "t", "events": [{ "task": 5, "seq": 1, "actor": party }] });
        assert_eq!(found(&mut events), vec![("t".to_string(), 5, false)]);
        let mut asked = json!({ "questions": [{ "team": "u", "task": 7, "askedBy": by,
            "question": { "author": party, "origin": { "accountUid": W } }, "answer": null }] });
        assert_eq!(found(&mut asked).len(), 3);
        let mut posts = json!({ "team": "t", "posts": [
            { "team": "t", "task": 4, "author": party }, { "team": "t", "author": party }] });
        assert_eq!(found(&mut posts), vec![("t".to_string(), 4, false)]);
    }

    #[test]
    fn blanked_fields_keep_their_keys_and_the_counts_stay() {
        let mut a = json!({ "n": 1, "account": { "uid": W }, "runner": { "uid": "r" }, "workerName": "w",
            "product": "p", "model": "m", "tokens": { "input": 5 },
            "usage": { "models": [{ "model": "m", "tokens": { "input": 5 } }] } });
        blank(a.as_object_mut().unwrap(), ATTEMPT);
        assert_eq!(
            a,
            json!({ "n": 1, "account": null, "runner": null, "workerName": null,
                "product": null, "model": null, "tokens": { "input": 5 },
                "usage": { "models": [{ "model": null, "tokens": { "input": 5 } }] } })
        );
    }
}
