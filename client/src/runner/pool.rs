//! The worker pool: slots per product, how many to open and close, the usage
//! limits products report, and the suggested size.
//!
//! **What "warm" means here.** A Claude Code process is started with its working directory
//! (the task's worktree), its settings file (the permission profile and sandbox computed for
//! that worktree and the other task directories), its MCP configuration (holding that task's
//! one-time worker key) and its rules. None of these exist before the task is claimed, and
//! none can be changed in a running process, so a process started before its task is known
//! could serve no task safely; and one process (one conversation) is never given a second
//! task. A pool **slot** is therefore capacity, not a process: an idle slot runs nothing, and
//! its process is started when a task is claimed for it (the sequence is unchanged).
//! `pool_min` keeps that many slots open (reported as idle workers); more open while there
//! is work this runner would take, one per `pool_grow_secs`, up to `pool_max`; a slot idle
//! for `pool_idle_secs` above `pool_min` closes. Since no process outlives its task, there is
//! nothing to recycle: `maxTasks` / `maxLifetime` from the design are not settings.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;
use tokio::time::Instant;

use super::worker::Limit;
use crate::help_i18n::Lang;
use crate::msg_i18n as msg;

/// The server's longest usage limit (`server/src/runners.rs` `LIMIT_MAX_SECS`).
pub const LIMIT_MAX_SECS: i64 = 7 * 24 * 3600;

/// What one worker process uses, for the suggestion (the design's figure).
pub const PER_WORKER_BYTES: i64 = 1 << 30;
/// Memory left for the rest of the computer before any worker.
pub const RESERVED_BYTES: i64 = 4 << 30;
/// The suggestion never goes above this (the provider's usage limit is the real ceiling).
pub const SUGGEST_CAP: u32 = 6;

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Products at their usage limit and until when (Unix seconds); shared by the runs, which
/// set it the moment the product says so, and the runner, which stops claiming for them.
#[derive(Clone, Default)]
pub struct UsageLimits(Arc<Mutex<BTreeMap<String, i64>>>);

impl UsageLimits {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, i64>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `product` is limited until the time it gave, else for `default`; at most a week. A
    /// later time already known is kept. Returns the time.
    pub fn set(&self, product: &str, l: Limit, default: Duration) -> i64 {
        let now = unix_now();
        let until = l
            .resets_at
            .filter(|t| *t > now)
            .unwrap_or(now + default.as_secs().max(1) as i64)
            .min(now + LIMIT_MAX_SECS);
        let mut m = self.lock();
        let e = m.entry(product.to_string()).or_insert(until);
        *e = (*e).max(until);
        *e
    }

    /// The limits still running at `now` (expired ones are dropped).
    pub fn current_at(&self, now: i64) -> BTreeMap<String, i64> {
        let mut m = self.lock();
        m.retain(|_, t| *t > now);
        m.clone()
    }

    pub fn current(&self) -> BTreeMap<String, i64> {
        self.current_at(unix_now())
    }
}

/// One pool slot: capacity for one worker of `product`. While `task` is set, a run (and its
/// one agent process) is going on in it.
pub struct Slot {
    pub id: u32,
    pub product: String,
    pub task: Option<(String, i64)>,
    pub stop: Option<watch::Sender<bool>>,
    pub handle: Option<tokio::task::JoinHandle<()>>,
    /// When it became idle (for closing) and the same as text (for the status).
    pub idle_since: Instant,
    pub idle_text: String,
}

impl Slot {
    pub fn idle(id: u32, product: &str) -> Slot {
        Slot {
            id,
            product: product.to_string(),
            task: None,
            stop: None,
            handle: None,
            idle_since: Instant::now(),
            idle_text: super::log::utc_now(),
        }
    }

    pub fn is_idle(&self) -> bool {
        self.task.is_none()
    }
}

/// The pool's numbers for one product.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Numbers {
    pub min: u32,
    pub max: u32,
    /// Between two openings while there is backlog.
    pub grow_cooldown: Duration,
    /// An idle slot above `min` closes after this.
    pub idle_timeout: Duration,
}

/// How many slots to open now: up to `min` at once; then one more when tasks wait that the
/// idle slots cannot take, below `max`, and the cool-down since the last opening is over.
pub fn to_open(
    open: u32,
    idle: u32,
    backlog: u32,
    n: &Numbers,
    last_grow: Option<Instant>,
    now: Instant,
) -> u32 {
    if open < n.min {
        return n.min - open;
    }
    let cooled = last_grow.is_none_or(|t| now.saturating_duration_since(t) >= n.grow_cooldown);
    u32::from(backlog > idle && open < n.max && cooled)
}

