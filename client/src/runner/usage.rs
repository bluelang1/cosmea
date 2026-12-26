//! Usage and budgets (stage M2e): token numbers per model, the runner's price table and the
//! cost it computes from it, the limits a task runs under, and the totals `runner status`
//! shows. Pure code; the reading of the product's stream is in `worker::claude`, the
//! enforcement in `job`.
//!
//! - Every number from the agent program is untrusted input: negative or non-numbers count as
//!   0, anything above [`MAX_REPORTED`] counts as [`MAX_REPORTED`], sums saturate at
//!   [`MAX_TOTAL`] (the server's own limit), and nothing the program reports later can lower
//!   a number already measured (merges take the larger value).
//! - Cost is never taken from the product (`costUSD`, `total_cost_usd` are ignored): it is
//!   computed here from [`Prices`], in integer pico-dollars. A model without a price makes the
//!   cost unknown (`None`), never a guess.
//! - Prices are US dollars per million tokens, per model, for the four kinds of tokens.

use std::collections::BTreeMap;

use serde::Serialize;

/// The largest number taken from one report of the program (one message, one result).
pub const MAX_REPORTED: i64 = 1_000_000_000;
/// The largest total kept (the server's `MAX_TOKENS`).
pub const MAX_TOTAL: i64 = 1_000_000_000_000;
/// Most models kept apart per attempt; tokens of any further model count under [`OTHER`].
pub const MAX_MODELS: usize = 16;
/// The name tokens of an unnamed or unreadable model are kept under.
pub const UNKNOWN: &str = "unknown";
/// The name of the models past [`MAX_MODELS`].
pub const OTHER: &str = "other";
/// The largest price per million tokens accepted (dollars).
pub const MAX_PRICE: f64 = 10_000.0;
/// The largest cost budget per task accepted (dollars; the server's `MAX_COST_USD`).
pub const MAX_COST: f64 = 1_000_000.0;

/// When the built-in prices were read from the provider's price page. No prices were
/// recorded in this repository when stage M2e was built, so the built-in table is empty:
/// every price comes from the runner settings (`[prices."<model>"]`) until it is filled.
pub const PRICES_AS_OF: &str = "none recorded";

/// The built-in prices: (model, input, output, cache read, cache write), dollars per million
/// tokens, as of [`PRICES_AS_OF`]. Empty on purpose (see there); the settings override and
/// extend it.
pub const BUILTIN_PRICES: [(&str, f64, f64, f64, f64); 0] = [];

/// Token numbers of one report, one turn or a running total.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

/// A number from the program: a non-negative integer (or a finite non-negative float, cut
/// to an integer) at most [`MAX_REPORTED`]; anything else is 0.
pub fn reported(v: &serde_json::Value) -> i64 {
    if let Some(n) = v.as_i64() {
        return n.clamp(0, MAX_REPORTED);
    }
    if let Some(n) = v.as_u64() {
        return n.min(MAX_REPORTED as u64) as i64;
    }
    match v.as_f64() {
        Some(f) if f.is_finite() && f > 0.0 => f.min(MAX_REPORTED as f64) as i64,
        _ => 0,
    }
}

impl Usage {
    pub fn add(&mut self, o: &Usage) {
        let f = |a: i64, b: i64| a.saturating_add(b).clamp(0, MAX_TOTAL);
        self.input = f(self.input, o.input);
        self.output = f(self.output, o.output);
        self.cache_read = f(self.cache_read, o.cache_read);
        self.cache_write = f(self.cache_write, o.cache_write);
    }

    /// The larger of each number.
    pub fn max(&self, o: &Usage) -> Usage {
        Usage {
            input: self.input.max(o.input),
            output: self.output.max(o.output),
            cache_read: self.cache_read.max(o.cache_read),
            cache_write: self.cache_write.max(o.cache_write),
        }
    }

