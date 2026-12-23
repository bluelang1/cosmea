//! One lease ticker for the whole runner (stage M2d).
//!
//! Every running task holds its lease epoch here ([`Leases::hold`]); one task of the runner
//! sends `POST /v1/leases/tick` every `tick` with **every** held task and its epoch, and hands
//! each holder its verdict. A task the answer names in `lost` gets [`Tick::Lost`] and only its
//! worker stops; the others get [`Tick::Renewed`]. A tick that is refused or fails gives no
//! verdict (each run's own stale timer then decides, as in M2b).
//!
//! A `409 lease_lost` for the whole tick (an older server answered so when one epoch was stale)
//! does not say which task: each held task is then ticked alone, so only the stale one stops.
//!
//! The server (stage M3a) accepts `complete: true`: the tick lists every task this runner
//! holds and the server releases the others it holds through this runner (`not_held`, named
//! in the answer's `released`). [`TICK_COMPLETE`] is that switch, on since stage M3h: a task is
//! held here from just before its claim is sent (the claim gate, [`Leases::claiming`]) until
//! its release or submit was answered, so every state of a run (claiming, preparing, working,
//! submitting, stopping) is listed. A complete tick is sent only while no claim is in flight;
//! otherwise that one tick goes without `complete`, since the server could see the new claim
//! before the tick that does not list it yet. A task named in `released` counts as lost.
//!
//! Stage M3h, the timing invariant: a run stops its worker and writes nothing more when no tick
//! confirmed its task for `self_stop` ([`SELF_STOP_SECS`] by default), which must stay below
//! the server's rescue ([`SERVER_RESCUE_SECS`]): a runner cut off from the server stops before
//! its task is given to someone else. [`check_timing`] refuses settings that break it.
//!
//! A held task gets `Renewed` only when the answer accounts for it: `lost` is a list that
//! does not name it and `renewed` (when given) covers every task not lost. Anything else gives
//! no verdict, as a failed tick does.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::log::Log;
use crate::api::{explain, Api, Reply};
use crate::Token;

/// Send `complete: true` with every tick (the server knows it since stage M3a; on since M3h).
pub const TICK_COMPLETE: bool = true;

pub use super::settings::{check_timing, SELF_STOP_SECS, SERVER_RESCUE_SECS, TICK_SECS};

/// A lease tick's verdict for one task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    Renewed,
    Lost,
}

struct Held {
    team: String,
    seq: i64,
    epoch: i64,
    tx: mpsc::UnboundedSender<Tick>,
    state: Arc<HoldState>,
}

/// What a hold knows about its task between verdicts.
struct HoldState {
    /// When a tick last confirmed the task (the hold's start before the first one).
    confirmed: Mutex<tokio::time::Instant>,
    /// The same on the wall clock: the monotonic one does not advance while a Mac sleeps, so
    /// the self-stop looks at both (as M2e's deadline does).
    confirmed_wall: Mutex<std::time::SystemTime>,
    lost: AtomicBool,
    /// Tests only: left out of the tick bodies (a task the runner "forgot").
    unlisted: AtomicBool,
}

/// The leases the runner's tasks hold now.
#[derive(Clone, Default)]
pub struct Leases {
    held: Arc<Mutex<HashMap<u64, Held>>>,
    next: Arc<AtomicU64>,
    /// Claims hold it shared while in flight; a complete tick takes it alone.
    gate: Arc<tokio::sync::RwLock<()>>,
    /// Tests only: no tick is sent (as if the server stopped answering them).
    muted: Arc<AtomicBool>,
}

/// Stage M3m: whether a run may still write for its task, seen from outside the run.
#[derive(Clone)]
pub struct HoldView {
    state: Arc<HoldState>,
    self_stop: Duration,
}

impl std::fmt::Debug for HoldView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HoldView")
    }
}

impl HoldView {
    /// Not lost and confirmed within the self-stop on both clocks (as [`Hold::fresh`]).
    pub fn writable(&self) -> bool {
        let wall = *self
            .state
            .confirmed_wall
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let confirmed = *self
            .state
            .confirmed
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        !self.state.lost.load(Ordering::SeqCst)
            && confirmed.elapsed() < self.self_stop
            && wall.elapsed().unwrap_or_default() < self.self_stop
    }
}

/// Holding a lease: dropping it takes the task off the ticks.
pub struct Hold {
    leases: Leases,
    id: u64,
    state: Arc<HoldState>,
}

