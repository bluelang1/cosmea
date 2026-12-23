//! Stage M4j step S-W2: the "same company" rule (owner decision of 2026-11-28).
//!
//! Two accounts are the same company when the domains after `@` of their **verified** emails
//! are exactly equal: the full domain, lower-cased, nothing else. No sub-domain matching
//! (`a.example.com` is not `example.com`), no look-alike matching (no Unicode, no IDNA
//! conversion: an international domain counts only in the ASCII `xn--` form it is stored in,
//! and that form equals only itself), no trailing dot. A public mail domain
//! ([`PUBLIC_MAIL_DOMAINS`], plus the operator's `[accounts] public_mail_domains`) is never a
//! company, and an account whose email is not verified (`accounts.email_verified`: set only by
//! a provider sign-in that reports the stored address as verified; never by the operator's
//! CLI) is in no company.
//!
//! What this is not: proof of employment. Anyone who can verify an address at a domain is "in"
//! it. It is an honest-user aid and a matching filter: a runner that declares
//! `accepts.companyOnly` is offered other accounts' tasks only from issuers of its own company.
//!
//! The rule is decided here twice, kept in step: in Rust ([`CompanyRule`], for a direct claim
//! and the per-caller task mark) and in SQL ([`issuer_in_company_sql`], inside `pick`).

use board_store::pg::PgConnection;
use uuid::Uuid;

use crate::board::db_err;
use crate::db::Db;

type R<T> = Result<T, board_store::StoreError>;

/// Mail domains anyone can get an address at: never a company. Exact, lower-case domains.
/// The operator adds more with `[accounts] public_mail_domains` (never removes these).
pub const PUBLIC_MAIL_DOMAINS: &[&str] = &[
    // Google
    "gmail.com",
    "googlemail.com",
    // Korea
    "naver.com",
    "daum.net",
    "hanmail.net",
    "kakao.com",
    "nate.com",
    "korea.com",
    "dreamwiz.com",
    "empas.com",
    "paran.com",
    "hanmir.com",
    "lycos.co.kr",
    // Microsoft
    "outlook.com",
    "hotmail.com",
    "hotmail.co.uk",
    "hotmail.fr",
    "hotmail.de",
    "hotmail.it",
    "hotmail.es",
    "live.com",
    "live.co.uk",
    "live.fr",
    "live.de",
    "live.jp",
    "outlook.jp",
    "outlook.fr",
    "outlook.de",
    "outlook.kr",
    "msn.com",
    // Yahoo
    "yahoo.com",
    "yahoo.co.jp",
    "yahoo.co.kr",
    "yahoo.co.uk",
    "yahoo.com.tw",
    "yahoo.com.hk",
    "yahoo.com.sg",
    "yahoo.com.au",
    "yahoo.com.br",
    "yahoo.de",
    "yahoo.fr",
    "yahoo.es",
    "yahoo.it",
    "yahoo.ca",
    "yahoo.in",
    "ymail.com",
    "rocketmail.com",
    // Apple
    "icloud.com",
    "me.com",
    "mac.com",
    // Others
    "proton.me",
    "protonmail.com",
    "pm.me",
    "aol.com",
    "gmx.com",
    "gmx.net",
    "gmx.de",
    "web.de",
    "mail.com",
    "yandex.com",
    "yandex.ru",
    "mail.ru",
    "qq.com",
    "163.com",
    "126.com",
    "sina.com",
    "zoho.com",
    "hey.com",
    "fastmail.com",
    "tutanota.com",
    "tuta.io",
    "tutamail.com",
    // Relay and alias services anyone can sign up for
    "users.noreply.github.com",
    "privaterelay.appleid.com",
    "duck.com",
    "mozmail.com",
    "simplelogin.com",
    "simplelogin.co",
    "passmail.net",
    "passinbox.com",
    "anonaddy.com",
    "anonaddy.me",
    "addy.io",
    "33mail.com",
];

/// Domains that are never a company together with **every sub-domain** of them (matched as a
/// suffix on purpose, unlike the exact list above): GitHub's noreply addresses
/// (`<id>+<login>@users.noreply.github.com`), which GitHub reports as verified for every user.
pub const PUBLIC_MAIL_SUFFIXES: &[&str] = &["noreply.github.com"];

