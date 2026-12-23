//! The HTTP calls `cosmea` makes. One client: rustls with the system trust store, connect 10 s,
//! total 30 s, no redirects (a redirect must never carry the token elsewhere), a
//! `cosmea/<version>` user agent. Error texts name the server and the status, never a token.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::Token;

pub const CLIENT_NAME: &str = "cosmea";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The largest answer body read (a task list of 500 tasks with long bodies fits); a longer
/// answer is an error, so a hostile or broken server cannot make the client hold unbounded
/// memory.
pub const MAX_BODY: usize = 32 * 1024 * 1024;

/// The MCP protocol revision the runner speaks to the server's `/mcp`.
pub const MCP_LEGACY_VERSION: &str = "2025-06-18";

/// Stage M5b: the server's refusal of a client below its `min_client_version` (status 426 and
/// this `error`). `/health`, `/ready` and `/version` aside, it answers every route like this.
pub const TOO_OLD_ERROR: &str = "client_too_old";
/// The constant end of [`too_old_text`]: `main` recognises the refusal by it (exit code 3).
pub const TOO_OLD_TEXT: &str = "update cosmea, then run the command again";
/// While the server refuses this client: the wait before the first probe; it doubles with
/// every refused probe, up to [`PROBE_WAIT_MAX`].
pub const PROBE_WAIT: Duration = Duration::from_secs(5);
pub const PROBE_WAIT_MAX: Duration = Duration::from_secs(60);

/// What is said about the refusal: text of this client only, and `minimum` when it is a
/// version ([`valid_minimum`]). `version`: the refused client's own.
pub fn too_old_text(version: &str, minimum: Option<&str>) -> String {
    match minimum.and_then(valid_minimum) {
        Some(m) => format!(
            "this server needs cosmea {m} or newer (this is cosmea {version}): {TOO_OLD_TEXT}"
        ),
        None => {
            format!("this server needs a newer cosmea (this is cosmea {version}): {TOO_OLD_TEXT}")
        }
    }
}

/// `text` when it is 1-4 dot-separated groups of 1-9 ASCII digits. The server's `minimum` is
/// untrusted: anything else counts as unknown and is shown nowhere.
pub fn valid_minimum(text: &str) -> Option<&str> {
    let mut groups = 0;
    for g in text.split('.') {
        groups += 1;
        if groups > 4 || g.is_empty() || g.len() > 9 || !g.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    Some(text)
}

/// The server refuses this client as too old.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooOld {
    /// The version the server asks for; None when it named none this client can read.
    pub minimum: Option<String>,
    /// When the refusal was first seen (since the server last let this client in).
    pub since: SystemTime,
}

/// Stage M5b: shared by every clone of one [`Api`]. After a refusal it is closed: requests are
/// answered here with the same refusal and nothing is sent, except one probe after each wait.
/// An answer to the probe that is not the refusal opens it, so a runner the server allows
/// again goes on without a restart.
#[derive(Debug, Clone)]
pub struct Gate(Arc<Mutex<GateState>>);

#[derive(Debug)]
struct GateState {
    first: Duration,
    max: Duration,
    closed: Option<Closed>,
}

#[derive(Debug)]
struct Closed {
    why: TooOld,
    wait: Duration,
    next_probe: Instant,
    probing: bool,
}

impl Default for Gate {
    fn default() -> Gate {
        Gate(Arc::new(Mutex::new(GateState {
            first: PROBE_WAIT,
            max: PROBE_WAIT_MAX,
            closed: None,
        })))
    }
}

impl Gate {
    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The refusal, for as long as the server is not known to let this client in again.
    pub fn too_old(&self) -> Option<TooOld> {
        self.lock().closed.as_ref().map(|c| c.why.clone())
    }

    /// Other waits (tests).
    #[doc(hidden)]
    pub fn set_waits(&self, first: Duration, max: Duration) {
        let mut s = self.lock();
        s.first = first;
        s.max = max;
    }

    /// May a request be sent now? Else the refusal to answer it with. `may_probe`: whether it
    /// may be the probe.
    fn enter(&self, may_probe: bool) -> Result<Pass, Reply> {
        let mut s = self.lock();
        let probe = match s.closed.as_mut() {
            None => false,
            Some(c) if may_probe && !c.probing && Instant::now() >= c.next_probe => {
                c.probing = true;
                true
            }
            Some(c) => return Err(refusal(c.why.minimum.as_deref())),
        };
        Ok(Pass {
            gate: self.clone(),
            probe,
        })
    }
}

