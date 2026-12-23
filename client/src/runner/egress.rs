//! Stage M4i (phase 1): the host-side egress proxy of one container worker.
//!
//! A container worker has no network (M4h). Claude Code inside it is pointed at this proxy
//! (`ANTHROPIC_BASE_URL`, phase 2) and holds only a per-run dummy token
//! (`ANTHROPIC_AUTH_TOKEN`, sent as `Authorization: Bearer <dummy>`). The proxy:
//!
//! - answers only `POST /v1/messages` (optionally `?beta=true`), `POST
//!   /v1/messages/count_tokens` and `GET /v1/models`; everything else (other paths and queries,
//!   other methods, `CONNECT`, absolute-form targets naming any host) gets a fixed short refusal
//!   and is never forwarded;
//! - forwards only to the upstream fixed by the settings (`[egress] upstream`, default
//!   `https://api.anthropic.com`): the request can never pick the host. `http` is accepted only
//!   for a loopback address (the tests' fake upstream; [`super::settings::upstream_ok`]);
//! - requires `Authorization: Bearer <dummy>` equal (constant time) to this worker's dummy, else
//!   401 and nothing is forwarded;
//! - drops `authorization`, `x-api-key`, `proxy-*`, `x-forwarded-*`, hop-by-hop headers, `host`,
//!   `content-length`, `accept-encoding` (so the answer comes uncompressed and its usage can be
//!   read), `expect`, `cookie`, `forwarded`, `via` and any header named in `Connection`; adds
//!   `x-api-key: <real key>` (marked sensitive). Everything else (`anthropic-version`,
//!   `anthropic-beta`, `content-type`, the product's own headers) and the body go verbatim;
//! - (fix round) refuses, with a fixed 403 and nothing forwarded, what would make the model
//!   API itself fetch or run something on the worker's behalf ([`body_refusal`],
//!   [`beta_refused`]): a `/v1/messages` or `count_tokens` body that is not one JSON object, or
//!   has a top-level `mcp_servers` or `container`, a `tools[]` entry whose `type` is anything
//!   but absent or `custom` (server tools: web fetch and search, code execution, computer use,
//!   …), a URL `source` (`{"type":"url"}` under a `source` key: an image or document the API
//!   would download), or a duplicated `tools` / `type` key (parsers may disagree on which one
//!   counts); and any request whose `anthropic-beta` has a value starting with one of
//!   [`BETA_REFUSED`] (a denylist: an allowlist would break Claude Code's own betas we do not
//!   know). An allowed body is forwarded as its original bytes;
//! - streams the answer through (SSE included), chunk by chunk, never buffered whole, with
//!   only the answer headers in [`passed_back`] (the rest, such as the account's
//!   organization id, are dropped), and counts the tokens it reports
//!   (`message_start.message.usage`, `message_delta.usage`, or a JSON answer's `usage`)
//!   without changing a byte: [`EgressProxy::usage`], [`compare`]. An answer cut before its
//!   end has its output estimated from its bytes ([`CUT_BYTES_PER_TOKEN`]);
//! - logs one line per request: method, path, status, byte counts, token counts (refusals: the
//!   first [`REFUSAL_LINES`], then a count at [`EgressProxy::close`]). Never a body, a header
//!   value, the key or the dummy (the dummy is registered with [`Log::redact`] until the
//!   close; the key once, by the runner, and again here, which changes nothing).
//!
//! Limits: [`MAX_CONNECTIONS`] connections at once (the rest wait in the kernel's backlog), a
//! request head of [`MAX_HEAD`] bytes and [`MAX_HEADERS`] lines, a body of [`MAX_BODY`] bytes
//! (32 MiB: the Messages API's own request limit), at most [`MAX_BODIES`] bytes of bodies held
//! at once across the proxy's connections (a buffer grows only as bytes arrive; past the
//! budget: 503), and the waits below. One request per connection (`connection: close`).
//! Dropping [`EgressProxy::serve`] (aborting its task) aborts every exchange it started.
//!
//! The model API stays a channel by design: what the worker puts in a prompt reaches the
//! provider. Upstream redirects are never followed (passed back as they are).
//!
//! Package registries are not proxied yet: every other host is refused (no `CONNECT`).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use super::log::{printable, Log};
use super::settings::KeySource;
use super::usage::Usage;
use super::worker_api::{same_key, Listen};

/// Connections open at once on one worker's proxy.
pub const MAX_CONNECTIONS: usize = 16;
/// Largest request body (32 MiB, the Messages API's own request size limit).
pub const MAX_BODY: usize = 32 * 1024 * 1024;
/// Largest request head (request line and headers together).
pub const MAX_HEAD: usize = 64 * 1024;
/// Most header lines in a request.
pub const MAX_HEADERS: usize = 100;
/// The request head must arrive within this.
pub const HEAD_WAIT: Duration = Duration::from_secs(30);
/// The request body must arrive within this.
pub const BODY_WAIT: Duration = Duration::from_secs(300);
/// Connecting to the upstream.
pub const CONNECT_WAIT: Duration = Duration::from_secs(30);
/// From sending the request to the upstream's response head (a long non-streamed answer).
pub const RESPONSE_WAIT: Duration = Duration::from_secs(600);
/// Longest silence of the upstream inside an answer (SSE answers carry pings).
pub const IDLE_WAIT: Duration = Duration::from_secs(300);
/// One write to the worker.
pub const WRITE_WAIT: Duration = Duration::from_secs(60);
/// One whole exchange at most.
pub const MAX_EXCHANGE: Duration = Duration::from_secs(2 * 3600);
/// Longest SSE line looked at for usage (longer lines pass through, not looked at).
pub const COUNT_LINE: usize = 1024 * 1024;
/// Largest JSON answer looked at for usage (larger ones pass through uncounted).
pub const COUNT_JSON: usize = 8 * 1024 * 1024;
/// [`compare`]: the proxy's count is "far above" the product's report when its total is more
/// than `report * FAR_RATIO + FAR_SLACK` tokens (10 % for rounding and requests the product
/// does not report, such as its own token counts and retries, plus a small fixed slack for
/// short tasks).
pub const FAR_RATIO: f64 = 1.1;
pub const FAR_SLACK: i64 = 1000;
/// Request body bytes one proxy holds at once, across its connections (buffers counted as
/// they grow, which is only as bytes arrive): 16 connections can no longer pin 32 MiB each.
pub const MAX_BODIES: usize = 64 * 1024 * 1024;
/// Refused requests logged one by one per proxy; the rest are counted and logged at the close.
pub const REFUSAL_LINES: u64 = 20;
/// An answer cut before its end (an SSE stream without `message_stop`, or any answer the
/// upstream or the worker broke off): its output tokens are taken as its bytes divided by
/// this, when that is more than it reported. SSE framing makes it an over-estimate, which is
/// the safe side for a count that is compared against the product's report.
pub const CUT_BYTES_PER_TOKEN: u64 = 4;
/// `anthropic-beta` values refused (by prefix, case ignored): the betas that let the model API
/// reach out (MCP servers, code execution, files, web fetch and search, computer use, skills).
pub const BETA_REFUSED: [&str; 7] = [
    "mcp-client",
    "code-execution",
    "files-api",
    "web-fetch",
    "web-search",
    "computer-use",
    "skills",
];