impl Hold {
    /// When a tick last confirmed this task.
    pub fn confirmed(&self) -> tokio::time::Instant {
        *self
            .state
            .confirmed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// A tick said the task is no longer this runner's.
    pub fn lost(&self) -> bool {
        self.state.lost.load(Ordering::SeqCst)
    }

    /// Confirmed within `self_stop` and not lost: the runner may still write for the task.
    pub fn fresh(&self, self_stop: Duration) -> bool {
        let wall = *self
            .state
            .confirmed_wall
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        !self.lost()
            && self.confirmed().elapsed() < self_stop
            && wall.elapsed().unwrap_or_default() < self_stop
    }

    /// Stage M3m: a view of this hold for the worker's hook (which posts approval requests):
    /// it may write only while the run may (not lost, confirmed within the self-stop).
    pub fn view(&self, self_stop: Duration) -> HoldView {
        HoldView {
            state: self.state.clone(),
            self_stop,
        }
    }

    /// Tests only: move the wall-clock confirmation back by `by` (a sleep the monotonic clock
    /// did not see).
    #[doc(hidden)]
    pub fn age_wall(&self, by: Duration) {
        let mut w = self
            .state
            .confirmed_wall
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *w -= by;
    }

    /// Tests only: leave this task out of the tick bodies, as a runner that lost track of it
    /// would (the server then releases it as `not_held`).
    #[doc(hidden)]
    pub fn unlist(&self) {
        self.state.unlisted.store(true, Ordering::SeqCst);
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.leases.lock().remove(&self.id);
    }
}

/// One held task as a tick names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: u64,
    pub team: String,
    pub seq: i64,
    pub epoch: i64,
}

impl Leases {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Held>> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Tick `team#seq` at `epoch` from now on; verdicts arrive on the receiver.
    pub fn hold(&self, team: &str, seq: i64, epoch: i64) -> (Hold, mpsc::UnboundedReceiver<Tick>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(HoldState {
            confirmed: Mutex::new(tokio::time::Instant::now()),
            confirmed_wall: Mutex::new(std::time::SystemTime::now()),
            lost: AtomicBool::new(false),
            unlisted: AtomicBool::new(false),
        });
        self.lock().insert(
            id,
            Held {
                team: team.to_string(),
                seq,
                epoch,
                tx,
                state: state.clone(),
            },
        );
        (
            Hold {
                leases: self.clone(),
                id,
                state,
            },
            rx,
        )
    }

    /// Held while a claim is in flight (until its hold is taken): no complete tick is sent
    /// meanwhile, so the server never sees a claim of ours that a complete tick leaves out.
    pub async fn claiming(&self) -> tokio::sync::OwnedRwLockReadGuard<()> {
        self.gate.clone().read_owned().await
    }

    /// Tests only: leave `team#seq` out of the tick bodies from now on.
    #[doc(hidden)]
    pub fn unlist(&self, team: &str, seq: i64) {
        for h in self.lock().values() {
            if h.team == team && h.seq == seq {
                h.state.unlisted.store(true, Ordering::SeqCst);
            }
        }
    }

    /// What one tick sends: the claim gate (taken alone when no claim is in flight: then the
    /// tick is complete, and the gate is held until its answer is read), every held task, and
    /// those listed in the body. The gate is taken **before** the tasks are read, so a claim
    /// that registers its hold in between cannot be left out of a complete tick. `between`
    /// runs between the two steps (tests force a claim there).
    pub fn snapshot(
        &self,
        between: impl FnOnce(),
    ) -> (
        Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
        Vec<Entry>,
        Vec<Entry>,
    ) {
        let gate = if TICK_COMPLETE {
            self.gate.clone().try_write_owned().ok()
        } else {
            None
        };
        between();
        let entries = self.entries();
        let listed: Vec<Entry> = entries.iter().filter(|e| self.listed(e)).cloned().collect();
        (gate, entries, listed)
    }

    /// Tests only: send no ticks while `on` (the runner sees no answer, as from a server that
    /// stopped answering ticks).
    #[doc(hidden)]
    pub fn mute(&self, on: bool) {
        self.muted.store(on, Ordering::SeqCst);
    }

    fn listed(&self, e: &Entry) -> bool {
        self.lock()
            .get(&e.id)
            .is_some_and(|h| !h.state.unlisted.load(Ordering::SeqCst))
    }

