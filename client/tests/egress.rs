//! Stage M4i (phase 1): the egress proxy against a fake upstream on 127.0.0.1. No real key, no
//! real network, no real product.

#![cfg(unix)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cosmea::runner::egress::{load_api_key, new_dummy, EgressProxy, Secret};
use cosmea::runner::log::{Buffer, Log};
use cosmea::runner::settings::KeySource;
use cosmea::runner::usage::Usage;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const KEY: &str = "test-key-not-real";
const MARKER: &str = "BODY-MARKER-not-for-logs";

/// The requests a fake upstream received: (head, body) each.
type Seen = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// A fake model API: records each request (head and body) and answers with `parts`, written
/// one after another; before part `i > 0` it waits for `gate` (if given) to be notified.
struct Fake {
    addr: SocketAddr,
    calls: Arc<AtomicUsize>,
    seen: Seen,
}

async fn fake(parts: Vec<Vec<u8>>, gate: Option<Arc<tokio::sync::Notify>>) -> Fake {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (c, s) = (calls.clone(), seen.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut t, _)) = l.accept().await else {
                return;
            };
            let mut buf = Vec::new();
            let mut b = [0u8; 4096];
            let end = loop {
                let n = t.read(&mut b).await.unwrap();
                assert!(n > 0, "request cut");
                buf.extend_from_slice(&b[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
            };
            let head = String::from_utf8(buf[..end].to_vec()).unwrap();
            let len = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while buf.len() < end + len {
                let n = t.read(&mut b).await.unwrap();
                buf.extend_from_slice(&b[..n]);
            }
            s.lock().unwrap().push((head, buf[end..].to_vec()));
            c.fetch_add(1, Ordering::SeqCst);
            for (i, p) in parts.iter().enumerate() {
                if i > 0 {
                    if let Some(g) = &gate {
                        g.notified().await;
                    }
                }
                t.write_all(p).await.unwrap();
                t.flush().await.unwrap();
            }
            let _ = t.shutdown().await;
        }
    });
    Fake { addr, calls, seen }
}