/// One request that is being sent. Dropped without an answer (no connection, a cancelled
/// call), a probe leaves the gate closed for the same wait again.
struct Pass {
    gate: Gate,
    probe: bool,
}

impl Pass {
    /// The request was answered with something other than the refusal. Only a probe's answer
    /// opens the gate: one to a request sent before the refusal says nothing new.
    fn accepted(mut self) {
        if std::mem::take(&mut self.probe) {
            self.gate.lock().closed = None;
        }
    }

    /// The request was refused. Many refused at once count as one.
    fn refused(mut self, minimum: Option<&str>) {
        let probe = std::mem::take(&mut self.probe);
        let mut s = self.gate.lock();
        let (first, max) = (s.first, s.max);
        match s.closed.as_mut() {
            None => {
                s.closed = Some(Closed {
                    why: TooOld {
                        minimum: minimum.map(str::to_string),
                        since: SystemTime::now(),
                    },
                    wait: first,
                    next_probe: Instant::now() + first,
                    probing: false,
                })
            }
            Some(c) => {
                c.why.minimum = minimum.map(str::to_string);
                if probe {
                    c.probing = false;
                    c.wait = c.wait.saturating_mul(2).min(max);
                    c.next_probe = Instant::now() + c.wait;
                }
            }
        }
    }

    /// `reply` as the caller gets it: the refusal is noted and reduced to its two known
    /// fields, so no other text of it can be printed anywhere.
    fn judge(self, reply: Reply) -> Reply {
        if !is_too_old(&reply) {
            self.accepted();
            return reply;
        }
        let clean = refusal(reply.body["minimum"].as_str());
        self.refused(clean.body["minimum"].as_str());
        clean
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        if self.probe {
            if let Some(c) = self.gate.lock().closed.as_mut() {
                c.probing = false;
                c.next_probe = Instant::now() + c.wait;
            }
        }
    }
}

/// Whether `r` is the server's refusal of a too old client (another 426, or this error with
/// another status, is not).
pub fn is_too_old(r: &Reply) -> bool {
    r.status == StatusCode::UPGRADE_REQUIRED && r.error() == TOO_OLD_ERROR
}

fn refusal(minimum: Option<&str>) -> Reply {
    Reply {
        status: StatusCode::UPGRADE_REQUIRED,
        retry_after: None,
        body: json!({ "error": TOO_OLD_ERROR, "minimum": minimum.and_then(valid_minimum) }),
    }
}

#[derive(Clone)]
pub struct Api {
    pub server: String,
    /// Stage M5b: whether the server refuses this client as too old.
    gate: Gate,
    http: reqwest::Client,
    /// For the change stream: no total timeout (a stream stays open); the runner bounds every
    /// read with its own idle timeout.
    stream_http: reqwest::Client,
}

/// An answer: status, `Retry-After` (seconds) and the JSON body (Null when it was not JSON).
#[derive(Debug)]
pub struct Reply {
    pub status: StatusCode,
    pub retry_after: Option<u64>,
    pub body: Value,
}

/// An answer of [`Api::post_mcp_raw`]: the body bytes exactly as the server sent them (empty
/// for a status whose body is not read).
pub struct RawReply {
    pub status: StatusCode,
    pub retry_after: Option<u64>,
    pub body: Vec<u8>,
}

/// Why [`Api::post_mcp_raw`] got no answer (a kind only: no text that could quote anything).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawFailure {
    Timeout,
    Connect,
    TooLarge,
    Other,
}

impl RawFailure {
    fn of(e: &reqwest::Error) -> RawFailure {
        if e.is_timeout() {
            RawFailure::Timeout
        } else if e.is_connect() {
            RawFailure::Connect
        } else {
            RawFailure::Other
        }
    }
}

impl Reply {
    /// The OAuth / API `error` field.
    pub fn error(&self) -> &str {
        self.body["error"].as_str().unwrap_or("")
    }

    pub fn description(&self) -> Option<&str> {
        self.body["error_description"].as_str()
    }
}

