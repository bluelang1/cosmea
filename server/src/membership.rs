//! Who may become a member, and email handling shared with accounts.
//!
//! Sign-in alone does not admit anyone (design, "Membership"). A server admits an email when
//! it is listed in `admin_emails` or `invited_emails`, or when its domain is exactly one of
//! `allowed_email_domains`. An empty rule admits nobody. Parsed and checked now (stage M1c
//! part 1); sign-in enforces it from part 2.
//!
//! Emails are compared in lower case (also the local part: the providers Barycenter signs in
//! with treat it case-insensitively, and accounts store emails lower-cased). A subdomain is
//! not admitted by its parent: `allowed_email_domains = ["example.com"]` does not admit
//! `someone@dev.example.com`; list `dev.example.com` too if it should be.

/// Longest email accepted (RFC 5321 path limit).
pub const MAX_EMAIL_LEN: usize = 254;

/// The membership rule from the configuration (all values normalised, lower case).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rule {
    /// Email domains whose addresses are admitted (exact match, no subdomains).
    pub allowed_email_domains: Vec<String>,
    /// Single addresses admitted regardless of their domain.
    pub invited_emails: Vec<String>,
    /// Addresses that become admins; always admitted.
    pub admin_emails: Vec<String>,
}

impl Rule {
    /// No domain and no address: nobody can sign in.
    pub fn admits_nobody(&self) -> bool {
        self.allowed_email_domains.is_empty()
            && self.invited_emails.is_empty()
            && self.admin_emails.is_empty()
    }

    /// Whether a verified `email` gets the admin role (when created or at sign-in).
    pub fn is_admin(&self, email: &str) -> bool {
        normalize_email(email).is_ok_and(|e| self.admin_emails.contains(&e))
    }
}

/// Whether the rule admits `email` (a verified address from the identity provider).
pub fn admits(email: &str, rule: &Rule) -> bool {
    let Ok(email) = normalize_email(email) else {
        return false;
    };
    if rule.invited_emails.contains(&email) || rule.admin_emails.contains(&email) {
        return true;
    }
    let domain = email.rsplit_once('@').map(|(_, d)| d).unwrap_or("");
    rule.allowed_email_domains.iter().any(|d| d == domain)
}

/// Trimmed and lower-cased, the domain normalised as [`normalize_domain`] does (so
/// `Someone@Example.COM.` becomes `someone@example.com`). Refused unless it is `local@domain`
/// with exactly one `@`, no spaces or control characters, at most [`MAX_EMAIL_LEN`] bytes.
///
/// ASCII only for now: an address with any other character is refused (an internationalised
/// domain is accepted in its `xn--` form). Checked before lower-casing, because Unicode case
/// rules map some characters to ASCII letters (the Kelvin sign U+212A lower-cases to `k`),
/// which would let a look-alike address match an admin's.
pub fn normalize_email(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if !t.is_ascii() {
        return Err(
            "only ASCII email addresses are supported for now (write an international domain in its xn-- form)"
                .into(),
        );
    }
    let e = t.to_ascii_lowercase();
    let bad = || format!("not an email address: {}", mask_email(&e));
    if e.len() > MAX_EMAIL_LEN
        || e.chars()
            .any(|c| c.is_ascii_whitespace() || c.is_ascii_control())
    {
        return Err(bad());
    }
    let (local, domain) = e.split_once('@').ok_or_else(bad)?;
    if local.is_empty() || domain.contains('@') {
        return Err(bad());
    }
    let domain = normalize_domain(domain).map_err(|_| bad())?;
    Ok(format!("{local}@{domain}"))
}

/// Trimmed and lower-cased; a leading `@` and a trailing `.` are dropped. Refused unless it
/// has at least two labels of ASCII letters, digits and `-` (not at a label's ends);
/// internationalised domains are written in their `xn--` form.
pub fn normalize_domain(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if !t.is_ascii() {
        return Err("only ASCII email domains are supported for now (write an international domain in its xn-- form)".into());
    }
    let d = t.to_ascii_lowercase();
    let d = d.strip_prefix('@').unwrap_or(&d);
    let d = d.strip_suffix('.').unwrap_or(d).to_string();
    let labels: Vec<&str> = d.split('.').collect();
    let label_ok = |l: &&str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    if labels.len() < 2 || !labels.iter().all(label_ok) || d.len() > 253 {
        return Err(format!("not an email domain: {d}"));
    }
    Ok(d)
}