/// Which idle slots to close: those idle for `idle_timeout`, longest idle first, while more
/// than `min` stay open. `idle` is (slot id, idle since).
pub fn to_close(open: u32, idle: &[(u32, Instant)], n: &Numbers, now: Instant) -> Vec<u32> {
    let mut due: Vec<(u32, Instant)> = idle
        .iter()
        .copied()
        .filter(|(_, since)| now.saturating_duration_since(*since) >= n.idle_timeout)
        .collect();
    due.sort_by_key(|(id, since)| (*since, *id));
    let spare = open.saturating_sub(n.min) as usize;
    due.into_iter().take(spare).map(|(id, _)| id).collect()
}

/// The suggested `pool_max` from the cores and free memory: `min(cores, (free - 4 GiB) /
/// per worker, 6)`, never below 1, with the reasoning.
pub fn suggested_max(cores: Option<usize>, free: Option<i64>, per_worker: i64) -> (u32, String) {
    suggested_max_in(Lang::En, cores, free, per_worker)
}

/// [`suggested_max`] with the reasoning in `lang`.
pub fn suggested_max_in(
    lang: Lang,
    cores: Option<usize>,
    free: Option<i64>,
    per_worker: i64,
) -> (u32, String) {
    let by_cores = cores.map(|c| c.max(1) as u32);
    let by_memory = free.map(|f| ((f - RESERVED_BYTES).max(0) / per_worker.max(1)) as u32);
    let n = [by_cores, by_memory, Some(SUGGEST_CAP)]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(1)
        .max(1);
    let gib = |b: i64| format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64);
    let why = msg::pool_why(
        lang,
        by_cores.map_or_else(|| msg::pool_unknown(lang), |c| c.to_string()),
        free.map_or_else(|| msg::pool_unknown(lang), gib),
        gib(per_worker),
        gib(RESERVED_BYTES),
        SUGGEST_CAP,
    );
    (n, why)
}

/// The runner's workers: the setup, the pool's slots and what every run shares.
pub struct Work {
    pub setup: super::job::WorkSetup,
    pub grants: super::worker_api::Grants,
    pub leases: super::lease::Leases,
    pub limits: UsageLimits,
    /// Every product with workers here, by name.
    pub products: BTreeMap<String, Arc<dyn super::worker::Product>>,
    pub slots: Vec<Slot>,
    /// The last opening for backlog, per product (the cool-down runs from it).
    pub last_grow: std::collections::HashMap<String, Instant>,
    pub next_id: u32,
    /// Tasks not to take again before the time (a failed run released them).
    pub cooldown: std::collections::HashMap<(String, i64), Instant>,
    /// Repositories no task is taken for until the runner restarts.
    pub blocked: std::collections::HashSet<std::path::PathBuf>,
    /// Tasks this runner does not take again until it restarts (a write-only
    /// task whose worker changed nothing).
    pub blocked_tasks: std::collections::HashSet<(String, i64)>,
    /// The runner-wide lease ticker.
    pub ticker: Option<tokio::task::JoinHandle<()>>,
    pub suggestion: (u32, String),
    /// When the pool is looked at next (idle slots, usage limits, cool-downs).
    pub next_look: Instant,
}

impl Work {
    pub fn new(setup: super::job::WorkSetup) -> Work {
        let mut products: BTreeMap<String, Arc<dyn super::worker::Product>> = BTreeMap::new();
        for p in std::iter::once(&setup.product).chain(setup.more_products.iter()) {
            products
                .entry(p.name().to_string())
                .or_insert_with(|| p.clone());
        }
        Work {
            setup,
            grants: Default::default(),
            leases: Default::default(),
            limits: Default::default(),
            products,
            slots: Vec::new(),
            last_grow: Default::default(),
            next_id: 1,
            cooldown: Default::default(),
            blocked: Default::default(),
            blocked_tasks: Default::default(),
            ticker: None,
            suggestion: (1, String::new()),
            next_look: Instant::now(),
        }
    }

    /// How often the pool is looked at: a quarter of its shortest timing, 50 ms to 1 s.
    pub fn look_every(&self) -> Duration {
        (self.setup.grow_cooldown.min(self.setup.pool_idle) / 4)
            .clamp(Duration::from_millis(50), Duration::from_secs(1))
    }