    /// Every held task, in a stable order.
    pub fn entries(&self) -> Vec<Entry> {
        let mut v: Vec<Entry> = self
            .lock()
            .iter()
            .map(|(id, h)| Entry {
                id: *id,
                team: h.team.clone(),
                seq: h.seq,
                epoch: h.epoch,
            })
            .collect();
        v.sort_by(|a, b| (&a.team, a.seq, a.id).cmp(&(&b.team, b.seq, b.id)));
        v
    }

    /// Give `id` its verdict; a lost lease is not ticked again.
    pub fn verdict(&self, id: u64, t: Tick) {
        let mut m = self.lock();
        if let Some(h) = m.get(&id) {
            match t {
                Tick::Renewed => {
                    *h.state.confirmed.lock().unwrap_or_else(|e| e.into_inner()) =
                        tokio::time::Instant::now();
                    *h.state
                        .confirmed_wall
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = std::time::SystemTime::now();
                }
                Tick::Lost => h.state.lost.store(true, Ordering::SeqCst),
            }
            let _ = h.tx.send(t);
        }
        if t == Tick::Lost {
            m.remove(&id);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

/// The tick's body: the account's own lease owner, the lease length and every held task.
pub fn tick_body(account: &str, lease_ms: i64, entries: &[Entry], complete: bool) -> Value {
    let tasks: Vec<Value> = entries
        .iter()
        .map(|e| json!({ "team": e.team, "seq": e.seq, "leaseEpoch": e.epoch }))
        .collect();
    let mut b = json!({ "alive": [account], "leaseMs": lease_ms, "tasks": tasks });
    if complete {
        b["complete"] = json!(true);
    }
    b
}

/// The entries a successful answer names in `lost` or `released` (by team, number and epoch:
/// a complete tick's `released` names tasks the tick did not list, which are lost the same).
pub fn lost_in(answer: &Value, entries: &[Entry]) -> Vec<u64> {
    let mut lost = answer["lost"].as_array().cloned().unwrap_or_default();
    lost.extend(answer["released"].as_array().cloned().unwrap_or_default());
    entries
        .iter()
        .filter(|e| {
            lost.iter().any(|l| {
                l["team"].as_str() == Some(e.team.as_str())
                    && l["seq"].as_i64() == Some(e.seq)
                    && l["leaseEpoch"].as_i64() == Some(e.epoch)
            })
        })
        .map(|e| e.id)
        .collect()
}

/// Each entry's verdict from a successful answer: `Lost` when named in `lost`; `Renewed`
/// only when the answer accounts for it (a `lost` list, and a `renewed` count, when given,
/// that covers every entry not lost); else None.
pub fn verdicts(answer: &Value, entries: &[Entry]) -> Vec<(u64, Option<Tick>)> {
    if !answer["lost"].is_array() {
        return entries.iter().map(|e| (e.id, None)).collect();
    }
    let lost = lost_in(answer, entries);
    let kept = (entries.len() - lost.len()) as i64;
    let counted = answer["renewed"].as_i64().is_none_or(|n| n >= kept);
    entries
        .iter()
        .map(|e| {
            let v = if lost.contains(&e.id) {
                Some(Tick::Lost)
            } else if counted {
                Some(Tick::Renewed)
            } else {
                None
            };
            (e.id, v)
        })
        .collect()
}

fn lease_lost(r: &Reply) -> bool {
    r.status == reqwest::StatusCode::CONFLICT && r.error() == "lease_lost"
}

/// The runner's ticker: every `every`, one tick for every held task (none while nothing is
/// held). Runs until aborted.
pub async fn run(
    api: Api,
    token: Token,
    account: String,
    lease_ms: i64,
    every: Duration,
    leases: Leases,
    log: Log,
) {
    let mut t = tokio::time::interval(every);
    t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    t.tick().await;
    // Stage M5b: the refusal of a too old client already said, by when it began (once each).
    let mut said: Option<std::time::SystemTime> = None;
    let mut refused = |r: &Reply| {
        if !crate::api::is_too_old(r) {
            return log.warn(format!("lease tick refused: {}", explain(r)));
        }
        let since = api.too_old().map(|o| o.since);
        if since.is_none() || since != said {
            said = since;
            log.warn(format!(
                "no lease is renewed while the server refuses this client; running workers stop by themselves: {}",
                explain(r)
            ));
        }
    };
    loop {
        t.tick().await;
        if leases.is_empty() || leases.muted.load(Ordering::SeqCst) {
            continue;
        }
        let (gate, entries, listed) = leases.snapshot(|| {});
        if entries.is_empty() {
            continue;
        }
        let body = tick_body(&account, lease_ms, &listed, gate.is_some());
        let answer = api.post_json_authed("/v1/leases/tick", &token, &body).await;
        drop(gate);
        match answer {
            Ok(r) if r.status.is_success() => {
                let mut unclear = 0;
                for (id, v) in verdicts(&r.body, &entries) {
                    match v {
                        Some(v) => leases.verdict(id, v),
                        None => unclear += 1,
                    }
                }
                if unclear > 0 {
                    log.warn(format!(
                        "lease tick: the answer does not say whether {unclear} task(s) were renewed"
                    ));
                }
            }
            Ok(r) if lease_lost(&r) => {
                // Which one is not said: each alone.
                for e in &entries {
                    let one = tick_body(&account, lease_ms, std::slice::from_ref(e), false);
                    match api.post_json_authed("/v1/leases/tick", &token, &one).await {
                        Ok(r) if r.status.is_success() => {
                            if let Some((_, Some(v))) =
                                verdicts(&r.body, std::slice::from_ref(e)).first()
                            {
                                leases.verdict(e.id, *v);
                            }
                        }
                        Ok(r) if lease_lost(&r) => leases.verdict(e.id, Tick::Lost),
                        Ok(r) => refused(&r),
                        Err(e) => log.warn(format!("lease tick: {e}")),
                    }
                }
            }
            Ok(r) => refused(&r),
            Err(e) => log.warn(format!("lease tick: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_tick_names_every_held_task_and_only_the_lost_one_is_stopped() {
        let l = Leases::default();
        let (_a, mut ra) = l.hold("core", 1, 3);
        let (_b, mut rb) = l.hold("core", 2, 5);
        let e = l.entries();
        assert_eq!(e.len(), 2);
        let body = tick_body("acct", 120_000, &e, false);
        assert_eq!(
            body,
            json!({ "alive": ["acct"], "leaseMs": 120000, "tasks": [
                { "team": "core", "seq": 1, "leaseEpoch": 3 },
                { "team": "core", "seq": 2, "leaseEpoch": 5 }]})
        );
        const { assert!(TICK_COMPLETE, "stage M3h sends complete ticks") };
        assert_eq!(tick_body("acct", 1, &e, true)["complete"], true);
        // The answer names core#2 at epoch 5 (core#1 at another epoch does not count).
        let lost = lost_in(
            &json!({ "lost": [{ "team": "core", "seq": 2, "leaseEpoch": 5 },
                               { "team": "core", "seq": 1, "leaseEpoch": 2 }] }),
            &e,
        );
        assert_eq!(lost, vec![e[1].id]);
        for x in &e {
            l.verdict(
                x.id,
                if lost.contains(&x.id) {
                    Tick::Lost
                } else {
                    Tick::Renewed
                },
            );
        }
        assert_eq!(ra.try_recv(), Ok(Tick::Renewed));
        assert_eq!(rb.try_recv(), Ok(Tick::Lost));
        // A lost lease is not ticked again; a dropped hold is gone too.
        assert_eq!(l.entries().len(), 1);
        drop(_a);
        assert!(l.is_empty());
    }

    #[test]
    fn a_task_the_answer_does_not_account_for_gets_no_verdict() {
        let l = Leases::default();
        let (_a, _) = l.hold("core", 1, 3);
        let (_b, _) = l.hold("core", 2, 5);
        let e = l.entries();
        let v = |answer: Value| -> Vec<Option<Tick>> {
            verdicts(&answer, &e).into_iter().map(|(_, t)| t).collect()
        };
        // No `lost` list: nothing is known (before, both counted as renewed).
        assert_eq!(v(json!({ "renewed": 0 })), [None, None]);
        assert_eq!(v(json!({})), [None, None]);
        // `renewed` lower than the tasks not lost: those get no verdict; the lost one is lost.
        assert_eq!(
            v(json!({ "renewed": 0, "lost": [{ "team": "core", "seq": 2, "leaseEpoch": 5 }] })),
            [None, Some(Tick::Lost)]
        );
        // Accounted for.
        assert_eq!(
            v(json!({ "renewed": 2, "lost": [] })),
            [Some(Tick::Renewed), Some(Tick::Renewed)]
        );
        assert_eq!(
            v(json!({ "lost": [] })),
            [Some(Tick::Renewed), Some(Tick::Renewed)]
        );
    }

    #[test]
    fn a_task_named_in_released_is_lost_and_a_renewal_moves_the_confirmation() {
        let l = Leases::default();
        let (a, _ra) = l.hold("core", 1, 3);
        let (b, _rb) = l.hold("core", 2, 5);
        let e = l.entries();
        let v: Vec<Option<Tick>> = verdicts(
            &json!({ "renewed": 1, "lost": [],
                     "released": [{ "team": "core", "seq": 2, "leaseEpoch": 5, "reason": "not_held" }] }),
            &e,
        )
        .into_iter()
        .map(|(_, t)| t)
        .collect();
        assert_eq!(v, [Some(Tick::Renewed), Some(Tick::Lost)]);
        let before = a.confirmed();
        std::thread::sleep(Duration::from_millis(5));
        l.verdict(e[0].id, Tick::Renewed);
        l.verdict(e[1].id, Tick::Lost);
        assert!(a.confirmed() > before);
        assert!(a.fresh(Duration::from_secs(60)) && !a.lost());
        assert!(b.lost() && !b.fresh(Duration::from_secs(60)));
        assert!(!a.fresh(Duration::ZERO), "older than the self-stop");
    }

    #[test]
    fn the_self_stop_must_come_before_the_rescue_and_fit_two_ticks() {
        let s = Duration::from_secs;
        const { assert!(SELF_STOP_SECS < SERVER_RESCUE_SECS) };
        check_timing(s(SELF_STOP_SECS), s(TICK_SECS), s(120)).unwrap();
        assert!(check_timing(s(90), s(30), s(120))
            .unwrap_err()
            .contains("rescue"));
        assert!(check_timing(s(100), s(30), s(120)).is_err());
        assert!(check_timing(s(60), s(31), s(120))
            .unwrap_err()
            .contains("two lease ticks"));
        assert!(check_timing(s(60), s(0), s(120)).is_err());
        assert!(check_timing(s(60), s(30), s(60))
            .unwrap_err()
            .contains("lease"));
        check_timing(Duration::from_secs(3), Duration::from_millis(300), s(60)).unwrap();
    }

    #[tokio::test]
    async fn a_complete_tick_waits_for_no_claim_in_flight() {
        let l = Leases::default();
        let g = l.claiming().await;
        assert!(
            l.gate.clone().try_write_owned().is_err(),
            "a claim is in flight"
        );
        drop(g);
        let w = l.gate.clone().try_write_owned().unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), l.claiming())
                .await
                .is_err(),
            "a claim waits for the complete tick's answer"
        );
        drop(w);
        let (h, _) = l.hold("core", 7, 1);
        let e = l.entries();
        assert!(l.listed(&e[0]));
        h.unlist();
        assert!(!l.listed(&e[0]), "left out of the tick body only");
        assert_eq!(l.entries().len(), 1);
    }

    #[tokio::test]
    async fn a_claim_between_reading_the_tasks_and_the_gate_is_never_left_out_of_a_complete_tick() {
        let l = Leases::default();
        let (_a, _) = l.hold("core", 1, 3);
        let claimed: std::sync::Mutex<Option<Hold>> = std::sync::Mutex::new(None);
        let (gate, entries, listed) = l.snapshot(|| {
            // A claim that gets through now registers its hold and lets the gate go.
            if let Ok(g) = l.gate.clone().try_read_owned() {
                let (h, _) = l.hold("core", 2, 1);
                *claimed.lock().unwrap() = Some(h);
                drop(g);
            }
        });
        let has_new = listed.iter().any(|e| e.seq == 2);
        let claimed_meanwhile = claimed.lock().unwrap().is_some();
        assert!(gate.is_some(), "no claim was in flight before");
        assert!(
            !claimed_meanwhile || has_new,
            "a complete tick that leaves out the task claimed meanwhile: {entries:?}"
        );
    }

    #[test]
    fn a_wall_clock_jump_makes_the_hold_stale_although_the_monotonic_clock_did_not_move() {
        let l = Leases::default();
        let (h, _) = l.hold("core", 1, 3);
        assert!(h.fresh(Duration::from_secs(60)));
        h.age_wall(Duration::from_secs(3600));
        assert!(h.confirmed().elapsed() < Duration::from_secs(60));
        assert!(!h.fresh(Duration::from_secs(60)), "an hour asleep");
        // A renewal sets both clocks again.
        let id = l.entries()[0].id;
        l.verdict(id, Tick::Renewed);
        assert!(h.fresh(Duration::from_secs(60)));
    }
}
