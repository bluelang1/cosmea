//! Presence reports (`PUT /v1/runner/presence`): what this computer serves and how its pool
//! stands, at a steady interval and at once when what it serves, its pool's idle and busy
//! counts or its products' usage limits change (stage M2d; with workers off the counts are 0).

use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::watch;

use super::log::Log;
use super::settings::{check_available, served_names, Repo, Settings};
use super::SharedStatus;
use crate::api::{explain, Api};
use crate::Token;

/// Stage M4j C-W1: whether the server takes presence `accepts.companyOnly` and `planKind`
/// (step S-W2; the server refuses unknown fields). Flipped to true by step C-W4 (S-W2 is
/// merged). While false neither field is sent, and a runner that would need `companyOnly`
/// (`[accept] same_company = true`) takes no other account's task at all. A consumer plan
/// never sends `companyOnly` ([`super::matching::SAME_COMPANY_PERSONAL`]).
pub const SERVER_HAS_COMPANY_FIELDS: bool = true;

/// Stage M4j C-W1: the `accepts` object and `planKind` for what this runner takes from other
/// accounts. `accepts` is absent when it takes none (the server's default: own tasks only, so
/// the body is the one before C-W1).
pub fn accepts_of(
    foreign: &super::matching::Foreign,
    plan: Option<super::plan::PlanKind>,
    server_has_company: bool,
) -> (Option<Value>, Option<&'static str>) {
    let plan = plan.filter(|_| server_has_company).map(|p| p.name());
    if !foreign.any() {
        return (None, plan);
    }
    let mut classes = Vec::new();
    if foreign.read {
        classes.push("read");
    }
    if foreign.code {
        classes.push("code");
    }
    let mut a = json!({ "scope": "any", "classes": classes, "writeOnly": foreign.code });
    if server_has_company {
        a["companyOnly"] = json!(foreign.company_only);
    }
    if let Some(t) = foreign.daily_max_tokens {
        a["dailyMaxTokens"] = json!(t);
    }
    if let Some(m) = foreign.daily_max_cost_micros {
        a["dailyMaxCostUsd"] = json!(m as f64 / 1e6);
    }
    (Some(a), plan)
}

/// Total and free memory in bytes, when this system tells (Linux `/proc/meminfo`; macOS
/// `sysctl hw.memsize` and `vm_stat`). Never fails: unknown is None.
pub fn memory() -> (Option<i64>, Option<i64>) {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let kb = |key: &str| {
            text.lines()
                .find(|l| l.starts_with(key))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|n| n.parse::<i64>().ok())
                .map(|n| n * 1024)
        };
        (kb("MemTotal:"), kb("MemAvailable:"))
    }
    #[cfg(target_os = "macos")]
    {
        let run = |cmd: &str, args: &[&str]| {
            std::process::Command::new(cmd)
                .args(args)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
        };
        let total = run("/usr/sbin/sysctl", &["-n", "hw.memsize"])
            .and_then(|s| s.trim().parse::<i64>().ok());
        let free = run("/usr/bin/vm_stat", &[]).and_then(|s| {
            let page = s
                .lines()
                .next()
                .and_then(|l| l.split("page size of ").nth(1))
                .and_then(|r| r.split_whitespace().next())
                .and_then(|n| n.parse::<i64>().ok())?;
            let pages = |key: &str| {
                s.lines()
                    .find(|l| l.starts_with(key))
                    .and_then(|l| l.split(':').nth(1))
                    .and_then(|n| n.trim().trim_end_matches('.').parse::<i64>().ok())
                    .unwrap_or(0)
            };
            Some((pages("Pages free") + pages("Pages inactive")) * page)
        });
        let free = match (total, free) {
            (Some(t), Some(f)) => Some(f.min(t)),
            (_, f) => f,
        };
        (total, free)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        (None, None)
    }
}

/// The report body: `settings` with the repositories served now and the memory numbers.
pub fn body(
    settings: &Settings,
    repositories: &[String],
    memory: (Option<i64>, Option<i64>),
    pool: Option<&super::PoolStatus>,
    now_unix: i64,
    isolation: Option<&str>,
    work_refused: bool,
) -> Value {
    body_with(
        settings,
        repositories,
        memory,
        pool,
        now_unix,
        isolation,
        work_refused,
        (None, None),
    )
}