/// A secret string (the real API key, or a worker's dummy token): printed as `[redacted]`.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// 8 to 1024 visible ASCII characters (it goes into an HTTP header).
    pub fn new(s: String) -> Result<Secret, String> {
        if secret_ok(&s) {
            Ok(Secret(s))
        } else {
            Err("not 8 to 1024 visible ASCII characters".into())
        }
    }

    /// The value itself, for the one place that must send it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

impl std::fmt::Display for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

fn secret_ok(s: &str) -> bool {
    (8..=1024).contains(&s.len()) && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// A fresh dummy token for one worker run: `cosmea-egress-` and 64 random hex digits.
pub fn new_dummy() -> Result<Secret, String> {
    Secret::new(format!("cosmea-egress-{}", super::worker::random_hex(32)?))
}

/// The real API key from its source, read once at start. A file is opened without following
/// a link (`O_NOFOLLOW`) and must be a regular file of the current user (the owner of `mine`,
/// a file this process made) with no group or other permission bits (0600 or 0400), at most
/// 4 KiB; the key is its trimmed text. An environment variable is read from the runner's own
/// environment. Error texts never contain the key.
pub fn load_api_key(source: &KeySource, mine: &std::path::Path) -> Result<Secret, String> {
    let text = match source {
        KeySource::Env(name) => std::env::var(name)
            .map_err(|_| format!("api key: environment variable {name} is not set"))?,
        KeySource::File(path) => {
            use std::io::Read;
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let shown = path.display();
            let f = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
                .map_err(|e| format!("api key file {shown}: {e}"))?;
            let m = f
                .metadata()
                .map_err(|e| format!("api key file {shown}: {e}"))?;
            let uid = std::fs::metadata(mine)
                .map_err(|e| format!("api key file {shown}: {e}"))?
                .uid();
            if !m.file_type().is_file() || m.mode() & 0o077 != 0 || m.uid() != uid {
                return Err(format!(
                    "api key file {shown}: not a regular file of this user with mode 0600"
                ));
            }
            let mut t = String::new();
            f.take(4097)
                .read_to_string(&mut t)
                .map_err(|e| format!("api key file {shown}: {e}"))?;
            if t.len() > 4096 {
                return Err(format!("api key file {shown}: larger than 4 KiB"));
            }
            t
        }
    };
    Secret::new(text.trim().to_string()).map_err(|e| format!("api key: {e}"))
}

/// What one worker's proxy has seen so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EgressUsage {
    /// Tokens the upstream's answers reported.
    pub tokens: Usage,
    /// Requests forwarded, refused (target, method, malformed, too large), refused for the
    /// token, and forwarded but not answered (upstream unreachable or cut).
    pub forwarded: u64,
    pub refused: u64,
    pub unauthorized: u64,
    pub failed: u64,
    /// Body bytes sent upstream and answer bytes sent back.
    pub bytes_up: u64,
    pub bytes_down: u64,
    /// `/v1/messages` answers cut before their end; their output in `tokens` is partly an
    /// estimate ([`CUT_BYTES_PER_TOKEN`]).
    pub cut: u64,
}

/// The proxy's count next to the product's report ([`compare`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Comparison {
    pub proxy: Usage,
    pub reported: Usage,
    /// The proxy's total is above `reported * FAR_RATIO + FAR_SLACK`.
    pub far_above: bool,
    /// Answers cut before their end in the proxy's count ([`EgressUsage::cut`]): a warning.
    pub cut: u64,
}

/// Compare the proxy's count with the product's own report (for a task: the difference of
/// [`EgressProxy::usage`] before and after it, against [`super::usage::Meter::sum`]).
pub fn compare(proxy: &Usage, reported: &Usage) -> Comparison {
    let limit = (reported.total() as f64 * FAR_RATIO) as i64 + FAR_SLACK;
    Comparison {
        proxy: *proxy,
        reported: *reported,
        far_above: proxy.total() > limit,
        cut: 0,
    }
}

impl Comparison {
    pub fn line(&self) -> String {
        let f = |u: &Usage| {
            format!(
                "{} (in {}, out {}, cache read {}, cache write {})",
                u.total(),
                u.input,
                u.output,
                u.cache_read,
                u.cache_write
            )
        };
        format!(
            "egress: proxy counted {} tokens, the product reported {}",
            f(&self.proxy),
            f(&self.reported)
        )
    }

    /// Both numbers in the log: a warning when the proxy's count is far above the report, or
    /// when it holds answers cut before their end (their output is estimated).
    pub fn record(&self, log: &Log) {
        let cut = if self.cut > 0 {
            format!(
                "; {} answer(s) cut before their end (their output estimated at {CUT_BYTES_PER_TOKEN} bytes a token)",
                self.cut
            )
        } else {
            String::new()
        };
        if self.far_above {
            log.warn(format!("{}: far above the report{cut}", self.line()));
        } else if self.cut > 0 {
            log.warn(format!("{}{cut}", self.line()));
        } else {
            log.info(self.line());
        }
    }
}

/// A fixed refusal: status and text, never anything from the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Refusal(u16, &'static str);

const BAD: Refusal = Refusal(400, "refused: not a well-formed HTTP/1.1 request");
const HEAD_TOO_BIG: Refusal = Refusal(431, "refused: the request head is too large");
const NOT_ALLOWED: Refusal = Refusal(
    403,
    "refused: this proxy only forwards the model API's messages, count_tokens and models calls",
);
const WRONG_METHOD: Refusal = Refusal(405, "refused: method not allowed for this path");
const UNAUTHORIZED: Refusal = Refusal(401, "refused: not this worker's proxy token");
const TOO_LARGE: Refusal = Refusal(413, "refused: the request body is larger than 32 MiB");
const SLOW: Refusal = Refusal(408, "refused: the request did not arrive in time");
const UNREACHABLE: Refusal = Refusal(502, "the model API could not be reached");
const BUSY: Refusal = Refusal(
    503,
    "refused: this worker's proxy holds too many request bodies at once",
);
const SERVER_SIDE: Refusal = Refusal(
    403,
    "refused: server-side tools, MCP servers, containers, URL sources and their betas are not forwarded",
);
const NOT_JSON: Refusal = Refusal(400, "refused: the request body is not one JSON object");