/// The domain part of an email, lower-cased, when it has the plain form a company domain must
/// have: ASCII only, exactly one `@` with something before it, at least two labels of letters,
/// digits and `-` (not at a label's ends), no empty label, no trailing dot. Anything else is
/// None (in no company).
pub fn email_domain(email: &str) -> Option<String> {
    if !email.is_ascii() {
        return None;
    }
    let (local, domain) = email.split_once('@')?;
    if local.is_empty() || domain.contains('@') {
        return None;
    }
    let d = domain.to_ascii_lowercase();
    let labels: Vec<&str> = d.split('.').collect();
    let label_ok = |l: &&str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    (labels.len() >= 2 && labels.iter().all(label_ok) && d.len() <= 253).then_some(d)
}

/// The rule with the operator's additions to the public mail domains.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompanyRule {
    /// `[accounts] public_mail_domains`: normalised, sorted, unique.
    pub extra_public: Vec<String>,
}

impl CompanyRule {
    pub fn new(mut extra_public: Vec<String>) -> CompanyRule {
        extra_public.sort();
        extra_public.dedup();
        CompanyRule { extra_public }
    }

    /// Whether `domain` (lower case) is a public mail domain: built in or added by the operator.
    pub fn is_public(&self, domain: &str) -> bool {
        PUBLIC_MAIL_DOMAINS.contains(&domain)
            || self.extra_public.iter().any(|d| d == domain)
            || PUBLIC_MAIL_SUFFIXES
                .iter()
                .any(|s| domain == *s || domain.ends_with(&format!(".{s}")))
    }

    /// The company an account is in (its email's domain), or None: not verified, not a plain
    /// domain, or a public mail domain.
    pub fn company_of(&self, email: &str, verified: bool) -> Option<String> {
        if !verified {
            return None;
        }
        email_domain(email).filter(|d| !self.is_public(d))
    }

    /// Whether two accounts (email, verified) are the same company.
    pub fn same_company(&self, a: (&str, bool), b: (&str, bool)) -> bool {
        match (self.company_of(a.0, a.1), self.company_of(b.0, b.1)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        }
    }
}

/// The company an account is in now (None: none, or no such account).
pub async fn company_of_account(db: &Db, c: &mut PgConnection, uid: Uuid) -> R<Option<String>> {
    let row: Option<(String, bool)> =
        sqlx::query_as(&db.s("SELECT email, email_verified FROM @@.accounts WHERE uid = $1"))
            .bind(uid)
            .fetch_optional(&mut *c)
            .await
            .map_err(|e| db_err(db, e))?;
    Ok(row.and_then(|(email, verified)| db.company.company_of(&email, verified)))
}

/// Whether two accounts are the same company now (each one's stored email and mark).
pub async fn same_company(db: &Db, c: &mut PgConnection, a: Uuid, b: Uuid) -> R<bool> {
    let x = company_of_account(db, c, a).await?;
    if x.is_none() {
        return Ok(false);
    }
    Ok(x == company_of_account(db, c, b).await?)
}

/// The companies of several accounts at once (accounts in no company are left out).
pub async fn companies_of(
    db: &Db,
    c: &mut PgConnection,
    uids: &[Uuid],
) -> R<std::collections::HashMap<Uuid, String>> {
    let rows: Vec<(Uuid, String, bool)> = sqlx::query_as(
        &db.s("SELECT uid, email, email_verified FROM @@.accounts WHERE uid = ANY($1)"),
    )
    .bind(uids)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(rows
        .into_iter()
        .filter_map(|(u, email, verified)| db.company.company_of(&email, verified).map(|d| (u, d)))
        .collect())
}