    /// Open a new idle slot for `product`; its id.
    pub fn open(&mut self, product: &str) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.slots.push(Slot::idle(id, product));
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbers(min: u32, max: u32) -> Numbers {
        Numbers {
            min,
            max,
            grow_cooldown: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(600),
        }
    }

    #[test]
    fn slots_open_for_backlog_one_per_cool_down_up_to_the_maximum() {
        let now = Instant::now();
        let n = numbers(0, 3);
        // Nothing waits: nothing opens.
        assert_eq!(to_open(0, 0, 0, &n, None, now), 0);
        // The first opening needs no cool-down.
        assert_eq!(to_open(0, 0, 2, &n, None, now), 1);
        // Within the cool-down nothing more; after it, one more.
        assert_eq!(
            to_open(1, 0, 1, &n, Some(now), now + Duration::from_secs(29)),
            0
        );
        assert_eq!(
            to_open(1, 0, 1, &n, Some(now), now + Duration::from_secs(30)),
            1
        );
        // An idle slot takes the waiting task: no opening.
        assert_eq!(to_open(2, 1, 1, &n, None, now), 0);
        // Never above the maximum.
        assert_eq!(to_open(3, 0, 5, &n, None, now), 0);
        // pool_min opens at once, cool-down or not.
        assert_eq!(to_open(0, 0, 0, &numbers(2, 3), Some(now), now), 2);
        // pool_max 1 (the default): exactly one, as before the pool.
        assert_eq!(to_open(1, 0, 4, &numbers(0, 1), None, now), 0);
    }

    #[test]
    fn idle_slots_above_the_minimum_close_after_the_idle_time() {
        let t0 = Instant::now();
        let n = numbers(1, 4);
        let idle = [
            (1, t0),
            (2, t0 + Duration::from_secs(5)),
            (3, t0 + Duration::from_secs(700)),
        ];
        // Not yet idle long enough.
        assert!(to_close(3, &idle, &n, t0 + Duration::from_secs(599)).is_empty());
        // Slot 1 first, then 2; slot 3 is idle too briefly.
        assert_eq!(
            to_close(3, &idle, &n, t0 + Duration::from_secs(605)),
            vec![1, 2]
        );
        // One must stay open (pool_min 1) when all three are due.
        assert_eq!(
            to_close(3, &idle, &n, t0 + Duration::from_secs(2000)),
            vec![1, 2]
        );
        assert_eq!(
            to_close(1, &idle[..1], &n, t0 + Duration::from_secs(2000)),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn the_suggestion_follows_cores_and_free_memory_and_is_at_least_one() {
        let g = 1i64 << 30;
        assert_eq!(suggested_max(Some(4), Some(32 * g), g).0, 4);
        assert_eq!(suggested_max(Some(16), Some(32 * g), g).0, 6);
        assert_eq!(suggested_max(Some(16), Some(6 * g), g).0, 2);
        assert_eq!(suggested_max(Some(16), Some(2 * g), g).0, 1);
        assert_eq!(suggested_max(None, None, g).0, 6);
        let (_, why) = suggested_max(Some(4), Some(8 * g), g);
        assert!(
            why.contains("4 cores") && why.contains("8.0 GiB free"),
            "{why}"
        );
    }

    #[test]
    fn a_usage_limit_runs_until_its_time_or_the_default_and_then_ends() {
        let l = UsageLimits::default();
        let now = unix_now();
        let t = l.set(
            "claude",
            Limit {
                resets_at: Some(now + 100),
            },
            Duration::from_secs(5),
        );
        assert_eq!(t, now + 100);
        // An earlier time does not shorten it; no time means the default.
        assert_eq!(
            l.set("claude", Limit { resets_at: None }, Duration::from_secs(5)),
            now + 100
        );
        let c = l.set("codex", Limit { resets_at: None }, Duration::from_secs(5));
        assert!((now + 5..=now + 6).contains(&c));
        // Never longer than the server accepts.
        let far = l.set(
            "gemini",
            Limit {
                resets_at: Some(now + 10 * LIMIT_MAX_SECS),
            },
            Duration::from_secs(5),
        );
        assert!(far <= unix_now() + LIMIT_MAX_SECS);
        assert_eq!(l.current_at(now).len(), 3);
        assert_eq!(
            l.current_at(now + 50).keys().collect::<Vec<_>>(),
            ["claude", "gemini"]
        );
        assert!(l.current_at(now + 200).contains_key("gemini"));
        assert!(!l.current_at(now + 200).contains_key("claude"));
    }
}
