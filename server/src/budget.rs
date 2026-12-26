//! Budgets and prices on the server.
//!
//! - **Prices**: the operator's dated price table (`prices_as_of`, `[prices."<model>"]` in the
//!   configuration file; dollars per million tokens, stored as whole micro-dollars). The built-in
//!   table is empty: no price is invented. On every attempt report the server computes its own
//!   cost from the reported token numbers (`cost_server_micros`, integer micro-dollars); a model
//!   with tokens and no price makes the cost **unknown** (NULL), never guessed. The runner's own
//!   number (`costUsdEstimate`) is kept as reported and never used for a limit.
//! - **Daily ledger** (`usage_daily`): tokens and server cost per issuer account (every attempt
//!   on its tasks, kind `issuer`), per issuer account again for its own runners' attempts only
//!   (kind `issuer_own`), and per runner (its foreign attempts only, kind `runner`), by UTC day,
//!   raised by the delta of each cumulative report in the report's own transaction.
//! - **Limits**: an issuer account's daily tokens / cost (server default, per-account override
//!   set by an admin), and a runner's daily cap for other accounts' work (declared in presence).
//!   The issuer's limit stops another account's runner when the issuer's total (`issuer`) reaches
//!   it, and the issuer's own runners only when their own usage (`issuer_own`) reaches it: other
//!   accounts' usage never closes an issuer's tasks to the issuer itself.
//!   A used-up limit refuses claims (409 `budget_exhausted`, claim-next skips); it is temporary.

use std::collections::BTreeMap;

use board_store::StoreError;
use serde_json::Value;
use sqlx::PgConnection;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use crate::board::db_err;
use crate::db::Db;

type R<T> = Result<T, StoreError>;

/// Largest price (dollars per million tokens) and largest daily cost limit (dollars).
pub const MAX_USD: f64 = 1_000_000.0;
/// Largest daily token limit.
pub const MAX_DAILY_TOKENS: i64 = 1_000_000_000_000_000;

/// One model's price, micro-dollars per million tokens of each kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Price {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

/// The operator's price table (empty by default) and its date.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prices {
    pub as_of: Option<Date>,
    pub models: BTreeMap<String, Price>,
}

/// Dollars as whole micro-dollars (`what` names the setting in the error). Refused: negative,
/// not finite, above [`MAX_USD`], or not a whole number of micro-dollars (never rounded).
pub fn usd_to_micros(what: &str, usd: f64) -> Result<i64, String> {
    if !(usd.is_finite() && (0.0..=MAX_USD).contains(&usd)) {
        return Err(format!("{what} must be 0-{MAX_USD} dollars"));
    }
    // Whole micro-dollars only: the value must come back exactly from the stored integer
    // (the task budget's rule, notes-m3f).
    let micros = (usd * 1e6).round() as i64;
    if micros as f64 / 1e6 != usd {
        return Err(format!("{what} must be whole micro-dollars"));
    }
    Ok(micros)
}

/// Micro-dollars as dollars (for display; storage stays integer).
pub fn micros_to_usd(m: i64) -> f64 {
    m as f64 / 1_000_000.0
}

impl Prices {
    /// The model's own entry, else the entry it extends with `-` and exactly 8 digits (a dated
    /// release: `x-1-20260101` takes `x-1`), the runner's rule (notes-m2e). Nothing else.
    pub fn lookup(&self, model: &str) -> Option<&Price> {
        if let Some(p) = self.models.get(model) {
            return Some(p);
        }
        let (base, date) = model.rsplit_once('-')?;
        if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) {
            return self.models.get(base);
        }
        None
    }

    /// The cost of `tokens` (input, output, cache read, cache write) at `model`'s price, in
    /// micro-dollars rounded up. No tokens: 0 (whatever the model). Tokens and no model or no
    /// price: None (unknown).
    pub fn cost(&self, model: Option<&str>, tokens: [i64; 4]) -> Option<i64> {
        if tokens.iter().all(|t| *t <= 0) {
            return Some(0);
        }
        let p = self.lookup(model?.trim())?;
        let rates = [p.input, p.output, p.cache_read, p.cache_write];
        let pico: i128 = tokens
            .iter()
            .zip(rates)
            .map(|(t, r)| i128::from((*t).max(0)) * i128::from(r))
            .sum();
        let micros = (pico + 999_999) / 1_000_000;
        Some(i64::try_from(micros).unwrap_or(i64::MAX))
    }

    /// An attempt's server cost: the attempt's model with its token columns and, when the
    /// runner sent the usage detail's per-model numbers, the higher of the two (a side is
    /// unknown when a model with tokens has no price; unknown only when both are).
    pub fn attempt_cost(
        &self,
        model: Option<&str>,
        tokens: [i64; 4],
        detail: &Value,
    ) -> Option<i64> {
        let columns = self.cost(model, tokens);
        let models = detail
            .get("models")
            .and_then(Value::as_array)
            .filter(|m| !m.is_empty());
        let Some(models) = models else {
            return columns;
        };
        let mut sum: Option<i64> = Some(0);
        for m in models {
            let t = &m["tokens"];
            let n = |k: &str| t.get(k).and_then(Value::as_i64).unwrap_or(0);
            let toks = [n("input"), n("output"), n("cacheRead"), n("cacheWrite")];
            sum = match (sum, self.cost(m.get("model").and_then(Value::as_str), toks)) {
                (Some(s), Some(c)) => Some(s.saturating_add(c)),
                _ => None,
            };
        }
        // Review fix: the per-model list never lowers the cost of the token columns (and the
        // other way round); one known side is a floor when the other is unknown.
        match (columns, sum) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }
}

