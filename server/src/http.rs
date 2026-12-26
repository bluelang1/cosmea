//! HTTP: the router, its middleware (request id, trace, panic guard, body limit, timeout; no
//! CORS), the `/health`, `/ready` and `/version` endpoints, the `/v1` API (`api.rs`), browser
//! sign-in (`web.rs`, when configured) and the connection loop (header-read / idle timeout, a
//! cap on concurrent connections, graceful shutdown). API bodies are JSON; errors never carry
//! SQL, connection details or panic text.

use std::any::Any;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::middleware::{from_fn, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tower::util::MapRequestLayer;
use tower::ServiceBuilder;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::{DefaultOnFailure, DefaultOnResponse, TraceLayer};
use tracing::Level;

use crate::client_version::{self, ClientVersion};
use crate::db::Db;
use crate::migrate::{self, Check};
use crate::ratelimit::PeerAddr;
use crate::web::SignIn;

pub const REQUEST_ID: &str = "x-request-id";
/// How long a `/ready` answer is reused.
pub const READY_TTL: Duration = Duration::from_secs(1);
pub const DRAINING: &str = "shutting down";

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Db>,
    pub ready: Arc<Readiness>,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub request_timeout: Duration,
    pub body_limit: usize,
}

/// `/ready`, cached. Until the schema was verified once (at startup or by a later refresh)
/// every refresh is the full check; after that a refresh is one `SELECT 1`, and a failed one
/// makes the next refresh a full check again. At most one refresh per [`READY_TTL`]; requests
/// arriving meanwhile wait for it and share its answer. While draining it is always 503.
pub struct Readiness {
    verified: AtomicBool,
    draining: AtomicBool,
    cache: tokio::sync::Mutex<Option<(Instant, Result<(), String>)>>,
    /// True once shutdown started: open change streams end on it.
    shutdown: tokio::sync::watch::Sender<bool>,
    /// Refreshes done (for tests and metrics).
    pub refreshes: AtomicU64,
}

impl Readiness {
    pub fn new(verified: bool) -> Readiness {
        Readiness {
            verified: AtomicBool::new(verified),
            draining: AtomicBool::new(false),
            cache: tokio::sync::Mutex::new(None),
            shutdown: tokio::sync::watch::Sender::new(false),
            refreshes: AtomicU64::new(0),
        }
    }

    pub fn start_draining(&self) {
        self.draining.store(true, Ordering::SeqCst);
        self.shutdown.send_replace(true);
    }

    /// Changes to true when shutdown starts (open streams end then).
    pub fn shutdown_watch(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub async fn get(&self, db: &Db) -> Result<(), String> {
        if self.is_draining() {
            return Err(DRAINING.into());
        }
        let mut cache = self.cache.lock().await;
        if let Some((at, r)) = cache.as_ref() {
            if at.elapsed() < READY_TTL {
                return r.clone();
            }
        }
        self.refreshes.fetch_add(1, Ordering::Relaxed);
        let verified = self.verified.load(Ordering::SeqCst);
        let limit = db.connect_timeout + Duration::from_secs(2);
        let r = tokio::time::timeout(limit, async {
            if verified {
                migrate::ping(db).await
            } else {
                match migrate::check(db).await {
                    Check::Ready => Ok(()),
                    Check::NotReady { reason } => Err(reason),
                    Check::Newer(m) => {
                        tracing::error!(error = %m, "readiness: the database is newer than this binary");
                        Err("database schema is newer than this binary: update barycenter".into())
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err(migrate::UNREACHABLE.into()));
        self.verified.store(r.is_ok(), Ordering::SeqCst);
        *cache = Some((Instant::now(), r.clone()));
        r
    }
}

/// A caller's `x-request-id`, kept for the log only (when short and plain); the response
/// always carries the server's own id.
#[derive(Debug, Clone)]
pub struct ClientRequestId(pub String);

fn acceptable_request_id(v: &HeaderValue) -> bool {
    let b = v.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_' || *c == b'.')
}

fn take_client_request_id(mut req: Request) -> Request {
    if let Some(v) = req.headers_mut().remove(REQUEST_ID) {
        if acceptable_request_id(&v) {
            if let Ok(s) = v.to_str() {
                let id = ClientRequestId(s.to_string());
                req.extensions_mut().insert(id);
            }
        }
    }
    req
}

/// A handler panicked: log it, answer a fixed 500.
fn panic_response(err: Box<dyn Any + Send + 'static>) -> Response {
    let detail = err
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| err.downcast_ref::<&str>().copied())
        .unwrap_or("(no message)");
    tracing::error!(panic = %detail, "a request handler panicked");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "internal error" })),
    )
        .into_response()
}