/// [`body`] with stage M4j C-W1's `accepts` and `planKind` ([`accepts_of`]).
#[allow(clippy::too_many_arguments)]
pub fn body_with(
    settings: &Settings,
    repositories: &[String],
    memory: (Option<i64>, Option<i64>),
    pool: Option<&super::PoolStatus>,
    now_unix: i64,
    isolation: Option<&str>,
    work_refused: bool,
    accepts: (Option<Value>, Option<&str>),
) -> Value {
    // Usage limits still running, in whole seconds from now (the server keeps the end).
    let limited: Vec<Value> = pool
        .map(|p| p.limited.as_slice())
        .unwrap_or_default()
        .iter()
        .filter(|l| l.until_unix > now_unix)
        .map(|l| json!({ "product": l.product, "forSecs": (l.until_unix - now_unix).min(7 * 24 * 3600) }))
        .collect();
    let mut b = json!({
        "products": settings.products,
        "types": settings.types,
        "repositories": repositories,
        "poolMin": settings.pool_min,
        "poolMax": settings.pool_max,
        "workersIdle": pool.map_or(0, |p| p.idle),
        "workersBusy": pool.map_or(0, |p| p.busy),
        "memoryTotal": memory.0,
        "memoryFree": memory.1,
        "limited": limited,
        "clientVersion": crate::api::VERSION,
    });
    // Stage M4h step 1: declared only when workers really run in containers (the docker CLI
    // answered at start); without it the server keeps `none`, as before.
    if let Some(i) = isolation {
        b["isolation"] = json!(i);
    }
    // A runner that refused to work (container mode without its transport) does not look
    // able to take any.
    if work_refused {
        b["poolMin"] = json!(0);
        b["poolMax"] = json!(0);
    }
    if let Some(a) = accepts.0 {
        b["accepts"] = a;
    }
    if let Some(p) = accepts.1 {
        b["planKind"] = json!(p);
    }
    b
}

/// What a report's answer means for the runner.
pub enum Sent {
    Ok,
    /// The token is no longer accepted: the runner stops.
    Unauthorized,
    /// Try again after this long.
    Later(Duration),
}

pub async fn send(api: &Api, token: &Token, body: &Value, log: &Log) -> Sent {
    match api
        .put_json_authed("/v1/runner/presence", token, body)
        .await
    {
        Ok(r) if r.status.is_success() => Sent::Ok,
        Ok(r) if r.status == reqwest::StatusCode::UNAUTHORIZED => Sent::Unauthorized,
        Ok(r) => {
            log.warn(format!("presence report refused: {}", explain(&r)));
            Sent::Later(Duration::from_secs(
                r.retry_after.unwrap_or(10).clamp(1, 300),
            ))
        }
        Err(e) => {
            log.warn(format!("presence report failed: {e}"));
            Sent::Later(Duration::from_secs(5))
        }
    }
}