/// The UTC day of a database time (the ledger's key).
pub fn day_of(now: &OffsetDateTime) -> Date {
    crate::clock::utc_day(now)
}

/// The database's UTC day, as SQL (claims compare with it).
pub const TODAY_SQL: &str = "(clock_timestamp() AT TIME ZONE 'UTC')::date";

/// Add a delta to one ledger row (`issuer`, `issuer_own` or `runner`) of `day`. Atomic increment (`ON
/// CONFLICT DO UPDATE`): concurrent reports never lose an update; the sum saturates at the
/// largest BIGINT (computed in numeric, so the addition itself cannot overflow). Nothing is
/// written for a zero delta.
#[allow(clippy::too_many_arguments)]
pub async fn add_usage(
    db: &Db,
    c: &mut PgConnection,
    day: Date,
    kind: &str,
    subject: Option<Uuid>,
    tokens: i64,
    cost_micros: i64,
) -> R<()> {
    let Some(subject) = subject else {
        return Ok(());
    };
    if tokens <= 0 && cost_micros <= 0 {
        return Ok(());
    }
    sqlx::query(&db.s(
        "INSERT INTO @@.usage_daily (kind, subject, day, tokens, cost_micros) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (kind, subject, day) DO UPDATE SET
           tokens = LEAST(@@.usage_daily.tokens::numeric + excluded.tokens, 9223372036854775807)::bigint,
           cost_micros = LEAST(@@.usage_daily.cost_micros::numeric + excluded.cost_micros, 9223372036854775807)::bigint",
    ))
    .bind(kind)
    .bind(subject)
    .bind(day)
    .bind(tokens.max(0))
    .bind(cost_micros.max(0))
    .execute(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(())
}

/// Stage M4b review fix: what one foreign attempt may have added to its issuer's ledger, from
/// its reported totals: tokens at most the task's `maxTokens` (else `cap_tokens`, the server's
/// `foreign_attempt_ledger_max_tokens`); the cost at most the task's `maxCostUsd`, and, when the
/// tokens were capped, the cost of the capped tokens at the attempt's own price (the cost
/// prorated, rounded up). Unknown cost stays unknown.
pub fn foreign_issuer_share(
    total: i64,
    cost: Option<i64>,
    max_tokens: Option<i64>,
    max_cost: Option<i64>,
    cap_tokens: i64,
) -> (i64, Option<i64>) {
    let cap = max_tokens.unwrap_or(cap_tokens).max(0);
    let tokens = total.min(cap);
    let cost = cost.map(|c| {
        let c = if total > cap && total > 0 {
            let p = (i128::from(c) * i128::from(cap) + i128::from(total) - 1) / i128::from(total);
            i64::try_from(p).unwrap_or(c).min(c)
        } else {
            c
        };
        max_cost.map_or(c, |m| c.min(m))
    });
    (tokens, cost)
}

/// The ledger row an issuer's daily limit is checked against: for one of the issuer's own
/// runners only its own runners' usage, for another account's runner the issuer's total.
pub fn issuer_ledger_kind(own: bool) -> &'static str {
    if own {
        "issuer_own"
    } else {
        "issuer"
    }
}