    /// What `o` has above this, per kind (0 where it has less).
    pub fn above(&self, o: &Usage) -> Usage {
        Usage {
            input: (o.input - self.input).max(0),
            output: (o.output - self.output).max(0),
            cache_read: (o.cache_read - self.cache_read).max(0),
            cache_write: (o.cache_write - self.cache_write).max(0),
        }
    }

    /// Every kind together (saturating).
    pub fn total(&self) -> i64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .min(MAX_TOTAL)
    }

    pub fn is_zero(&self) -> bool {
        *self == Usage::default()
    }

    /// From a usage object with `snake` keys (`input_tokens`, …, the API's) or `camel` keys
    /// (`inputTokens`, …, Claude Code's per-model maps), each number checked by [`reported`].
    pub fn from_json(v: &serde_json::Value) -> Usage {
        let pick = |a: &str, b: &str| {
            let x = reported(&v[a]);
            if x > 0 {
                x
            } else {
                reported(&v[b])
            }
        };
        Usage {
            input: pick("input_tokens", "inputTokens"),
            output: pick("output_tokens", "outputTokens"),
            cache_read: pick("cache_read_input_tokens", "cacheReadInputTokens"),
            cache_write: pick("cache_creation_input_tokens", "cacheCreationInputTokens"),
        }
    }
}

/// A model name from the program, as kept: 1-128 of `A-Z a-z 0-9 . _ - : / @ [ ]`, else
/// [`UNKNOWN`] (Claude Code's `<synthetic>` messages, empty names, anything odd).
pub fn model_name(s: &str) -> String {
    let ok = !s.is_empty()
        && s.len() <= 128
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'.' | b'_' | b'-' | b':' | b'/' | b'@' | b'[' | b']')
        });
    if ok {
        s.to_string()
    } else {
        UNKNOWN.to_string()
    }
}

/// Tokens per model, and how many model calls (requests) they came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Meter {
    pub by_model: BTreeMap<String, Usage>,
    pub requests: u64,
}

impl Meter {
    /// The model's entry; past [`MAX_MODELS`] the [`OTHER`] one.
    fn slot(&mut self, model: &str) -> &mut Usage {
        let name = model_name(model);
        let name = if self.by_model.contains_key(&name) || self.by_model.len() < MAX_MODELS {
            name
        } else {
            OTHER.to_string()
        };
        self.by_model.entry(name).or_default()
    }

    /// Add `u` for `model` (empty or zero numbers add nothing).
    pub fn add_usage(&mut self, model: &str, u: &Usage) {
        if !u.is_zero() {
            self.slot(model).add(u);
        }
    }

    /// Add every model of `o` and its requests.
    pub fn add(&mut self, o: &Meter) {
        for (m, u) in &o.by_model {
            self.add_usage(m, u);
        }
        self.requests = self.requests.saturating_add(o.requests);
    }

    /// The larger number of each model and kind, and of the requests.
    pub fn max(&self, o: &Meter) -> Meter {
        let mut out = self.clone();
        for (m, u) in &o.by_model {
            if u.is_zero() {
                continue;
            }
            let e = out.slot(m);
            *e = e.max(u);
        }
        out.requests = out.requests.max(o.requests);
        out
    }

    /// Every model together.
    pub fn sum(&self) -> Usage {
        let mut t = Usage::default();
        for u in self.by_model.values() {
            t.add(u);
        }
        t
    }

    /// Every token of every kind and model.
    pub fn tokens(&self) -> i64 {
        self.sum().total()
    }

    /// The models, most tokens first.
    pub fn models(&self) -> Vec<String> {
        let mut v: Vec<(&String, i64)> = self
            .by_model
            .iter()
            .filter(|(_, u)| !u.is_zero())
            .map(|(m, u)| (m, u.total()))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        v.into_iter().map(|(m, _)| m.clone()).collect()
    }