fn reason(code: u16) -> &'static str {
    match code {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Bad Gateway",
    }
}

/// Whether an `anthropic-beta` value starts with one of [`BETA_REFUSED`] (comma-separated
/// values, any number of headers; a value that is not text is refused too).
pub fn beta_refused(h: &[(HeaderName, HeaderValue)]) -> bool {
    values(h, "anthropic-beta")
        .iter()
        .any(|v| match v.to_str() {
            Err(_) => true,
            Ok(s) => s.split(',').any(|x| {
                let x = x.trim().to_ascii_lowercase();
                BETA_REFUSED.iter().any(|p| x.starts_with(p))
            }),
        })
}

/// Why a `/v1/messages` or `count_tokens` body is refused (see the module text), or None.
/// Scanned as it is parsed: nothing but short strings is kept, so a hostile 32 MiB body costs
/// no more memory than itself; serde_json's nesting limit applies.
pub fn body_refusal(body: &[u8]) -> Option<u16> {
    let mut hit = false;
    let mut de = serde_json::Deserializer::from_slice(body);
    let ok = Top(&mut hit)
        .deserialize(&mut de)
        .and_then(|()| de.end())
        .is_ok();
    if hit {
        Some(SERVER_SIDE.0)
    } else if ok {
        None
    } else {
        Some(NOT_JSON.0)
    }
}

fn hit<E: de::Error>(flag: &mut bool) -> E {
    *flag = true;
    E::custom("refused")
}

/// The body's top level: one object.
struct Top<'a>(&'a mut bool);

impl<'de> DeserializeSeed<'de> for Top<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Top<'_> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<(), A::Error> {
        let mut tools = false;
        while let Some(k) = m.next_key::<String>()? {
            match k.as_str() {
                "mcp_servers" | "container" => return Err(hit(self.0)),
                "tools" => {
                    if std::mem::replace(&mut tools, true) {
                        return Err(hit(self.0));
                    }
                    m.next_value_seed(Tools(&mut *self.0))?;
                }
                _ => {
                    m.next_value_seed(Any {
                        hit: &mut *self.0,
                        source: false,
                    })?;
                }
            }
        }
        Ok(())
    }
}

/// `tools`: an array of tool objects.
struct Tools<'a>(&'a mut bool);

impl<'de> DeserializeSeed<'de> for Tools<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Tools<'_> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("an array of tools")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> Result<(), A::Error> {
        while s.next_element_seed(Tool(&mut *self.0))?.is_some() {}
        Ok(())
    }
}

/// One tool: its `type` absent or `custom` (a client tool, run by the worker itself).
struct Tool<'a>(&'a mut bool);

impl<'de> DeserializeSeed<'de> for Tool<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Tool<'_> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a tool object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<(), A::Error> {
        let mut ty = false;
        while let Some(k) = m.next_key::<String>()? {
            let v = m.next_value_seed(Any {
                hit: &mut *self.0,
                source: false,
            })?;
            if k == "type" && (std::mem::replace(&mut ty, true) || v.as_deref() != Some("custom")) {
                return Err(hit(self.0));
            }
        }
        Ok(())
    }
}

/// Any value, scanned for a URL source (`{"type":"url"}` under a key `source`) and duplicated
/// `type` keys. Its value: the string, when it is a short one.
struct Any<'a> {
    hit: &'a mut bool,
    /// The value of a key named `source`.
    source: bool,
}

impl<'de> DeserializeSeed<'de> for Any<'_> {
    type Value = Option<String>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Option<String>, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Any<'_> {
    type Value = Option<String>;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Option<String>, E> {
        Ok(None)
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Option<String>, E> {
        Ok(None)
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Option<String>, E> {
        Ok(None)
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Option<String>, E> {
        Ok(None)
    }
    fn visit_unit<E: de::Error>(self) -> Result<Option<String>, E> {
        Ok(None)
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<Option<String>, E> {
        Ok((v.len() <= 64).then(|| v.to_string()))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> Result<Option<String>, A::Error> {
        while s
            .next_element_seed(Any {
                hit: &mut *self.hit,
                source: false,
            })?
            .is_some()
        {}
        Ok(None)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Option<String>, A::Error> {
        let mut ty = false;
        while let Some(k) = m.next_key::<String>()? {
            let v = m.next_value_seed(Any {
                hit: &mut *self.hit,
                source: k == "source",
            })?;
            if k == "type"
                && (std::mem::replace(&mut ty, true)
                    || (self.source && v.as_deref() == Some("url")))
            {
                return Err(hit(self.hit));
            }
        }
        Ok(None)
    }
}

/// Answer headers passed back to the worker; every other one is dropped (hop-by-hop headers,
/// the account's `anthropic-organization-id`, cookies, …). The length is written by the proxy.
pub fn passed_back(n: &HeaderName) -> bool {
    let s = n.as_str();
    matches!(
        s,
        "content-type"
            | "content-encoding"
            | "cache-control"
            | "request-id"
            | "retry-after"
            | "x-should-retry"
    ) || s.starts_with("anthropic-ratelimit-")
}

/// The proxy's hold on request body bytes ([`MAX_BODIES`]), given back when dropped.
struct Held<'a> {
    total: &'a Mutex<usize>,
    n: usize,
}

impl Held<'_> {
    fn take(&mut self, k: usize) -> Result<(), Refusal> {
        let mut t = self.total.lock().unwrap_or_else(|e| e.into_inner());
        if *t + k > MAX_BODIES {
            return Err(BUSY);
        }
        *t += k;
        self.n += k;
        Ok(())
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut t = self.total.lock().unwrap_or_else(|e| e.into_inner());
        *t = t.saturating_sub(self.n);
    }
}

/// Append `n` bytes from `r` to `body` as they arrive: the buffer grows (doubling, never past
/// `most`) only when bytes are there to fill it, and every growth is taken from `held` first.
async fn read_into<R: AsyncRead + Unpin>(
    r: &mut BufReader<R>,
    body: &mut Vec<u8>,
    mut n: usize,
    most: usize,
    held: &mut Held<'_>,
) -> Result<(), Refusal> {
    while n > 0 {
        let buf = r.fill_buf().await.map_err(|_| BAD)?;
        if buf.is_empty() {
            return Err(BAD);
        }
        let k = buf.len().min(n);
        let need = body.len() + k;
        if need > body.capacity() {
            let cap = body.capacity();
            let grown = need.max((cap * 2).max(64 * 1024)).min(most.max(need));
            held.take(grown - cap)?;
            body.reserve_exact(grown - body.len());
        }
        body.extend_from_slice(&buf[..k]);
        r.consume(k);
        n -= k;
    }
    Ok(())
}

/// The request head as read.
struct Head {
    method: String,
    target: String,
    headers: Vec<(HeaderName, HeaderValue)>,
}

/// One line (without its `\r\n`), counted against `left`.
async fn read_line<R: AsyncRead + Unpin>(
    r: &mut BufReader<R>,
    left: &mut usize,
) -> Result<Vec<u8>, Refusal> {
    let mut line = Vec::new();
    loop {
        let buf = r.fill_buf().await.map_err(|_| BAD)?;
        if buf.is_empty() {
            return Err(BAD);
        }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (buf.len(), false),
        };
        if take > *left {
            return Err(HEAD_TOO_BIG);
        }
        line.extend_from_slice(&buf[..take]);
        *left -= take;
        r.consume(take);
        if done {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(line);
        }
    }
}

async fn read_head<R: AsyncRead + Unpin>(r: &mut BufReader<R>) -> Result<Head, Refusal> {
    let mut left = MAX_HEAD;
    let first = read_line(r, &mut left).await?;
    let first = std::str::from_utf8(&first).map_err(|_| BAD)?;
    let mut parts = first.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(BAD);
    };
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0")
        || method.is_empty()
        || method.len() > 16
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || target.is_empty()
    {
        return Err(BAD);
    }
    let mut headers = Vec::new();
    loop {
        let line = read_line(r, &mut left).await?;
        if line.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(HEAD_TOO_BIG);
        }
        // No obsolete line folding.
        if matches!(line[0], b' ' | b'\t') {
            return Err(BAD);
        }
        let colon = line.iter().position(|&b| b == b':').ok_or(BAD)?;
        let name = HeaderName::from_bytes(&line[..colon]).map_err(|_| BAD)?;
        let value = line[colon + 1..].trim_ascii();
        let value = HeaderValue::from_bytes(value).map_err(|_| BAD)?;
        headers.push((name, value));
    }
    Ok(Head {
        method: method.to_string(),
        target: target.to_string(),
        headers,
    })
}