impl Api {
    /// `server` is an origin from [`crate::server::origin`].
    pub fn new(server: &str) -> Result<Api, String> {
        let mut b = reqwest::Client::builder();
        // A proxy from the environment (HTTPS_PROXY, …) is used for other servers, never to
        // reach this computer.
        if crate::server::is_loopback_origin(server) {
            b = b.no_proxy();
        }
        let http = b
            .user_agent(format!("{CLIENT_NAME}/{VERSION}"))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("cannot set up HTTPS: {e}"))?;
        let mut sb = reqwest::Client::builder();
        if crate::server::is_loopback_origin(server) {
            sb = sb.no_proxy();
        }
        let stream_http = sb
            .user_agent(format!("{CLIENT_NAME}/{VERSION}"))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("cannot set up HTTPS: {e}"))?;
        Ok(Api {
            server: server.to_string(),
            gate: Gate::default(),
            http,
            stream_http,
        })
    }

    /// The refusal, while the server refuses this client as too old.
    pub fn too_old(&self) -> Option<TooOld> {
        self.gate.too_old()
    }

    pub fn gate(&self) -> &Gate {
        &self.gate
    }

    async fn send(&self, req: reqwest::RequestBuilder, path: &str) -> Result<Reply, String> {
        self.send_gated(req, path, true).await
    }

    /// `may_probe`: only for requests with the 30 s total timeout. A probe that stays open
    /// (a large upload, a stream) would keep every other request waiting for its answer.
    async fn send_gated(
        &self,
        req: reqwest::RequestBuilder,
        path: &str,
        may_probe: bool,
    ) -> Result<Reply, String> {
        let pass = match self.gate.enter(may_probe) {
            Ok(p) => p,
            Err(refused) => return Ok(refused),
        };
        let res = req.send().await.map_err(|e| {
            let why = if e.is_timeout() {
                "it did not answer in time"
            } else if e.is_connect() {
                "cannot connect"
            } else {
                "the request failed"
            };
            format!("{}{path}: {why}", self.server)
        })?;
        let status = res.status();
        let retry_after = res
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok());
        let bytes = read_capped(res, MAX_BODY)
            .await
            .map_err(|why| format!("{}{path}: {why}", self.server))?;
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Ok(pass.judge(Reply {
            status,
            retry_after,
            body,
        }))
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.server)
    }

    pub async fn post_json(&self, path: &str, body: &Value) -> Result<Reply, String> {
        let req = self
            .http
            .post(self.url(path))
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string());
        self.send(req, path).await
    }

    fn bearer(token: &Token) -> Result<HeaderMap, String> {
        let mut h = HeaderMap::new();
        let mut v = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
            .map_err(|_| "the stored token is not valid header text".to_string())?;
        v.set_sensitive(true);
        h.insert(AUTHORIZATION, v);
        Ok(h)
    }

    pub async fn get_authed(&self, path: &str, token: &Token) -> Result<Reply, String> {
        let req = self.http.get(self.url(path)).headers(Self::bearer(token)?);
        self.send(req, path).await
    }

    pub async fn put_json_authed(
        &self,
        path: &str,
        token: &Token,
        body: &Value,
    ) -> Result<Reply, String> {
        let req = self
            .http
            .put(self.url(path))
            .headers(Self::bearer(token)?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string());
        self.send(req, path).await
    }

    pub async fn post_json_authed(
        &self,
        path: &str,
        token: &Token,
        body: &Value,
    ) -> Result<Reply, String> {
        let req = self
            .http
            .post(self.url(path))
            .headers(Self::bearer(token)?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string());
        self.send(req, path).await
    }

    /// Stage M4l C-R5: [`Api::post_json_authed`] with an `Idempotency-Key` (1–128 visible
    /// ASCII). Sent again with the same key and the same `body`, the server answers a write it
    /// already made with that first answer (`Idempotency-Replayed: true`), writing nothing.
    pub async fn post_json_authed_keyed(
        &self,
        path: &str,
        token: &Token,
        body: &Value,
        key: &str,
    ) -> Result<Reply, String> {
        let key = HeaderValue::from_str(key)
            .map_err(|_| "the idempotency key is not valid header text".to_string())?;
        let req = self
            .http
            .post(self.url(path))
            .headers(Self::bearer(token)?)
            .header(CONTENT_TYPE, "application/json")
            .header("idempotency-key", key)
            .body(body.to_string());
        self.send(req, path).await
    }

    /// One JSON-RPC message to the server's `/mcp` (legacy protocol era: no handshake or
    /// session is needed for a single `tools/call`).
    pub async fn post_mcp(&self, token: &Token, body: &Value) -> Result<Reply, String> {
        let req = self
            .http
            .post(self.url("/mcp"))
            .headers(Self::bearer(token)?)
            .header(CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .header("mcp-protocol-version", MCP_LEGACY_VERSION)
            .body(body.to_string());
        self.send(req, "/mcp").await
    }

    /// Stage M5a: [`Api::post_mcp`] for the stdio bridge (`crate::mcp`). `headers` are added to
    /// the usual ones (the caller picks the protocol headers), `timeout` replaces the client's
    /// total one, and the body comes back as the server's own bytes, at most `cap` of them. Only
    /// a 200, 400 or 404 body is read (the only statuses that carry a JSON-RPC answer), so a
    /// refusal keeps its status even when its body is cut off.
    pub async fn post_mcp_raw(
        &self,
        token: &Token,
        body: &Value,
        headers: HeaderMap,
        timeout: Option<Duration>,
        cap: usize,
    ) -> Result<RawReply, RawFailure> {
        let auth = Self::bearer(token).map_err(|_| RawFailure::Other)?;
        let mut req = self
            .http
            .post(self.url("/mcp"))
            .headers(headers)
            .headers(auth)
            .header(CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .body(body.to_string());
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        let res = req.send().await.map_err(|e| RawFailure::of(&e))?;
        let status = res.status();
        let retry_after = res
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok());
        let body = match status.as_u16() {
            200 | 400 | 404 => read_capped_typed(res, cap).await.map_err(|e| match e {
                CappedRead::TooLarge => RawFailure::TooLarge,
                CappedRead::Broken(e) => RawFailure::of(&e),
            })?,
            _ => Vec::new(),
        };
        Ok(RawReply {
            status,
            retry_after,
            body,
        })
    }

    /// Open the change stream at `path` (`/v1/stream?…`), resuming after `last_event_id`. The
    /// answer must be 200 with `text/event-stream`; anything else is returned as a [`Reply`]
    /// (status and JSON body) for the caller to explain.
    pub async fn open_stream(
        &self,
        path: &str,
        token: &Token,
        last_event_id: Option<i64>,
    ) -> Result<Result<reqwest::Response, Reply>, String> {
        let mut req = self
            .stream_http
            .get(self.url(path))
            .headers(Self::bearer(token)?)
            .header(reqwest::header::ACCEPT, "text/event-stream");
        if let Some(id) = last_event_id {
            req = req.header("last-event-id", id.to_string());
        }
        let pass = match self.gate.enter(false) {
            Ok(p) => p,
            Err(refused) => return Ok(Err(refused)),
        };
        let res = req
            .send()
            .await
            .map_err(|e| format!("{}{path}: {}", self.server, why_failed(&e)))?;
        let is_sse = res
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim_start().starts_with("text/event-stream"));
        if res.status() == StatusCode::OK && is_sse {
            return Ok(Ok(res));
        }
        let status = res.status();
        let retry_after = res
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok());
        let bytes = read_capped(res, 64 * 1024).await.unwrap_or_default();
        Ok(Err(pass.judge(Reply {
            status,
            retry_after,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        })))
    }

    /// Stage M4k C-W4: start an artifact download (`GET …/artifacts/{id}`). A 200 answer is
    /// returned unread for the caller to stream into its checked sink; anything else as a
    /// [`Reply`] (status and JSON body). No total timeout (the caller bounds the whole
    /// download); the token goes in the header only, never in `path`.
    pub async fn download_authed(
        &self,
        path: &str,
        token: &Token,
    ) -> Result<Result<reqwest::Response, Reply>, String> {
        let req = self
            .stream_http
            .get(self.url(path))
            .headers(Self::bearer(token)?)
            .header(reqwest::header::ACCEPT, "application/octet-stream");
        let pass = match self.gate.enter(false) {
            Ok(p) => p,
            Err(refused) => return Ok(Err(refused)),
        };
        let res = req
            .send()
            .await
            .map_err(|e| format!("{}{path}: {}", self.server, why_failed(&e)))?;
        if res.status() == StatusCode::OK {
            return Ok(Ok(res));
        }
        let status = res.status();
        let retry_after = res
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok());
        let bytes = read_capped(res, 64 * 1024).await.unwrap_or_default();
        Ok(Err(pass.judge(Reply {
            status,
            retry_after,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        })))
    }

    /// Stage M4k C-W4: upload `body` to an artifact route (`POST …/artifacts/{kind}`) with the
    /// store's headers `X-Artifact-Sha256` and `X-Artifact-Size`. No total timeout (the
    /// caller bounds it).
    pub async fn upload_authed(
        &self,
        path: &str,
        token: &Token,
        sha256: &str,
        body: Vec<u8>,
    ) -> Result<Reply, String> {
        let req = self
            .stream_http
            .post(self.url(path))
            .headers(Self::bearer(token)?)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("x-artifact-sha256", sha256)
            .header("x-artifact-size", body.len().to_string())
            .body(body);
        self.send_gated(req, path, false).await
    }

    pub async fn delete_authed(&self, path: &str, token: &Token) -> Result<Reply, String> {
        let req = self
            .http
            .delete(self.url(path))
            .headers(Self::bearer(token)?);
        self.send(req, path).await
    }
}