    /// A model map from the program (`{"<model>": {"inputTokens": …}, …}`).
    pub fn from_model_map(v: &serde_json::Value) -> Meter {
        let mut m = Meter::default();
        if let Some(o) = v.as_object() {
            for (name, u) in o.iter().take(MAX_MODELS * 4) {
                m.add_usage(name, &Usage::from_json(u));
            }
        }
        m
    }
}

/// One model's price in micro-dollars per million tokens (integers: no rounding drift, and
/// the settings stay comparable).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Price {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

/// Dollars per million tokens as micro-dollars: finite, 0 to [`MAX_PRICE`].
pub fn price_micros(dollars: f64) -> Result<u64, String> {
    if !(dollars.is_finite() && (0.0..=MAX_PRICE).contains(&dollars)) {
        return Err(format!("0 to {MAX_PRICE} dollars per million tokens"));
    }
    Ok((dollars * 1_000_000.0).round() as u64)
}

impl Price {
    pub fn dollars(
        input: f64,
        output: f64,
        cache_read: f64,
        cache_write: f64,
    ) -> Result<Price, String> {
        Ok(Price {
            input: price_micros(input)?,
            output: price_micros(output)?,
            cache_read: price_micros(cache_read)?,
            cache_write: price_micros(cache_write)?,
        })
    }

    /// The cost of `u` in pico-dollars (10^-12).
    pub fn picos(&self, u: &Usage) -> u128 {
        let k = |n: i64, p: u64| (n.max(0) as u128) * (p as u128);
        k(u.input, self.input)
            + k(u.output, self.output)
            + k(u.cache_read, self.cache_read)
            + k(u.cache_write, self.cache_write)
    }
}

/// Pico-dollars as dollars.
pub fn dollars(picos: u128) -> f64 {
    picos as f64 / 1e12
}

/// The price table: built-in entries ([`BUILTIN_PRICES`]) overridden and extended by the
/// settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prices(pub BTreeMap<String, Price>);

impl Prices {
    /// The built-in table with `overrides` on top.
    pub fn with(overrides: &BTreeMap<String, Price>) -> Prices {
        let mut t = BTreeMap::new();
        for (m, i, o, r, w) in BUILTIN_PRICES {
            if let Ok(p) = Price::dollars(i, o, r, w) {
                t.insert(m.to_string(), p);
            }
        }
        for (m, p) in overrides {
            t.insert(m.clone(), *p);
        }
        Prices(t)
    }

    /// The price of `model`: its own entry, else the entry it is followed by `-` and exactly
    /// 8 digits (a dated release: `claude-x-1-20260101` takes `claude-x-1`). Nothing else:
    /// `claude-x-5` never prices `claude-x-5-2`. None: unknown.
    pub fn lookup(&self, model: &str) -> Option<Price> {
        if let Some(p) = self.0.get(model) {
            return Some(*p);
        }
        let (base, date) = model.rsplit_once('-')?;
        if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) {
            return self.0.get(base).copied();
        }
        None
    }

    /// The cost of `m` in pico-dollars; None when a model with tokens has no price.
    pub fn picos(&self, m: &Meter) -> Option<u128> {
        let mut total: u128 = 0;
        for (model, u) in &m.by_model {
            if u.is_zero() {
                continue;
            }
            total = total.saturating_add(self.lookup(model)?.picos(u));
        }
        Some(total)
    }

    /// The cost of `m` in dollars (None: unknown).
    pub fn cost(&self, m: &Meter) -> Option<f64> {
        self.picos(m).map(dollars)
    }

    /// The models with tokens in `m` and no price, most tokens first: why [`Prices::cost`]
    /// is None.
    pub fn unpriced(&self, m: &Meter) -> Vec<String> {
        m.models()
            .into_iter()
            .filter(|k| self.lookup(k).is_none())
            .collect()
    }
}

/// How many models without a price a message names before "and N more".
pub const UNPRICED_SHOWN: usize = 3;

/// A model id as printed in a message: cleaned of control and direction characters, at most
/// 80 characters (it comes from the product).
fn shown_model(m: &str) -> String {
    let c = crate::login::clean(m);
    if c.chars().count() > 80 {
        format!("{}…", c.chars().take(80).collect::<String>())
    } else {
        c
    }
}