/// The router without browser sign-in (bearer tokens only).
pub fn router(state: AppState, limits: Limits) -> Router {
    router_with(state, limits, None)
}

/// The router; with `signin`, also `/`, `/auth/*` and browser sessions on `/v1`.
pub fn router_with(state: AppState, limits: Limits, signin: Option<Arc<SignIn>>) -> Router {
    let mut routes = Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route("/version", get(version))
        .merge(crate::api::routes())
        .merge(crate::board::routes())
        .merge(crate::changes::routes())
        .merge(crate::runners::routes())
        .merge(crate::blocks::routes())
        .merge(crate::mcp::routes());
    if signin.is_some() {
        routes = routes.merge(crate::web::routes(state.clone()));
    }
    // The artifact routes stream bodies far larger than `body_limit` (the handler
    // enforces `[artifacts] max_bytes` while it reads) and may take longer than
    // `request_timeout`; they get their own middleware with those two limits changed.
    let art_timeout = state
        .db
        .artifacts
        .as_ref()
        .map(|a| a.cfg.request_timeout)
        .unwrap_or(limits.request_timeout);
    let min_client = state.db.min_client_version;
    let mut artifacts = crate::artifacts::routes().with_state(state.clone());
    let mut routes = routes.fallback(not_found).with_state(state);
    if let Some(si) = signin {
        routes = routes.layer(axum::Extension(si.clone()));
        artifacts = artifacts.layer(axum::Extension(si));
    }
    let artifacts = with_middleware(
        artifacts,
        Limits {
            request_timeout: art_timeout,
            body_limit: usize::MAX,
        },
        min_client,
    );
    with_middleware(routes, limits, min_client).merge(artifacts)
}

/// The middleware every route gets (also used by tests with extra routes). `min_client`: the
/// setting `min_client_version`; a refused request reaches no handler, so its
/// token is not read, the database not asked and its body not consumed.
pub fn with_middleware(
    routes: Router,
    limits: Limits,
    min_client: Option<ClientVersion>,
) -> Router {
    let id = HeaderName::from_static(REQUEST_ID);
    let middleware = ServiceBuilder::new()
        .layer(MapRequestLayer::new(take_client_request_id))
        .layer(SetRequestIdLayer::new(id.clone(), MakeRequestUuid))
        .layer(
            TraceLayer::new_for_http()
                // Path only: query strings may carry secrets (a sign-in's `code` and `state`).
                .make_span_with(|req: &Request| {
                    let rid = req
                        .headers()
                        .get(REQUEST_ID)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("-");
                    let client = req
                        .extensions()
                        .get::<ClientRequestId>()
                        .map(|c| c.0.as_str())
                        .unwrap_or("-");
                    tracing::info_span!(
                        "request",
                        method = %req.method(),
                        path = %req.uri().path(),
                        request_id = %rid,
                        client_request_id = %client
                    )
                })
                .on_request(())
                .on_response(DefaultOnResponse::new().level(Level::INFO))
                // A 5xx (such as /ready while the database is away) is a warning, not an error.
                .on_failure(DefaultOnFailure::new().level(Level::WARN)),
        )
        .layer(PropagateRequestIdLayer::new(id))
        .layer(CatchPanicLayer::custom(panic_response))
        .layer(from_fn(move |req: Request, next: Next| async move {
            match min_client {
                Some(min) if client_version::too_old(min, req.uri().path(), req.headers()) => {
                    client_too_old(min)
                }
                _ => next.run(req).await,
            }
        }))
        .layer(RequestBodyLimitLayer::new(limits.body_limit))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::GATEWAY_TIMEOUT,
            limits.request_timeout,
        ));
    routes.layer(middleware)
}

