//! Stage M3l: a worker's question waiting for its answer (design C of
//! the answer delivery research notes; stage M3l design notes; both not in this repository).
//!
//! The worker asks through `ask_question` (worker_api.rs: the board's questions route,
//! fenced, with `timeoutSecs` = `answer_wait_secs`). When its turn ends with the question
//! open, the run parks: the process stays started with its input open, the run keeps its
//! pool slot and its lease (the board blocks the task and the tick renews blocked tasks).
//! The run learns what became of the question from the board, here:
//!
//! - [`Wakes`]: the runner's change handler (`question.*` rows of a task) wakes the parked
//!   run at once; otherwise it reads the board every `answer_poll` (60 s) as a safety net.
//! - [`read`]: the question's state from `GET …/tasks/{n}/questions` (the answer's text, the
//!   answerer's nickname and kind).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::Notify;

use crate::api::{explain, Api};
use crate::Token;

/// How often a parked run reads its question when no change row woke it.
pub const ANSWER_POLL: std::time::Duration = std::time::Duration::from_secs(60);

/// After the answer wait, how long the run still waits for the board to expire the question
/// itself (its sweeper) before giving up on its own.
pub const ANSWER_GRACE: std::time::Duration = std::time::Duration::from_secs(120);

/// The parked runs, by task: the change handler wakes the one whose task a `question.*`
/// row names.
#[derive(Clone, Default)]
pub struct Wakes(Arc<Mutex<WakeMap>>);

/// Each parked run's notifier, by (team, task number).
type WakeMap = HashMap<(String, i64), Arc<Notify>>;

impl Wakes {
    /// The run of `team#seq` waits on the returned notifier (until [`Wakes::remove`]).
    pub fn register(&self, team: &str, seq: i64) -> Arc<Notify> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((team.to_string(), seq))
            .or_default()
            .clone()
    }

    pub fn remove(&self, team: &str, seq: i64) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(team.to_string(), seq));
    }

    /// A change row about `team#seq`'s questions arrived (a wake-up with no run waiting is
    /// kept for the next wait, which only reads the board once more).
    pub fn wake(&self, team: &str, seq: i64) {
        if let Some(n) = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(team.to_string(), seq))
        {
            n.notify_one();
        }
    }
}

/// What became of a question, as the board says.
#[derive(Debug, Clone, PartialEq)]
pub enum Seen {
    Open,
    /// Answered: the answer post's text, the answerer's nickname and kind (`person`,
    /// `agent`).
    Answered {
        text: String,
        by: String,
        kind: String,
    },
    /// Expired: the server released the task (`question_timed_out`).
    Expired,
    /// Closed otherwise (`withdrawn`: the attempt ended, or the task is no longer blocked).
    Closed(String),
}

/// What `view` (one entry of `GET …/questions`) says.
pub fn seen_of(view: &Value) -> Seen {
    match view["state"].as_str().unwrap_or("") {
        "open" => Seen::Open,
        // An answer without text is not delivered as an empty message (review M3l).
        "answered"
            if view["answer"]["text"]
                .as_str()
                .is_none_or(|t| t.trim().is_empty()) =>
        {
            Seen::Closed("answered without text".into())
        }
        "answered" => Seen::Answered {
            text: view["answer"]["text"].as_str().unwrap_or("").to_string(),
            by: view["answeredBy"]["name"]
                .as_str()
                .or_else(|| view["answer"]["origin"]["nickname"].as_str())
                .unwrap_or("")
                .to_string(),
            kind: view["answeredBy"]["kind"]
                .as_str()
                .unwrap_or("")
                .to_string(),
        },
        "expired" => Seen::Expired,
        other => Seen::Closed(crate::login::clean(other).chars().take(40).collect()),
    }
}

/// Read question `id` of `team#seq` from the board.
pub async fn read(api: &Api, token: &Token, team: &str, seq: i64, id: i64) -> Result<Seen, String> {
    list(api, token, team, seq)
        .await?
        .iter()
        .find(|q| q["id"].as_i64() == Some(id))
        .map(seen_of)
        .ok_or_else(|| format!("the board does not list question {id}"))
}

/// Every question of `team#seq`, as the board lists them.
pub async fn list(api: &Api, token: &Token, team: &str, seq: i64) -> Result<Vec<Value>, String> {
    let path = format!("/v1/teams/{team}/tasks/{seq}/questions");
    let r = api.get_authed(&path, token).await?;
    if !r.status.is_success() {
        return Err(explain(&r));
    }
    Ok(r.body["questions"]
        .as_array()
        .or_else(|| r.body.as_array())
        .cloned()
        .unwrap_or_default())
}