/// SQL: the issuer account `issuer` (an expression) has used up its daily limit today for a
/// runner of `account` (an expression): when `account` is the issuer, its own runners' usage
/// (`issuer_own`) is compared, else its total (`issuer`). `tok` and `cost` are the parameters
/// holding the server's defaults (NULL: no limit); an account's override row replaces both (its
/// NULL: no limit of that kind).
pub fn issuer_exhausted_sql(issuer: &str, account: &str, tok: &str, cost: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM @@.usage_daily u LEFT JOIN @@.account_budgets b ON b.account_uid = u.subject
           WHERE u.kind = (CASE WHEN {issuer} = {account} THEN 'issuer_own' ELSE 'issuer' END)
             AND u.subject = {issuer} AND u.day = {TODAY_SQL}
             AND (u.tokens >= (CASE WHEN b.account_uid IS NULL THEN {tok}::bigint ELSE b.daily_max_tokens END)
               OR u.cost_micros >= (CASE WHEN b.account_uid IS NULL THEN {cost}::bigint ELSE b.daily_max_cost_micros END)))"
    )
}

/// Why `issuer`'s tasks may not be claimed today (None: its limits are not used up). `own`: the
/// claiming runner belongs to the issuer account (only its own runners' usage counts then).
pub async fn issuer_exhausted(
    db: &Db,
    c: &mut PgConnection,
    issuer: Uuid,
    own: bool,
) -> R<Option<String>> {
    let row: Option<(i64, i64, Option<i64>, Option<i64>)> = sqlx::query_as(&db.s(&format!(
        "SELECT u.tokens, u.cost_micros,
           CASE WHEN b.account_uid IS NULL THEN $2::bigint ELSE b.daily_max_tokens END,
           CASE WHEN b.account_uid IS NULL THEN $3::bigint ELSE b.daily_max_cost_micros END
         FROM @@.usage_daily u LEFT JOIN @@.account_budgets b ON b.account_uid = u.subject
         WHERE u.kind = $4 AND u.subject = $1 AND u.day = {TODAY_SQL}"
    )))
    .bind(issuer)
    .bind(db.issuer_daily_max_tokens)
    .bind(db.issuer_daily_max_cost_micros)
    .bind(issuer_ledger_kind(own))
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(row.and_then(|(tokens, cost, max_t, max_c)| {
        used_up(tokens, cost, max_t, max_c).map(|w| {
            format!("its issuer account has used up its daily {w} (UTC day); claims resume tomorrow or when an admin raises the limit")
        })
    }))
}

/// Why `runner` may not take another account's task today (None: its declared cap is not used
/// up, or it declared none).
pub async fn runner_foreign_exhausted(
    db: &Db,
    c: &mut PgConnection,
    runner: Uuid,
) -> R<Option<String>> {
    let row: Option<(i64, i64, Option<i64>, Option<i64>)> = sqlx::query_as(&db.s(&format!(
        "SELECT u.tokens, u.cost_micros, p.foreign_daily_max_tokens, p.foreign_daily_max_cost_micros
         FROM @@.runner_presence p JOIN @@.usage_daily u ON u.kind = 'runner' AND u.subject = p.runner_uid
         WHERE p.runner_uid = $1 AND u.day = {TODAY_SQL}"
    )))
    .bind(runner)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(row.and_then(|(tokens, cost, max_t, max_c)| {
        used_up(tokens, cost, max_t, max_c).map(|w| {
            format!(
                "this runner has used up its declared daily {w} for other accounts' work (UTC day)"
            )
        })
    }))
}

/// Which limit is used up (`token limit` / `cost limit`), if any.
fn used_up(tokens: i64, cost: i64, max_t: Option<i64>, max_c: Option<i64>) -> Option<&'static str> {
    if max_t.is_some_and(|m| tokens >= m) {
        Some("token limit")
    } else if max_c.is_some_and(|m| cost >= m) {
        Some("cost limit")
    } else {
        None
    }
}

/// Today's ledger row of `(kind, subject)` as `{tokens, costUsd}` (zeros when none).
pub async fn today(db: &Db, c: &mut PgConnection, kind: &str, subject: Uuid) -> R<Value> {
    let row: Option<(i64, i64)> = sqlx::query_as(&db.s(&format!(
        "SELECT tokens, cost_micros FROM @@.usage_daily WHERE kind = $1 AND subject = $2 AND day = {TODAY_SQL}"
    )))
    .bind(kind)
    .bind(subject)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let (t, m) = row.unwrap_or((0, 0));
    Ok(serde_json::json!({ "tokens": t, "costUsd": micros_to_usd(m) }))
}