/// `someone@example.com` → `s***@example.com`, for output an operator may share.
pub fn mask_email(email: &str) -> String {
    match email.split_once('@') {
        Some((local, domain)) => {
            let first: String = local.chars().take(1).collect();
            format!("{first}***@{domain}")
        }
        None => "***".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(domains: &[&str], invited: &[&str], admins: &[&str]) -> Rule {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect();
        Rule {
            allowed_email_domains: v(domains),
            invited_emails: v(invited),
            admin_emails: v(admins),
        }
    }

    #[test]
    fn an_allowed_domain_admits_its_addresses_in_any_case() {
        let r = rule(&["example.com"], &[], &[]);
        assert!(admits("someone@example.com", &r));
        assert!(admits("Someone@Example.COM", &r));
        assert!(admits("  someone@example.com ", &r));
    }

    #[test]
    fn a_subdomain_is_not_admitted_unless_listed() {
        let r = rule(&["example.com"], &[], &[]);
        assert!(!admits("someone@dev.example.com", &r));
        assert!(!admits("someone@example.com.evil.test", &r));
        assert!(!admits("someone@notexample.com", &r));
        let r = rule(&["example.com", "dev.example.com"], &[], &[]);
        assert!(admits("someone@dev.example.com", &r));
    }

    #[test]
    fn invited_and_admin_addresses_are_admitted_whatever_their_domain() {
        let r = rule(
            &["example.com"],
            &["guest@example.org"],
            &["boss@example.net"],
        );
        assert!(admits("Guest@Example.org", &r));
        assert!(admits("boss@example.net", &r));
        assert!(!admits("other@example.org", &r));
        assert!(r.is_admin("BOSS@example.net"));
        assert!(!r.is_admin("guest@example.org"));
    }

    #[test]
    fn an_empty_rule_admits_nobody() {
        let r = Rule::default();
        assert!(r.admits_nobody());
        assert!(!admits("someone@example.com", &r));
    }

    #[test]
    fn malformed_addresses_are_never_admitted() {
        let r = rule(&["example.com"], &[], &[]);
        for bad in [
            "",
            "example.com",
            "@example.com",
            "someone@",
            "a@b@example.com",
            "some one@example.com",
            "someone@example",
            "someone@-example.com",
            "someone@example..com",
        ] {
            assert!(!admits(bad, &r), "{bad}");
            assert!(normalize_email(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn domains_are_normalised() {
        assert_eq!(normalize_domain(" Example.COM ").unwrap(), "example.com");
        assert_eq!(normalize_domain("@example.com").unwrap(), "example.com");
        assert_eq!(normalize_domain("example.com.").unwrap(), "example.com");
        assert!(normalize_domain("localhost").is_err());
        assert!(normalize_domain("exa mple.com").is_err());
        assert!(normalize_domain("someone@example.com").is_err());
    }

    #[test]
    fn the_domain_of_an_email_is_normalised_like_a_listed_domain() {
        assert_eq!(
            normalize_email(" Someone@Example.COM. ").unwrap(),
            "someone@example.com"
        );
        let r = rule(&["example.com"], &[], &["boss@example.net"]);
        assert!(admits("someone@example.com.", &r));
        assert!(r.is_admin("Boss@Example.net."));
    }

    #[test]
    fn only_ascii_addresses_are_accepted_for_now() {
        let r = rule(
            &["example.com"],
            &["kelly@example.org"],
            &["kelly@example.net"],
        );
        // U+212A KELVIN SIGN lower-cases to an ASCII `k`: it must not match `kelly`.
        for bad in [
            "\u{212A}elly@example.net",
            "\u{212A}elly@example.org",
            "someone@exampl\u{0435}.com", // Cyrillic e
            "sómeone@example.com",
            "someone@bücher.example",
        ] {
            let e = normalize_email(bad).unwrap_err();
            assert!(e.contains("only ASCII"), "{bad}: {e}");
            assert!(!admits(bad, &r), "{bad}");
            assert!(!r.is_admin(bad), "{bad}");
        }
        assert!(normalize_domain("b\u{fc}cher.example")
            .unwrap_err()
            .contains("only ASCII"));
        // The xn-- form of an internationalised domain is fine.
        assert_eq!(
            normalize_email("someone@xn--bcher-kva.example").unwrap(),
            "someone@xn--bcher-kva.example"
        );
        assert_eq!(
            normalize_domain("XN--bcher-kva.example").unwrap(),
            "xn--bcher-kva.example"
        );
    }

    #[test]
    fn emails_are_masked_for_output() {
        assert_eq!(mask_email("someone@example.com"), "s***@example.com");
        assert_eq!(mask_email("a@example.com"), "a***@example.com");
        assert_eq!(mask_email("nonsense"), "***");
        // An error about a bad address does not quote it whole.
        let e = normalize_email("someone@@example.com").unwrap_err();
        assert!(!e.contains("someone"), "{e}");
    }
}