/// The open question asked under lease epoch `epoch` (this attempt's), if any: a question the
/// board made although its reply never reached the runner (review M3l).
pub fn open_of_epoch(list: &[Value], epoch: i64) -> Option<i64> {
    list.iter()
        .find(|q| q["state"] == "open" && q["leaseEpoch"].as_i64() == Some(epoch))
        .and_then(|q| q["id"].as_i64())
}

/// After an unblock the board refused (not `lease_lost`): whether the task is already
/// unblocked and still this attempt's, from the task view and its attempts list. True: the
/// answer is delivered anyway (an earlier unblock went through but its reply was lost, or
/// someone else unblocked it).
pub fn unblocked_and_ours(task: &Value, attempts: &Value, epoch: i64) -> bool {
    let state = task["task"]["state"].as_str().or(task["state"].as_str());
    state == Some("claimed")
        && attempts["attempts"].as_array().is_some_and(|a| {
            a.iter()
                .any(|x| x["leaseEpoch"].as_i64() == Some(epoch) && x["endedAt"].is_null())
        })
}

/// [`unblocked_and_ours`] read from the board.
pub async fn check_unblocked(
    api: &Api,
    token: &Token,
    team: &str,
    seq: i64,
    epoch: i64,
) -> Result<bool, String> {
    let t = api
        .get_authed(&format!("/v1/teams/{team}/tasks/{seq}"), token)
        .await?;
    let a = api
        .get_authed(&format!("/v1/teams/{team}/tasks/{seq}/attempts"), token)
        .await?;
    if !t.status.is_success() || !a.status.is_success() {
        return Err("the task or its attempts could not be read".into());
    }
    Ok(unblocked_and_ours(&t.body, &a.body, epoch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_board_view_says_what_became_of_a_question() {
        assert_eq!(seen_of(&json!({ "state": "open" })), Seen::Open);
        assert_eq!(seen_of(&json!({ "state": "expired" })), Seen::Expired);
        assert_eq!(
            seen_of(&json!({ "state": "withdrawn" })),
            Seen::Closed("withdrawn".into())
        );
        assert_eq!(
            seen_of(&json!({
                "state": "answered",
                "answer": { "text": "use blue" },
                "answeredBy": { "account": "x", "name": "ada", "kind": "person" },
            })),
            Seen::Answered {
                text: "use blue".into(),
                by: "ada".into(),
                kind: "person".into()
            }
        );
    }

    #[test]
    fn an_answer_without_text_is_a_close_and_lost_replies_are_found_by_epoch() {
        for a in [json!({ "text": "  " }), json!({}), json!(null)] {
            assert_eq!(
                seen_of(&json!({ "state": "answered", "answer": a })),
                Seen::Closed("answered without text".into())
            );
        }
        let list = vec![
            json!({ "id": 1, "state": "withdrawn", "leaseEpoch": 4 }),
            json!({ "id": 2, "state": "open", "leaseEpoch": 3 }),
            json!({ "id": 3, "state": "open", "leaseEpoch": 4 }),
        ];
        assert_eq!(open_of_epoch(&list, 4), Some(3));
        assert_eq!(open_of_epoch(&list, 5), None);
        assert_eq!(open_of_epoch(&list[..2], 4), None);
    }

    #[test]
    fn a_refused_unblock_is_fine_only_when_the_task_is_claimed_under_our_open_attempt() {
        let ours = json!({ "attempts": [
            { "leaseEpoch": 2, "endedAt": null },
            { "leaseEpoch": 1, "endedAt": "2026-01-01T00:00:00Z" },
        ] });
        let claimed = json!({ "task": { "state": "claimed" } });
        assert!(unblocked_and_ours(&claimed, &ours, 2));
        // Still blocked, another attempt's epoch, or our attempt ended: not delivered.
        assert!(!unblocked_and_ours(
            &json!({ "task": { "state": "blocked" } }),
            &ours,
            2
        ));
        assert!(!unblocked_and_ours(&claimed, &ours, 1));
        assert!(!unblocked_and_ours(&claimed, &ours, 3));
        assert!(!unblocked_and_ours(
            &json!({ "task": { "state": "open" } }),
            &ours,
            2
        ));
    }

    #[tokio::test]
    async fn a_wake_reaches_only_the_registered_task_and_is_kept_until_waited() {
        let w = Wakes::default();
        let n = w.register("core", 3);
        w.wake("core", 4);
        w.wake("other", 3);
        let quick = tokio::time::timeout(std::time::Duration::from_millis(50), n.notified()).await;
        assert!(quick.is_err(), "no wake for another task");
        w.wake("core", 3);
        tokio::time::timeout(std::time::Duration::from_millis(50), n.notified())
            .await
            .expect("woken");
        w.remove("core", 3);
        w.wake("core", 3);
        let after = tokio::time::timeout(std::time::Duration::from_millis(50), n.notified()).await;
        assert!(after.is_err(), "removed");
    }
}