/// What to add to the runner settings so `model` has a price: its own entry when the name is
/// a plain model id, else the `<model>` placeholder.
pub fn add_price_hint(model: &str) -> String {
    let key = if model_name(model) == model && model != UNKNOWN && model != OTHER {
        model
    } else {
        "<model>"
    };
    format!("add [prices.\"{key}\"] to the runner settings")
}

/// Why a cost is unknown, for a person: the models without a price (cleaned, at most
/// [`UNPRICED_SHOWN`] named) and what to add.
pub fn no_price_text(models: &[String]) -> String {
    match models {
        [] => "a model has no price".into(),
        [one] => format!("no price for {}; {}", shown_model(one), add_price_hint(one)),
        _ => {
            let names: Vec<String> = models
                .iter()
                .take(UNPRICED_SHOWN)
                .map(|m| shown_model(m))
                .collect();
            let list = if models.len() > UNPRICED_SHOWN {
                format!(
                    "{} and {} more",
                    names.join(", "),
                    models.len() - UNPRICED_SHOWN
                )
            } else {
                let (last, rest) = names.split_last().expect("two or more");
                format!("{} and {last}", rest.join(", "))
            };
            format!("no price for {list}; add [prices.\"<model>\"] for each to the runner settings")
        }
    }
}

/// Where a limit came from (said in the release note).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Task,
    Runner,
    Product,
}

impl Source {
    pub fn text(self) -> &'static str {
        match self {
            Source::Task => "the task's budget",
            Source::Runner => "this runner's limit per task",
            Source::Product => "this runner's limit per task for the product",
        }
    }
}

/// The limits of one task: tokens of every kind together, and cost in micro-dollars.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Budget {
    pub max_tokens: Option<(u64, Source)>,
    pub max_cost_micros: Option<(u64, Source)>,
}

fn smaller<T: Ord + Copy>(a: Option<(T, Source)>, b: Option<(T, Source)>) -> Option<(T, Source)> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if y.0 < x.0 { y } else { x }),
        (x, None) => x,
        (None, y) => y,
    }
}

impl Budget {
    /// Each limit the smaller of the two.
    pub fn and(self, o: Budget) -> Budget {
        Budget {
            max_tokens: smaller(self.max_tokens, o.max_tokens),
            max_cost_micros: smaller(self.max_cost_micros, o.max_cost_micros),
        }
    }

    pub fn is_none(&self) -> bool {
        self.max_tokens.is_none() && self.max_cost_micros.is_none()
    }

    /// What `m` crosses, given the table (checked in this order: tokens, then cost).
    pub fn check(&self, m: &Meter, prices: &Prices) -> Option<Crossed> {
        let used = m.tokens().max(0) as u64;
        if let Some((max, from)) = self.max_tokens {
            if used > max {
                return Some(Crossed::Tokens { used, max, from });
            }
        }
        if let Some((max, from)) = self.max_cost_micros {
            match prices.picos(m) {
                Some(p) if p > (max as u128) * 1_000_000 => {
                    return Some(Crossed::Cost {
                        used: dollars(p),
                        max: max as f64 / 1e6,
                        from,
                    })
                }
                Some(_) => {}
                None => {
                    let unpriced = m
                        .by_model
                        .iter()
                        .find(|(k, u)| !u.is_zero() && prices.lookup(k).is_none())
                        .map(|(k, _)| k.clone())
                        .unwrap_or_else(|| UNKNOWN.into());
                    return Some(Crossed::NoPrice {
                        model: unpriced,
                        during: true,
                    });
                }
            }
        }
        None
    }
}