fn why_failed(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "it did not answer in time"
    } else if e.is_connect() {
        "cannot connect"
    } else {
        "the request failed"
    }
}

/// The body of `res`, at most `cap` bytes (an error past that, or when it was cut off).
pub async fn read_capped(res: reqwest::Response, cap: usize) -> Result<Vec<u8>, String> {
    read_capped_typed(res, cap).await.map_err(|e| match e {
        CappedRead::TooLarge => format!("the answer is larger than {cap} bytes"),
        CappedRead::Broken(_) => "the answer was cut off".to_string(),
    })
}

/// Why [`read_capped`] stopped.
enum CappedRead {
    TooLarge,
    Broken(reqwest::Error),
}

async fn read_capped_typed(mut res: reqwest::Response, cap: usize) -> Result<Vec<u8>, CappedRead> {
    if res.content_length().is_some_and(|n| n > cap as u64) {
        return Err(CappedRead::TooLarge);
    }
    let mut out = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(CappedRead::Broken)? {
        if out.len() + chunk.len() > cap {
            return Err(CappedRead::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// A one-line reason for a failed API answer (control characters removed). Stage M5b: for the
/// refusal of a too old client the fixed [`too_old_text`].
pub fn explain(r: &Reply) -> String {
    if is_too_old(r) {
        return too_old_text(VERSION, r.body["minimum"].as_str());
    }
    crate::login::clean(&explain_raw(r))
}

fn explain_raw(r: &Reply) -> String {
    let e = r.body["error"].as_str().unwrap_or("");
    match (r.description(), e) {
        (Some(d), _) => format!("{} ({})", d, r.status),
        (None, "") => format!("the server answered {}", r.status),
        (None, e) => match r.body["message"].as_str() {
            Some(m) => format!("{e}: {m} ({})", r.status),
            None => format!("{e} ({})", r.status),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(status: u16, body: Value) -> Reply {
        Reply {
            status: StatusCode::from_u16(status).unwrap(),
            retry_after: None,
            body,
        }
    }

    fn too_old(minimum: Value) -> Reply {
        reply(426, json!({ "error": TOO_OLD_ERROR, "minimum": minimum }))
    }

    /// The wait is over: the next request may be the probe.
    fn wait_over(g: &Gate) {
        g.lock().closed.as_mut().unwrap().next_probe = Instant::now();
    }

    fn waiting(g: &Gate) -> Duration {
        g.lock().closed.as_ref().unwrap().wait
    }

    /// Only a version of 1-4 groups of 1-9 ASCII digits is ever shown.
    #[test]
    fn a_minimum_that_is_not_a_version_is_unknown() {
        for ok in ["1", "0.5.0", "1.2.3.4", "123456789.0"] {
            assert_eq!(valid_minimum(ok), Some(ok));
        }
        for bad in [
            "",
            ".",
            "1.",
            ".1",
            "1..2",
            "1.2.3.4.5",
            "1234567890",
            "1.0 see https://evil.invalid/x",
            "1.0\n",
            "v1",
            "1.0-beta",
            "\u{661}.0",
        ] {
            assert_eq!(valid_minimum(bad), None, "{bad:?}");
        }
    }

    /// The text is this client's own: the validated minimum is all that comes from the server.
    #[test]
    fn the_refusal_is_explained_with_fixed_text_only() {
        assert_eq!(
            explain(&too_old(json!("9.1.0"))),
            format!("this server needs cosmea 9.1.0 or newer (this is cosmea {VERSION}): update cosmea, then run the command again")
        );
        let unknown = format!("this server needs a newer cosmea (this is cosmea {VERSION}): update cosmea, then run the command again");
        for m in [
            json!("1.0 see https://evil.invalid/x"),
            json!(5),
            Value::Null,
        ] {
            assert_eq!(explain(&too_old(m)), unknown);
        }
        let mut r = too_old(json!("9.1.0"));
        r.body["url"] = json!("https://evil.invalid/x");
        r.body["error_description"] = json!("run this");
        r.body["message"] = json!("run this");
        assert_eq!(explain(&r), explain(&too_old(json!("9.1.0"))));
        // What the callers get holds nothing else either.
        let g = Gate::default();
        let got = g.enter(true).ok().unwrap().judge(r);
        assert_eq!(
            got.body,
            json!({ "error": "client_too_old", "minimum": "9.1.0" })
        );
        assert_eq!(g.too_old().unwrap().minimum.as_deref(), Some("9.1.0"));
    }

    /// Another 426, or the same error with another status, is an ordinary failed answer.
    #[test]
    fn only_a_426_with_the_error_is_the_refusal() {
        for r in [
            reply(426, json!({ "error": "upgrade_required" })),
            reply(426, Value::Null),
            reply(400, json!({ "error": TOO_OLD_ERROR, "minimum": "9.1.0" })),
            reply(503, json!({ "error": TOO_OLD_ERROR, "minimum": "9.1.0" })),
        ] {
            assert!(!is_too_old(&r), "{r:?}");
            assert!(!explain(&r).contains(TOO_OLD_TEXT), "{r:?}");
            let g = Gate::default();
            g.enter(true).ok().unwrap().judge(r);
            assert!(g.too_old().is_none());
        }
    }

    /// One probe at a time; each refused one doubles the wait, up to a minute; `since` stays.
    #[test]
    fn refused_probes_double_the_wait_up_to_the_cap() {
        let g = Gate::default();
        let clone = g.clone();
        // Three requests under way at the first refusal count as one.
        let passes: Vec<Pass> = (0..3).map(|_| g.enter(true).ok().unwrap()).collect();
        for p in passes {
            p.judge(too_old(json!("9.1.0")));
        }
        assert_eq!(waiting(&g), Duration::from_secs(5));
        let since = g.too_old().unwrap().since;
        for next in [10, 20, 40, 60, 60] {
            let r = clone.enter(true).err().expect("nothing is sent meanwhile");
            assert_eq!(r.status.as_u16(), 426);
            assert_eq!(r.body, too_old(json!("9.1.0")).body);
            wait_over(&g);
            assert!(clone.enter(false).is_err(), "never an upload or a stream");
            let probe = clone.enter(true).expect("the probe");
            assert!(g.enter(true).is_err(), "one probe at a time");
            probe.judge(too_old(json!("9.1.0")));
            assert_eq!(waiting(&g), Duration::from_secs(next));
        }
        assert_eq!(g.too_old().unwrap().since, since);
    }

    /// Any other answer to the probe opens the gate, and the next refusal starts at the first
    /// wait again; an answer to a request sent before the refusal does not open it.
    #[test]
    fn only_the_answer_to_a_probe_opens_the_gate() {
        let g = Gate::default();
        let early = g.enter(true).ok().unwrap();
        let first = g.enter(true).ok().unwrap();
        first.judge(too_old(json!("9.1.0")));
        early.judge(reply(200, json!({})));
        assert!(g.too_old().is_some(), "a late answer opened it");
        // A probe without an answer (no connection, a cancelled call): the same wait again.
        wait_over(&g);
        drop(g.enter(true).ok().unwrap());
        assert!(g.enter(true).is_err());
        assert_eq!(waiting(&g), Duration::from_secs(5));
        wait_over(&g);
        g.enter(true)
            .ok()
            .unwrap()
            .judge(reply(401, json!({ "error": "unauthorized" })));
        assert!(g.too_old().is_none());
        g.enter(false).ok().unwrap().judge(too_old(Value::Null));
        assert_eq!(waiting(&g), Duration::from_secs(5));
        assert_eq!(g.too_old().unwrap().minimum, None);
    }
}