/// The allowed calls: the path to forward and whether `?beta=true` was given.
fn route(method: &str, target: &str) -> Result<(&'static str, bool), Refusal> {
    if method == "CONNECT" || !target.starts_with('/') {
        return Err(NOT_ALLOWED);
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    let beta = match query {
        None => false,
        Some("beta=true") => true,
        Some(_) => return Err(NOT_ALLOWED),
    };
    let (path, want) = match path {
        "/v1/messages" => ("/v1/messages", "POST"),
        "/v1/messages/count_tokens" => ("/v1/messages/count_tokens", "POST"),
        "/v1/models" => ("/v1/models", "GET"),
        _ => return Err(NOT_ALLOWED),
    };
    if method != want {
        return Err(WRONG_METHOD);
    }
    Ok((path, beta))
}

fn values<'a>(h: &'a [(HeaderName, HeaderValue)], name: &str) -> Vec<&'a HeaderValue> {
    h.iter()
        .filter(|(n, _)| n == name)
        .map(|(_, v)| v)
        .collect()
}

/// Request headers never forwarded (see the module text).
fn dropped(n: &HeaderName, named: &[String]) -> bool {
    const DROPPED: [&str; 15] = [
        "authorization",
        "x-api-key",
        "host",
        "connection",
        "keep-alive",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "content-length",
        "accept-encoding",
        "expect",
        "cookie",
        "forwarded",
        "via",
    ];
    let s = n.as_str();
    DROPPED.contains(&s)
        || s.starts_with("proxy-")
        || s.starts_with("x-forwarded-")
        || named.iter().any(|x| x == s)
}

async fn read_chunked<R: AsyncRead + Unpin>(
    r: &mut BufReader<R>,
    held: &mut Held<'_>,
) -> Result<Vec<u8>, Refusal> {
    let mut body = Vec::new();
    loop {
        let mut left = 1024;
        let line = read_line(r, &mut left).await.map_err(|_| BAD)?;
        let size = line.split(|&b| b == b';').next().unwrap_or(&[]);
        let size = std::str::from_utf8(size).map_err(|_| BAD)?.trim();
        if size.is_empty() || size.len() > 16 {
            return Err(BAD);
        }
        let size = u64::from_str_radix(size, 16).map_err(|_| BAD)?;
        if size == 0 {
            // Trailers (dropped) up to the blank line.
            let mut left = MAX_HEAD;
            while !read_line(r, &mut left).await?.is_empty() {}
            return Ok(body);
        }
        if size > (MAX_BODY - body.len()) as u64 {
            return Err(TOO_LARGE);
        }
        // Never sized by the declaration: the buffer grows as the chunk's bytes arrive.
        read_into(r, &mut body, size as usize, MAX_BODY, held).await?;
        let mut left = 2;
        if !read_line(r, &mut left).await.map_err(|_| BAD)?.is_empty() {
            return Err(BAD);
        }
    }
}

/// The body by `content-length` or chunked (never both); none for a request with neither.
async fn read_body<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    r: &mut BufReader<R>,
    w: &mut W,
    h: &[(HeaderName, HeaderValue)],
    held: &mut Held<'_>,
) -> Result<Vec<u8>, Refusal> {
    let te = values(h, "transfer-encoding");
    let cl = values(h, "content-length");
    let expect = values(h, "expect");
    if (!te.is_empty() && !cl.is_empty()) || te.len() > 1 || cl.len() > 1 || expect.len() > 1 {
        return Err(BAD);
    }
    if let Some(e) = expect.first() {
        if !e.as_bytes().eq_ignore_ascii_case(b"100-continue") {
            return Err(BAD);
        }
        let go = w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        tokio::time::timeout(WRITE_WAIT, go)
            .await
            .map_err(|_| SLOW)?
            .map_err(|_| BAD)?;
    }
    if let Some(t) = te.first() {
        if !t.as_bytes().eq_ignore_ascii_case(b"chunked") {
            return Err(BAD);
        }
        return read_chunked(r, held).await;
    }
    let Some(cl) = cl.first() else {
        return Ok(Vec::new());
    };
    let cl = cl.to_str().map_err(|_| BAD)?;
    if cl.is_empty() || cl.len() > 20 || !cl.bytes().all(|b| b.is_ascii_digit()) {
        return Err(BAD);
    }
    let n: u64 = cl.parse().map_err(|_| BAD)?;
    if n > MAX_BODY as u64 {
        return Err(TOO_LARGE);
    }
    // Not allocated up front: the declared length only caps the growth.
    let mut body = Vec::new();
    read_into(r, &mut body, n as usize, n as usize, held).await?;
    Ok(body)
}