/// A limit that was crossed.
#[derive(Debug, Clone, PartialEq)]
pub enum Crossed {
    Tokens {
        used: u64,
        max: u64,
        from: Source,
    },
    Cost {
        used: f64,
        max: f64,
        from: Source,
    },
    /// A cost budget is set but a model used has no price (no meter: stop rather than guess).
    NoPrice {
        model: String,
        /// It showed while the task ran (else: before the worker started).
        during: bool,
    },
}

impl Crossed {
    /// One sentence for the task's thread: which limit and the numbers (no agent text; the
    /// model name is checked by [`model_name`]).
    pub fn note(&self) -> String {
        match self {
            Crossed::Tokens { used, max, from } => format!(
                "{used} tokens used (all kinds), above {} of {max} tokens.",
                from.text()
            ),
            Crossed::Cost { used, max, from } => {
                format!("${used:.4} used, above {} of ${max:.4}.", from.text())
            }
            Crossed::NoPrice {
                model,
                during: false,
            } => format!(
                "A cost budget is set but the runner has no price for model {} ({}).",
                model_name(model),
                add_price_hint(&model_name(model))
            ),
            Crossed::NoPrice {
                model,
                during: true,
            } => format!(
                "The worker used model {} while the task ran, and a cost budget is set but the runner has no price for it ({}; price every model the product can use).",
                model_name(model),
                add_price_hint(&model_name(model))
            ),
        }
    }
}

/// A task's own budget from its view, when the board has one (`task.budget.maxTokens`,
/// `task.budget.maxCostUsd`; the server stage that adds them comes later, so absence and
/// unreadable values mean no limit; a value of 0 is a limit of 0).
pub fn task_budget(task: &serde_json::Value) -> Budget {
    let b = &task["budget"];
    let tokens = b["maxTokens"]
        .as_u64()
        .filter(|n| *n <= MAX_TOTAL as u64)
        .map(|n| (n, Source::Task));
    let cost = b["maxCostUsd"]
        .as_f64()
        .filter(|c| c.is_finite() && (0.0..=MAX_COST).contains(c))
        .map(|c| ((c * 1e6).round() as u64, Source::Task));
    Budget {
        max_tokens: tokens,
        max_cost_micros: cost,
    }
}

/// Tokens by kind (the board's names).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub total: i64,
}

impl From<Usage> for Tokens {
    fn from(u: Usage) -> Tokens {
        Tokens {
            input: u.input,
            output: u.output,
            cache_read: u.cache_read,
            cache_write: u.cache_write,
            total: u.total(),
        }
    }
}

/// Totals since the runner started, for the runner and for each worker slot.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Totals {
    pub tokens: Tokens,
    /// The cost of the tasks whose cost was known (dollars).
    pub cost_usd: f64,
    /// Tasks whose cost was unknown (a model without a price): not in `costUsd`.
    pub cost_unknown_tasks: u64,
    /// Tasks submitted (or done), released, and ended otherwise (lease lost, release failed).
    pub tasks_done: u64,
    pub tasks_released: u64,
    pub tasks_other: u64,
}

/// How a finished task counts in [`Totals`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Done,
    Released,
    Other,
}

impl Totals {
    pub fn add(&mut self, sum: &Usage, cost: Option<f64>, ended: Ended) {
        let mut u = Usage {
            input: self.tokens.input,
            output: self.tokens.output,
            cache_read: self.tokens.cache_read,
            cache_write: self.tokens.cache_write,
        };
        u.add(sum);
        self.tokens = u.into();
        match cost {
            Some(c) if c.is_finite() && c >= 0.0 => self.cost_usd += c,
            _ => self.cost_unknown_tasks += 1,
        }
        match ended {
            Ended::Done => self.tasks_done += 1,
            Ended::Released => self.tasks_released += 1,
            Ended::Other => self.tasks_other += 1,
        }
    }
}