/// `(kind, subject)`'s counted failures as `{counted, foreign}` (stage M4b, read-only).
pub async fn failures(db: &Db, c: &mut PgConnection, kind: &str, subject: Uuid) -> R<Value> {
    let row: Option<(i64, i64)> = sqlx::query_as(&db.s(
        "SELECT counted, foreign_counted FROM @@.failure_counts WHERE kind = $1 AND subject = $2",
    ))
    .bind(kind)
    .bind(subject)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let (n, f) = row.unwrap_or((0, 0));
    Ok(serde_json::json!({ "counted": n, "foreign": f }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Prices {
        let mut models = BTreeMap::new();
        models.insert(
            "m-1".to_string(),
            Price {
                input: 1_000_000,
                output: 5_000_000,
                cache_read: 100_000,
                cache_write: 1_250_000,
            },
        );
        Prices {
            as_of: None,
            models,
        }
    }

    #[test]
    fn cost_is_computed_from_tokens_and_rounded_up() {
        let p = table();
        // 1M input at $1/M = $1; 1 output token at $5/M = 5 micros.
        assert_eq!(p.cost(Some("m-1"), [1_000_000, 0, 0, 0]), Some(1_000_000));
        assert_eq!(p.cost(Some("m-1"), [0, 1, 0, 0]), Some(5));
        // 1 cache-read token at $0.1/M = 0.1 micro: rounded up to 1.
        assert_eq!(p.cost(Some("m-1"), [0, 0, 1, 0]), Some(1));
        assert_eq!(p.cost(Some("m-1-20260101"), [0, 1, 0, 0]), Some(5));
        assert_eq!(p.cost(Some("m-1-2026"), [0, 1, 0, 0]), None);
        assert_eq!(p.cost(Some("other"), [1, 0, 0, 0]), None);
        assert_eq!(p.cost(None, [1, 0, 0, 0]), None);
        assert_eq!(p.cost(None, [0, 0, 0, 0]), Some(0));
    }

    #[test]
    fn detail_models_price_each_model_or_nothing() {
        let p = table();
        let d = serde_json::json!({ "models": [
            { "model": "m-1", "tokens": { "input": 1_000_000 } },
            { "model": "m-1-20250101", "tokens": { "output": 2 } },
        ]});
        // Columns unknown (model x): the per-model cost.
        assert_eq!(p.attempt_cost(Some("x"), [5, 5, 5, 5], &d), Some(1_000_010));
        // Columns priced higher than the list: the columns win (never lowered by the list).
        assert_eq!(
            p.attempt_cost(Some("m-1"), [3_000_000, 0, 0, 0], &d),
            Some(3_000_000)
        );
        let d = serde_json::json!({ "models": [
            { "model": "m-1", "tokens": { "input": 1 } },
            { "model": "unknown", "tokens": { "input": 1 } },
        ]});
        // The list is unknown, the columns are known: the known side.
        assert_eq!(p.attempt_cost(Some("m-1"), [2, 0, 0, 0], &d), Some(2));
        assert_eq!(p.attempt_cost(Some("zz"), [2, 0, 0, 0], &d), None);
        assert_eq!(
            p.attempt_cost(Some("m-1"), [2, 0, 0, 0], &Value::Null),
            Some(2)
        );
    }

    #[test]
    fn a_foreign_attempts_issuer_share_is_capped() {
        // Task budget caps tokens and cost.
        assert_eq!(
            foreign_issuer_share(2000, Some(9_000_000), Some(1000), Some(50), 2_000_000),
            (1000, Some(50))
        );
        // A huge over-report: the cost of the capped tokens at its own price.
        assert_eq!(
            foreign_issuer_share(
                1_000_000_000_000,
                Some(9_000_000),
                Some(1000),
                Some(50),
                2_000_000
            ),
            (1000, Some(1))
        );
        // No budget: the server's cap, the cost prorated (rounded up).
        assert_eq!(
            foreign_issuer_share(4_000_000, Some(3), None, None, 2_000_000),
            (2_000_000, Some(2))
        );
        // Under the cap: everything.
        assert_eq!(
            foreign_issuer_share(10, None, None, None, 2_000_000),
            (10, None)
        );
    }

    #[test]
    fn dollars_must_be_whole_micro_dollars() {
        assert_eq!(usd_to_micros("x", 1.25), Ok(1_250_000));
        assert_eq!(usd_to_micros("x", 0.000001), Ok(1));
        assert!(usd_to_micros("x", 0.0000005).is_err());
        assert!(usd_to_micros("x", -1.0).is_err());
        assert!(usd_to_micros("x", f64::NAN).is_err());
        assert!(usd_to_micros("x", 2_000_000.0).is_err());
    }
}
