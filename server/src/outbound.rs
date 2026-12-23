//! Outbound HTTP to identity providers: one client with short timeouts, no redirects (a token
//! or user-info call that redirects is refused rather than followed), a cap on response
//! bodies, rustls with ring and the system's certificate store.
//!
//! Errors never carry what was sent: codes, tokens and client secrets travel in request bodies
//! and headers, and only the method, host and path of a failed call are logged.

use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION};
use reqwest::{Client, Response, StatusCode};
use url::Url;

use crate::config::{check_provider_url, Secret};

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest provider response read (discovery documents, key sets, user lists are small).
pub const MAX_BODY: usize = 1024 * 1024;

/// A failed provider call, safe to log (no secrets, no response body).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallError(pub String);

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// `host/path` of a URL, for messages (never the query).
pub fn describe(u: &Url) -> String {
    format!("{}{}", u.host_str().unwrap_or("?"), u.path())
}

#[derive(Clone)]
pub struct Http {
    client: Client,
}

impl Http {
    pub fn new() -> Result<Http, String> {
        let client = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(TOTAL_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("barycenter/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("cannot build the HTTP client: {e}"))?;
        Ok(Http { client })
    }

    /// GET `url` (checked: https, or http to loopback) and read at most [`MAX_BODY`] bytes.
    /// Only a 2xx answer is returned.
    pub async fn get(
        &self,
        url: &Url,
        accept: &str,
        bearer: Option<&str>,
    ) -> Result<Vec<u8>, CallError> {
        check_url(url)?;
        let mut req = self.client.get(url.clone()).header(ACCEPT, accept);
        if let Some(t) = bearer {
            req = req.header(AUTHORIZATION, format!("Bearer {t}"));
        }
        let res = req.send().await.map_err(|e| send_error(url, e))?;
        ok_body(url, res).await
    }

    /// POST a form to `url`; with `basic`, the client id and secret go in HTTP Basic
    /// authentication (RFC 6749 2.3.1, form-encoded first). Returns the status and the body
    /// (also for 4xx: token endpoints explain refusals in JSON).
    pub async fn post_form(
        &self,
        url: &Url,
        form: &[(&str, &str)],
        basic: Option<(&str, &Secret)>,
    ) -> Result<(StatusCode, Vec<u8>), CallError> {
        check_url(url)?;
        let mut req = self
            .client
            .post(url.clone())
            .header(ACCEPT, "application/json")
            .form(form);
        if let Some((id, secret)) = basic {
            req = req.basic_auth(form_encode(id), Some(form_encode(secret.expose())));
        }
        let res = req.send().await.map_err(|e| send_error(url, e))?;
        let status = res.status();
        if status.is_redirection() {
            return Err(CallError(format!(
                "{} answered a redirect ({status}); redirects are not followed",
                describe(url)
            )));
        }
        Ok((status, read_capped(url, res).await?))
    }
}

fn check_url(url: &Url) -> Result<(), CallError> {
    check_provider_url(url.as_str(), "a provider URL")
        .map(|_| ())
        .map_err(CallError)
}

fn send_error(url: &Url, e: reqwest::Error) -> CallError {
    let kind = if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "connection failed"
    } else {
        "request failed"
    };
    // `without_url`: the message names the host and path below, never a query.
    CallError(format!("{} {kind}: {}", describe(url), e.without_url()))
}

async fn ok_body(url: &Url, res: Response) -> Result<Vec<u8>, CallError> {
    let status = res.status();
    if !status.is_success() {
        return Err(CallError(format!("{} answered {status}", describe(url))));
    }
    read_capped(url, res).await
}

async fn read_capped(url: &Url, mut res: Response) -> Result<Vec<u8>, CallError> {
    let too_big = || CallError(format!("{} sent more than {MAX_BODY} bytes", describe(url)));
    if res.content_length().is_some_and(|n| n > MAX_BODY as u64) {
        return Err(too_big());
    }
    let mut out = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| send_error(url, e))? {
        if out.len() + chunk.len() > MAX_BODY {
            return Err(too_big());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// `application/x-www-form-urlencoded` of one value (RFC 6749 2.3.1 asks for it before Basic).
fn form_encode(v: &str) -> String {
    url::form_urlencoded::byte_serialize(v.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_or_loopback_urls_are_called() {
        for ok in [
            "https://idp.example.com/token",
            "http://127.0.0.1:9000/token",
            "http://[::1]:9000/token",
            "http://localhost/token",
        ] {
            assert!(check_url(&Url::parse(ok).unwrap()).is_ok(), "{ok}");
        }
        for bad in [
            "http://idp.example.com/token",
            "ftp://idp.example.com/x",
            "http://10.0.0.1/token",
            "https://user:pw@idp.example.com/",
        ] {
            assert!(check_url(&Url::parse(bad).unwrap()).is_err(), "{bad}");
        }
    }

    #[test]
    fn messages_name_host_and_path_but_not_the_query() {
        let u = Url::parse("https://idp.example.com/token?code=abc").unwrap();
        assert_eq!(describe(&u), "idp.example.com/token");
    }
}
