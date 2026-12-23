//! `cosmea login` against a scripted fake server on loopback (no database): hostile or odd
//! answers must not open a browser elsewhere, put control characters on the terminal, make the
//! client wait for ever, or overflow.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use cosmea::credentials::Store;
use cosmea::login::{self, Prompt};
use serde_json::{json, Value};

type Script = Arc<Mutex<VecDeque<(u16, Value)>>>;

/// A server answering `/auth/device/code` with `code(its origin)` and `/auth/device/token` from
/// `polls` (then `expired_token`).
async fn fake(code: impl Fn(&str) -> Value, polls: Vec<(u16, Value)>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let code = code(&origin);
    let script: Script = Arc::new(Mutex::new(polls.into()));
    let app = Router::new()
        .route(
            "/auth/device/code",
            post(move || {
                let code = code.clone();
                async move { Json(code) }
            }),
        )
        .route(
            "/auth/device/token",
            post(move || {
                let script = script.clone();
                async move {
                    let (status, body) = script
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or((400, json!({ "error": "expired_token" })));
                    (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

struct Recorder(Vec<String>);

impl Prompt for Recorder {
    fn open(&mut self, url: &str, _: &str) -> bool {
        self.0.push(url.to_string());
        true
    }
}

fn store() -> Store {
    Store::new(std::env::temp_dir().join(format!(
        "cosmea-hostile-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    )))
}

/// Runs a login; returns (result, printed text, opened URLs, every wait asked for).
async fn run(
    origin: &str,
) -> (
    Result<login::LoggedIn, String>,
    String,
    Vec<String>,
    Vec<Duration>,
) {
    let s = store();
    let waits = Arc::new(Mutex::new(vec![]));
    let w = waits.clone();
    let mut rec = Recorder(vec![]);
    let mut out = Vec::new();
    let r = login::login(origin, "box", &s, &mut rec, &mut out, move |d| {
        w.lock().unwrap().push(d);
        async {}
    })
    .await;
    let _ = std::fs::remove_dir_all(&s.dir);
    let waits = waits.lock().unwrap().clone();
    (r, String::from_utf8(out).unwrap(), rec.0, waits)
}

fn code(origin: &str, complete: &str) -> Value {
    json!({
        "device_code": "d".repeat(52),
        "user_code": "BCDF-GHJK",
        "verification_uri": format!("{origin}/auth/device"),
        "verification_uri_complete": complete,
        "expires_in": 600,
        "interval": 5,
    })
}

#[tokio::test]
async fn a_link_to_anywhere_else_is_printed_but_not_opened() {
    for hostile in [
        "https://evil.example/auth/device?code=BCDF-GHJK",
        "file:///etc/passwd",
        "C:\\Windows\\System32\\calc.exe",
        "myapp://run?x=1",
        "https://evil.example/&calc",
    ] {
        let origin = fake(|o| code(o, hostile), vec![]).await;
        let (r, printed, opened, _) = run(&origin).await;
        assert!(r.unwrap_err().contains("expired"));
        assert!(opened.is_empty(), "{hostile}: {opened:?}");
        assert!(printed.contains("BCDF-GHJK"));
    }
}

#[tokio::test]
async fn the_same_origin_link_is_opened() {
    let origin = fake(
        |o| code(o, &format!("{o}/auth/device?code=BCDF-GHJK")),
        vec![(400, json!({ "error": "access_denied" }))],
    )
    .await;
    let (r, _, opened, _) = run(&origin).await;
    assert!(r.unwrap_err().contains("denied"));
    assert_eq!(opened, vec![format!("{origin}/auth/device?code=BCDF-GHJK")]);
}

#[tokio::test]
async fn huge_values_are_clamped_and_control_characters_never_printed() {
    let esc = "\u{1b}]0;owned\u{7}\u{1b}[2J\u{9b}31m";
    let body = json!({
        "device_code": "d".repeat(52),
        "user_code": format!("BCDF{esc}-GHJK"),
        "verification_uri": format!("https://x.example/{esc}"),
        "expires_in": u64::MAX,
        "interval": u64::MAX,
    });
    let origin = fake(
        move |_| body.clone(),
        vec![
            (400, json!({ "error": "slow_down", "interval": u64::MAX })),
            (400, json!({ "error": "slow_down" })),
            (400, json!({ "error": "authorization_pending" })),
            (
                400,
                json!({ "error": "access_denied", "error_description": format!("no{esc}pe") }),
            ),
        ],
    )
    .await;
    let (r, printed, opened, waits) = run(&origin).await;
    let e = r.unwrap_err();
    assert!(!e.chars().any(char::is_control), "{e:?}");
    assert!(e.contains("not approved") && e.contains("owned"), "{e}");
    assert!(
        !printed.chars().any(|c| c.is_control() && c != '\n'),
        "{printed:?}"
    );
    assert!(printed.contains("BCDF]0;owned[2J31m-GHJK"), "{printed}");
    assert!(printed.contains("expires in 30 minutes"), "{printed}");
    assert!(opened.is_empty());
    assert_eq!(waits.len(), 4);
    assert!(
        waits.iter().all(|w| *w == Duration::from_secs(60)),
        "{waits:?}"
    );
}

#[tokio::test]
async fn slow_down_adds_five_seconds_and_expiry_ends_the_login() {
    let origin = fake(
        |o| code(o, &format!("{o}/auth/device")),
        vec![
            (400, json!({ "error": "authorization_pending" })),
            (400, json!({ "error": "slow_down" })),
            (400, json!({ "error": "slow_down", "interval": 30 })),
            (400, json!({ "error": "authorization_pending" })),
            (400, json!({ "error": "expired_token" })),
        ],
    )
    .await;
    let (r, _, _, waits) = run(&origin).await;
    assert!(r.unwrap_err().contains("expired"));
    let secs: Vec<u64> = waits.iter().map(Duration::as_secs).collect();
    assert_eq!(secs, vec![5, 5, 10, 30, 30]);
}

#[tokio::test]
async fn a_server_that_goes_away_while_polling_ends_the_login_after_a_few_tries() {
    // The code answer points the polls at a port where nothing listens.
    let origin = fake(|o| code(o, &format!("{o}/auth/device")), vec![]).await;
    let api = cosmea::api::Api::new("http://127.0.0.1:9").unwrap();
    let d = login::DeviceCode {
        device_code: "d".repeat(52),
        user_code: "BCDF-GHJK".into(),
        verification_uri: format!("{origin}/auth/device"),
        verification_uri_complete: None,
        expires_in: 600,
        interval: 5,
    };
    let n = Arc::new(Mutex::new(0));
    let n2 = n.clone();
    let e = login::wait(&api, &d, move |_| {
        *n2.lock().unwrap() += 1;
        async {}
    })
    .await
    .unwrap_err();
    assert!(e.contains("5 times in a row"), "{e}");
    assert_eq!(*n.lock().unwrap(), login::MAX_POLL_ERRORS);
}