/// The refusal of a client below the minimum. It names no address: a client must not learn
/// from a server where to download a program.
fn client_too_old(minimum: ClientVersion) -> Response {
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(json!({ "error": "client_too_old", "minimum": minimum.to_string() })),
    )
        .into_response()
}

/// The process is up. Never touches the database.
async fn health() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

/// The database is reachable and its schema matches this binary (cached; see [`Readiness`]).
async fn ready(State(st): State<AppState>) -> Response {
    match st.ready.get(&st.db).await {
        Ok(()) => Json(json!({ "status": "ready" })).into_response(),
        Err(reason) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "unavailable", "reason": reason })),
        )
            .into_response(),
    }
}

pub fn version_body() -> serde_json::Value {
    json!({
        "name": "barycenter",
        "version": env!("CARGO_PKG_VERSION"),
        "schemaVersion": migrate::SCHEMA_VERSION,
        "boardSchemaVersion": migrate::BOARD_SCHEMA_VERSION,
    })
}

/// [`version_body`] and the minimum client version in force (null: none).
async fn version(State(st): State<AppState>) -> Json<serde_json::Value> {
    let mut body = version_body();
    body["minClientVersion"] = json!(st.db.min_client_version.map(|v| v.to_string()));
    Json(body)
}

async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response()
}

#[derive(Debug, Clone, Copy)]
pub struct ServeOptions {
    /// Headers must arrive within this; hyper starts the same timer while a kept-alive
    /// connection waits for its next request, so it is also the idle cap.
    pub header_read_timeout: Duration,
    pub max_connections: usize,
    /// After shutdown starts, how long open connections may finish.
    pub shutdown_grace: Duration,
}