/// SQL: the account `issuer` (an SQL expression) is in the company `domain` (a parameter
/// holding the caller's company from [`CompanyRule::company_of`], NULL when the caller is in
/// none: then nothing matches). The same rule as [`CompanyRule::same_company`]: the issuer's
/// email is verified, ASCII, has exactly one `@` with something before it, and its domain
/// lower-cased equals the caller's (which is already a plain, non-public domain, so equality
/// carries those checks over).
pub fn issuer_in_company_sql(issuer: &str, domain: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM @@.accounts co WHERE co.uid = {issuer} AND co.email_verified
           AND octet_length(co.email) = char_length(co.email)
           AND co.email NOT LIKE '@%' AND co.email NOT LIKE '%@%@%'
           AND split_part(lower(co.email), '@', 2) = {domain}::text)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule() -> CompanyRule {
        CompanyRule::default()
    }

    #[test]
    fn public_mail_domains_are_never_a_company() {
        let r = rule();
        for d in [
            "gmail.com",
            "naver.com",
            "outlook.com",
            "yahoo.co.jp",
            "icloud.com",
        ] {
            let a = format!("one@{d}");
            let b = format!("two@{d}");
            assert!(!r.same_company((&a, true), (&b, true)), "{d}");
            assert_eq!(r.company_of(&a, true), None, "{d}");
        }
        // Upper case does not escape the list.
        assert!(!r.same_company(("one@GMAIL.com", true), ("two@gmail.COM", true)));
    }

    #[test]
    fn noreply_and_relay_addresses_are_never_a_company() {
        let r = rule();
        for d in [
            "users.noreply.github.com",
            "noreply.github.com",
            "x.noreply.github.com",
            "Users.NoReply.GitHub.com",
            "privaterelay.appleid.com",
            "duck.com",
            "mozmail.com",
            "addy.io",
        ] {
            let a = format!("1+one@{d}");
            let b = format!("2+two@{d}");
            assert!(!r.same_company((&a, true), (&b, true)), "{d}");
        }
        // The suffix rule is only for that entry: github.com itself is an ordinary domain.
        assert!(r.same_company(("one@github.com", true), ("two@github.com", true)));
        assert!(r.same_company(
            ("one@reply.github.com", true),
            ("two@reply.github.com", true)
        ));
    }

    #[test]
    fn the_full_domain_is_compared_lower_cased_and_exactly() {
        let r = rule();
        assert!(r.same_company(("one@Example.COM", true), ("two@example.com", true)));
        assert!(!r.same_company(("one@a.example.com", true), ("two@example.com", true)));
        assert!(!r.same_company(("one@example.com", true), ("two@example.org", true)));
        assert!(!r.same_company(("one@example.co", true), ("two@example.com", true)));
    }

    #[test]
    fn look_alike_domains_do_not_match() {
        let r = rule();
        // Cyrillic "а" (U+0430) for the Latin "a": not ASCII, in no company.
        assert_eq!(r.company_of("one@ex\u{0430}mple.com", true), None);
        assert!(!r.same_company(("one@ex\u{0430}mple.com", true), ("two@example.com", true)));
        // A trailing dot: not the plain form, in no company.
        assert_eq!(r.company_of("one@example.com.", true), None);
        assert!(!r.same_company(("one@example.com.", true), ("two@example.com", true)));
        assert!(!r.same_company(("one@example.com.", true), ("two@example.com.", true)));
        // The punycode form of "exämple.com" equals only itself: no IDNA conversion.
        let puny = "one@xn--exmple-cua.com";
        assert_eq!(
            r.company_of(puny, true).as_deref(),
            Some("xn--exmple-cua.com")
        );
        assert!(!r.same_company((puny, true), ("two@example.com", true)));
        assert!(!r.same_company((puny, true), ("two@ex\u{e4}mple.com", true)));
        assert!(r.same_company((puny, true), ("two@XN--EXMPLE-CUA.com", true)));
        // Odd shapes are in no company.
        for e in [
            "@example.com",
            "one@@example.com",
            "one@ex@ample.com",
            "one@example",
            "one@-example.com",
            "one@example..com",
            "one@exa mple.com",
            "no-at-sign",
        ] {
            assert_eq!(r.company_of(e, true), None, "{e}");
        }
    }

    #[test]
    fn an_unverified_email_is_in_no_company() {
        let r = rule();
        assert_eq!(r.company_of("one@example.com", false), None);
        assert!(!r.same_company(("one@example.com", false), ("two@example.com", true)));
        assert!(!r.same_company(("one@example.com", true), ("two@example.com", false)));
    }

    #[test]
    fn the_operator_adds_public_domains_and_never_removes_built_in_ones() {
        let r = CompanyRule::new(vec!["mail.example.net".into(), "mail.example.net".into()]);
        assert_eq!(r.extra_public, vec!["mail.example.net".to_string()]);
        assert!(!r.same_company(
            ("one@mail.example.net", true),
            ("two@mail.example.net", true)
        ));
        assert!(r.is_public("gmail.com"));
        // A sub-domain of an added domain is not public, and not that domain either.
        assert!(r.same_company(
            ("one@x.mail.example.net", true),
            ("two@x.mail.example.net", true)
        ));
    }

    #[test]
    fn the_built_in_list_is_lower_case_plain_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for d in PUBLIC_MAIL_DOMAINS {
            assert_eq!(email_domain(&format!("x@{d}")).as_deref(), Some(*d), "{d}");
            assert!(seen.insert(*d), "{d} twice");
        }
    }
}