/// Report every `every`, and at once when the served repositories change (a repository
/// appeared or went away on disk). The repositories are looked at every `min(every, 5 s)` off
/// the runtime thread and published on `repos`, which the matching follows too, so presence
/// and decisions never disagree. The body (with memory, also read off the runtime thread) is
/// built only when a report is due. Ends on shutdown or when the token is refused (then it
/// sets `stop`).
#[allow(clippy::too_many_arguments)]
pub async fn run(
    api: Api,
    token: Token,
    settings: Settings,
    every: Duration,
    log: Log,
    status: SharedStatus,
    mut shutdown: watch::Receiver<bool>,
    stop: watch::Sender<bool>,
    repos: watch::Sender<Vec<Repo>>,
) {
    type Shape = (
        Vec<String>,
        Option<(u32, u32, Vec<String>)>,
        (super::matching::Foreign, Option<super::plan::PlanKind>),
    );
    let mut last: Option<(Shape, tokio::time::Instant)> = None;
    let mut retry_at = tokio::time::Instant::now();
    let tick = every.min(Duration::from_secs(5));
    loop {
        if *shutdown.borrow() {
            return;
        }
        let current = repos.borrow().clone();
        let checked = match tokio::task::spawn_blocking(move || check_available(current)).await {
            Ok(c) => c,
            Err(_) => repos.borrow().clone(),
        };
        let served = served_names(&checked);
        // What changes the report at once: the repositories served, the pool's numbers and
        // the products at a usage limit.
        let (pool, isolation, work_refused, foreign, plan) = {
            let st = status.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.pool.clone(),
                st.isolation.clone(),
                st.work_refused,
                st.foreign.clone(),
                st.plan,
            )
        };
        let shape = (
            served.clone(),
            pool.as_ref().map(|p| {
                (
                    p.idle,
                    p.busy,
                    p.limited
                        .iter()
                        .map(|l| l.product.clone())
                        .collect::<Vec<_>>(),
                )
            }),
            (foreign.clone(), plan),
        );
        repos.send_if_modified(|cur| {
            if *cur != checked {
                *cur = checked;
                true
            } else {
                false
            }
        });
        let now = tokio::time::Instant::now();
        let changed = last.as_ref().is_some_and(|(prev, _)| *prev != shape);
        let served_changed = last.as_ref().is_some_and(|(prev, _)| prev.0 != shape.0);
        let due = match &last {
            None => true,
            Some((_, at)) => changed || now.duration_since(*at) >= every,
        } && now >= retry_at;
        if due {
            if served_changed {
                log.info("what this runner serves changed: reporting it");
            }
            let mem = tokio::task::spawn_blocking(memory)
                .await
                .unwrap_or((None, None));
            let now_unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let b = body_with(
                &settings,
                &served,
                mem,
                pool.as_ref(),
                now_unix,
                isolation.as_deref(),
                work_refused,
                accepts_of(&foreign, plan, SERVER_HAS_COMPANY_FIELDS),
            );
            match send(&api, &token, &b, &log).await {
                Sent::Ok => {
                    if last.is_none() {
                        log.info("presence reported");
                    } else {
                        log.debug("presence reported");
                    }
                    {
                        let mut st = status.lock().unwrap_or_else(|e| e.into_inner());
                        st.presence_at = Some(super::log::utc_now());
                        // Stage M4j C-W1 review: what the server now knows this runner accepts
                        // (a foreign claim waits for it).
                        st.accepts_acked = Some(b.get("accepts").cloned());
                    }
                    last = Some((shape, tokio::time::Instant::now()));
                }
                Sent::Unauthorized => {
                    log.error("the server no longer accepts this computer's token: stopping (run `cosmea login` again)");
                    let _ = stop.send(true);
                    return;
                }
                Sent::Later(d) => retry_at = tokio::time::Instant::now() + d,
            }
        }
        tokio::select! {
            r = shutdown.changed() => if r.is_err() { return },
            _ = tokio::time::sleep(tick) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{LimitedStatus, PoolStatus};

    #[test]
    fn the_report_carries_the_pool_counts_and_running_usage_limits() {
        let s = Settings::parse(
            "teams = [\"t\"]\nproducts = [\"claude\", \"codex\"]\ntypes = [\"implement\"]\npool_max = 3\n",
        )
        .unwrap();
        let off = body(&s, &[], (None, None), None, 1000, None, false);
        assert!(off.get("isolation").is_none());
        let c = body(&s, &[], (None, None), None, 1000, Some("container"), false);
        assert_eq!(c["isolation"], "container");
        assert_eq!(c["poolMax"], 3);
        let r = body(&s, &[], (None, None), None, 1000, None, true);
        assert_eq!(
            (r["poolMin"].clone(), r["poolMax"].clone()),
            (json!(0), json!(0))
        );
        assert!(r.get("isolation").is_none());
        assert_eq!(
            (off["workersIdle"].clone(), off["workersBusy"].clone()),
            (json!(0), json!(0))
        );
        assert_eq!(off["limited"], json!([]));
        let p = PoolStatus {
            min: 0,
            max: 3,
            idle: 1,
            busy: 2,
            limited: vec![
                LimitedStatus {
                    product: "claude".into(),
                    until: String::new(),
                    until_unix: 1600,
                },
                LimitedStatus {
                    product: "codex".into(),
                    until: String::new(),
                    until_unix: 900,
                },
            ],
            ..PoolStatus::default()
        };
        let b = body(&s, &[], (None, None), Some(&p), 1000, None, false);
        assert_eq!(b["poolMax"], 3);
        assert_eq!(
            (b["workersIdle"].clone(), b["workersBusy"].clone()),
            (json!(1), json!(2))
        );
        // Only limits still running, in seconds from now.
        assert_eq!(
            b["limited"],
            json!([{ "product": "claude", "forSecs": 600 }])
        );
    }

    #[test]
    fn default_settings_send_the_body_from_before_c_w1() {
        use crate::runner::matching::{foreign_policy, Foreign};
        use crate::runner::plan::PlanKind;
        let s =
            Settings::parse("teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n")
                .unwrap();
        // What `body` sent before C-W1, key for key and byte for byte.
        let before = json!({
            "products": ["claude"], "types": ["implement"], "repositories": ["r"],
            "poolMin": 0, "poolMax": 1, "workersIdle": 0, "workersBusy": 0,
            "memoryTotal": 8, "memoryFree": 4, "limited": [],
            "clientVersion": crate::api::VERSION,
        });
        let r = ["r".to_string()];
        let old = body(&s, &r, (Some(8), Some(4)), None, 0, None, false);
        assert_eq!(old.to_string(), before.to_string());
        // Default settings, every plan kind, both values of the server constant and of
        // BUNDLE_JOBS_BUILT: still byte-identical while the server has no company fields.
        for plan in [None, Some(PlanKind::ApiKey), Some(PlanKind::Consumer)] {
            for built in [false, true] {
                let f = foreign_policy(&s.accept, plan, false, built, false);
                assert_eq!(f, Foreign::default());
                // Review item 7: the same with the company fields on the server (the value
                // now in use).
                assert_eq!(
                    foreign_policy(&s.accept, plan, true, built, false),
                    Foreign::default()
                );
                let b = body_with(
                    &s,
                    &r,
                    (Some(8), Some(4)),
                    None,
                    0,
                    None,
                    false,
                    accepts_of(&f, plan, false),
                );
                assert_eq!(b.to_string(), before.to_string());
                // With the company fields: only `planKind` is added.
                let b = body_with(
                    &s,
                    &r,
                    (Some(8), Some(4)),
                    None,
                    0,
                    None,
                    false,
                    accepts_of(&f, plan, true),
                );
                assert!(b.get("accepts").is_none());
                assert_eq!(
                    b.get("planKind").and_then(Value::as_str),
                    plan.map(|p| p.name())
                );
            }
        }
    }

    #[test]
    fn accepts_is_declared_as_the_server_defines_it() {
        use crate::runner::matching::foreign_policy;
        use crate::runner::plan::PlanKind;
        let with = |t: &str| {
            Settings::parse(&format!(
                "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n[accept]\n{t}\n"
            ))
            .unwrap()
        };
        let both = with("scope = \"any\"\nclasses = [\"read\", \"code\"]\ndaily_max_tokens = 5000\ndaily_max_cost_usd = 2.5");
        // Write-only jobs not built: read only, no writeOnly, no code.
        let f = foreign_policy(&both.accept, Some(PlanKind::ApiKey), false, false, false);
        assert_eq!(
            accepts_of(&f, Some(PlanKind::ApiKey), false),
            (
                Some(
                    json!({ "scope": "any", "classes": ["read"], "writeOnly": false, "dailyMaxTokens": 5000, "dailyMaxCostUsd": 2.5 })
                ),
                None
            )
        );
        // Built: code and writeOnly.
        let f = foreign_policy(&both.accept, Some(PlanKind::ApiKey), false, true, false);
        let (a, _) = accepts_of(&f, Some(PlanKind::ApiKey), false);
        assert_eq!(a.as_ref().unwrap()["classes"], json!(["read", "code"]));
        assert_eq!(a.unwrap()["writeOnly"], true);
        // With the company fields: companyOnly and planKind.
        let (a, p) = accepts_of(&f, Some(PlanKind::ApiKey), true);
        assert_eq!(a.unwrap()["companyOnly"], false);
        assert_eq!(p, Some("api_key"));
        // Consumer with the switch: nothing declared (scope own), under both server values
        // (the switch is not available with a personal subscription); planKind is still sent.
        let sc = with("scope = \"any\"\nclasses = [\"read\"]\nsame_company = true");
        for built in [false, true] {
            let f = foreign_policy(&sc.accept, Some(PlanKind::Consumer), false, built, false);
            assert_eq!(
                accepts_of(&f, Some(PlanKind::Consumer), false),
                (None, None)
            );
            let f = foreign_policy(&sc.accept, Some(PlanKind::Consumer), true, built, false);
            assert_eq!(
                accepts_of(&f, Some(PlanKind::Consumer), true),
                (None, Some("consumer"))
            );
        }
        // Another plan with the switch: companyOnly once the server can filter by company.
        let f = foreign_policy(&sc.accept, Some(PlanKind::Company), true, true, false);
        let (a, p) = accepts_of(&f, Some(PlanKind::Company), true);
        assert_eq!(
            a.unwrap(),
            json!({ "scope": "any", "classes": ["read"], "writeOnly": false, "companyOnly": true })
        );
        assert_eq!(p, Some("company"));
        // Consumer without the switch: nothing, under both server values.
        let r = with("scope = \"any\"\nclasses = [\"read\"]");
        for co in [false, true] {
            let f = foreign_policy(&r.accept, Some(PlanKind::Consumer), co, true, false);
            assert!(accepts_of(&f, Some(PlanKind::Consumer), co).0.is_none());
        }
        // The body carries them.
        let f = foreign_policy(&r.accept, Some(PlanKind::Company), false, false, false);
        let b = body_with(
            &r,
            &[],
            (None, None),
            None,
            0,
            None,
            false,
            accepts_of(&f, Some(PlanKind::Company), false),
        );
        assert_eq!(
            b["accepts"],
            json!({ "scope": "any", "classes": ["read"], "writeOnly": false })
        );
        assert!(b.get("planKind").is_none());
    }
}