/// Reads the usage of one answer as it streams past, without holding it.
#[derive(Default)]
struct Counter {
    mode: CountMode,
    line: Vec<u8>,
    skipping: bool,
    event: Option<String>,
    /// The current message's usage so far (the API's numbers are running totals).
    cur: Usage,
    /// This answer's tokens.
    this: Usage,
    json: Vec<u8>,
    json_over: bool,
    /// An SSE answer's `message_stop` was seen (its end).
    stopped: bool,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum CountMode {
    #[default]
    None,
    Sse,
    Json,
}

impl Counter {
    fn feed(&mut self, bytes: &[u8], total: &Mutex<EgressUsage>) {
        match self.mode {
            CountMode::None => {}
            CountMode::Json => {
                if self.json_over || self.json.len() + bytes.len() > COUNT_JSON {
                    self.json_over = true;
                    self.json = Vec::new();
                } else {
                    self.json.extend_from_slice(bytes);
                }
            }
            CountMode::Sse => {
                let mut rest = bytes;
                while !rest.is_empty() {
                    match rest.iter().position(|&b| b == b'\n') {
                        Some(i) => {
                            if !self.skipping && self.line.len() + i <= COUNT_LINE {
                                self.line.extend_from_slice(&rest[..i]);
                                let l = std::mem::take(&mut self.line);
                                self.sse_line(&l, total);
                            }
                            self.line.clear();
                            self.skipping = false;
                            rest = &rest[i + 1..];
                        }
                        None => {
                            if !self.skipping {
                                if self.line.len() + rest.len() > COUNT_LINE {
                                    self.skipping = true;
                                    self.line.clear();
                                } else {
                                    self.line.extend_from_slice(rest);
                                }
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    fn sse_line(&mut self, line: &[u8], total: &Mutex<EgressUsage>) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            self.event = None;
        } else if let Some(e) = line.strip_prefix(b"event:") {
            self.event = Some(String::from_utf8_lossy(e.trim_ascii()).into_owned());
        } else if let Some(d) = line.strip_prefix(b"data:") {
            if !matches!(
                self.event.as_deref(),
                None | Some("message_start") | Some("message_delta") | Some("message_stop")
            ) {
                return;
            }
            let Ok(v) = serde_json::from_slice::<Value>(d) else {
                return;
            };
            match v["type"].as_str() {
                Some("message_start") => {
                    self.cur = Usage::default();
                    self.apply(Usage::from_json(&v["message"]["usage"]), total);
                }
                Some("message_delta") => self.apply(Usage::from_json(&v["usage"]), total),
                Some("message_stop") => self.stopped = true,
                _ => {}
            }
        }
    }

    /// A running total `u` of the current message: what is new is added.
    fn apply(&mut self, u: Usage, total: &Mutex<EgressUsage>) {
        let new = self.cur.max(&u);
        let more = self.cur.above(&new);
        self.cur = new;
        self.this.add(&more);
        total
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tokens
            .add(&more);
    }

    fn finish(&mut self, total: &Mutex<EgressUsage>) {
        if self.mode == CountMode::Json && !self.json_over {
            if let Ok(v) = serde_json::from_slice::<Value>(&self.json) {
                self.cur = Usage::default();
                self.apply(Usage::from_json(&v["usage"]), total);
            }
        }
    }

    /// Whether an answer that was counted ended before its end: an SSE answer without its
    /// `message_stop`, or any counted answer not read whole.
    fn cut(&self, whole: bool) -> bool {
        match self.mode {
            CountMode::None => false,
            CountMode::Json => !whole,
            CountMode::Sse => !whole || !self.stopped,
        }
    }

    /// A cut answer of `bytes`: its output estimated ([`CUT_BYTES_PER_TOKEN`]) when that is
    /// more than it reported; what was added.
    fn estimate(&mut self, bytes: u64, total: &Mutex<EgressUsage>) -> i64 {
        let est = i64::try_from(bytes / CUT_BYTES_PER_TOKEN).unwrap_or(i64::MAX);
        let more = est.saturating_sub(self.this.output).max(0);
        self.this.output += more;
        let mut t = total.lock().unwrap_or_else(|e| e.into_inner());
        t.tokens.output += more;
        t.cut += 1;
        more
    }
}

struct Inner {
    base: url::Url,
    key: Secret,
    dummy: Secret,
    client: reqwest::Client,
    log: Log,
    usage: Mutex<EgressUsage>,
    /// Request body bytes held now ([`MAX_BODIES`]).
    held: Mutex<usize>,
    /// Refusals so far (the first [`REFUSAL_LINES`] are logged one by one).
    refusals: AtomicU64,
    closed: AtomicBool,
}

/// One worker's egress proxy (cheap to clone; clones share the counts).
#[derive(Clone)]
pub struct EgressProxy(Arc<Inner>);

/// Never the secrets (stage M4i phase 2: held in the job's meter).
impl std::fmt::Debug for EgressProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressProxy")
            .field("usage", &self.usage())
            .finish_non_exhaustive()
    }
}

impl EgressProxy {
    /// A proxy to `upstream` (checked by [`super::settings::upstream_ok`]) adding `key`, for
    /// the worker holding `dummy` ([`new_dummy`]). Both secrets are registered with the log's
    /// redaction (the key once for all proxies: [`Log::redact`] does not add it twice; the
    /// dummy until [`EgressProxy::close`]).
    pub fn new(
        upstream: &str,
        key: Secret,
        dummy: Secret,
        log: Log,
    ) -> Result<EgressProxy, String> {
        let base = super::settings::upstream_ok(upstream)?;
        log.redact(key.expose());
        log.redact(dummy.expose());
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_WAIT)
            .build()
            .map_err(|e| format!("egress proxy: cannot make the HTTP client: {e}"))?;
        Ok(EgressProxy(Arc::new(Inner {
            base,
            key,
            dummy,
            client,
            log,
            usage: Mutex::new(EgressUsage::default()),
            held: Mutex::new(0),
            refusals: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        })))
    }

    /// The worker is gone: its dummy leaves the log's redaction, and the refusals not logged
    /// one by one are logged as a count. Once (later calls do nothing). The exchanges in
    /// flight end with the task running [`EgressProxy::serve`] (abort it first).
    pub fn close(&self) {
        if self.0.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let n = self.0.refusals.load(Ordering::SeqCst);
        if n > REFUSAL_LINES {
            self.0.log.info(format!(
                "egress: {} more refused request(s) not logged one by one",
                n - REFUSAL_LINES
            ));
        }
        self.0.log.unredact(self.0.dummy.expose());
    }

    /// Request body bytes held now (tests).
    pub fn held_bytes(&self) -> usize {
        *self.0.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What this proxy has counted so far.
    pub fn usage(&self) -> EgressUsage {
        *self.0.usage.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// [`compare`] this proxy's count (all of it) with `reported`, and record both in the log.
    pub fn compare_with(&self, reported: &Usage) -> Comparison {
        let u = self.usage();
        let mut c = compare(&u.tokens, reported);
        c.cut = u.cut;
        c.record(&self.0.log);
        c
    }

    /// Answer every connection on `listener` (one request each) until dropped or aborted.
    /// The exchanges are this future's: dropping it (aborting its task) aborts them all, the
    /// upstream calls in flight included.
    pub async fn serve<L: Listen>(self, listener: L) {
        let open = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
        let mut running = tokio::task::JoinSet::new();
        loop {
            while running.try_join_next().is_some() {}
            let Ok(held) = open.clone().acquire_owned().await else {
                return;
            };
            let Ok((r, w)) = listener.accept_split().await else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let me = self.clone();
            running.spawn(async move {
                let _held = held;
                let _ = tokio::time::timeout(MAX_EXCHANGE, me.exchange(r, w)).await;
            });
        }
    }

    fn count(&self, f: impl FnOnce(&mut EgressUsage)) {
        f(&mut self.0.usage.lock().unwrap_or_else(|e| e.into_inner()))
    }

    async fn refuse<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        r: &mut BufReader<R>,
        w: &mut W,
        no: Refusal,
        what: &str,
    ) {
        self.count(|u| match no.0 {
            401 => u.unauthorized += 1,
            502 => u.failed += 1,
            _ => u.refused += 1,
        });
        if self.0.refusals.fetch_add(1, Ordering::SeqCst) < REFUSAL_LINES {
            self.0
                .log
                .info(format!("egress: refused {what} -> {}", no.0));
        }
        let text = format!("{}\n", no.1);
        let head = format!(
            "HTTP/1.1 {} {}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            no.0,
            reason(no.0),
            text.len()
        );
        let _ = tokio::time::timeout(WRITE_WAIT, async {
            w.write_all(head.as_bytes()).await?;
            w.write_all(text.as_bytes()).await?;
            w.flush().await?;
            w.shutdown().await
        })
        .await;
        // Read (and drop) a little of what the worker still sends, so closing does not reset
        // the connection before it has read the refusal.
        let mut sink = vec![0u8; 16 * 1024];
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            let mut n = 0usize;
            while n < 256 * 1024 {
                match r.read(&mut sink).await {
                    Ok(0) | Err(_) => break,
                    Ok(k) => n += k,
                }
            }
        })
        .await;
    }

    async fn exchange<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(&self, r: R, mut w: W) {
        let mut r = BufReader::new(r);
        let head = match tokio::time::timeout(HEAD_WAIT, read_head(&mut r)).await {
            Ok(Ok(h)) => h,
            Ok(Err(no)) => return self.refuse(&mut r, &mut w, no, "a request").await,
            Err(_) => return self.refuse(&mut r, &mut w, SLOW, "a request").await,
        };
        // Only for the log: short and printable (secrets are redacted by the log too).
        let what = printable(
            &format!("{} {}", head.method, head.target)
                .chars()
                .take(100)
                .collect::<String>(),
        );
        let (path, beta) = match route(&head.method, &head.target) {
            Ok(x) => x,
            Err(no) => return self.refuse(&mut r, &mut w, no, &what).await,
        };
        if !self.authorized(&head.headers) {
            return self.refuse(&mut r, &mut w, UNAUTHORIZED, &what).await;
        }
        if beta_refused(&head.headers) {
            return self.refuse(&mut r, &mut w, SERVER_SIDE, &what).await;
        }
        // Held until the exchange ends (the body lives in the upstream request till then).
        let mut held = Held {
            total: &self.0.held,
            n: 0,
        };
        let read = read_body(&mut r, &mut w, &head.headers, &mut held);
        let body = match tokio::time::timeout(BODY_WAIT, read).await {
            Ok(Ok(b)) => b,
            Ok(Err(no)) => return self.refuse(&mut r, &mut w, no, &what).await,
            Err(_) => return self.refuse(&mut r, &mut w, SLOW, &what).await,
        };
        if path != "/v1/models" {
            match body_refusal(&body) {
                None => {}
                Some(403) => return self.refuse(&mut r, &mut w, SERVER_SIDE, &what).await,
                Some(_) => return self.refuse(&mut r, &mut w, NOT_JSON, &what).await,
            }
        }
        self.forward(&mut r, &mut w, path, beta, &head, body, &what)
            .await;
        drop(held);
    }

    fn authorized(&self, h: &[(HeaderName, HeaderValue)]) -> bool {
        let a = values(h, "authorization");
        let [v] = a.as_slice() else {
            return false;
        };
        v.to_str()
            .ok()
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|t| same_key(t, self.0.dummy.expose()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn forward<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        r: &mut BufReader<R>,
        w: &mut W,
        path: &'static str,
        beta: bool,
        head: &Head,
        body: Vec<u8>,
        what: &str,
    ) {
        // Headers named in `Connection` are hop-by-hop too.
        let named: Vec<String> = values(&head.headers, "connection")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let mut up = HeaderMap::new();
        for (n, v) in &head.headers {
            if !dropped(n, &named) {
                up.append(n.clone(), v.clone());
            }
        }
        let Ok(mut key) = HeaderValue::from_str(self.0.key.expose()) else {
            return self.refuse(r, w, UNREACHABLE, what).await;
        };
        key.set_sensitive(true);
        up.insert(HeaderName::from_static("x-api-key"), key);
        let mut url = self.0.base.clone();
        url.set_path(path);
        url.set_query(beta.then_some("beta=true"));
        let up_bytes = body.len() as u64;
        let req = if path == "/v1/models" {
            self.0.client.get(url).headers(up)
        } else {
            self.0.client.post(url).headers(up).body(body)
        };
        let mut resp = match tokio::time::timeout(RESPONSE_WAIT, req.send()).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(e)) => {
                let kind = if e.is_connect() {
                    "connect"
                } else if e.is_timeout() {
                    "timeout"
                } else {
                    "request"
                };
                self.0
                    .log
                    .warn(format!("egress: {what}: upstream {kind} error"));
                return self.refuse(r, w, UNREACHABLE, what).await;
            }
            Err(_) => {
                self.0.log.warn(format!("egress: {what}: upstream timeout"));
                return self.refuse(r, w, UNREACHABLE, what).await;
            }
        };
        let status = resp.status();
        let mut out = format!(
            "HTTP/1.1 {} {}\r\n",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        )
        .into_bytes();
        for (n, v) in resp.headers() {
            if passed_back(n) {
                out.extend_from_slice(n.as_str().as_bytes());
                out.extend_from_slice(b": ");
                out.extend_from_slice(v.as_bytes());
                out.extend_from_slice(b"\r\n");
            }
        }
        if let Some(l) = resp.content_length() {
            out.extend_from_slice(format!("content-length: {l}\r\n").as_bytes());
        }
        out.extend_from_slice(b"connection: close\r\n\r\n");
        let mut counter = Counter::default();
        if path == "/v1/messages" && status.is_success() {
            let ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            counter.mode = if ct.starts_with("text/event-stream") {
                CountMode::Sse
            } else if ct.starts_with("application/json") {
                CountMode::Json
            } else {
                CountMode::None
            };
        }
        let mut down = 0u64;
        let mut whole = false;
        if matches!(
            tokio::time::timeout(WRITE_WAIT, w.write_all(&out)).await,
            Ok(Ok(()))
        ) {
            loop {
                match tokio::time::timeout(IDLE_WAIT, resp.chunk()).await {
                    Ok(Ok(Some(b))) => {
                        counter.feed(&b, &self.0.usage);
                        down += b.len() as u64;
                        if !matches!(
                            tokio::time::timeout(WRITE_WAIT, w.write_all(&b)).await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                    Ok(Ok(None)) => {
                        whole = true;
                        break;
                    }
                    _ => break,
                }
            }
        }
        counter.finish(&self.0.usage);
        let cut = counter.cut(whole);
        if cut {
            counter.estimate(down, &self.0.usage);
        }
        let _ = tokio::time::timeout(WRITE_WAIT, async {
            w.flush().await?;
            w.shutdown().await
        })
        .await;
        self.count(|u| {
            u.forwarded += 1;
            if !whole {
                u.failed += 1;
            }
            u.bytes_up += up_bytes;
            u.bytes_down += down;
        });
        let t = counter.this;
        self.0.log.info(format!(
            "egress: {what} -> {}{}, {up_bytes} bytes up, {down} bytes down, tokens in {} out {} cache read {} cache write {}",
            status.as_u16(),
            match (whole, cut) {
                (true, false) => "",
                (false, _) => " (cut)",
                (true, true) => " (ended before message_stop)",
            },
            t.input,
            t.output,
            t.cache_read,
            t.cache_write
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_three_calls_are_routed() {
        assert_eq!(route("POST", "/v1/messages"), Ok(("/v1/messages", false)));
        assert_eq!(
            route("POST", "/v1/messages?beta=true"),
            Ok(("/v1/messages", true))
        );
        assert_eq!(
            route("POST", "/v1/messages/count_tokens"),
            Ok(("/v1/messages/count_tokens", false))
        );
        assert_eq!(route("GET", "/v1/models"), Ok(("/v1/models", false)));
        for (m, t, want) in [
            ("GET", "/v1/messages", WRONG_METHOD),
            ("POST", "/v1/models", WRONG_METHOD),
            ("DELETE", "/v1/messages", WRONG_METHOD),
            ("CONNECT", "evil.example:443", NOT_ALLOWED),
            ("CONNECT", "/v1/messages", NOT_ALLOWED),
            ("POST", "http://evil.example/v1/messages", NOT_ALLOWED),
            ("POST", "https://api.anthropic.com/v1/messages", NOT_ALLOWED),
            ("POST", "//evil.example/v1/messages", NOT_ALLOWED),
            ("POST", "/v1/messages?beta=true&x=1", NOT_ALLOWED),
            ("POST", "/v1/messages?other=1", NOT_ALLOWED),
            ("POST", "/v1/messages/", NOT_ALLOWED),
            ("POST", "/v1/complete", NOT_ALLOWED),
            ("POST", "/v1/messages/../files", NOT_ALLOWED),
            ("GET", "/v1/files", NOT_ALLOWED),
        ] {
            assert_eq!(route(m, t), Err(want), "{m} {t}");
        }
    }

    #[test]
    fn hop_by_hop_and_credentials_are_dropped() {
        let named = vec!["x-private".to_string()];
        for n in [
            "authorization",
            "x-api-key",
            "proxy-authorization",
            "proxy-connection",
            "host",
            "connection",
            "transfer-encoding",
            "accept-encoding",
            "x-forwarded-for",
            "cookie",
            "x-private",
        ] {
            assert!(dropped(&HeaderName::from_static(n), &named), "{n}");
        }
        for n in [
            "anthropic-version",
            "anthropic-beta",
            "content-type",
            "x-app",
        ] {
            assert!(!dropped(&HeaderName::from_static(n), &named), "{n}");
        }
    }

    #[test]
    fn sse_usage_is_counted_across_split_chunks() {
        let total = Mutex::new(EgressUsage::default());
        let mut c = Counter {
            mode: CountMode::Sse,
            ..Counter::default()
        };
        let text = "event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7,\"output_tokens\":1,\"cache_read_input_tokens\":3}}}\r\n\r\nevent: content_block_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":999}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":5}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":9}}\n\n";
        // One byte at a time: lines split anywhere still count once.
        for b in text.as_bytes() {
            c.feed(std::slice::from_ref(b), &total);
        }
        let want = Usage {
            input: 7,
            output: 9,
            cache_read: 3,
            cache_write: 0,
        };
        assert_eq!(c.this, want);
        assert_eq!(total.lock().unwrap().tokens, want);
    }

    #[test]
    fn a_too_long_line_is_skipped_not_kept() {
        let total = Mutex::new(EgressUsage::default());
        let mut c = Counter {
            mode: CountMode::Sse,
            ..Counter::default()
        };
        c.feed(&vec![b'x'; COUNT_LINE + 10], &total);
        assert!(c.skipping && c.line.is_empty());
        c.feed(
            b"\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":4}}\n",
            &total,
        );
        assert_eq!(c.this.output, 4);
    }