/// What a worker's current task has used so far (`runner status`).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskUsage {
    pub tokens: Tokens,
    /// Per model, most tokens first.
    pub models: Vec<ModelTokens>,
    /// Dollars from the runner's price table; null when a model has no price.
    pub cost_usd: Option<f64>,
    /// Model calls (requests) seen.
    pub requests: u64,
    /// Seconds since the brief was sent.
    pub duration_secs: u64,
    /// The limits this task runs under (null: none).
    pub max_tokens: Option<u64>,
    pub max_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelTokens {
    pub model: String,
    pub tokens: Tokens,
}

impl TaskUsage {
    pub fn of(m: &Meter, prices: &Prices, budget: &Budget, secs: u64) -> TaskUsage {
        TaskUsage {
            tokens: m.sum().into(),
            models: m
                .models()
                .into_iter()
                .map(|k| ModelTokens {
                    tokens: m.by_model[&k].into(),
                    model: k,
                })
                .collect(),
            cost_usd: prices.cost(m),
            requests: m.requests,
            duration_secs: secs,
            max_tokens: budget.max_tokens.map(|b| b.0),
            max_cost_usd: budget.max_cost_micros.map(|b| b.0 as f64 / 1e6),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn u(i: i64, o: i64, r: i64, w: i64) -> Usage {
        Usage {
            input: i,
            output: o,
            cache_read: r,
            cache_write: w,
        }
    }

    #[test]
    fn reported_numbers_are_checked_and_capped() {
        assert_eq!(reported(&json!(12)), 12);
        assert_eq!(reported(&json!(-5)), 0);
        assert_eq!(reported(&json!("7")), 0);
        assert_eq!(reported(&json!(null)), 0);
        assert_eq!(reported(&json!(1e30)), MAX_REPORTED);
        assert_eq!(reported(&json!(u64::MAX)), MAX_REPORTED);
        assert_eq!(reported(&json!(3.9)), 3);
        let x = Usage::from_json(
            &json!({"input_tokens": 5, "outputTokens": 6, "cache_read_input_tokens": -1, "cacheCreationInputTokens": 9}),
        );
        assert_eq!(x, u(5, 6, 0, 9));
    }

    #[test]
    fn sums_saturate_and_merges_never_lower() {
        let mut a = u(MAX_TOTAL - 1, 0, 0, 0);
        a.add(&u(MAX_REPORTED, 1, 1, 1));
        assert_eq!(a.input, MAX_TOTAL);
        assert!(u(i64::MAX, i64::MAX, i64::MAX, i64::MAX).total() <= MAX_TOTAL);
        assert_eq!(u(5, 1, 0, 0).max(&u(2, 3, 0, 0)), u(5, 3, 0, 0));
        assert_eq!(u(5, 1, 0, 0).above(&u(7, 0, 2, 0)), u(2, 0, 2, 0));
        let mut m = Meter::default();
        m.add_usage("claude-x", &u(10, 0, 0, 0));
        let lower = {
            let mut l = Meter::default();
            l.add_usage("claude-x", &u(1, 0, 0, 0));
            l
        };
        assert_eq!(m.max(&lower), m);
    }

    #[test]
    fn model_names_are_checked_and_capped_in_number() {
        assert_eq!(
            model_name("claude-haiku-4-5-20251001"),
            "claude-haiku-4-5-20251001"
        );
        assert_eq!(model_name("<synthetic>"), UNKNOWN);
        assert_eq!(model_name("a b"), UNKNOWN);
        assert_eq!(model_name(&"x".repeat(200)), UNKNOWN);
        let mut m = Meter::default();
        for i in 0..40 {
            m.add_usage(&format!("m{i}"), &u(1, 0, 0, 0));
        }
        assert_eq!(m.by_model.len(), MAX_MODELS + 1);
        assert_eq!(m.by_model[OTHER].input, 40 - MAX_MODELS as i64);
        assert_eq!(m.tokens(), 40);
    }

    #[test]
    fn an_unknown_cost_names_the_models_without_a_price_and_what_to_add() {
        let mut o = BTreeMap::new();
        o.insert(
            "claude-priced".to_string(),
            Price::dollars(1.0, 1.0, 1.0, 1.0).unwrap(),
        );
        let p = Prices::with(&o);
        let mut m = Meter::default();
        m.add_usage("claude-priced", &u(100, 0, 0, 0));
        assert!(p.unpriced(&m).is_empty());
        assert_eq!(no_price_text(&p.unpriced(&m)), "a model has no price");
        // One.
        m.add_usage("claude-opus-5-6", &u(5, 0, 0, 0));
        assert_eq!(p.cost(&m), None);
        assert_eq!(p.unpriced(&m), vec!["claude-opus-5-6".to_string()]);
        assert_eq!(
            no_price_text(&p.unpriced(&m)),
            "no price for claude-opus-5-6; add [prices.\"claude-opus-5-6\"] to the runner settings"
        );
        // Several (most tokens first).
        m.add_usage("claude-b", &u(50, 0, 0, 0));
        assert_eq!(
            no_price_text(&p.unpriced(&m)),
            "no price for claude-b and claude-opus-5-6; add [prices.\"<model>\"] for each to the runner settings"
        );
        m.add_usage("claude-c", &u(40, 0, 0, 0));
        assert_eq!(
            no_price_text(&p.unpriced(&m)),
            "no price for claude-b, claude-c and claude-opus-5-6; add [prices.\"<model>\"] for each to the runner settings"
        );
        // More than the cap.
        m.add_usage("claude-d", &u(3, 0, 0, 0));
        m.add_usage("claude-e", &u(2, 0, 0, 0));
        assert_eq!(p.unpriced(&m).len(), 5);
        assert_eq!(
            no_price_text(&p.unpriced(&m)),
            "no price for claude-b, claude-c, claude-opus-5-6 and 2 more; add [prices.\"<model>\"] for each to the runner settings"
        );
    }

    #[test]
    fn a_hostile_model_id_is_cleaned_and_never_put_in_the_hint() {
        let evil = "evil\u{1b}[31m\nnext\u{202e}line\"".to_string();
        let t = no_price_text(std::slice::from_ref(&evil));
        assert!(!t.chars().any(|c| c.is_control()), "{t:?}");
        assert!(!t.contains('\u{202e}'), "{t:?}");
        assert_eq!(
            t,
            "no price for evil[31mnextline\"; add [prices.\"<model>\"] to the runner settings"
        );
        let long = "m".repeat(300);
        let t = no_price_text(&[long.clone(), evil]);
        assert!(t.contains(&format!("{}…", "m".repeat(80))), "{t}");
        assert!(!t.contains(&"m".repeat(81)), "{t}");
        // The placeholder for what is not a plain model id, and for the catch-all names.
        assert_eq!(
            add_price_hint("(the program's default; set the product's model)"),
            "add [prices.\"<model>\"] to the runner settings"
        );
        assert_eq!(
            add_price_hint(OTHER),
            "add [prices.\"<model>\"] to the runner settings"
        );
    }

    #[test]
    fn cost_comes_from_the_table_and_an_unknown_model_makes_it_unknown() {
        let mut o = BTreeMap::new();
        o.insert(
            "claude-test-1".to_string(),
            Price::dollars(1.0, 2.0, 0.5, 1.5).unwrap(),
        );
        o.insert(
            "claude-test".to_string(),
            Price::dollars(100.0, 100.0, 100.0, 100.0).unwrap(),
        );
        let p = Prices::with(&o);
        // A dated name (`-` and exactly 8 digits) takes its entry's price; nothing else does.
        assert_eq!(
            p.lookup("claude-test-1-20260101"),
            o.get("claude-test-1").copied()
        );
        assert_eq!(p.lookup("claude-test-1"), o.get("claude-test-1").copied());
        assert_eq!(p.lookup("claude-test-10"), None);
        // `claude-x-5` never prices `claude-x-5-2` (another model), nor odd dates.
        assert_eq!(p.lookup("claude-test-1-2"), None);
        assert_eq!(p.lookup("claude-test-1-2026010"), None);
        assert_eq!(p.lookup("claude-test-1-202601011"), None);
        assert_eq!(p.lookup("claude-test-1-2026010a"), None);
        assert_eq!(p.lookup("claude-tes"), None);
        let mut m = Meter::default();
        m.add_usage(
            "claude-test-1-20260101",
            &u(1_000_000, 500_000, 2_000_000, 100_000),
        );
        // 1.0 + 1.0 + 1.0 + 0.15
        assert_eq!(p.cost(&m), Some(3.15));
        m.add_usage("claude-unpriced", &u(1, 0, 0, 0));
        assert_eq!(p.cost(&m), None);
        // A model with nothing used does not make it unknown.
        let mut z = Meter::default();
        z.by_model
            .insert("claude-unpriced".into(), Usage::default());
        assert_eq!(p.cost(&z), Some(0.0));
        assert!(BUILTIN_PRICES.is_empty() && Prices::with(&BTreeMap::new()).0.is_empty());
        assert!(Price::dollars(-1.0, 0.0, 0.0, 0.0).is_err());
        assert!(Price::dollars(f64::NAN, 0.0, 0.0, 0.0).is_err());
    }

    #[test]
    fn the_smaller_limit_wins_and_crossing_says_which() {
        let runner = Budget {
            max_tokens: Some((1000, Source::Runner)),
            max_cost_micros: None,
        };
        let task = task_budget(&json!({"budget": {"maxTokens": 500, "maxCostUsd": 0.25}}));
        let b = runner.and(task);
        assert_eq!(b.max_tokens, Some((500, Source::Task)));
        assert_eq!(b.max_cost_micros, Some((250_000, Source::Task)));
        assert_eq!(runner.and(Budget::default()), runner);
        // Absent or unreadable task budgets are no limit.
        for t in [
            json!({}),
            json!({"budget": null}),
            json!({"budget": {"maxTokens": -1, "maxCostUsd": "x"}}),
        ] {
            assert!(task_budget(&t).is_none(), "{t}");
        }
        let mut prices = BTreeMap::new();
        prices.insert("m".to_string(), Price::dollars(1.0, 1.0, 1.0, 1.0).unwrap());
        let prices = Prices::with(&prices);
        let mut m = Meter::default();
        m.add_usage("m", &u(400, 0, 0, 0));
        assert_eq!(b.check(&m, &prices), None);
        m.add_usage("m", &u(0, 101, 0, 0));
        let c = b.check(&m, &prices).unwrap();
        assert_eq!(
            c,
            Crossed::Tokens {
                used: 501,
                max: 500,
                from: Source::Task
            }
        );
        assert_eq!(
            c.note(),
            "501 tokens used (all kinds), above the task's budget of 500 tokens."
        );
        let money = Budget {
            max_tokens: None,
            max_cost_micros: Some((100, Source::Runner)),
        };
        let mut one = Meter::default();
        one.add_usage("m", &u(101, 0, 0, 0));
        assert!(matches!(
            money.check(&one, &prices),
            Some(Crossed::Cost { .. })
        ));
        one.add_usage("unpriced", &u(1, 0, 0, 0));
        assert_eq!(
            money.check(&one, &prices),
            Some(Crossed::NoPrice {
                model: "unpriced".into(),
                during: true
            })
        );
    }

    #[test]
    fn totals_add_up_by_kind_and_outcome() {
        let mut t = Totals::default();
        t.add(&u(1, 2, 3, 4), Some(0.5), Ended::Done);
        t.add(&u(1, 0, 0, 0), None, Ended::Released);
        assert_eq!(
            t.tokens,
            Tokens {
                input: 2,
                output: 2,
                cache_read: 3,
                cache_write: 4,
                total: 11
            }
        );
        assert_eq!((t.cost_usd, t.cost_unknown_tasks), (0.5, 1));
        assert_eq!((t.tasks_done, t.tasks_released, t.tasks_other), (1, 1, 0));
    }
}
