//! The HTML around every page Barycenter serves: one layout (header, navigation for signed-in
//! pages, main), the security headers, the one stylesheet (served under a content-hashed path
//! so it can be cached for a year) and small formatting helpers.
//!
//! Pages carry no inline script or style. The Content-Security-Policy allows stylesheets from
//! this origin only and nothing else (`default-src 'none'`), so even an escaping mistake could
//! not run script. Every value put into a page goes through [`esc`].

use std::sync::OnceLock;

use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, LOCATION, REFERRER_POLICY, SET_COOKIE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::strings as s;

pub const CSP: &str = "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

/// The stylesheet's text (compiled in).
pub const CSS: &str = include_str!("../assets/cosmea.css");

/// `/static/cosmea-<first 16 hex digits of SHA-256(CSS)>.css`.
pub fn css_path() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        let h = Sha256::digest(CSS.as_bytes());
        let hex: String = h[..8].iter().map(|b| format!("{b:02x}")).collect();
        format!("/static/cosmea-{hex}.css")
    })
}

/// The stylesheet, cacheable for a year (its path changes when its content does).
pub async fn css() -> Response {
    let mut r = CSS.into_response();
    let h = r.headers_mut();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/css; charset=utf-8"),
    );
    h.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    h.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    r
}

/// Text for HTML (element content and quoted attribute values).
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// A value for a query string (`return_to=` and the like).
pub fn url_encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// `2026-11-22 09:15 UTC` inside a `<time>` element carrying the exact RFC 3339 value.
pub fn time(t: &DateTime<Utc>) -> String {
    format!(
        "<time datetime=\"{}\">{}</time>",
        esc(&crate::clock::rfc3339_us(t)),
        esc(&t.format("%Y-%m-%d %H:%M UTC").to_string())
    )
}

pub fn opt_time(t: &Option<DateTime<Utc>>) -> String {
    match t {
        Some(t) => time(t),
        None => esc(s::NEVER),
    }
}

/// The headers every page and redirect carries.
pub fn secure_headers(h: &mut HeaderMap) {
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // same-origin, not no-referrer: with no-referrer browsers send `Origin: null` on form
    // POSTs, which the origin check cannot tell from a cross-site one. Cross-origin requests
    // (the provider) still get no Referer.
    h.insert(REFERRER_POLICY, HeaderValue::from_static("same-origin"));
    h.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
}

/// Which page of the signed-in navigation is shown, and what the sign-out form needs.
pub struct Nav<'a> {
    pub csrf: &'a str,
    pub admin: bool,
    /// The path of the current section (`/account`, `/account/computers`, …).
    pub current: &'a str,
}

fn nav_html(n: &Nav) -> String {
    let mut items = vec![
        ("/account", s::NAV_ACCOUNT),
        ("/account/computers", s::NAV_COMPUTERS),
        ("/account/sessions", s::NAV_SESSIONS),
        ("/approvals", s::NAV_APPROVALS),
        ("/scores", s::NAV_SCORES),
    ];
    if n.admin {
        items.push(("/admin/accounts", s::NAV_ADMIN));
    }
    let mut out = format!("<ul class=\"nav\" aria-label=\"{}\">", esc(s::NAV_LABEL));
    for (href, label) in items {
        let cur = if href == n.current {
            " aria-current=\"page\""
        } else {
            ""
        };
        out.push_str(&format!(
            "<li><a href=\"{href}\"{cur}>{}</a></li>",
            esc(label)
        ));
    }
    out.push_str(&format!(
        "<li><form method=\"post\" action=\"/auth/logout\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><button type=\"submit\" class=\"plain\">{}</button></form></li></ul>",
        esc(n.csrf),
        esc(s::BTN_SIGN_OUT)
    ));
    out
}

/// A full page; `body` is HTML the caller has escaped.
pub fn layout(status: StatusCode, title: &str, nav: Option<&Nav>, body: &str) -> Response {
    let nav = nav.map(nav_html).unwrap_or_default();
    let html = format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><meta name=\"color-scheme\" content=\"light dark\"><title>{t} - Cosmea</title><link rel=\"stylesheet\" href=\"{css}\"></head>\n<body>\n<header class=\"top\"><a class=\"brand\" href=\"/\">{brand}</a>{nav}</header>\n<main>\n<h1>{t}</h1>\n{body}\n</main>\n</body></html>\n",
        t = esc(title),
        css = css_path(),
        brand = esc(s::BRAND),
    );
    let mut r = (status, html).into_response();
    let h = r.headers_mut();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(CSP),
    );
    h.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    secure_headers(h);
    r
}

/// A page without navigation (sign-in, errors).
pub fn page(status: StatusCode, title: &str, body: &str) -> Response {
    layout(status, title, None, body)
}

/// A page with one plain-text message and a link back to the start.
pub fn message(status: StatusCode, title: &str, msg: &str) -> Response {
    page(
        status,
        title,
        &format!(
            "<p>{}</p>\n<p><a href=\"/\">{}</a></p>",
            esc(msg),
            esc(s::BACK_TO_START)
        ),
    )
}

/// 303 to `location` (a provider URL or a path here), with cookies.
pub fn redirect(location: &str, cookies: Vec<HeaderValue>) -> Response {
    let mut r = StatusCode::SEE_OTHER.into_response();
    let h = r.headers_mut();
    h.insert(
        LOCATION,
        HeaderValue::from_str(location).unwrap_or(HeaderValue::from_static("/")),
    );
    for c in cookies {
        h.append(SET_COOKIE, c);
    }
    secure_headers(h);
    r
}

pub fn with_cookies(mut r: Response, cookies: Vec<HeaderValue>) -> Response {
    for c in cookies {
        r.headers_mut().append(SET_COOKIE, c);
    }
    r
}

/// The hidden CSRF field of a form (always this attribute order).
pub fn csrf_field(csrf: &str) -> String {
    format!(
        "<input type=\"hidden\" name=\"csrf\" value=\"{}\">",
        esc(csrf)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_is_escaped() {
        assert_eq!(
            esc("<script>alert('x')</script> & \"q\""),
            "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; &amp; &quot;q&quot;"
        );
    }

    #[test]
    fn the_stylesheet_path_carries_a_content_hash() {
        let p = css_path();
        assert!(
            p.starts_with("/static/cosmea-") && p.ends_with(".css"),
            "{p}"
        );
        assert_eq!(p.len(), "/static/cosmea-".len() + 16 + ".css".len());
        // Light and dark, and no external resources.
        assert!(CSS.contains("prefers-color-scheme: dark"));
        assert!(!CSS.contains("url(") && !CSS.contains("@import"));
    }

    #[test]
    fn pages_link_the_stylesheet_and_allow_only_it() {
        assert!(CSP.contains("style-src 'self'") && CSP.starts_with("default-src 'none'"));
        assert!(!CSP.contains("script-src") && !CSP.contains("unsafe-inline"));
        let nav = Nav {
            csrf: "c\"srf",
            admin: true,
            current: "/account",
        };
        let r = layout(StatusCode::OK, "T", Some(&nav), "<p>x</p>");
        assert_eq!(r.headers()["content-security-policy"], CSP);
        assert_eq!(r.headers()["x-frame-options"], "DENY");
    }

    #[test]
    fn times_are_shown_in_utc_minutes_with_the_exact_value_kept() {
        let t = DateTime::from_timestamp_micros(1_763_800_000_123_456).unwrap();
        assert_eq!(
            time(&t),
            "<time datetime=\"2025-11-22T08:26:40.123456Z\">2025-11-22 08:26 UTC</time>"
        );
    }
}