/// Serve HTTP/1.1 on `listener` until `shutdown` resolves, then mark `/ready` as draining,
/// stop accepting and let open connections finish (up to the grace period). At most
/// `max_connections` are served at once; further clients wait in the listen backlog. Returns
/// false when connections were still open after the grace period.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    opts: ServeOptions,
    shutdown: impl Future<Output = ()>,
    ready: Arc<Readiness>,
) -> bool {
    let slots = Arc::new(Semaphore::new(opts.max_connections));
    let graceful = GracefulShutdown::new();
    tokio::pin!(shutdown);
    loop {
        let permit = tokio::select! {
            _ = &mut shutdown => break,
            p = slots.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => break,
            },
        };
        let stream = tokio::select! {
            _ = &mut shutdown => break,
            a = listener.accept() => match a {
                Ok(accepted) => accepted,
                Err(e) => {
                    // Out of file descriptors and the like: back off instead of spinning.
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let mut builder = http1::Builder::new();
        builder
            .timer(TokioTimer::new())
            .header_read_timeout(opts.header_read_timeout)
            .keep_alive(true);
        let (stream, peer) = stream;
        // The peer address, for the sign-in rate limit (`ratelimit::client_ip`).
        let svc = tower::ServiceExt::map_request(
            app.clone(),
            move |mut req: axum::http::Request<hyper::body::Incoming>| {
                req.extensions_mut().insert(PeerAddr(peer));
                req
            },
        );
        let conn = builder.serve_connection(TokioIo::new(stream), TowerToHyperService::new(svc));
        let conn = graceful.watch(conn);
        tokio::spawn(async move {
            let _slot = permit;
            if let Err(e) = conn.await {
                tracing::debug!(error = %e, "connection ended with an error");
            }
        });
    }
    ready.start_draining();
    drop(listener);
    tracing::info!("draining open connections");
    tokio::select! {
        _ = graceful.shutdown() => true,
        _ = tokio::time::sleep(opts.shutdown_grace) => {
            tracing::warn!(grace_secs = opts.shutdown_grace.as_secs(), "connections still open after the grace period: stopping anyway");
            false
        }
    }
}

/// Resolves on SIGTERM or SIGINT (Ctrl-C).
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %e, "cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => tracing::info!("SIGINT received: shutting down"),
        _ = term => tracing::info!("SIGTERM received: shutting down"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Mode;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt;

    const LIMITS: Limits = Limits {
        request_timeout: Duration::from_secs(30),
        body_limit: 1024 * 1024,
    };

    /// A database that does not exist (nothing listens on port 1).
    fn offline_db() -> Arc<Db> {
        let env: HashMap<String, String> = [
            (
                "BARYCENTER_DATABASE_URL",
                "postgres://barycenter:change-me@127.0.0.1:1/barycenter",
            ),
            ("BARYCENTER_CONNECT_TIMEOUT_SECS", "1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let cfg = Config::from_sources(&env, None, None).unwrap();
        Arc::new(Db::connect_lazy(&cfg, Mode::Serve))
    }

    fn offline_state() -> AppState {
        AppState {
            db: offline_db(),
            ready: Arc::new(Readiness::new(false)),
        }
    }

    fn offline_app() -> Router {
        router(offline_state(), LIMITS)
    }

    async fn call(
        app: Router,
        req: axum::http::Request<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
        let res = app.oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    fn get(path: &str) -> axum::http::Request<Body> {
        axum::http::Request::get(path).body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn health_answers_without_a_database() {
        let (status, headers, body) = call(offline_app(), get("/health")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");
        assert!(headers.get(REQUEST_ID).is_some());
    }

    #[tokio::test]
    async fn ready_is_503_with_a_plain_reason_when_the_database_is_down() {
        let (status, headers, body) = call(offline_app(), get("/ready")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["reason"], "database unreachable");
        assert!(!body.to_string().contains("127.0.0.1") && !body.to_string().contains("change-me"));
        assert!(headers.get(REQUEST_ID).is_some());
    }

    #[tokio::test]
    async fn ready_reuses_its_answer_for_a_second() {
        let st = offline_state();
        let app = router(st.clone(), LIMITS);
        for _ in 0..3 {
            let (status, _, _) = call(app.clone(), get("/ready")).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        }
        assert_eq!(st.ready.refreshes.load(Ordering::Relaxed), 1);
        tokio::time::sleep(READY_TTL + Duration::from_millis(50)).await;
        call(app, get("/ready")).await;
        assert_eq!(st.ready.refreshes.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn ready_is_503_while_draining_without_asking_the_database() {
        let st = AppState {
            db: offline_db(),
            ready: Arc::new(Readiness::new(true)),
        };
        st.ready.start_draining();
        let (status, _, body) = call(router(st.clone(), LIMITS), get("/ready")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["reason"], DRAINING);
        assert_eq!(st.ready.refreshes.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn version_reports_binary_and_schema_versions() {
        let (status, _, body) = call(offline_app(), get("/version")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["name"], "barycenter");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["schemaVersion"], migrate::SCHEMA_VERSION);
        assert_eq!(body["boardSchemaVersion"], 4);
        // The key is there, null, when no minimum is set.
        assert_eq!(body.get("minClientVersion"), Some(&json!(null)));
    }

    #[tokio::test]
    async fn unknown_paths_get_json_404_with_a_request_id() {
        let (status, headers, body) = call(offline_app(), get("/nope")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "not found");
        assert!(headers.get(REQUEST_ID).is_some());
    }

    #[tokio::test]
    async fn the_server_always_makes_its_own_request_id() {
        let long = "x".repeat(65);
        for sent in ["trace-abc_1.2", "has space", long.as_str()] {
            let req = axum::http::Request::get("/health")
                .header(REQUEST_ID, sent)
                .body(Body::empty())
                .unwrap();
            let (_, headers, _) = call(offline_app(), req).await;
            let got = headers
                .get(REQUEST_ID)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            assert_ne!(got, sent);
            assert!(uuid::Uuid::parse_str(&got).is_ok(), "a fresh UUID: {got}");
        }
    }

    #[test]
    fn a_plain_client_request_id_is_kept_for_the_log_only() {
        let req = axum::http::Request::get("/health")
            .header(REQUEST_ID, "trace-abc_1.2")
            .body(Body::empty())
            .unwrap();
        let req = take_client_request_id(req);
        assert!(req.headers().get(REQUEST_ID).is_none());
        assert_eq!(
            req.extensions().get::<ClientRequestId>().unwrap().0,
            "trace-abc_1.2"
        );
        let req = axum::http::Request::get("/health")
            .header(REQUEST_ID, "semi;colon")
            .body(Body::empty())
            .unwrap();
        let req = take_client_request_id(req);
        assert!(req.headers().get(REQUEST_ID).is_none());
        assert!(req.extensions().get::<ClientRequestId>().is_none());
    }

    #[tokio::test]
    async fn no_cors_headers_even_when_an_origin_is_sent() {
        let req = axum::http::Request::get("/health")
            .header("origin", "https://elsewhere.example")
            .body(Body::empty())
            .unwrap();
        let (_, headers, _) = call(offline_app(), req).await;
        assert!(
            headers
                .keys()
                .all(|k| !k.as_str().starts_with("access-control-")),
            "{headers:?}"
        );
    }

    #[tokio::test]
    async fn bodies_over_the_limit_are_refused() {
        let req = axum::http::Request::post("/health")
            .header("content-length", (2 * 1024 * 1024).to_string())
            .body(Body::from(vec![b'a'; 2 * 1024 * 1024]))
            .unwrap();
        let res = offline_app().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn a_panic_becomes_a_fixed_500_without_its_text() {
        let routes = Router::new().route(
            "/boom",
            axum::routing::get(|| async {
                if true {
                    panic!("secret detail from the handler");
                }
                "unreachable"
            }),
        );
        let app = with_middleware(routes, LIMITS, None);
        let (status, headers, body) = call(app, get("/boom")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, json!({ "error": "internal error" }));
        assert!(headers.get(REQUEST_ID).is_some());
    }

    #[tokio::test]
    async fn a_slow_request_gets_504() {
        let routes = Router::new().route(
            "/slow",
            axum::routing::get(|| async {
                tokio::time::sleep(Duration::from_secs(3)).await;
                "late"
            }),
        );
        let limits = Limits {
            request_timeout: Duration::from_secs(1),
            ..LIMITS
        };
        let res = with_middleware(routes, limits, None)
            .oneshot(get("/slow"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::GATEWAY_TIMEOUT);
    }

    #[tokio::test]
    async fn v1_routes_refuse_a_missing_or_malformed_token_with_one_body() {
        let fake_secret = "a".repeat(crate::token::SECRET_LEN);
        let requests = [
            ("GET", "/v1/me", None),
            ("GET", "/v1/me/runners", None),
            ("POST", "/v1/me/runners", Some("Basic abc".to_string())),
            (
                "GET",
                "/v1/admin/accounts",
                Some("Bearer not-a-token".to_string()),
            ),
            (
                "GET",
                "/v1/me",
                Some(format!("Bearer cosmea_AAAAAAAA_{fake_secret}")),
            ),
            ("GET", "/v1/me", Some("Bearer".to_string())),
        ];
        for (method, path, auth) in requests {
            let mut req = axum::http::Request::builder().method(method).uri(path);
            if let Some(a) = &auth {
                req = req.header("authorization", a);
            }
            let (status, headers, body) =
                call(offline_app(), req.body(Body::empty()).unwrap()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path} {auth:?}");
            assert_eq!(body, json!({ "error": "unauthorized" }));
            assert_eq!(headers.get("www-authenticate").unwrap(), "Bearer");
            assert!(headers.get(REQUEST_ID).is_some());
        }
    }

    #[tokio::test]
    async fn a_well_formed_token_with_the_database_down_is_503_not_401() {
        let fake_secret = "a".repeat(crate::token::SECRET_LEN);
        let req = axum::http::Request::get("/v1/me")
            .header(
                "authorization",
                format!("Bearer cosmea_aaaaaaaa_{fake_secret}"),
            )
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = call(offline_app(), req).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, json!({ "error": "database unavailable" }));
    }

    // ── The connection loop ───────────────────────────────────────────

    struct Running {
        addr: std::net::SocketAddr,
        stop: tokio::sync::oneshot::Sender<()>,
        done: tokio::task::JoinHandle<bool>,
    }

    async fn start(max_connections: usize) -> Running {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, rx) = tokio::sync::oneshot::channel::<()>();
        let opts = ServeOptions {
            header_read_timeout: Duration::from_secs(1),
            max_connections,
            shutdown_grace: Duration::from_secs(5),
        };
        let st = offline_state();
        let ready = st.ready.clone();
        let done = tokio::spawn(serve(
            listener,
            router(st, LIMITS),
            opts,
            async move {
                let _ = rx.await;
            },
            ready,
        ));
        Running { addr, stop, done }
    }

    /// Read until the server closes the connection; (bytes, seconds it took).
    async fn read_until_closed(s: &mut tokio::net::TcpStream) -> (String, f64) {
        let t = Instant::now();
        let mut buf = Vec::new();
        let r = tokio::time::timeout(Duration::from_secs(6), s.read_to_end(&mut buf)).await;
        assert!(r.is_ok(), "the server did not close the connection");
        (
            String::from_utf8_lossy(&buf).to_string(),
            t.elapsed().as_secs_f64(),
        )
    }

    #[tokio::test]
    async fn a_connection_that_sends_no_headers_is_closed_after_the_timeout() {
        let srv = start(16).await;
        let mut silent = tokio::net::TcpStream::connect(srv.addr).await.unwrap();
        let (_, secs) = read_until_closed(&mut silent).await;
        assert!((0.8..4.0).contains(&secs), "closed after {secs} s");
        // Half a request line, then nothing: also closed.
        let mut partial = tokio::net::TcpStream::connect(srv.addr).await.unwrap();
        partial.write_all(b"GET /health HT").await.unwrap();
        let (_, secs) = read_until_closed(&mut partial).await;
        assert!((0.8..4.0).contains(&secs), "closed after {secs} s");
        srv.stop.send(()).unwrap();
        assert!(srv.done.await.unwrap());
    }

    #[tokio::test]
    async fn an_idle_kept_alive_connection_is_closed_after_the_timeout() {
        let srv = start(16).await;
        let mut s = tokio::net::TcpStream::connect(srv.addr).await.unwrap();
        s.write_all(b"GET /health HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .unwrap();
        let (text, secs) = read_until_closed(&mut s).await;
        assert!(text.starts_with("HTTP/1.1 200"), "{text}");
        assert!((0.8..4.0).contains(&secs), "closed after {secs} s");
        srv.stop.send(()).unwrap();
        srv.done.await.unwrap();
    }

    #[tokio::test]
    async fn connections_over_the_cap_wait_for_a_free_slot() {
        let srv = start(1).await;
        // Takes the only slot until its header timeout (1 s).
        let _hog = tokio::net::TcpStream::connect(srv.addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut next = tokio::net::TcpStream::connect(srv.addr).await.unwrap();
        next.write_all(b"GET /health HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let (text, secs) = read_until_closed(&mut next).await;
        assert!(text.starts_with("HTTP/1.1 200"), "{text}");
        assert!(secs >= 0.7, "served after {secs} s: the cap did not hold");
        srv.stop.send(()).unwrap();
        srv.done.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_stops_accepting_and_finishes() {
        let srv = start(16).await;
        let mut s = tokio::net::TcpStream::connect(srv.addr).await.unwrap();
        s.write_all(b"GET /health HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let (text, _) = read_until_closed(&mut s).await;
        assert!(text.starts_with("HTTP/1.1 200"));
        srv.stop.send(()).unwrap();
        assert!(srv.done.await.unwrap(), "drained within the grace period");
        assert!(tokio::net::TcpStream::connect(srv.addr).await.is_err());
    }
}