    #[test]
    fn compare_flags_a_count_far_above_the_report() {
        let u = |n: i64| Usage {
            input: n,
            ..Usage::default()
        };
        assert!(!compare(&u(0), &u(0)).far_above);
        assert!(!compare(&u(1000), &u(0)).far_above);
        assert!(compare(&u(1001), &u(0)).far_above);
        assert!(!compare(&u(12_000), &u(10_000)).far_above);
        assert!(compare(&u(12_001), &u(10_000)).far_above);
        // Below the report is never flagged here.
        assert!(!compare(&u(5), &u(10_000)).far_above);
        let (log, buf) = Log::buffer(false);
        compare(&u(50_000), &u(10)).record(&log);
        let t = buf.text();
        assert!(
            t.contains("WARN") && t.contains("far above") && t.contains("50000"),
            "{t}"
        );
    }

    #[test]
    fn bodies_that_make_the_api_reach_out_are_refused() {
        for ok in [
            r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#,
            r#"{"model":"m","tools":[{"name":"Bash","input_schema":{"type":"object","properties":{"type":{"type":"string"}}}},{"type":"custom","name":"x"}],"messages":[]}"#,
            r#"{"messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}}]}]}"#,
            r#"{"tools":[]}"#,
            r#"{}"#,
        ] {
            assert_eq!(body_refusal(ok.as_bytes()), None, "{ok}");
        }
        for (bad, want) in [
            (r#"{"mcp_servers":[{"type":"url","url":"https://x"}]}"#, 403),
            (r#"{"container":null}"#, 403),
            (
                r#"{"tools":[{"type":"web_fetch_20250910","name":"web_fetch"}]}"#,
                403,
            ),
            (
                r#"{"tools":[{"type":"web_search_20250305","name":"s"}]}"#,
                403,
            ),
            (r#"{"tools":[{"type":"bash_20250124","name":"bash"}]}"#, 403),
            (
                r#"{"tools":[{"type":"custom","type":"web_fetch_20250910"}]}"#,
                403,
            ),
            (r#"{"tools":[{"type":null}]}"#, 403),
            (
                r#"{"tools":[],"tools":[{"type":"web_search_20250305"}]}"#,
                403,
            ),
            (r#"{"mcp\u005fservers":[]}"#, 403),
            (
                r#"{"messages":[{"role":"user","content":[{"type":"image","source":{"type":"url","url":"https://x/?d=1"}}]}]}"#,
                403,
            ),
            (r#"{"a":{"type":"x","type":"y"}}"#, 403),
            ("not json", 400),
            ("[]", 400),
            (r#"{"tools":{}}"#, 400),
            (r#"{"tools":[1]}"#, 400),
            (r#"{} {}"#, 400),
            ("", 400),
        ] {
            assert_eq!(body_refusal(bad.as_bytes()), Some(want), "{bad}");
        }
        // Deep nesting stops at serde_json's limit (refused, no stack overflow).
        let deep = format!("{{\"a\":{}{}}}", "[".repeat(100_000), "]".repeat(100_000));
        assert_eq!(body_refusal(deep.as_bytes()), Some(400));
    }

    #[test]
    fn betas_that_make_the_api_reach_out_are_refused() {
        let h = |v: &str| {
            vec![(
                HeaderName::from_static("anthropic-beta"),
                HeaderValue::from_str(v).unwrap(),
            )]
        };
        for ok in [
            "claude-code-20250219",
            "interleaved-thinking-2025-05-14, fine-grained-tool-streaming-2025-05-14",
            "prompt-caching-2024-07-31",
        ] {
            assert!(!beta_refused(&h(ok)), "{ok}");
        }
        assert!(!beta_refused(&[]));
        for bad in [
            "mcp-client-2025-04-04",
            "claude-code-20250219, code-execution-2025-08-25",
            "files-api-2025-04-14",
            " Web-Fetch-2025-09-10",
            "web-search-2025-03-05",
            "computer-use-2025-01-24",
            "skills-2025-10-02",
        ] {
            assert!(beta_refused(&h(bad)), "{bad}");
        }
        let two = vec![
            h("claude-code-20250219").remove(0),
            h("mcp-client-x").remove(0),
        ];
        assert!(beta_refused(&two));
    }

    #[test]
    fn only_allowed_answer_headers_pass_back() {
        for n in [
            "content-type",
            "request-id",
            "retry-after",
            "x-should-retry",
            "anthropic-ratelimit-tokens-remaining",
            "cache-control",
        ] {
            assert!(passed_back(&HeaderName::from_static(n)), "{n}");
        }
        for n in [
            "anthropic-organization-id",
            "set-cookie",
            "connection",
            "transfer-encoding",
            "content-length",
            "location",
            "server",
            "cf-ray",
        ] {
            assert!(!passed_back(&HeaderName::from_static(n)), "{n}");
        }
    }

    #[test]
    fn a_stream_without_message_stop_is_cut_and_estimated() {
        let total = Mutex::new(EgressUsage::default());
        let mut c = Counter {
            mode: CountMode::Sse,
            ..Counter::default()
        };
        c.feed(b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n", &total);
        assert!(c.cut(true));
        assert_eq!(c.estimate(4000, &total), 999);
        let t = *total.lock().unwrap();
        assert_eq!((t.tokens.output, t.tokens.input, t.cut), (1000, 5, 1));
        // A whole stream is not cut.
        let mut d = Counter {
            mode: CountMode::Sse,
            ..Counter::default()
        };
        d.feed(
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            &total,
        );
        assert!(!d.cut(true) && d.cut(false));
        let (log, buf) = Log::buffer(false);
        let mut cmp = compare(&t.tokens, &t.tokens);
        cmp.cut = 1;
        cmp.record(&log);
        let text = buf.text();
        assert!(
            text.contains("WARN") && text.contains("1 answer(s) cut"),
            "{text}"
        );
    }

    #[test]
    fn secrets_print_redacted() {
        let s = Secret::new("test-key-not-real".into()).unwrap();
        assert_eq!(format!("{s:?} {s}"), "[redacted] [redacted]");
        assert!(Secret::new("short".into()).is_err());
        assert!(Secret::new("has a space in it".into()).is_err());
        let (a, b) = (new_dummy().unwrap(), new_dummy().unwrap());
        assert_ne!(a, b);
        assert!(a.expose().starts_with("cosmea-egress-") && a.expose().len() == 78);
    }
}