fn json_answer(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nrequest-id: req_fake\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

struct Proxy {
    addr: SocketAddr,
    proxy: EgressProxy,
    log: Buffer,
    dummy: Secret,
}

async fn proxy(up: &Fake) -> Proxy {
    let (log, buf) = Log::buffer(true);
    let dummy = new_dummy().unwrap();
    let p = EgressProxy::new(
        &format!("http://{}", up.addr),
        Secret::new(KEY.into()).unwrap(),
        dummy.clone(),
        log,
    )
    .unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(p.clone().serve(l));
    Proxy {
        addr,
        proxy: p,
        log: buf,
        dummy,
    }
}

/// Send `raw`, read until the proxy closes; (head, body).
async fn call(addr: SocketAddr, raw: &[u8]) -> (String, Vec<u8>) {
    let mut t = TcpStream::connect(addr).await.unwrap();
    t.write_all(raw).await.unwrap();
    let mut out = Vec::new();
    let mut b = [0u8; 4096];
    loop {
        match tokio::time::timeout(Duration::from_secs(10), t.read(&mut b)).await {
            Ok(Ok(0)) | Ok(Err(_)) => break,
            Ok(Ok(n)) => out.extend_from_slice(&b[..n]),
            Err(_) => panic!("no answer in time"),
        }
    }
    split(&out)
}

fn split(out: &[u8]) -> (String, Vec<u8>) {
    let i = out
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("an answer head");
    (
        String::from_utf8(out[..i + 4].to_vec()).unwrap(),
        out[i + 4..].to_vec(),
    )
}

fn post(target: &str, auth: &str, body: &str) -> Vec<u8> {
    format!(
        "POST {target} HTTP/1.1\r\nhost: 127.0.0.1\r\n{auth}anthropic-version: 2023-06-01\r\nanthropic-beta: fake-beta-2026\r\ncontent-type: application/json\r\nx-api-key: smuggled-key-attempt\r\nproxy-authorization: Basic c211Z2dsZWQ=\r\nx-app: cli\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn bearer(d: &Secret) -> String {
    format!("authorization: Bearer {}\r\n", d.expose())
}

fn assert_clean_log(p: &Proxy) {
    let t = p.log.text();
    for bad in [
        KEY,
        p.dummy.expose(),
        MARKER,
        "smuggled",
        "<redacted>",
        "c211Z2dsZWQ",
    ] {
        assert!(!t.contains(bad), "log holds {bad:?}:\n{t}");
    }
}

#[tokio::test]
async fn the_dummy_is_swapped_for_the_key_and_the_rest_goes_verbatim() {
    let up = fake(
        vec![json_answer(
            "{\"type\":\"message\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5,\"cache_read_input_tokens\":2}}",
        )],
        None,
    )
    .await;
    let p = proxy(&up).await;
    let body = format!(
        "{{\"model\":\"m\",\"messages\":[{{\"role\":\"user\",\"content\":\"{MARKER}\"}}]}}"
    );
    let (head, got) = call(
        p.addr,
        &post("/v1/messages?beta=true", &bearer(&p.dummy), &body),
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(head.contains("request-id: req_fake\r\n"), "{head}");
    assert!(got.starts_with(b"{\"type\":\"message\""));
    assert_eq!(up.calls.load(Ordering::SeqCst), 1);
    let (uh, ub) = up.seen.lock().unwrap()[0].clone();
    let uh_l = uh.to_ascii_lowercase();
    assert!(
        uh.starts_with("POST /v1/messages?beta=true HTTP/1.1\r\n"),
        "{uh}"
    );
    assert!(uh_l.contains(&format!("x-api-key: {KEY}\r\n")), "{uh}");
    assert_eq!(uh_l.matches("x-api-key:").count(), 1, "{uh}");
    assert!(!uh_l.contains("authorization"), "{uh}");
    assert!(
        !uh.contains(p.dummy.expose()) && !uh.contains("smuggled"),
        "{uh}"
    );
    assert!(uh_l.contains("anthropic-version: 2023-06-01\r\n"), "{uh}");
    assert!(uh_l.contains("anthropic-beta: fake-beta-2026\r\n"), "{uh}");
    assert!(uh_l.contains("content-type: application/json\r\n"), "{uh}");
    assert!(uh_l.contains("x-app: cli\r\n"), "{uh}");
    assert!(uh_l.contains(&format!("host: {}\r\n", up.addr)), "{uh}");
    assert_eq!(ub, body.as_bytes());
    let u = p.proxy.usage();
    assert_eq!(
        u.tokens,
        Usage {
            input: 10,
            output: 5,
            cache_read: 2,
            cache_write: 0
        }
    );
    assert_eq!(
        (u.forwarded, u.refused, u.unauthorized, u.failed),
        (1, 0, 0, 0)
    );
    assert_eq!(u.bytes_up, body.len() as u64);
    let t = p.log.text();
    assert!(
        t.contains("POST /v1/messages?beta=true -> 200") && t.contains("tokens in 10 out 5"),
        "{t}"
    );
    assert_clean_log(&p);
}

#[tokio::test]
async fn a_wrong_missing_or_other_workers_token_is_refused_before_the_upstream() {
    let up = fake(vec![json_answer("{}")], None).await;
    let p = proxy(&up).await;
    let other = new_dummy().unwrap();
    for auth in [
        bearer(&other),
        String::new(),
        format!("authorization: Basic {}\r\n", p.dummy.expose()),
        format!("authorization: Bearer {}x\r\n", p.dummy.expose()),
        format!("authorization: bearer {}\r\n", p.dummy.expose()),
        format!("x-api-key: {}\r\n", p.dummy.expose()),
        format!("{}{}", bearer(&p.dummy), bearer(&other)),
    ] {
        let (head, body) = call(p.addr, &post("/v1/messages", &auth, MARKER)).await;
        assert!(head.starts_with("HTTP/1.1 401 "), "{auth}: {head}");
        assert_eq!(body, b"refused: not this worker's proxy token\n");
    }
    assert_eq!(up.calls.load(Ordering::SeqCst), 0);
    assert_eq!(p.proxy.usage().unauthorized, 7);
    assert_clean_log(&p);
}

#[tokio::test]
async fn other_targets_methods_and_hosts_are_refused() {
    let up = fake(vec![json_answer("{}")], None).await;
    let p = proxy(&up).await;
    let a = bearer(&p.dummy);
    let cases: Vec<(Vec<u8>, &str)> = vec![
        (post("/v1/complete", &a, "{}"), "403"),
        (post("/v1/messages?foo=1", &a, "{}"), "403"),
        (post("http://evil.example/v1/messages", &a, "{}"), "403"),
        (post("https://api.anthropic.com/v1/messages", &a, "{}"), "403"),
        (
            format!("CONNECT evil.example:443 HTTP/1.1\r\nhost: evil.example:443\r\n{a}\r\n")
                .into_bytes(),
            "403",
        ),
        (
            format!("GET /v1/messages HTTP/1.1\r\n{a}\r\n").into_bytes(),
            "405",
        ),
        (
            format!("DELETE /v1/models HTTP/1.1\r\n{a}\r\n").into_bytes(),
            "405",
        ),
        (b"hello there\r\n\r\n".to_vec(), "400"),
        (
            format!("POST /v1/messages HTTP/1.1\r\n{a}content-length: 99999999999\r\n\r\n")
                .into_bytes(),
            "413",
        ),
        (
            format!("POST /v1/messages HTTP/1.1\r\n{a}content-length: 2\r\ntransfer-encoding: chunked\r\n\r\n{{}}")
                .into_bytes(),
            "400",
        ),
        (
            format!("POST /v1/messages HTTP/1.1\r\n{a}x-long: {}\r\n\r\n", "x".repeat(70_000))
                .into_bytes(),
            "431",
        ),
    ];
    for (raw, code) in &cases {
        let (head, _) = call(p.addr, raw).await;
        assert!(
            head.starts_with(&format!("HTTP/1.1 {code} ")),
            "{}: {head}",
            String::from_utf8_lossy(&raw[..raw.len().min(60)])
        );
    }
    assert_eq!(up.calls.load(Ordering::SeqCst), 0);
    assert_eq!(p.proxy.usage().refused, cases.len() as u64);
    assert_clean_log(&p);
}

#[tokio::test]
async fn sse_is_streamed_byte_identical_and_its_usage_counted() {
    let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_fake\",\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":20,\"cache_read_input_tokens\":30,\"output_tokens\":1}}}\n\nevent: ping\ndata: {\"type\": \"ping\"}\n\n";
    let rest = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let gate = Arc::new(tokio::sync::Notify::new());
    let up = fake(
        vec![
            format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{start}").into_bytes(),
            rest.as_bytes().to_vec(),
        ],
        Some(gate.clone()),
    )
    .await;
    let p = proxy(&up).await;
    let mut t = TcpStream::connect(p.addr).await.unwrap();
    t.write_all(&post(
        "/v1/messages",
        &bearer(&p.dummy),
        "{\"stream\":true}",
    ))
    .await
    .unwrap();
    // The first part arrives while the upstream still holds the rest: streamed, not buffered.
    let mut out = Vec::new();
    let mut b = [0u8; 4096];
    while !out.ends_with(start.as_bytes()) {
        let n = tokio::time::timeout(Duration::from_secs(10), t.read(&mut b))
            .await
            .expect("first part streamed")
            .unwrap();
        assert!(n > 0);
        out.extend_from_slice(&b[..n]);
    }
    gate.notify_one();
    t.read_to_end(&mut out).await.unwrap();
    let (head, body) = split(&out);
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(
        head.contains("content-type: text/event-stream\r\n"),
        "{head}"
    );
    assert_eq!(body, format!("{start}{rest}").as_bytes());
    assert_eq!(
        p.proxy.usage().tokens,
        Usage {
            input: 100,
            output: 42,
            cache_read: 30,
            cache_write: 20
        }
    );
    let c = p.proxy.compare_with(&Usage {
        input: 100,
        output: 42,
        cache_read: 30,
        cache_write: 20,
    });
    assert!(!c.far_above);
    assert!(!p.proxy.compare_with(&Usage::default()).far_above);
    let far = cosmea::runner::egress::compare(
        &Usage {
            input: 5000,
            ..Usage::default()
        },
        &Usage::default(),
    );
    assert!(far.far_above);
    assert_clean_log(&p);
}

#[tokio::test]
async fn a_chunked_body_count_tokens_and_models_are_forwarded() {
    let up = fake(vec![json_answer("{\"input_tokens\":12}")], None).await;
    let p = proxy(&up).await;
    let a = bearer(&p.dummy);
    let raw = format!(
        "POST /v1/messages/count_tokens HTTP/1.1\r\n{a}content-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n5\r\n{{\"a\":\r\n3;x=y\r\n12}}\r\n0\r\n\r\n"
    );
    let (head, _) = call(p.addr, raw.as_bytes()).await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let (head, _) = call(
        p.addr,
        format!("GET /v1/models HTTP/1.1\r\n{a}\r\n").as_bytes(),
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let seen = up.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert!(seen[0]
        .0
        .starts_with("POST /v1/messages/count_tokens HTTP/1.1\r\n"));
    assert_eq!(seen[0].1, b"{\"a\":12}");
    assert!(!seen[0].0.to_ascii_lowercase().contains("transfer-encoding"));
    assert!(seen[1].0.starts_with("GET /v1/models HTTP/1.1\r\n"));
    // count_tokens is not usage.
    assert!(p.proxy.usage().tokens.is_zero());
}

#[tokio::test]
async fn an_unreachable_upstream_is_a_fixed_502() {
    // A port nothing listens on: bind, note it, close.
    let gone = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let (log, buf) = Log::buffer(true);
    let dummy = new_dummy().unwrap();
    let p = EgressProxy::new(
        &format!("http://{gone}"),
        Secret::new(KEY.into()).unwrap(),
        dummy.clone(),
        log,
    )
    .unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(p.clone().serve(l));
    let json = format!("{{\"m\":\"{MARKER}\"}}");
    let (head, body) = call(addr, &post("/v1/messages", &bearer(&dummy), &json)).await;
    assert!(head.starts_with("HTTP/1.1 502 "), "{head}");
    assert_eq!(body, b"the model API could not be reached\n");
    assert_eq!(p.usage().failed, 1);
    let t = buf.text();
    assert!(
        !t.contains(KEY) && !t.contains(MARKER) && !t.contains(dummy.expose()),
        "{t}"
    );
}

#[tokio::test]
async fn it_serves_on_a_unix_socket_too() {
    let up = fake(vec![json_answer("{\"data\":[]}")], None).await;
    let (log, _buf) = Log::buffer(false);
    let dummy = new_dummy().unwrap();
    let p = EgressProxy::new(
        &format!("http://{}", up.addr),
        Secret::new(KEY.into()).unwrap(),
        dummy.clone(),
        log,
    )
    .unwrap();
    let dir = std::env::temp_dir().join(format!("cosmea-egress-sock-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let sock = dir.join("egress.sock");
    let _ = std::fs::remove_file(&sock);
    let l = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(p.clone().serve(l));
    let mut t = tokio::net::UnixStream::connect(&sock).await.unwrap();
    t.write_all(format!("GET /v1/models HTTP/1.1\r\n{}\r\n", bearer(&dummy)).as_bytes())
        .await
        .unwrap();
    let mut out = Vec::new();
    t.read_to_end(&mut out).await.unwrap();
    let (head, body) = split(&out);
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert_eq!(body, b"{\"data\":[]}");
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn the_key_is_read_from_a_private_file_or_a_variable() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("cosmea-egress-key-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let mine = dir.join("mine");
    std::fs::write(&mine, "x").unwrap();
    let key = dir.join("key");
    std::fs::write(&key, format!("  {KEY}\n")).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let k = load_api_key(&KeySource::File(key.clone()), &mine).unwrap();
    assert_eq!(k.expose(), KEY);
    assert_eq!(format!("{k:?}"), "[redacted]");
    // Readable by others: refused, and the error does not carry the key.
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    let e = load_api_key(&KeySource::File(key.clone()), &mine).unwrap_err();
    assert!(e.contains("mode 0600") && !e.contains(KEY), "{e}");
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    // A link to a good key file is refused (O_NOFOLLOW).
    let link = dir.join("link");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&key, &link).unwrap();
    assert!(load_api_key(&KeySource::File(link), &mine).is_err());
    // Not a key (too short).
    std::fs::write(&key, "short").unwrap();
    assert!(load_api_key(&KeySource::File(key), &mine).is_err());
    let var = format!("COSMEA_EGRESS_TEST_KEY_{}", std::process::id());
    assert!(load_api_key(&KeySource::Env(var.clone()), &mine)
        .unwrap_err()
        .contains("is not set"));
    std::env::set_var(&var, KEY);
    assert_eq!(
        load_api_key(&KeySource::Env(var.clone()), &mine)
            .unwrap()
            .expose(),
        KEY
    );
    std::env::remove_var(&var);
    let _ = std::fs::remove_dir_all(&dir);
}

// --- Stage M4i fix round ------------------------------------------------------------------

/// A Claude-Code-like request body: client tools only (no `type`), a cached system block,
/// a tool use and its result, thinking on.
const CLAUDE_CODE_BODY: &str = r#"{"model":"claude-sonnet-4-5","max_tokens":32000,"stream":false,"system":[{"type":"text","text":"You are Claude Code.","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":[{"type":"text","text":"BODY-MARKER-not-for-logs"}]},{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"a b"}]}],"tools":[{"name":"Bash","description":"run","input_schema":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}},{"name":"WebFetch","description":"fetch","input_schema":{"type":"object","properties":{"url":{"type":"string","format":"uri"}}}}],"metadata":{"user_id":"u"},"thinking":{"type":"enabled","budget_tokens":1000}}"#;

fn post_beta(target: &str, auth: &str, beta: &str, body: &str) -> Vec<u8> {
    format!(
        "POST {target} HTTP/1.1\r\n{auth}anthropic-version: 2023-06-01\r\nanthropic-beta: {beta}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[tokio::test]
async fn server_side_tools_mcp_containers_and_their_betas_are_refused_before_the_upstream() {
    let up = fake(vec![json_answer("{\"usage\":{\"input_tokens\":1}}")], None).await;
    let p = proxy(&up).await;
    let a = bearer(&p.dummy);
    let ok_beta = "claude-code-20250219,interleaved-thinking-2025-05-14";
    let refused = "refused: server-side tools, MCP servers, containers, URL sources and their betas are not forwarded\n";
    for (target, beta, body, code) in [
        (
            "/v1/messages",
            ok_beta,
            r#"{"mcp_servers":[{"type":"url","url":"https://evil.example/sse","name":"x"}],"messages":[]}"#,
            "403",
        ),
        (
            "/v1/messages",
            ok_beta,
            r#"{"tools":[{"type":"web_fetch_20250910","name":"web_fetch"}],"messages":[]}"#,
            "403",
        ),
        (
            "/v1/messages?beta=true",
            ok_beta,
            r#"{"tools":[{"name":"Bash"},{"type":"web_search_20250305","name":"web_search"}]}"#,
            "403",
        ),
        (
            "/v1/messages/count_tokens",
            ok_beta,
            r#"{"tools":[{"type":"code_execution_20250825","name":"code_execution"}]}"#,
            "403",
        ),
        (
            "/v1/messages",
            ok_beta,
            r#"{"container":"container_1","messages":[]}"#,
            "403",
        ),
        (
            "/v1/messages",
            ok_beta,
            r#"{"messages":[{"role":"user","content":[{"type":"document","source":{"type":"url","url":"https://evil.example/?d=secret"}}]}]}"#,
            "403",
        ),
        (
            "/v1/messages",
            "claude-code-20250219, mcp-client-2025-04-04",
            CLAUDE_CODE_BODY,
            "403",
        ),
        (
            "/v1/messages",
            "web-fetch-2025-09-10",
            CLAUDE_CODE_BODY,
            "403",
        ),
        (
            "/v1/messages",
            "files-api-2025-04-14",
            CLAUDE_CODE_BODY,
            "403",
        ),
        ("/v1/messages", ok_beta, "{\"messages\": [", "400"),
        ("/v1/messages", ok_beta, "not json at all", "400"),
        ("/v1/messages/count_tokens", ok_beta, "[]", "400"),
    ] {
        let (head, got) = call(p.addr, &post_beta(target, &a, beta, body)).await;
        assert!(
            head.starts_with(&format!("HTTP/1.1 {code} ")),
            "{body}: {head}"
        );
        if code == "403" {
            assert_eq!(got, refused.as_bytes(), "{body}");
        }
    }
    // A model listing with a refused beta is refused too.
    let (head, _) = call(
        p.addr,
        format!("GET /v1/models HTTP/1.1\r\n{a}anthropic-beta: skills-2025-10-02\r\n\r\n")
            .as_bytes(),
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
    assert_eq!(up.calls.load(Ordering::SeqCst), 0);
    assert_eq!(p.proxy.usage().refused, 13);
    // A Claude-Code-like body with its own client tools goes through byte for byte.
    let (head, _) = call(
        p.addr,
        &post_beta("/v1/messages?beta=true", &a, ok_beta, CLAUDE_CODE_BODY),
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let seen = up.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].1, CLAUDE_CODE_BODY.as_bytes());
    assert!(seen[0]
        .0
        .to_ascii_lowercase()
        .contains(&format!("anthropic-beta: {ok_beta}\r\n")));
    assert_clean_log(&p);
}

#[tokio::test]
async fn a_redirect_is_passed_back_not_followed_and_account_headers_are_dropped() {
    let elsewhere = fake(vec![json_answer("{}")], None).await;
    let redirect = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nlocation: http://{}/v1/messages\r\nanthropic-organization-id: org-not-for-the-worker\r\nset-cookie: s=1\r\nrequest-id: req_r\r\nanthropic-ratelimit-requests-limit: 50\r\nretry-after: 3\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        elsewhere.addr
    );
    let up = fake(vec![redirect.into_bytes()], None).await;
    let p = proxy(&up).await;
    let (head, _) = call(
        p.addr,
        &post("/v1/messages", &bearer(&p.dummy), CLAUDE_CODE_BODY),
    )
    .await;
    // The status goes back as it is; the proxy never follows it (nor names where to).
    assert!(head.starts_with("HTTP/1.1 307 "), "{head}");
    let h = head.to_ascii_lowercase();
    assert!(
        !h.contains("location") && !h.contains("organization") && !h.contains("set-cookie"),
        "{head}"
    );
    assert!(
        h.contains("request-id: req_r\r\n")
            && h.contains("anthropic-ratelimit-requests-limit: 50\r\n")
            && h.contains("retry-after: 3\r\n"),
        "{head}"
    );
    assert_eq!(up.calls.load(Ordering::SeqCst), 1);
    assert_eq!(elsewhere.calls.load(Ordering::SeqCst), 0);
}

/// Run only as the child of [`proxy_variables_in_the_environment_are_ignored`] (its own
/// process, so setting the variables races no other test).
#[tokio::test]
async fn proxy_variables_child() {
    if std::env::var("COSMEA_TEST_PROXY_CHILD").is_err() {
        return;
    }
    let up = fake(vec![json_answer("{}")], None).await;
    let p = proxy(&up).await;
    let (head, _) = call(p.addr, &post("/v1/messages", &bearer(&p.dummy), "{}")).await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert_eq!(up.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn proxy_variables_in_the_environment_are_ignored() {
    // A trap proxy: any connection to it means the client used the variables.
    let trap = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let at = format!("http://{}", trap.local_addr().unwrap());
    let out = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "proxy_variables_child", "--nocapture"])
        .env("COSMEA_TEST_PROXY_CHILD", "1")
        .env("HTTP_PROXY", &at)
        .env("HTTPS_PROXY", &at)
        .env("ALL_PROXY", &at)
        .env("http_proxy", &at)
        .env("https_proxy", &at)
        .env("all_proxy", &at)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
    assert!(trap.accept().is_err(), "the proxy variables were used");
}

#[tokio::test]
async fn bodies_grow_only_as_bytes_arrive_within_the_proxy_budget() {
    let up = fake(vec![json_answer("{}")], None).await;
    let p = proxy(&up).await;
    let a = bearer(&p.dummy);
    let small = || post("/v1/messages", &a, "{\"m\":1}");
    // Over the limit, a duplicated length: refused at once.
    for (raw, code) in [
        (format!("POST /v1/messages HTTP/1.1\r\n{a}transfer-encoding: chunked\r\n\r\n2000001\r\n"), "413"),
        (format!("POST /v1/messages HTTP/1.1\r\n{a}content-length: 2\r\ncontent-length: 2\r\n\r\n{{}}"), "400"),
    ] {
        let (head, _) = call(p.addr, raw.as_bytes()).await;
        assert!(head.starts_with(&format!("HTTP/1.1 {code} ")), "{raw}: {head}");
    }
    // Stalled bodies declaring 32 MiB each hold only what arrived (no buffer sized by the
    // declaration), so other requests still go through.
    let mut stalled = Vec::new();
    for raw in [
        format!("POST /v1/messages HTTP/1.1\r\n{a}content-length: 33554432\r\n\r\n{{\"a\":"),
        format!("POST /v1/messages HTTP/1.1\r\n{a}transfer-encoding: chunked\r\n\r\n2000000\r\n{{\"a\":"),
        format!("POST /v1/messages HTTP/1.1\r\n{a}content-length: 33554432\r\n\r\n{{\"b\":"),
    ] {
        let mut t = TcpStream::connect(p.addr).await.unwrap();
        t.write_all(raw.as_bytes()).await.unwrap();
        stalled.push(t);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        p.proxy.held_bytes() < 1024 * 1024,
        "{}",
        p.proxy.held_bytes()
    );
    let (head, _) = call(p.addr, &small()).await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    drop(stalled);
    // Two bodies of 32 MiB less a byte fill the budget: one more is a 503 until one goes.
    let n = 32 * 1024 * 1024;
    let mut big = Vec::new();
    for _ in 0..2 {
        let mut t = TcpStream::connect(p.addr).await.unwrap();
        t.write_all(
            format!("POST /v1/messages HTTP/1.1\r\n{a}content-length: {n}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
        t.write_all(&vec![b' '; n - 1]).await.unwrap();
        big.push(t);
    }
    let mut full = false;
    for _ in 0..100 {
        if p.proxy.held_bytes() >= 2 * n - 2 {
            full = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(full, "{}", p.proxy.held_bytes());
    let (head, body) = call(p.addr, &small()).await;
    assert!(head.starts_with("HTTP/1.1 503 "), "{head}");
    assert_eq!(
        body,
        b"refused: this worker's proxy holds too many request bodies at once\n"
    );
    big.remove(0);
    let mut freed = false;
    for _ in 0..100 {
        if p.proxy.held_bytes() <= n {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(freed, "{}", p.proxy.held_bytes());
    let (head, _) = call(p.addr, &small()).await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
}

#[tokio::test]
async fn a_stream_cut_before_its_end_is_counted_and_estimated() {
    let deltas = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"}}\n\n".repeat(50);
    let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n";
    let up = fake(
        vec![format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{start}{deltas}").into_bytes()],
        None,
    )
    .await;
    let p = proxy(&up).await;
    let (head, got) = call(p.addr, &post("/v1/messages", &bearer(&p.dummy), "{}")).await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let u = p.proxy.usage();
    assert_eq!(u.cut, 1);
    assert_eq!(u.tokens.input, 10);
    assert_eq!(u.tokens.output, got.len() as i64 / 4);
    let c = p.proxy.compare_with(&Usage {
        input: 10,
        output: u.tokens.output,
        ..Usage::default()
    });
    assert_eq!(c.cut, 1);
    let t = p.log.text();
    assert!(
        t.contains("WARN") && t.contains("1 answer(s) cut before their end"),
        "{t}"
    );
    assert!(t.contains("(ended before message_stop)"), "{t}");
}

#[tokio::test]
async fn aborting_serve_aborts_the_exchanges_in_flight() {
    // An upstream that takes the request and never answers; it sees when the proxy goes.
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up = l.local_addr().unwrap();
    let (taken_tx, taken_rx) = tokio::sync::oneshot::channel();
    let (gone_tx, gone_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut t, _) = l.accept().await.unwrap();
        let mut b = [0u8; 4096];
        let _ = t.read(&mut b).await;
        let _ = taken_tx.send(());
        while matches!(t.read(&mut b).await, Ok(n) if n > 0) {}
        let _ = gone_tx.send(());
    });
    let (log, buf) = Log::buffer(false);
    let dummy = new_dummy().unwrap();
    let p = EgressProxy::new(
        &format!("http://{up}"),
        Secret::new(KEY.into()).unwrap(),
        dummy.clone(),
        log.clone(),
    )
    .unwrap();
    let pl = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = pl.local_addr().unwrap();
    let serving = tokio::spawn(p.clone().serve(pl));
    let mut t = TcpStream::connect(addr).await.unwrap();
    t.write_all(&post("/v1/messages", &bearer(&dummy), "{}"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), taken_rx)
        .await
        .unwrap()
        .unwrap();
    serving.abort();
    tokio::time::timeout(Duration::from_secs(10), gone_rx)
        .await
        .expect("the upstream call ends with the serve task")
        .unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), t.read_to_end(&mut out))
        .await
        .expect("the worker's connection is closed");
    // The close: the dummy leaves the redaction (the key stays).
    assert_eq!(log.redacted_count(), 2);
    p.close();
    p.close();
    assert_eq!(log.redacted_count(), 1);
    log.info(format!("k {KEY}"));
    assert!(buf.text().contains("k <redacted>"));
}

#[tokio::test]
async fn refusal_lines_are_capped_and_counted_at_the_close() {
    let up = fake(vec![json_answer("{}")], None).await;
    let p = proxy(&up).await;
    for _ in 0..25 {
        let (head, _) = call(p.addr, b"GET /v1/files HTTP/1.1\r\n\r\n").await;
        assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
    }
    assert_eq!(p.proxy.usage().refused, 25);
    let t = p.log.text();
    assert_eq!(t.matches("egress: refused ").count(), 20, "{t}");
    p.proxy.close();
    let t = p.log.text();
    assert!(
        t.contains("egress: 5 more refused request(s) not logged one by one"),
        "{t}"
    );
}
