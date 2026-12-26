//! Browser sign-in against a fake identity provider (stage M1c part 2). The fake is a local
//! axum server on loopback acting as GitHub (token endpoint, `/user`, `/user/emails`) and as
//! an OpenID Connect issuer with its own P-256 signing key made at run time. Gated like the
//! other PostgreSQL tests: they run only when `BBARIT_TEST_PG_URL` points at a throwaway
//! server; every test migrates a fresh schema of its own.

mod support;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing;
use axum::{Json, Router};
use barycenter::accounts::{self, Actor};
use barycenter::clock::Ctx;
use barycenter::config::Config;
use barycenter::db::{Db, Mode};
use barycenter::http::{router_with, AppState, Limits, Readiness};
use barycenter::migrate;
use barycenter::web::SignIn;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::Connection;
use tower::ServiceExt;
use uuid::Uuid;

fn pg_url() -> Option<String> {
    let url = std::env::var("BBARIT_TEST_PG_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    if url.is_none() {
        let required = std::env::var("BBARIT_TEST_PG_REQUIRED").is_ok_and(|v| v.trim() == "1");
        assert!(
            !required,
            "BBARIT_TEST_PG_REQUIRED=1 but BBARIT_TEST_PG_URL is not set"
        );
        eprintln!("skipped: set BBARIT_TEST_PG_URL to run the Barycenter PostgreSQL tests");
    }
    url
}

// ── The fake provider ────────────────────────────────────────────────

const GH_CLIENT: &str = "gh-client";
const IDP_CLIENT: &str = "idp-client";
/// Low-entropy placeholders (not secrets).
const GH_SECRET: &str = "not-real-not-real";
const IDP_SECRET: &str = "not-real-either";

/// The fake provider's signing key. Tokens are signed here independently of the server's JWT
/// library (which, in Barycenter, only verifies): ES256 and HS256 with `ring`, RS256 with the
/// `rsa` crate (ring will not sign with an RSA key under 2048 bits, which one test needs).
enum Signer {
    Es256(ring::signature::EcdsaKeyPair),
    Rs256(Box<rsa::PrivateKey>),
    /// For the algorithm-confusion case: an HMAC key made of public key bytes.
    Hs256(ring::hmac::Key),
}

struct Key {
    kid: String,
    signer: Signer,
    jwk: Value,
    public: Vec<u8>,
}

fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

/// A compact JWS: `header` (with `alg` set from the key) and `claims`, signed with `signer`.
fn jws(signer: &Signer, mut header: Value, claims: &Value) -> String {
    header["alg"] = json!(match signer {
        Signer::Es256(_) => "ES256",
        Signer::Rs256(_) => "RS256",
        Signer::Hs256(_) => "HS256",
    });
    let signed = format!(
        "{}.{}",
        b64(header.to_string().as_bytes()),
        b64(claims.to_string().as_bytes())
    );
    let rng = ring::rand::SystemRandom::new();
    let sig = match signer {
        Signer::Es256(kp) => kp.sign(&rng, signed.as_bytes()).unwrap().as_ref().to_vec(),
        Signer::Rs256(k) => {
            // RSASSA-PKCS1-v1_5 with SHA-256: the DigestInfo prefix, then the digest.
            const SHA256_PREFIX: [u8; 19] = [
                0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x01, 0x05, 0x00, 0x04, 0x20,
            ];
            let digest = ring::digest::digest(&ring::digest::SHA256, signed.as_bytes());
            let padding = rsa::Pkcs1v15Sign {
                hash_len: Some(32),
                prefix: SHA256_PREFIX.into(),
            };
            k.sign(padding, digest.as_ref()).unwrap()
        }
        Signer::Hs256(k) => ring::hmac::sign(k, signed.as_bytes()).as_ref().to_vec(),
    };
    format!("{signed}.{}", b64(&sig))
}

/// A fresh P-256 key (ES256) with its JWK.
fn es256_key(kid: &str) -> Key {
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let public = kp.public_key().as_ref().to_vec();
    assert_eq!(public.len(), 65);
    Key {
        kid: kid.into(),
        signer: Signer::Es256(kp),
        jwk: json!({
            "kty": "EC", "crv": "P-256", "use": "sig", "alg": "ES256", "kid": kid,
            "x": b64(&public[1..33]), "y": b64(&public[33..65]),
        }),
        public,
    }
}

/// Randomness for the `rsa` crate's key generation, from ring's system source.
struct SysRng;
impl rsa::rand_core::TryRng for SysRng {
    type Error = std::convert::Infallible;
    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        let mut b = [0; 4];
        self.try_fill_bytes(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        let mut b = [0; 8];
        self.try_fill_bytes(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        use ring::rand::SecureRandom;
        ring::rand::SystemRandom::new().fill(dst).unwrap();
        Ok(())
    }
}
impl rsa::rand_core::TryCryptoRng for SysRng {}

/// A fresh RSA key (RS256) of `bits` bits, made at test time: no key is stored in the
/// repository.
fn rsa_key(kid: &str, bits: usize) -> Key {
    use rsa::traits::PublicKeyParts;
    let k = rsa::PrivateKey::new(&mut SysRng, bits).unwrap();
    let n = k.n_bytes().to_vec();
    assert_eq!(n.len() * 8, bits);
    Key {
        kid: kid.into(),
        jwk: json!({
            "kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid,
            "n": b64(&n), "e": b64(&k.e_bytes()),
        }),
        signer: Signer::Rs256(Box::new(k)),
        public: n,
    }
}

/// An RS256 key of 2048 bits: what providers use, and the smallest the server accepts.
fn rs256_key(kid: &str) -> Key {
    rsa_key(kid, 2048)
}

#[derive(Clone)]
enum Grant {
    Github {
        challenge: String,
        id: u64,
        login: String,
        emails: Value,
    },
    Oidc {
        challenge: String,
        id_token: String,
    },
}

#[derive(Default)]
struct FakeState {
    codes: HashMap<String, Grant>,
    access: HashMap<String, Grant>,
    jwks: Vec<Value>,
    jwks_fetches: u64,
    /// Every form posted to a token endpoint.
    token_forms: Vec<HashMap<String, String>>,
    /// Misbehaviours the tests switch on.
    wrong_issuer: bool,
    post_only: bool,
    gh_token_redirect: bool,
    huge_user: bool,
    discovery_fetches: u64,
}

#[derive(Clone)]
struct Fake {
    base: String,
    st: Arc<Mutex<FakeState>>,
}

fn pkce(verifier: &str) -> String {
    b64(&Sha256::digest(verifier.as_bytes()))
}

fn form(body: &Bytes) -> HashMap<String, String> {
    url::form_urlencoded::parse(body).into_owned().collect()
}

fn invalid_grant() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "invalid_grant" })),
    )
        .into_response()
}

async fn gh_token(State(f): State<Fake>, body: Bytes) -> Response {
    let f_ = form(&body);
    let mut st = f.st.lock().unwrap();
    if st.gh_token_redirect {
        return (
            StatusCode::FOUND,
            [("location", format!("{}/gh/elsewhere", f.base))],
        )
            .into_response();
    }
    st.token_forms.push(f_.clone());
    let ok_client = f_.get("client_id").map(String::as_str) == Some(GH_CLIENT)
        && f_.get("client_secret").map(String::as_str) == Some(GH_SECRET);
    let Some(grant) = f_.get("code").and_then(|c| st.codes.remove(c)) else {
        return invalid_grant();
    };
    let Grant::Github { challenge, .. } = &grant else {
        return invalid_grant();
    };
    let verifier = f_.get("code_verifier").cloned().unwrap_or_default();
    if !ok_client || pkce(&verifier) != *challenge {
        return invalid_grant();
    }
    let access = format!("fake-access-{}", Uuid::new_v4().simple());
    st.access.insert(access.clone(), grant);
    Json(json!({ "access_token": access, "token_type": "bearer", "scope": "read:user,user:email" }))
        .into_response()
}

fn gh_grant(f: &Fake, headers: &HeaderMap) -> Option<Grant> {
    let t = headers
        .get("authorization")?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?;
    f.st.lock().unwrap().access.get(t).cloned()
}

async fn gh_user(State(f): State<Fake>, headers: HeaderMap) -> Response {
    match gh_grant(&f, &headers) {
        Some(Grant::Github { id, login, .. }) => {
            if f.st.lock().unwrap().huge_user {
                let pad = "x".repeat(2 * 1024 * 1024);
                return Json(json!({ "id": id, "login": login, "bio": pad })).into_response();
            }
            Json(json!({ "id": id, "login": login })).into_response()
        }
        _ => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn fake_gh_emails(State(f): State<Fake>, headers: HeaderMap) -> Response {
    match gh_grant(&f, &headers) {
        Some(Grant::Github { emails, .. }) => Json(emails).into_response(),
        _ => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn oidc_discovery(State(f): State<Fake>) -> Json<Value> {
    let iss = format!("{}/oidc", f.base);
    let mut st = f.st.lock().unwrap();
    st.discovery_fetches += 1;
    let named = if st.wrong_issuer {
        "https://evil.example".to_string()
    } else {
        iss.clone()
    };
    let methods = if st.post_only {
        json!(["client_secret_post"])
    } else {
        json!(["client_secret_basic"])
    };
    Json(json!({
        "issuer": named,
        "authorization_endpoint": format!("{iss}/authorize"),
        "token_endpoint": format!("{iss}/token"),
        "jwks_uri": format!("{iss}/jwks"),
        "token_endpoint_auth_methods_supported": methods,
        "id_token_signing_alg_values_supported": ["ES256", "RS256"],
    }))
}

async fn oidc_jwks(State(f): State<Fake>) -> Json<Value> {
    let mut st = f.st.lock().unwrap();
    st.jwks_fetches += 1;
    Json(json!({ "keys": st.jwks }))
}

async fn oidc_token(State(f): State<Fake>, headers: HeaderMap, body: Bytes) -> Response {
    let f_ = form(&body);
    let mut st = f.st.lock().unwrap();
    st.token_forms.push(f_.clone());
    let want = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{IDP_CLIENT}:{IDP_SECRET}"))
    );
    let by_post = st.post_only
        && f_.get("client_id").map(String::as_str) == Some(IDP_CLIENT)
        && f_.get("client_secret").map(String::as_str) == Some(IDP_SECRET)
        && headers.get("authorization").is_none();
    let by_basic = !st.post_only
        && headers.get("authorization").and_then(|v| v.to_str().ok()) == Some(want.as_str());
    if !(by_post || by_basic) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid_client" })),
        )
            .into_response();
    }
    let Some(Grant::Oidc {
        challenge,
        id_token,
    }) = f_.get("code").and_then(|c| st.codes.remove(c))
    else {
        return invalid_grant();
    };
    if f_.get("grant_type").map(String::as_str) != Some("authorization_code")
        || pkce(f_.get("code_verifier").map(String::as_str).unwrap_or("")) != challenge
    {
        return invalid_grant();
    }
    Json(json!({ "access_token": "fake-access", "token_type": "Bearer", "id_token": id_token }))
        .into_response()
}

async fn start_fake() -> Fake {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let fake = Fake {
        base: format!("http://{addr}"),
        st: Arc::new(Mutex::new(FakeState::default())),
    };
    let app = Router::new()
        .route("/gh/token", routing::post(gh_token))
        .route("/gh/api/user", routing::get(gh_user))
        .route("/gh/api/user/emails", routing::get(fake_gh_emails))
        .route(
            "/oidc/.well-known/openid-configuration",
            routing::get(oidc_discovery),
        )
        .route("/oidc/jwks", routing::get(oidc_jwks))
        .route("/oidc/token", routing::post(oidc_token))
        .with_state(fake.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    fake
}

// ── The server under test ────────────────────────────────────────────

struct T {
    db: Arc<Db>,
    app: Router,
    fake: Fake,
    key: Key,
    origin: String,
    url: String,
    schema: String,
    /// Removes the test's schema when the last `T` on it is gone.
    _schema_guard: Arc<support::SchemaGuard>,
}

const PLAIN: &str = "http://127.0.0.1:8787";

/// How the server under test is configured.
#[derive(Clone)]
struct Opts {
    public: String,
    /// `trust_email_for = ["link", "admin"]` on github and idp.
    trust: bool,
    /// The membership lines (TOML, top level).
    membership: String,
    /// Other top-level lines.
    top: String,
    /// Tables appended at the end; `ISSUER` becomes the fake's issuer URL.
    tables: String,
}

const MEMBERSHIP: &str = r#"admin_emails = ["boss@example.com"]
allowed_email_domains = ["example.com"]
invited_emails = ["guest@example.org"]"#;

impl Default for Opts {
    fn default() -> Opts {
        Opts {
            public: PLAIN.into(),
            trust: true,
            membership: MEMBERSHIP.into(),
            top: String::new(),
            tables: String::new(),
        }
    }
}

fn toml_for(base: &str, o: &Opts) -> String {
    let trust = if o.trust {
        "trust_email_for = [\"link\", \"admin\"]"
    } else {
        ""
    };
    let tables = o.tables.replace("ISSUER", &format!("{base}/oidc"));
    format!(
        r#"public_url = "{public}"
{membership}
auth_rate_per_minute = 1000
{top}

[github]
client_id = "{GH_CLIENT}"
client_secret = "{GH_SECRET}"
authorize_url = "{base}/gh/authorize"
token_url = "{base}/gh/token"
api_url = "{base}/gh/api"
{trust}

[[oidc]]
id = "idp"
display_name = "Test <IdP>"
issuer = "{base}/oidc"
client_id = "{IDP_CLIENT}"
client_secret = "{IDP_SECRET}"
{trust}
{tables}
"#,
        public = o.public,
        membership = o.membership,
        top = o.top,
    )
}

async fn setup(url: &str) -> T {
    setup_opts(url, Opts::default()).await
}

async fn setup_with(url: &str, public: &str, tables: &str) -> T {
    setup_opts(
        url,
        Opts {
            public: public.into(),
            tables: tables.into(),
            ..Opts::default()
        },
    )
    .await
}

fn env_for(url: &str, schema: &str) -> HashMap<String, String> {
    [
        ("BARYCENTER_DATABASE_URL", url.to_string()),
        ("BARYCENTER_SCHEMA", schema.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

fn app_on(db: &Arc<Db>, cfg: &Config) -> Router {
    router_with(
        AppState {
            db: db.clone(),
            ready: Arc::new(Readiness::new(true)),
        },
        Limits {
            request_timeout: Duration::from_secs(20),
            body_limit: 64 * 1024,
        },
        SignIn::from_config(cfg).unwrap(),
    )
}

async fn setup_opts(url: &str, o: Opts) -> T {
    let fake = start_fake().await;
    let key = es256_key("k1");
    fake.st.lock().unwrap().jwks.push(key.jwk.clone());
    let schema_guard = support::fresh_schema(url, "bc_sign");
    let schema = schema_guard.name.clone();
    let mcfg = Config::from_sources(
        &env_for(url, &schema),
        Some(&toml_for(&fake.base, &o)),
        Some("t.toml"),
    )
    .unwrap();
    let mdb = Db::connect_lazy(&mcfg, Mode::Migrate);
    migrate::apply(&mdb).await.unwrap();
    mdb.pool.close().await;
    let db = Arc::new(Db::connect_lazy(&mcfg, Mode::Serve));
    let app = app_on(&db, &mcfg);
    T {
        db,
        app,
        fake,
        key,
        origin: o.public.clone(),
        url: url.to_string(),
        schema,
        _schema_guard: Arc::new(schema_guard),
    }
}

impl T {
    /// Another server on the same database and fake, configured with `o` (fresh caches).
    fn app_with(&self, o: &Opts) -> Router {
        let cfg = Config::from_sources(
            &env_for(&self.url, &self.schema),
            Some(&toml_for(&self.fake.base, o)),
            Some("t.toml"),
        )
        .unwrap();
        app_on(&self.db, &cfg)
    }
}

struct Res {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Res {
    fn location(&self) -> String {
        self.headers
            .get("location")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default()
    }

    fn set_cookies(&self) -> Vec<String> {
        self.headers
            .get_all("set-cookie")
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect()
    }

    /// `name=value` of a cookie this response sets (not a clearing one).
    fn cookie(&self, name: &str) -> Option<String> {
        self.set_cookies()
            .into_iter()
            .filter(|c| c.starts_with(&format!("{name}=")) && !c.contains("Max-Age=0"))
            .map(|c| c.split(';').next().unwrap().to_string())
            .next()
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    headers: &[(&str, String)],
    body: Option<String>,
) -> Res {
    let mut req = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        req = req.header(*k, v);
    }
    let req = req
        .body(body.map(Body::from).unwrap_or_else(Body::empty))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Res {
        status,
        headers,
        body: String::from_utf8_lossy(&bytes).to_string(),
    }
}

async fn get(app: &Router, path: &str, cookie: Option<&str>) -> Res {
    let h: Vec<(&str, String)> = cookie
        .map(|c| ("cookie", c.to_string()))
        .into_iter()
        .collect();
    send(app, "GET", path, &h, None).await
}

/// A started sign-in: the provider URL's parameters and the login cookie.
struct Started {
    params: HashMap<String, String>,
    cookie: String,
    res: Res,
}

impl Started {
    fn state(&self) -> &str {
        &self.params["state"]
    }
    fn challenge(&self) -> &str {
        &self.params["code_challenge"]
    }
    fn nonce(&self) -> &str {
        &self.params["nonce"]
    }
}

async fn start(t: &T, provider: &str, return_to: Option<&str>) -> Started {
    let path = match return_to {
        Some(r) => format!(
            "/auth/{provider}/start?return_to={}",
            url::form_urlencoded::byte_serialize(r.as_bytes()).collect::<String>()
        ),
        None => format!("/auth/{provider}/start"),
    };
    let res = get(&t.app, &path, None).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let loc = url::Url::parse(&res.location()).unwrap();
    let params: HashMap<String, String> = loc.query_pairs().into_owned().collect();
    let name = if t.origin.starts_with("https") {
        "__Host-cosmea_login"
    } else {
        "cosmea_login"
    };
    let cookie = res.cookie(name).expect("login cookie");
    Started {
        params,
        cookie,
        res,
    }
}

async fn callback(t: &T, provider: &str, state: &str, code: &str, cookie: &str) -> Res {
    get(
        &t.app,
        &format!("/auth/{provider}/callback?code={code}&state={state}"),
        Some(cookie),
    )
    .await
}

fn gh_emails(list: &[(&str, bool, bool)]) -> Value {
    Value::Array(
        list.iter()
            .map(|(e, primary, verified)| json!({ "email": e, "primary": primary, "verified": verified, "visibility": null }))
            .collect(),
    )
}

/// Let the fake accept `code` for this GitHub sign-in.
fn gh_code(t: &T, s: &Started, id: u64, login: &str, emails: Value) -> String {
    let code = format!("code-{}", Uuid::new_v4().simple());
    t.fake.st.lock().unwrap().codes.insert(
        code.clone(),
        Grant::Github {
            challenge: s.challenge().to_string(),
            id,
            login: login.into(),
            emails,
        },
    );
    code
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

fn good_claims(t: &T, s: &Started, sub: &str, email: &str) -> Value {
    json!({
        "iss": format!("{}/oidc", t.fake.base),
        "aud": IDP_CLIENT,
        "sub": sub,
        "iat": now(),
        "exp": now() + 300,
        "nonce": s.nonce(),
        "email": email,
        "email_verified": true,
        "preferred_username": "idp-person",
    })
}

fn sign(key: &Key, claims: &Value) -> String {
    jws(&key.signer, json!({ "typ": "JWT", "kid": key.kid }), claims)
}

fn oidc_code(t: &T, s: &Started, id_token: String) -> String {
    let code = format!("code-{}", Uuid::new_v4().simple());
    t.fake.st.lock().unwrap().codes.insert(
        code.clone(),
        Grant::Oidc {
            challenge: s.challenge().to_string(),
            id_token,
        },
    );
    code
}

/// Finish a sign-up: the form, then the POST; returns the session cookie (`name=value`).
async fn sign_up(t: &T, signup_cookie: &str, nickname: &str) -> (Res, Option<String>) {
    let form = get(&t.app, "/auth/signup", Some(signup_cookie)).await;
    assert_eq!(form.status, StatusCode::OK, "{}", form.body);
    let csrf = hidden_csrf(&form.body);
    let res = send(
        &t.app,
        "POST",
        "/auth/signup",
        &[
            ("cookie", signup_cookie.to_string()),
            ("origin", t.origin.clone()),
            ("content-type", "application/x-www-form-urlencoded".into()),
        ],
        Some(format!("nickname={nickname}&csrf={csrf}")),
    )
    .await;
    let session = res.cookie(&session_name(t));
    (res, session)
}

fn session_name(t: &T) -> String {
    if t.origin.starts_with("https") {
        "__Host-cosmea_session".into()
    } else {
        "cosmea_session".into()
    }
}

fn signup_name(t: &T) -> String {
    if t.origin.starts_with("https") {
        "__Host-cosmea_signup".into()
    } else {
        "cosmea_signup".into()
    }
}

fn hidden_csrf(html: &str) -> String {
    let i = html.find("name=\"csrf\" value=\"").expect("csrf field") + 19;
    html[i..i + 52].to_string()
}

/// GitHub sign-in of a new person through sign-up; returns the session cookie.
async fn github_signup(t: &T, id: u64, nickname: &str, email: &str) -> String {
    let s = start(t, "github", Some("/v1/me")).await;
    let code = gh_code(t, &s, id, nickname, gh_emails(&[(email, true, true)]));
    let r = callback(t, "github", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), "/auth/signup");
    let signup = r.cookie(&signup_name(t)).unwrap();
    let (res, session) = sign_up(t, &signup, nickname).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    session.expect("session cookie")
}

/// A GitHub sign-in of someone who has an account (no sign-up); returns the response.
async fn github_signin(t: &T, id: u64, login: &str, emails: Value) -> Res {
    let s = start(t, "github", None).await;
    let code = gh_code(t, &s, id, login, emails);
    callback(t, "github", s.state(), &code, &s.cookie).await
}

async fn count(db: &Db, sql: &str) -> i64 {
    sqlx::query_scalar(&db.s(sql))
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn audit_actions(db: &Db) -> Vec<(String, Value)> {
    sqlx::query_as(&db.s("SELECT action, detail FROM @@.audit_log ORDER BY id"))
        .fetch_all(&db.pool)
        .await
        .unwrap()
}

async fn make_local_account(db: &Db, email: &str, nickname: &str) -> (Uuid, String) {
    let mut c = db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = Ctx::read(&mut tx, "cli-test").await.unwrap();
    let a = accounts::create_account(
        db,
        &mut tx,
        &ctx,
        Actor::default(),
        email,
        nickname,
        accounts::PROVIDER_LOCAL_CLI,
        email,
        false,
    )
    .await
    .unwrap();
    let (_, tok) = accounts::create_runner(db, &mut tx, &ctx, Actor::default(), a.uid, "laptop")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (a.uid, tok.expose().to_string())
}

/// Stage M4j (S-W2): `accounts.email_verified` of the account holding `email`.
async fn email_verified(db: &Db, email: &str) -> bool {
    sqlx::query_scalar(&db.s("SELECT email_verified FROM @@.accounts WHERE email = $1"))
        .bind(email)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn me(t: &T, cookie: &str) -> Res {
    get(&t.app, "/v1/me", Some(cookie)).await
}

// ── Tests ────────────────────────────────────────────────────────────

#[tokio::test]
async fn github_sign_up_then_sign_in_with_a_session() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let s = start(&t, "github", Some("/v1/me")).await;
    // The provider URL carries PKCE S256, the state and our redirect URI.
    assert!(s
        .res
        .location()
        .starts_with(&format!("{}/gh/authorize?", t.fake.base)));
    assert_eq!(s.params["client_id"], GH_CLIENT);
    assert_eq!(
        s.params["redirect_uri"],
        format!("{PLAIN}/auth/github/callback")
    );
    assert_eq!(s.params["code_challenge_method"], "S256");
    assert_eq!(s.params["scope"], "read:user user:email");
    assert_eq!(s.cookie, format!("cosmea_login={}", s.state()));
    assert_eq!(s.res.headers["cache-control"], "no-store");
    assert_eq!(s.res.headers["referrer-policy"], "same-origin");
    // An unverified primary address is never used; the verified one is.
    let code = gh_code(
        &t,
        &s,
        4242,
        "octo-person",
        gh_emails(&[
            ("someone@unadmitted.example", true, false),
            ("octo@example.com", false, true),
        ]),
    );
    let r = callback(&t, "github", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), "/auth/signup");
    // PKCE: the verifier was sent and matches the challenge of the authorize URL.
    {
        let st = t.fake.st.lock().unwrap();
        let f = st.token_forms.last().unwrap();
        assert_eq!(pkce(&f["code_verifier"]), s.challenge());
        assert_eq!(f["redirect_uri"], format!("{PLAIN}/auth/github/callback"));
    }
    let signup = r.cookie("cosmea_signup").unwrap();
    let form = get(&t.app, "/auth/signup", Some(&signup)).await;
    assert_eq!(form.status, StatusCode::OK);
    assert!(form.body.contains("value=\"octo-person\""), "{}", form.body);
    assert!(form.body.contains("octo@example.com"));
    assert!(form.headers["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("frame-ancestors 'none'"));
    let (res, session) = sign_up(&t, &signup, "octo-person").await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.location(), "/v1/me");
    let session = session.unwrap();
    let cookie_line = res
        .set_cookies()
        .into_iter()
        .find(|c| c.starts_with("cosmea_session="))
        .unwrap();
    assert!(cookie_line.contains("HttpOnly") && cookie_line.contains("SameSite=Lax"));
    assert!(cookie_line.contains("Path=/") && !cookie_line.contains("Secure"));
    // /v1/me works with the session: no runner.
    let m = me(&t, &session).await;
    assert_eq!(m.status, StatusCode::OK, "{}", m.body);
    let b = m.json();
    assert_eq!(b["account"]["nickname"], "octo-person");
    assert_eq!(b["account"]["email"], "octo@example.com");
    assert_eq!(b["account"]["provider"], "github");
    assert_eq!(b["account"]["role"], "member");
    assert_eq!(b["runner"], Value::Null);
    // Only the hash of the session id is stored.
    let raw = session.split_once('=').unwrap().1.to_string();
    let stored: Vec<u8> = sqlx::query_scalar(&t.db.s("SELECT id_hash FROM @@.sessions"))
        .fetch_one(&t.db.pool)
        .await
        .unwrap();
    assert_eq!(stored, Sha256::digest(raw.as_bytes()).to_vec());
    // The pending sign-up is gone; signing in again goes straight back.
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.pending_signups").await,
        0
    );
    let again = github_signin(
        &t,
        4242,
        "octo-person",
        gh_emails(&[("octo@example.com", true, true)]),
    )
    .await;
    assert_eq!(again.status, StatusCode::SEE_OTHER, "{}", again.body);
    assert_eq!(again.location(), "/");
    assert!(again.cookie("cosmea_session").is_some());
    let actions: Vec<String> = audit_actions(&t.db)
        .await
        .into_iter()
        .map(|(a, _)| a)
        .collect();
    assert_eq!(
        actions,
        vec!["account.create", "account.signin", "account.signin"]
    );
    // Signed in, `/` leads to the account page, which shows who is signed in, with a
    // sign-out form.
    let home = get(&t.app, "/", Some(&session)).await;
    assert_eq!(home.status, StatusCode::SEE_OTHER);
    assert_eq!(home.location(), "/account");
    let home = get(&t.app, "/account", Some(&session)).await;
    assert!(home.body.contains("octo-person") && home.body.contains("/auth/logout"));
}

#[tokio::test]
async fn oidc_sign_up_makes_an_admin_and_rejects_bad_id_tokens() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let s = start(&t, "idp", None).await;
    assert!(s
        .res
        .location()
        .starts_with(&format!("{}/oidc/authorize?", t.fake.base)));
    assert_eq!(s.params["response_type"], "code");
    assert_eq!(s.params["scope"], "openid email profile");
    assert_eq!(s.params["nonce"].len(), 52);
    let code = oidc_code(
        &t,
        &s,
        sign(
            &t.key,
            &good_claims(&t, &s, "subject-1", "Boss@Example.com"),
        ),
    );
    let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let (res, session) = sign_up(&t, &r.cookie("cosmea_signup").unwrap(), "the-boss").await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let m = me(&t, &session.unwrap()).await;
    assert_eq!(m.json()["account"]["role"], "admin");
    assert_eq!(m.json()["account"]["email"], "boss@example.com");
    assert_eq!(m.json()["account"]["provider"], "idp");
    {
        let st = t.fake.st.lock().unwrap();
        assert_eq!(
            pkce(&st.token_forms.last().unwrap()["code_verifier"]),
            s.challenge()
        );
    }

    // Every bad ID token is refused, and nothing is created.
    let hs_key = Signer::Hs256(ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &t.key.public));
    type Bad = Box<dyn Fn(&T, &Started) -> String>;
    let cases: Vec<(&str, Bad, StatusCode)> = vec![
        (
            "wrong aud",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c["aud"] = json!("someone-else");
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "wrong iss",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c["iss"] = json!("https://evil.example");
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "expired",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c["iat"] = json!(now() - 400);
                c["exp"] = json!(now() - 200);
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "issued in the future",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c["iat"] = json!(now() + 3600);
                c["exp"] = json!(now() + 7200);
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "wrong nonce",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c["nonce"] = json!("another-nonce");
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "no nonce",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c.as_object_mut().unwrap().remove("nonce");
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "alg none",
            Box::new(|t, s| {
                let c = good_claims(t, s, "subject-2", "two@example.com");
                format!(
                    "{}.{}.",
                    b64(br#"{"alg":"none","typ":"JWT"}"#),
                    b64(c.to_string().as_bytes())
                )
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "HS256 with the public key",
            Box::new(move |t, s| {
                let c = good_claims(t, s, "subject-2", "two@example.com");
                jws(&hs_key, json!({ "typ": "JWT", "kid": "k1" }), &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "signed by another key with the known kid",
            Box::new(|t, s| {
                let other = es256_key("k1");
                sign(&other, &good_claims(t, s, "subject-2", "two@example.com"))
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "email not verified",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c["email_verified"] = json!(false);
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "email_verified as a string",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c["email_verified"] = json!("true");
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "several audiences without azp",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c["aud"] = json!([IDP_CLIENT, "someone-else"]);
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "azp of another client",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c["azp"] = json!("someone-else");
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "issued too long ago",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c["iat"] = json!(now() - 700);
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "not valid before a later time",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c["nbf"] = json!(now() + 600);
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            "no email_verified claim",
            Box::new(|t, s| {
                let mut c = good_claims(t, s, "subject-2", "two@example.com");
                c.as_object_mut().unwrap().remove("email_verified");
                sign(&t.key, &c)
            }),
            StatusCode::FORBIDDEN,
        ),
    ];
    for (what, make, want) in cases {
        let s = start(&t, "idp", None).await;
        let code = oidc_code(&t, &s, make(&t, &s));
        let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
        assert_eq!(r.status, want, "{what}: {}", r.body);
        assert!(
            r.cookie("cosmea_session").is_none() && r.cookie("cosmea_signup").is_none(),
            "{what}"
        );
        if what == "email not verified"
            || what == "email_verified as a string"
            || what == "no email_verified claim"
        {
            assert!(r.body.contains("not verified"), "{what}: {}", r.body);
        } else {
            assert!(
                r.body.contains("could not be accepted"),
                "{what}: {}",
                r.body
            );
        }
    }
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.accounts").await, 1);
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.pending_signups").await,
        0
    );
    // The good token still works after all that.
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(
            &t.key,
            &good_claims(&t, &s, "subject-1", "boss@example.com"),
        ),
    );
    let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), "/");
}

/// A correctly signed ID token whose time claim has the wrong JSON type is refused, never
/// accepted with the check skipped (advisory GHSA-h395-gr6q-cpjc against jsonwebtoken < 10.3).
#[tokio::test]
async fn oidc_refuses_id_tokens_with_mistyped_time_claims() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let cases: Vec<(&str, &str, Value)> = vec![
        ("exp as a string", "exp", json!((now() + 300).to_string())),
        (
            "nbf as a string in the future",
            "nbf",
            json!((now() + 600).to_string()),
        ),
        ("iat as a string", "iat", json!(now().to_string())),
        ("exp as null", "exp", Value::Null),
        ("nbf as an object", "nbf", json!({ "at": now() + 600 })),
        ("nbf as null", "nbf", Value::Null),
    ];
    // Every case is tried before the verdict, so a failure names all the accepted ones.
    let mut wrong = Vec::new();
    for (what, claim, value) in cases {
        let s = start(&t, "idp", None).await;
        let mut c = good_claims(&t, &s, "subject-1", "one@example.com");
        c[claim] = value;
        let code = oidc_code(&t, &s, sign(&t.key, &c));
        let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
        let refused = r.status == StatusCode::FORBIDDEN
            && r.body.contains("could not be accepted")
            && r.cookie("cosmea_session").is_none()
            && r.cookie("cosmea_signup").is_none();
        println!("{what}: {}", if refused { "refused" } else { "ACCEPTED" });
        if !refused {
            wrong.push(format!("{what}: {} {}", r.status, r.body));
        }
    }
    assert!(wrong.is_empty(), "accepted: {wrong:#?}");
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.accounts").await, 0);
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.pending_signups").await,
        0
    );
    // The same token with well-typed claims is accepted.
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(&t.key, &good_claims(&t, &s, "subject-1", "one@example.com")),
    );
    let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), "/auth/signup");
}

#[tokio::test]
async fn an_unknown_key_id_refreshes_the_key_set_once() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let fetches = || t.fake.st.lock().unwrap().jwks_fetches;
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(&t.key, &good_claims(&t, &s, "subject-1", "one@example.com")),
    );
    assert_eq!(
        callback(&t, "idp", s.state(), &code, &s.cookie)
            .await
            .status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(fetches(), 1);
    // A key the provider does not publish: one refresh, then refused.
    let stranger = es256_key("k-unknown");
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(
            &stranger,
            &good_claims(&t, &s, "subject-1", "one@example.com"),
        ),
    );
    let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(fetches(), 2);
    // Another unknown key right after: no second refresh (at most one per 30 s).
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(
            &stranger,
            &good_claims(&t, &s, "subject-1", "one@example.com"),
        ),
    );
    assert_eq!(
        callback(&t, "idp", s.state(), &code, &s.cookie)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(fetches(), 2);
}

#[tokio::test]
async fn a_rotated_key_is_picked_up_by_the_refresh() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(&t.key, &good_claims(&t, &s, "subject-1", "one@example.com")),
    );
    assert_eq!(
        callback(&t, "idp", s.state(), &code, &s.cookie)
            .await
            .status,
        StatusCode::SEE_OTHER
    );
    let k2 = es256_key("k2");
    t.fake.st.lock().unwrap().jwks.push(k2.jwk.clone());
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(&k2, &good_claims(&t, &s, "subject-1", "one@example.com")),
    );
    let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(t.fake.st.lock().unwrap().jwks_fetches, 2);
}

#[tokio::test]
async fn state_is_single_use_bound_to_the_browser_and_expires() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let s = start(&t, "github", None).await;
    let emails = gh_emails(&[("one@example.com", true, true)]);
    // Wrong state (the cookie says another one).
    let code = gh_code(&t, &s, 1, "one", emails.clone());
    let other = "a".repeat(52);
    let r = callback(&t, "github", &other, &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("expired, was already used"), "{}", r.body);
    // No cookie (another browser).
    let r = get(
        &t.app,
        &format!("/auth/github/callback?code={code}&state={}", s.state()),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // The real one works once …
    let r = callback(&t, "github", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    // … and never again.
    let code2 = gh_code(&t, &s, 1, "one", emails.clone());
    let r = callback(&t, "github", s.state(), &code2, &s.cookie).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // A state for another provider is not accepted here.
    let s = start(&t, "idp", None).await;
    let r = callback(&t, "github", s.state(), &code2, &s.cookie).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // Expired after 10 minutes (moved back in the database), and deleted on that attempt.
    let s = start(&t, "github", None).await;
    sqlx::query(
        &t.db
            .s("UPDATE @@.pending_logins SET expires_at = clock_timestamp() - interval '1 second'"),
    )
    .execute(&t.db.pool)
    .await
    .unwrap();
    let code = gh_code(&t, &s, 1, "one", emails);
    let r = callback(&t, "github", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.pending_logins WHERE provider = 'github'"
        )
        .await,
        0
    );
    // A verifier that does not match the challenge is refused by the provider (PKCE).
    let s = start(&t, "github", None).await;
    let code = format!("code-{}", Uuid::new_v4().simple());
    t.fake.st.lock().unwrap().codes.insert(
        code.clone(),
        Grant::Github {
            challenge: pkce("some-other-verifier"),
            id: 1,
            login: "one".into(),
            emails: gh_emails(&[("one@example.com", true, true)]),
        },
    );
    let r = callback(&t, "github", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
}

#[tokio::test]
async fn unverified_and_unadmitted_emails_are_refused_and_audited() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    // GitHub: no verified address at all.
    let r = github_signin(
        &t,
        7,
        "seven",
        gh_emails(&[("seven@example.com", true, false)]),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(r.body.contains("not verified"), "{}", r.body);
    // Verified but not admitted (domain not listed, not invited).
    let r = github_signin(
        &t,
        8,
        "eight",
        gh_emails(&[("eight@elsewhere.example", true, true)]),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(r.body.contains("not admitted"), "{}", r.body);
    // OIDC, not admitted.
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(&t.key, &good_claims(&t, &s, "s9", "nine@dev.example.com")),
    );
    let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.accounts").await, 0);
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.pending_signups").await,
        0
    );
    let rows = audit_actions(&t.db).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    for (action, detail) in &rows {
        assert_eq!(action, "signin.refuse");
        assert_eq!(detail["reason"], "not admitted");
        assert!(!detail.to_string().contains('@'), "no addresses: {detail}");
    }
    assert_eq!(rows[0].1["domains"], json!(["elsewhere.example"]));
    // An invited address of another domain is admitted.
    let r = github_signin(
        &t,
        10,
        "guest",
        gh_emails(&[("guest@example.org", true, true)]),
    )
    .await;
    assert_eq!(r.location(), "/auth/signup");
}

#[tokio::test]
async fn a_local_cli_account_is_linked_and_other_providers_are_not() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let (uid, token) = make_local_account(&t.db, "linked@example.com", "linked").await;
    let r = github_signin(
        &t,
        555,
        "linked",
        gh_emails(&[("Linked@Example.com", true, true)]),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), "/");
    let m = me(&t, &r.cookie("cosmea_session").unwrap()).await;
    assert_eq!(m.json()["account"]["uid"], uid.to_string());
    assert_eq!(m.json()["account"]["provider"], "github");
    let (provider, subject): (String, String) = sqlx::query_as(
        &t.db
            .s("SELECT provider, provider_subject FROM @@.accounts WHERE uid = $1"),
    )
    .bind(uid)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!((provider.as_str(), subject.as_str()), ("github", "555"));
    let rows = audit_actions(&t.db).await;
    let link = rows.iter().find(|(a, _)| a == "account.link").unwrap();
    assert_eq!(
        link.1,
        json!({ "from": "local-cli", "to": "github", "sessions_ended": 0 })
    );
    // The CLI token still works.
    let r = send(
        &t.app,
        "GET",
        "/v1/me",
        &[("authorization", format!("Bearer {token}"))],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.json()["runner"]["name"] == "laptop");

    // The same email through another real provider is refused (409), not linked.
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(
            &t.key,
            &good_claims(&t, &s, "oidc-555", "linked@example.com"),
        ),
    );
    let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert!(r.body.contains("barycenter account link"), "{}", r.body);
    let rows = audit_actions(&t.db).await;
    let refused = rows.last().unwrap();
    assert_eq!(refused.0, "signin.refuse");
    assert_eq!(refused.1["reason"], "email used by another sign-in");
    // What `barycenter account link` does lets that sign-in in (and GitHub's out).
    {
        let mut c = t.db.pool.acquire().await.unwrap();
        let mut tx = c.begin().await.unwrap();
        let ctx = Ctx::read(&mut tx, "cli-test").await.unwrap();
        let a = accounts::lock_by_email(&t.db, &mut tx, "linked@example.com")
            .await
            .unwrap()
            .unwrap();
        let issuer = format!("{}/oidc", t.fake.base);
        accounts::link(
            &t.db,
            &mut tx,
            &ctx,
            Actor::default(),
            a.uid,
            "idp",
            &issuer,
            "oidc-555",
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(
            &t.key,
            &good_claims(&t, &s, "oidc-555", "linked@example.com"),
        ),
    );
    let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = github_signin(
        &t,
        555,
        "linked",
        gh_emails(&[("linked@example.com", true, true)]),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
}

/// Stage M4j (S-W2): the same-company rule reads `accounts.email_verified`. Only a provider
/// sign-in sets it, from whether the provider reported the stored address as verified; the
/// operator's CLI (`account create`, `account link`) never does.
#[tokio::test]
async fn only_a_provider_sign_in_marks_the_stored_email_verified() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    // A sign-up: the address the provider reported verified.
    github_signup(&t, 71, "signedup", "signedup@example.com").await;
    assert!(email_verified(&t.db, "signedup@example.com").await);
    // The CLI: typed by the operator, not verified, and linking it does not change that.
    let (uid, _) = make_local_account(&t.db, "typed@example.com", "typed").await;
    assert!(!email_verified(&t.db, "typed@example.com").await);
    {
        let mut c = t.db.pool.acquire().await.unwrap();
        let mut tx = c.begin().await.unwrap();
        let ctx = Ctx::read(&mut tx, "cli-test").await.unwrap();
        let issuer = format!("{}/gh", t.fake.base);
        let issuer = sqlx::query_scalar::<_, Option<String>>(
            &t.db
                .s("SELECT provider_issuer FROM @@.accounts WHERE email = 'signedup@example.com'"),
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .unwrap_or(issuer);
        accounts::link(
            &t.db,
            &mut tx,
            &ctx,
            Actor::default(),
            uid,
            "github",
            &issuer,
            "72",
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    assert!(!email_verified(&t.db, "typed@example.com").await);
    // Its first provider sign-in that reports the stored address as verified marks it.
    let r = github_signin(
        &t,
        72,
        "typed",
        gh_emails(&[("typed@example.com", true, true)]),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(email_verified(&t.db, "typed@example.com").await);
    // Linking it by the CLI again (another subject) takes the mark away until a sign-in.
    {
        let mut c = t.db.pool.acquire().await.unwrap();
        let mut tx = c.begin().await.unwrap();
        let ctx = Ctx::read(&mut tx, "cli-test").await.unwrap();
        let issuer: String = sqlx::query_scalar(
            &t.db
                .s("SELECT provider_issuer FROM @@.accounts WHERE uid = $1"),
        )
        .bind(uid)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        accounts::link(
            &t.db,
            &mut tx,
            &ctx,
            Actor::default(),
            uid,
            "github",
            &issuer,
            "73",
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    assert!(!email_verified(&t.db, "typed@example.com").await);
    let r = github_signin(
        &t,
        73,
        "typed",
        gh_emails(&[("typed@example.com", true, true)]),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(email_verified(&t.db, "typed@example.com").await);
    // A sign-in where the provider reports it unverified (another address verified, but held
    // by another account so the stored one stays): the mark is taken away.
    let r = github_signin(
        &t,
        73,
        "typed",
        gh_emails(&[
            ("typed@example.com", false, false),
            ("signedup@example.com", true, true),
        ]),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(!email_verified(&t.db, "typed@example.com").await);
}

/// Stage M4j (S-W2, review fix): a provider the operator does not trust for emails (no
/// `trust_email_for`) puts nobody in a company, at sign-up or at a later sign-in.
#[tokio::test]
async fn an_untrusted_provider_never_marks_the_email_verified() {
    let Some(url) = pg_url() else { return };
    let t = setup_opts(
        &url,
        Opts {
            trust: false,
            ..Opts::default()
        },
    )
    .await;
    github_signup(&t, 81, "untrusted", "untrusted@example.com").await;
    assert!(!email_verified(&t.db, "untrusted@example.com").await);
    let r = github_signin(
        &t,
        81,
        "untrusted",
        gh_emails(&[("untrusted@example.com", true, true)]),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(!email_verified(&t.db, "untrusted@example.com").await);
    // The same steps with a trusted provider (the default set-up) mark it.
    let t = setup(&url).await;
    github_signup(&t, 81, "trusted", "trusted@example.com").await;
    assert!(email_verified(&t.db, "trusted@example.com").await);
}

#[tokio::test]
async fn an_email_change_at_the_provider_is_applied_when_free() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    github_signup(&t, 31, "changer", "old@example.com").await;
    make_local_account(&t.db, "taken@example.com", "holder").await;
    // Another account holds the new address: the stored one stays.
    let r = github_signin(
        &t,
        31,
        "changer",
        gh_emails(&[("taken@example.com", true, true)]),
    )
    .await;
    let m = me(&t, &r.cookie("cosmea_session").unwrap()).await;
    assert_eq!(m.json()["account"]["email"], "old@example.com");
    // Stage M4j (S-W2): the provider no longer reports the stored address: not verified.
    assert!(!email_verified(&t.db, "old@example.com").await);
    // A free, verified, admitted address replaces it (audited without addresses).
    let r = github_signin(
        &t,
        31,
        "changer",
        gh_emails(&[("new@example.com", true, true)]),
    )
    .await;
    let m = me(&t, &r.cookie("cosmea_session").unwrap()).await;
    assert_eq!(m.json()["account"]["email"], "new@example.com");
    assert!(email_verified(&t.db, "new@example.com").await);
    let rows = audit_actions(&t.db).await;
    let change = rows
        .iter()
        .find(|(a, _)| a == "account.email_change")
        .unwrap();
    assert_eq!(change.1, json!({ "provider": "github" }));
}

#[tokio::test]
async fn a_taken_nickname_is_refused_with_a_clear_message() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    make_local_account(&t.db, "first@example.com", "Taken").await;
    let s = start(&t, "github", None).await;
    let code = gh_code(
        &t,
        &s,
        77,
        "taken",
        gh_emails(&[("second@example.com", true, true)]),
    );
    let r = callback(&t, "github", s.state(), &code, &s.cookie).await;
    let signup = r.cookie("cosmea_signup").unwrap();
    let (res, session) = sign_up(&t, &signup, "taken").await;
    assert_eq!(res.status, StatusCode::CONFLICT);
    assert!(res.body.contains("This nickname is taken"), "{}", res.body);
    assert!(session.is_none());
    let (res, _) = sign_up(&t, &signup, "x").await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    assert!(res.body.contains("2 to 32"), "{}", res.body);
    let (res, session) = sign_up(&t, &signup, "second").await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(session.is_some());
    // The sign-up is used up.
    let (res, _) = sign_up_raw(&t, &signup, "third").await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
}

/// POST /auth/signup without first loading the form (csrf from the cookie value).
async fn sign_up_raw(t: &T, signup_cookie: &str, nickname: &str) -> (Res, Option<String>) {
    let secret = signup_cookie.split_once('=').unwrap().1;
    let csrf = barycenter::session::csrf_for(secret);
    let res = send(
        &t.app,
        "POST",
        "/auth/signup",
        &[
            ("cookie", signup_cookie.to_string()),
            ("origin", t.origin.clone()),
        ],
        Some(format!("nickname={nickname}&csrf={csrf}")),
    )
    .await;
    let s = res.cookie(&session_name(t));
    (res, s)
}

#[tokio::test]
async fn revoked_accounts_cannot_sign_in_and_lose_their_sessions() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let session = github_signup(&t, 90, "gone", "gone@example.com").await;
    let uid: Uuid = me(&t, &session).await.json()["account"]["uid"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    // Suspended: sign-in works (to see the state), the API says 403.
    {
        let mut c = t.db.pool.acquire().await.unwrap();
        let mut tx = c.begin().await.unwrap();
        let ctx = Ctx::read(&mut tx, "cli-test").await.unwrap();
        let until = ctx.now + time::Duration::hours(1);
        accounts::suspend(&t.db, &mut tx, &ctx, Actor::default(), uid, until, "test")
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let r = github_signin(
        &t,
        90,
        "gone",
        gh_emails(&[("gone@example.com", true, true)]),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let s2 = r.cookie("cosmea_session").unwrap();
    let m = me(&t, &s2).await;
    assert_eq!(m.status, StatusCode::FORBIDDEN);
    assert_eq!(m.json()["error"], "account suspended");
    let home = get(&t.app, "/account", Some(&s2)).await;
    assert!(home.body.contains("suspended until"), "{}", home.body);
    let info = get(&t.app, "/auth/session", Some(&s2)).await;
    assert_eq!(info.json()["suspended"], true);
    // Revoked: every session dies, and sign-in is refused.
    {
        let mut c = t.db.pool.acquire().await.unwrap();
        let mut tx = c.begin().await.unwrap();
        let ctx = Ctx::read(&mut tx, "cli-test").await.unwrap();
        accounts::revoke_account(&t.db, &mut tx, &ctx, Actor::default(), uid, Some("test"))
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.sessions").await, 0);
    assert_eq!(me(&t, &session).await.status, StatusCode::UNAUTHORIZED);
    let r = github_signin(
        &t,
        90,
        "gone",
        gh_emails(&[("gone@example.com", true, true)]),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(r.body.contains("revoked"), "{}", r.body);
    assert!(r.cookie("cosmea_session").is_none());
    let refused = audit_actions(&t.db).await.pop().unwrap();
    assert_eq!(refused.0, "signin.refuse");
    assert_eq!(refused.1["reason"], "revoked");
}

#[tokio::test]
async fn sessions_end_when_idle_or_at_their_absolute_limit_and_at_logout() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let s1 = github_signup(&t, 1, "sleepy", "sleepy@example.com").await;
    assert_eq!(me(&t, &s1).await.status, StatusCode::OK);
    let s2 = github_signin(
        &t,
        1,
        "sleepy",
        gh_emails(&[("sleepy@example.com", true, true)]),
    )
    .await
    .cookie("cosmea_session")
    .unwrap();
    let s3 = github_signin(
        &t,
        1,
        "sleepy",
        gh_emails(&[("sleepy@example.com", true, true)]),
    )
    .await
    .cookie("cosmea_session")
    .unwrap();
    let hash = |c: &str| Sha256::digest(c.split_once('=').unwrap().1.as_bytes()).to_vec();
    // Idle: no request for longer than session_idle_secs (default 12 h).
    sqlx::query(&t.db.s("UPDATE @@.sessions SET last_seen_at = clock_timestamp() - interval '12 hours 1 second' WHERE id_hash = $1"))
        .bind(hash(&s1))
        .execute(&t.db.pool)
        .await
        .unwrap();
    assert_eq!(me(&t, &s1).await.status, StatusCode::UNAUTHORIZED);
    // Just inside the idle limit still works.
    sqlx::query(&t.db.s("UPDATE @@.sessions SET last_seen_at = clock_timestamp() - interval '11 hours' WHERE id_hash = $1"))
        .bind(hash(&s3))
        .execute(&t.db.pool)
        .await
        .unwrap();
    assert_eq!(me(&t, &s3).await.status, StatusCode::OK);
    // Absolute: past expires_at, however recent the last request.
    sqlx::query(&t.db.s("UPDATE @@.sessions SET expires_at = clock_timestamp() - interval '1 second' WHERE id_hash = $1"))
        .bind(hash(&s2))
        .execute(&t.db.pool)
        .await
        .unwrap();
    assert_eq!(me(&t, &s2).await.status, StatusCode::UNAUTHORIZED);
    let absolute: f64 = sqlx::query_scalar(&t.db.s(
        "SELECT extract(epoch FROM expires_at - created_at)::float8 FROM @@.sessions WHERE id_hash = $1",
    ))
    .bind(hash(&s3))
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(absolute, 7.0 * 24.0 * 3600.0);
    // Logout needs the CSRF token and this origin.
    let home = get(&t.app, "/account", Some(&s3)).await;
    let csrf = hidden_csrf(&home.body);
    let r = send(
        &t.app,
        "POST",
        "/auth/logout",
        &[("cookie", s3.clone()), ("origin", t.origin.clone())],
        Some(String::new()),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(
        &t.app,
        "POST",
        "/auth/logout",
        &[
            ("cookie", s3.clone()),
            ("origin", "https://evil.example".into()),
        ],
        Some(format!("csrf={csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(me(&t, &s3).await.status, StatusCode::OK);
    let r = send(
        &t.app,
        "POST",
        "/auth/logout",
        &[("cookie", s3.clone()), ("origin", t.origin.clone())],
        Some(format!("csrf={csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location(), "/");
    assert!(r
        .set_cookies()
        .iter()
        .any(|c| c.starts_with("cosmea_session=;") && c.contains("Max-Age=0")));
    assert_eq!(me(&t, &s3).await.status, StatusCode::UNAUTHORIZED);
    // `barycenter cleanup` removes the dead rows.
    let mut c = t.db.pool.acquire().await.unwrap();
    let n = barycenter::session::cleanup(
        &t.db,
        &mut c,
        time::OffsetDateTime::now_utc(),
        Duration::from_secs(12 * 3600),
    )
    .await
    .unwrap();
    assert_eq!(n.0, 2, "{n:?}");
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.sessions").await, 0);
}

#[tokio::test]
async fn cookie_requests_that_change_state_need_csrf_and_bearer_requests_do_not() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let session = github_signup(&t, 5, "maker", "maker@example.com").await;
    let info = get(&t.app, "/auth/session", Some(&session)).await;
    assert_eq!(info.json()["signedIn"], true);
    let csrf = info.json()["csrfToken"].as_str().unwrap().to_string();
    let body = Some(json!({ "name": "desk" }).to_string());
    let json_ct = ("content-type", "application/json".to_string());
    // No token.
    let r = send(
        &t.app,
        "POST",
        "/v1/me/runners",
        &[
            ("cookie", session.clone()),
            ("origin", t.origin.clone()),
            json_ct.clone(),
        ],
        body.clone(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json(), json!({ "error": "csrf check failed" }));
    // Token, but a cross-site origin / fetch metadata.
    for bad in [
        vec![("origin", "https://evil.example".to_string())],
        vec![
            ("origin", t.origin.clone()),
            ("sec-fetch-site", "cross-site".to_string()),
        ],
        vec![],
    ] {
        let mut h = vec![
            ("cookie", session.clone()),
            ("x-csrf-token", csrf.clone()),
            json_ct.clone(),
        ];
        h.extend(bad.clone());
        let r = send(&t.app, "POST", "/v1/me/runners", &h, body.clone()).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{bad:?}");
    }
    // Token and origin: a runner and its token, the way a person gets one before part 3.
    let r = send(
        &t.app,
        "POST",
        "/v1/me/runners",
        &[
            ("cookie", session.clone()),
            ("origin", t.origin.clone()),
            ("x-csrf-token", csrf.clone()),
            json_ct.clone(),
        ],
        body.clone(),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(r.json()["runner"]["current"], false);
    let token = r.json()["token"].as_str().unwrap().to_string();
    let desk = r.json()["runner"]["uid"].as_str().unwrap().to_string();
    let audit = audit_actions(&t.db).await;
    assert_eq!(audit.last().unwrap().0, "runner.create");
    // The new token works as a bearer; bearer requests ignore the cookie and need no CSRF.
    let bearer = ("authorization", format!("Bearer {token}"));
    let r = send(&t.app, "GET", "/v1/me", std::slice::from_ref(&bearer), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["runner"]["name"], "desk");
    // A state change a token may make with sign-in on: rotating its own runner's token.
    let r = send(
        &t.app,
        "POST",
        &format!("/v1/me/runners/{desk}/token"),
        &[
            bearer.clone(),
            ("cookie", session.clone()),
            ("origin", "https://evil.example".into()),
        ],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.json()["runner"]["current"], true, "{}", r.body);
    // A bad bearer with a good cookie is still a bad bearer.
    let r = send(
        &t.app,
        "GET",
        "/v1/me",
        &[
            ("authorization", "Bearer nope".into()),
            ("cookie", session.clone()),
        ],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // GET needs no CSRF token; a session is not an admin's.
    assert_eq!(
        get(&t.app, "/v1/me/runners", Some(&session)).await.status,
        StatusCode::OK
    );
    assert_eq!(
        get(&t.app, "/v1/admin/accounts", Some(&session))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    // The form on the computers page makes a runner too (CSRF form field + origin).
    let home = get(&t.app, "/account/computers", Some(&session)).await;
    let csrf_form = hidden_csrf(&home.body);
    assert_eq!(csrf_form, csrf);
    let r = send(
        &t.app,
        "POST",
        "/account/computers",
        &[("cookie", session.clone()), ("origin", t.origin.clone())],
        Some(format!("name=laptop&csrf={csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert!(r.body.contains("cosmea_"), "{}", r.body);
    assert_eq!(r.headers["cache-control"], "no-store");
    let r = send(
        &t.app,
        "POST",
        "/account/computers",
        &[("cookie", session.clone()), ("origin", t.origin.clone())],
        Some("name=laptop2".into()),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // Sign-up POSTs need CSRF and this origin too.
    let s = start(&t, "github", None).await;
    let code = gh_code(
        &t,
        &s,
        6,
        "newbie",
        gh_emails(&[("newbie@example.com", true, true)]),
    );
    let signup = callback(&t, "github", s.state(), &code, &s.cookie)
        .await
        .cookie("cosmea_signup")
        .unwrap();
    let r = send(
        &t.app,
        "POST",
        "/auth/signup",
        &[("cookie", signup.clone()), ("origin", t.origin.clone())],
        Some("nickname=newbie".into()),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let secret = signup.split_once('=').unwrap().1;
    let good = barycenter::session::csrf_for(secret);
    let r = send(
        &t.app,
        "POST",
        "/auth/signup",
        &[
            ("cookie", signup.clone()),
            ("origin", "https://evil.example".into()),
        ],
        Some(format!("nickname=newbie&csrf={good}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.accounts WHERE nickname = 'newbie'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn return_to_cannot_leave_this_server() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    for bad in [
        "//evil.example",
        "https://evil.example",
        "/\\evil.example",
        "javascript:alert(1)",
    ] {
        start(&t, "github", Some(bad)).await;
        let stored: String = sqlx::query_scalar(
            &t.db
                .s("SELECT return_to FROM @@.pending_logins ORDER BY created_at DESC LIMIT 1"),
        )
        .fetch_one(&t.db.pool)
        .await
        .unwrap();
        assert_eq!(stored, "/", "{bad}");
    }
    github_signup(&t, 11, "homebody", "homebody@example.com").await;
    let s = start(&t, "github", Some("//evil.example/x")).await;
    let code = gh_code(
        &t,
        &s,
        11,
        "homebody",
        gh_emails(&[("homebody@example.com", true, true)]),
    );
    let r = callback(&t, "github", s.state(), &code, &s.cookie).await;
    assert_eq!(r.location(), "/");
    let s = start(&t, "github", Some("/v1/me/runners")).await;
    let code = gh_code(
        &t,
        &s,
        11,
        "homebody",
        gh_emails(&[("homebody@example.com", true, true)]),
    );
    let r = callback(&t, "github", s.state(), &code, &s.cookie).await;
    assert_eq!(r.location(), "/v1/me/runners");
}

#[tokio::test]
async fn over_https_cookies_are_host_prefixed_and_secure() {
    let Some(url) = pg_url() else { return };
    let t = setup_with(&url, "https://board.example.com", "").await;
    let s = start(&t, "github", None).await;
    let line = s
        .res
        .set_cookies()
        .into_iter()
        .find(|c| c.starts_with("__Host-cosmea_login="))
        .unwrap();
    for flag in [
        "Path=/",
        "Max-Age=600",
        "HttpOnly",
        "SameSite=Lax",
        "Secure",
    ] {
        assert!(line.contains(flag), "{line}");
    }
    assert!(!line.contains("Domain"), "{line}");
    assert_eq!(
        s.params["redirect_uri"],
        "https://board.example.com/auth/github/callback"
    );
    let session = github_signup(&t, 12, "secure", "secure@example.com").await;
    assert!(session.starts_with("__Host-cosmea_session="));
    assert_eq!(me(&t, &session).await.status, StatusCode::OK);
    // A cookie without the prefix is not this server's.
    let plain = session.replace("__Host-cosmea_session", "cosmea_session");
    assert_eq!(me(&t, &plain).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_endpoints_are_rate_limited_and_list_the_providers() {
    let Some(url) = pg_url() else { return };
    let t = setup_with(&url, PLAIN, "").await;
    let r = get(&t.app, "/auth/providers", None).await;
    assert_eq!(
        r.json()["providers"],
        json!([
            { "id": "github", "displayName": "GitHub", "start": "/auth/github/start" },
            { "id": "idp", "displayName": "Test <IdP>", "start": "/auth/idp/start" },
        ])
    );
    // The display name is escaped on the page.
    let home = get(&t.app, "/", None).await;
    assert!(
        home.body.contains("Test &lt;IdP&gt;") && !home.body.contains("<IdP>"),
        "{}",
        home.body
    );
    assert_eq!(
        get(&t.app, "/auth/nope/start", None).await.status,
        StatusCode::NOT_FOUND
    );
    // A tight limit: 3 a minute.
    let fake = start_fake().await;
    let toml = format!(
        "public_url = \"{PLAIN}\"\nauth_rate_per_minute = 3\n[github]\nclient_id = \"{GH_CLIENT}\"\nclient_secret = \"{GH_SECRET}\"\ntoken_url = \"{}/gh/token\"\n",
        fake.base
    );
    let env: HashMap<String, String> =
        [("BARYCENTER_DATABASE_URL".to_string(), url.clone())].into();
    let cfg = Config::from_sources(&env, Some(&toml), Some("t.toml")).unwrap();
    let app = router_with(
        AppState {
            db: t.db.clone(),
            ready: Arc::new(Readiness::new(true)),
        },
        Limits {
            request_timeout: Duration::from_secs(20),
            body_limit: 64 * 1024,
        },
        SignIn::from_config(&cfg).unwrap(),
    );
    for _ in 0..3 {
        assert_eq!(
            get(&app, "/auth/providers", None).await.status,
            StatusCode::OK
        );
    }
    let r = get(&app, "/auth/providers", None).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(r.headers.get("retry-after").is_some());
    // The API is not limited by it.
    assert_eq!(get(&app, "/health", None).await.status, StatusCode::OK);
}

#[tokio::test]
async fn signing_in_again_in_the_same_browser_ends_the_old_session() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let old = github_signup(&t, 21, "again", "again@example.com").await;
    let s = start(&t, "github", None).await;
    let code = gh_code(
        &t,
        &s,
        21,
        "again",
        gh_emails(&[("again@example.com", true, true)]),
    );
    let both = format!("{}; {old}", s.cookie);
    let r = callback(&t, "github", s.state(), &code, &both).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let new = r.cookie("cosmea_session").unwrap();
    assert_ne!(new, old);
    assert_eq!(me(&t, &old).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(me(&t, &new).await.status, StatusCode::OK);
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.sessions").await, 1);
}

#[tokio::test]
async fn a_hosted_domain_provider_needs_the_hd_claim() {
    let Some(url) = pg_url() else { return };
    // Same fake issuer and client, but with `hd` set (extra_toml is appended at the end).
    let t = setup_with(
        &url,
        PLAIN,
        &format!(
            "[[oidc]]\nid = \"corp\"\nissuer = \"ISSUER\"\nclient_id = \"{IDP_CLIENT}\"\nclient_secret = \"{IDP_SECRET}\"\nhd = \"example.com\"\n"
        ),
    )
    .await;
    let s = start(&t, "corp", None).await;
    assert_eq!(s.params["hd"], "example.com");
    let code = oidc_code(
        &t,
        &s,
        sign(&t.key, &good_claims(&t, &s, "c-1", "corp@example.com")),
    );
    let r = callback(&t, "corp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "no hd claim: {}", r.body);
    let s = start(&t, "corp", None).await;
    let mut c = good_claims(&t, &s, "c-1", "corp@example.com");
    c["hd"] = json!("other.example");
    let code = oidc_code(&t, &s, sign(&t.key, &c));
    let r = callback(&t, "corp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "another hd: {}", r.body);
    let s = start(&t, "corp", None).await;
    let mut c = good_claims(&t, &s, "c-1", "corp@example.com");
    c["hd"] = json!("example.com");
    let code = oidc_code(&t, &s, sign(&t.key, &c));
    let r = callback(&t, "corp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), "/auth/signup");
}

// ── Review follow-ups ────────────────────────────────────────────────

/// A form POST as a browser sends it under a strict referrer policy: `Origin: null` with
/// `Sec-Fetch-Site: same-origin`.
#[tokio::test]
async fn browsers_sending_origin_null_with_same_origin_fetch_metadata_are_accepted() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let s = start(&t, "github", None).await;
    let code = gh_code(
        &t,
        &s,
        61,
        "nully",
        gh_emails(&[("nully@example.com", true, true)]),
    );
    let signup = callback(&t, "github", s.state(), &code, &s.cookie)
        .await
        .cookie("cosmea_signup")
        .unwrap();
    let csrf = barycenter::session::csrf_for(signup.split_once('=').unwrap().1);
    let body = Some(format!("nickname=nully&csrf={csrf}"));
    // `Origin: null` alone is refused (a sandboxed or cross-site context sends it too).
    let r = send(
        &t.app,
        "POST",
        "/auth/signup",
        &[("cookie", signup.clone()), ("origin", "null".into())],
        body.clone(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(
        &t.app,
        "POST",
        "/auth/signup",
        &[
            ("cookie", signup.clone()),
            ("origin", "null".into()),
            ("sec-fetch-site", "same-origin".into()),
        ],
        body,
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let session = r.cookie("cosmea_session").unwrap();
    let home = get(&t.app, "/account", Some(&session)).await;
    assert_eq!(home.headers["referrer-policy"], "same-origin");
    let csrf = hidden_csrf(&home.body);
    let r = send(
        &t.app,
        "POST",
        "/account/computers",
        &[
            ("cookie", session.clone()),
            ("origin", "null".into()),
            ("sec-fetch-site", "same-origin".into()),
        ],
        Some(format!("name=box&csrf={csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let r = send(
        &t.app,
        "POST",
        "/auth/logout",
        &[("cookie", session.clone()), ("origin", "null".into())],
        Some(format!("csrf={csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(
        &t.app,
        "POST",
        "/auth/logout",
        &[
            ("cookie", session.clone()),
            ("origin", "null".into()),
            ("sec-fetch-site", "same-origin".into()),
        ],
        Some(format!("csrf={csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn without_trust_email_for_there_is_no_auto_link_and_no_promotion() {
    let Some(url) = pg_url() else { return };
    let t = setup_opts(
        &url,
        Opts {
            trust: false,
            ..Opts::default()
        },
    )
    .await;
    // A local-cli account with the same verified email: refused like another provider.
    let (uid, _) = make_local_account(&t.db, "local@example.com", "local").await;
    let r = github_signin(
        &t,
        71,
        "local",
        gh_emails(&[("local@example.com", true, true)]),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert!(r.body.contains("barycenter account link"));
    let refused = audit_actions(&t.db).await.pop().unwrap();
    assert_eq!(
        refused.1["reason"],
        "email of a local-cli account; provider not trusted to link"
    );
    let provider: String =
        sqlx::query_scalar(&t.db.s("SELECT provider FROM @@.accounts WHERE uid = $1"))
            .bind(uid)
            .fetch_one(&t.db.pool)
            .await
            .unwrap();
    assert_eq!(provider, "local-cli");
    // An admin_emails address signs up as a member and is not promoted at sign-in.
    let session = github_signup(&t, 72, "boss", "boss@example.com").await;
    assert_eq!(me(&t, &session).await.json()["account"]["role"], "member");
    let r = github_signin(
        &t,
        72,
        "boss",
        gh_emails(&[("boss@example.com", true, true)]),
    )
    .await;
    let m = me(&t, &r.cookie("cosmea_session").unwrap()).await;
    assert_eq!(m.json()["account"]["role"], "member");
    // The operator's `account set-role` does it, and the last-admin guard holds.
    let boss: Uuid = m.json()["account"]["uid"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let set = |role: &'static str| {
        let db = t.db.clone();
        async move {
            let mut c = db.pool.acquire().await.unwrap();
            let mut tx = c.begin().await.unwrap();
            let ctx = Ctx::read(&mut tx, "cli-test").await.unwrap();
            let r = accounts::set_role(&db, &mut tx, &ctx, Actor::default(), boss, role).await;
            if r.is_ok() {
                tx.commit().await.unwrap();
            }
            r
        }
    };
    assert_eq!(set("admin").await.unwrap().role, "admin");
    let e = set("member").await.unwrap_err();
    assert!(e.operator_message(&t.db).contains("last active admin"));
    assert!(set("owner").await.is_err());
    let roles: Vec<Value> = audit_actions(&t.db)
        .await
        .into_iter()
        .filter(|(a, _)| a == "account.role")
        .map(|(_, d)| d)
        .collect();
    assert_eq!(roles, vec![json!({ "from": "member", "to": "admin" })]);
}

#[tokio::test]
async fn github_trust_applies_to_the_primary_verified_address_only() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    // The primary comes first whatever GitHub's order.
    let s = start(&t, "github", None).await;
    let code = gh_code(
        &t,
        &s,
        81,
        "first",
        gh_emails(&[
            ("second@example.com", false, true),
            ("first@example.com", true, true),
        ]),
    );
    let signup = callback(&t, "github", s.state(), &code, &s.cookie)
        .await
        .cookie("cosmea_signup")
        .unwrap();
    let (_, session) = sign_up(&t, &signup, "first").await;
    assert_eq!(
        me(&t, &session.unwrap()).await.json()["account"]["email"],
        "first@example.com"
    );
    // Primary not admitted: the admitted secondary is used, but trust (admin) does not apply.
    let s = start(&t, "github", None).await;
    let code = gh_code(
        &t,
        &s,
        82,
        "notboss",
        gh_emails(&[
            ("me@elsewhere.example", true, true),
            ("boss@example.com", false, true),
        ]),
    );
    let signup = callback(&t, "github", s.state(), &code, &s.cookie)
        .await
        .cookie("cosmea_signup")
        .unwrap();
    let (_, session) = sign_up(&t, &signup, "notboss").await;
    let m = me(&t, &session.unwrap()).await;
    assert_eq!(m.json()["account"]["email"], "boss@example.com");
    assert_eq!(m.json()["account"]["role"], "member");
    // Nor linking: a local-cli account with a non-primary address stays unlinked.
    make_local_account(&t.db, "side@example.com", "side").await;
    let r = github_signin(
        &t,
        83,
        "side",
        gh_emails(&[
            ("me2@elsewhere.example", true, true),
            ("side@example.com", false, true),
        ]),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    // (Primary, trusted and listed: admin; see session_admin_and_runner_changes_….)
}

#[tokio::test]
async fn an_email_held_elsewhere_cannot_carry_a_stored_address_that_is_no_longer_admitted() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    github_signup(&t, 91, "guest", "guest@example.org").await;
    make_local_account(&t.db, "held@example.com", "holder").await;
    // The operator un-invites guest@example.org.
    let narrow = Opts {
        membership: r#"admin_emails = ["boss@example.com"]
allowed_email_domains = ["example.com"]"#
            .into(),
        ..Opts::default()
    };
    let app = t.app_with(&narrow);
    let s = start(
        &T {
            app: app.clone(),
            ..clone_t(&t)
        },
        "github",
        None,
    )
    .await;
    let code = gh_code(
        &t,
        &s,
        91,
        "guest",
        gh_emails(&[("held@example.com", true, true)]),
    );
    let r = get(
        &app,
        &format!("/auth/github/callback?code={code}&state={}", s.state()),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(r.body.contains("not admitted"));
    assert!(r.cookie("cosmea_session").is_none());
}

/// A `T` sharing `t`'s database and fake (for a second app).
fn clone_t(t: &T) -> T {
    T {
        db: t.db.clone(),
        app: t.app.clone(),
        fake: t.fake.clone(),
        key: es256_key("unused"),
        origin: t.origin.clone(),
        url: t.url.clone(),
        schema: t.schema.clone(),
        _schema_guard: t._schema_guard.clone(),
    }
}

#[tokio::test]
async fn a_changed_issuer_under_the_same_provider_id_matches_no_account() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(&t.key, &good_claims(&t, &s, "same-sub", "iss@example.com")),
    );
    let signup = callback(&t, "idp", s.state(), &code, &s.cookie)
        .await
        .cookie("cosmea_signup")
        .unwrap();
    sign_up(&t, &signup, "issued").await;
    let stored: Option<String> =
        sqlx::query_scalar(&t.db.s("SELECT provider_issuer FROM @@.accounts"))
            .fetch_one(&t.db.pool)
            .await
            .unwrap();
    assert_eq!(
        stored.as_deref(),
        Some(format!("{}/oidc", t.fake.base).as_str())
    );
    // As if the account had been made under another issuer with the same provider id.
    sqlx::query(
        &t.db
            .s("UPDATE @@.accounts SET provider_issuer = 'https://old-issuer.example'"),
    )
    .execute(&t.db.pool)
    .await
    .unwrap();
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(&t.key, &good_claims(&t, &s, "same-sub", "iss@example.com")),
    );
    let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert!(r.body.contains("another provider instance"), "{}", r.body);
    assert_eq!(
        audit_actions(&t.db).await.pop().unwrap().1["reason"],
        "issuer changed"
    );
    // GitHub accounts store the API's origin.
    github_signup(&t, 92, "gitty", "gitty@example.com").await;
    let gh: String = sqlx::query_scalar(
        &t.db
            .s("SELECT provider_issuer FROM @@.accounts WHERE provider = 'github'"),
    )
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(gh, t.fake.base);
}

#[tokio::test]
async fn rs256_id_tokens_are_accepted() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let rsa = rs256_key("rsa-1");
    t.fake.st.lock().unwrap().jwks.push(rsa.jwk.clone());
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(&rsa, &good_claims(&t, &s, "rsa-sub", "rsa@example.com")),
    );
    let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), "/auth/signup");
    // An RS256 header with the EC key's kid: the key family does not fit, refused.
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        jws(
            &rsa.signer,
            json!({ "typ": "JWT", "kid": "k1" }),
            &good_claims(&t, &s, "rsa-sub", "rsa@example.com"),
        ),
    );
    assert_eq!(
        callback(&t, "idp", s.state(), &code, &s.cookie)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(rsa.public.len(), 256, "a 2048-bit modulus");
}

/// `token` with its payload replaced by `claims`, the header and signature kept.
fn with_payload(token: &str, claims: &Value) -> String {
    let parts: Vec<&str> = token.split('.').collect();
    assert_eq!(parts.len(), 3);
    format!(
        "{}.{}.{}",
        parts[0],
        b64(claims.to_string().as_bytes()),
        parts[2]
    )
}

/// Only a signature from the published key itself, over the token as sent, is accepted: each
/// of these reaches signature verification (the `kid` names a published key of the right
/// family) and is refused there.
#[tokio::test]
async fn id_tokens_whose_signature_does_not_verify_are_refused() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let rsa = rs256_key("rsa-1");
    let small = rsa_key("rsa-small", 1024);
    {
        let mut st = t.fake.st.lock().unwrap();
        st.jwks.push(rsa.jwk.clone());
        st.jwks.push(small.jwk.clone());
    }
    type Make<'a> = Box<dyn Fn(&T, &Started) -> String + 'a>;
    let cases: Vec<(&str, Make<'_>)> = vec![
        (
            "RS256 signed by a second RSA key under the published kid",
            Box::new(|t, s| {
                let other = rs256_key("rsa-1");
                sign(&other, &good_claims(t, s, "rsa-sub", "rsa@example.com"))
            }),
        ),
        (
            "RS256 with the payload changed after signing",
            Box::new(|t, s| {
                let signed = sign(&rsa, &good_claims(t, s, "rsa-sub", "rsa@example.com"));
                with_payload(&signed, &good_claims(t, s, "other-sub", "rsa@example.com"))
            }),
        ),
        (
            "ES256 with the payload changed after signing",
            Box::new(|t, s| {
                let signed = sign(&t.key, &good_claims(t, s, "subject-1", "one@example.com"));
                with_payload(&signed, &good_claims(t, s, "other-sub", "one@example.com"))
            }),
        ),
        (
            "RS256 signed by a published 1024-bit key",
            Box::new(|t, s| sign(&small, &good_claims(t, s, "small-sub", "rsa@example.com"))),
        ),
    ];
    // Every case is tried before the verdict, so a failure names all the accepted ones.
    let mut wrong = Vec::new();
    for (what, make) in &cases {
        let s = start(&t, "idp", None).await;
        let code = oidc_code(&t, &s, make(&t, &s));
        let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
        let refused = r.status == StatusCode::FORBIDDEN
            && r.body.contains("could not be accepted")
            && r.cookie("cosmea_session").is_none()
            && r.cookie("cosmea_signup").is_none();
        println!("{what}: {}", if refused { "refused" } else { "ACCEPTED" });
        if !refused {
            wrong.push(format!("{what}: {} {}", r.status, r.body));
        }
    }
    assert!(wrong.is_empty(), "accepted: {wrong:#?}");
    assert_eq!(small.public.len(), 128, "a 1024-bit modulus");
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.pending_signups").await,
        0
    );
    // The untouched RS256 token is accepted.
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(&rsa, &good_claims(&t, &s, "rsa-sub", "rsa@example.com")),
    );
    let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
}

#[tokio::test]
async fn provider_misbehaviour_is_refused() {
    let Some(url) = pg_url() else { return };
    // Discovery naming another issuer: no sign-in starts (502), and the failure is remembered.
    let t = setup(&url).await;
    t.fake.st.lock().unwrap().wrong_issuer = true;
    let r = get(&t.app, "/auth/idp/start", None).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY);
    let r = get(&t.app, "/auth/idp/start", None).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        t.fake.st.lock().unwrap().discovery_fetches,
        1,
        "failure cached"
    );
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.pending_logins").await,
        0
    );

    // RFC 9207: an `iss` callback parameter naming another issuer is refused.
    let t = setup(&url).await;
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(&t.key, &good_claims(&t, &s, "s1", "one@example.com")),
    );
    let r = get(
        &t.app,
        &format!(
            "/auth/idp/callback?code={code}&state={}&iss=https%3A%2F%2Fevil.example",
            s.state()
        ),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(&t.key, &good_claims(&t, &s, "s1", "one@example.com")),
    );
    let iss: String =
        url::form_urlencoded::byte_serialize(format!("{}/oidc", t.fake.base).as_bytes()).collect();
    let r = get(
        &t.app,
        &format!(
            "/auth/idp/callback?code={code}&state={}&iss={iss}",
            s.state()
        ),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    // client_secret_post when that is all the provider offers.
    let t = setup(&url).await;
    t.fake.st.lock().unwrap().post_only = true;
    let s = start(&t, "idp", None).await;
    let code = oidc_code(
        &t,
        &s,
        sign(&t.key, &good_claims(&t, &s, "s2", "two@example.com")),
    );
    let r = callback(&t, "idp", s.state(), &code, &s.cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        t.fake.st.lock().unwrap().token_forms.last().unwrap()["client_secret"],
        IDP_SECRET
    );

    // A token endpoint that redirects is not followed.
    let t = setup(&url).await;
    t.fake.st.lock().unwrap().gh_token_redirect = true;
    let r = github_signin(&t, 1, "one", gh_emails(&[("one@example.com", true, true)])).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);

    // A provider answer over the 1 MiB cap is refused.
    let t = setup(&url).await;
    t.fake.st.lock().unwrap().huge_user = true;
    let r = github_signin(&t, 1, "one", gh_emails(&[("one@example.com", true, true)])).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.pending_signups").await,
        0
    );
}

#[tokio::test]
async fn membership_is_checked_again_when_the_sign_up_is_submitted() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let s = start(&t, "github", None).await;
    let code = gh_code(
        &t,
        &s,
        95,
        "late",
        gh_emails(&[("late@example.com", true, true)]),
    );
    let signup = callback(&t, "github", s.state(), &code, &s.cookie)
        .await
        .cookie("cosmea_signup")
        .unwrap();
    // Meanwhile the operator removes the domain.
    let narrow = Opts {
        membership: r#"admin_emails = ["boss@example.com"]"#.into(),
        ..Opts::default()
    };
    let other = T {
        app: t.app_with(&narrow),
        ..clone_t(&t)
    };
    let (r, session) = sign_up_raw(&other, &signup, "late").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(r.body.contains("not admitted"));
    assert!(session.is_none());
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.accounts").await, 0);
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.pending_signups").await,
        0
    );
}

#[tokio::test]
async fn session_admin_and_runner_changes_need_csrf_and_answers_are_private() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let admin = github_signup(&t, 101, "boss", "boss@example.com").await;
    let m = me(&t, &admin).await;
    assert_eq!(m.json()["account"]["role"], "admin");
    assert_eq!(m.headers["cache-control"], "private, no-store");
    let csrf = get(&t.app, "/auth/session", Some(&admin)).await.json()["csrfToken"]
        .as_str()
        .unwrap()
        .to_string();
    let member = github_signup(&t, 102, "member", "member@example.com").await;
    let target = me(&t, &member).await.json()["account"]["uid"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("/v1/admin/accounts/{target}/suspend");
    let body = json!({ "until": "2999-01-01T00:00:00Z", "reason": "test" }).to_string();
    let base = vec![
        ("cookie", admin.clone()),
        ("origin", t.origin.clone()),
        ("content-type", "application/json".to_string()),
    ];
    let r = send(&t.app, "POST", &path, &base, Some(body.clone())).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json()["error"], "csrf check failed");
    let mut with = base.clone();
    with.push(("x-csrf-token", csrf.clone()));
    let r = send(&t.app, "POST", &path, &with, Some(body)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.headers["cache-control"], "private, no-store");
    // DELETE of a runner.
    let r = send(
        &t.app,
        "POST",
        "/v1/me/runners",
        &with,
        Some(json!({ "name": "gone" }).to_string()),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let token = r.json()["token"].as_str().unwrap().to_string();
    let runner = r.json()["runner"]["uid"].as_str().unwrap().to_string();
    let path = format!("/v1/me/runners/{runner}");
    let r = send(
        &t.app,
        "DELETE",
        &path,
        &[("cookie", admin.clone()), ("origin", t.origin.clone())],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(
        &t.app,
        "DELETE",
        &path,
        &[
            ("cookie", admin.clone()),
            ("origin", "https://evil.example".into()),
            ("x-csrf-token", csrf.clone()),
        ],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(
        &t.app,
        "DELETE",
        &path,
        &[
            ("cookie", admin.clone()),
            ("origin", t.origin.clone()),
            ("x-csrf-token", csrf.clone()),
        ],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    // Bearer answers keep their old headers.
    let mine = send(
        &t.app,
        "POST",
        "/v1/me/runners",
        &with,
        Some(json!({ "name": "kept" }).to_string()),
    )
    .await;
    let bearer = mine.json()["token"].as_str().unwrap().to_string();
    let r = send(
        &t.app,
        "GET",
        "/v1/me",
        &[("authorization", format!("Bearer {bearer}"))],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.headers.get("cache-control").is_none());
    let r = send(
        &t.app,
        "GET",
        "/v1/me",
        &[("authorization", format!("Bearer {token}"))],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn linking_by_the_operator_ends_the_accounts_sessions() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let session = github_signup(&t, 111, "mover", "mover@example.com").await;
    let uid: Uuid = me(&t, &session).await.json()["account"]["uid"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let mut c = t.db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = Ctx::read(&mut tx, "cli-test").await.unwrap();
    let issuer = format!("{}/oidc", t.fake.base);
    accounts::link(
        &t.db,
        &mut tx,
        &ctx,
        Actor::default(),
        uid,
        "idp",
        &issuer,
        "moved-sub",
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(me(&t, &session).await.status, StatusCode::UNAUTHORIZED);
    let link = audit_actions(&t.db).await.pop().unwrap();
    assert_eq!(link.0, "account.link");
    assert_eq!(
        link.1,
        json!({ "from": "github", "to": "idp", "sessions_ended": 1 })
    );
}

#[tokio::test]
async fn sign_ins_in_progress_are_capped_and_cleanup_is_throttled() {
    let Some(url) = pg_url() else { return };
    let t = setup_opts(
        &url,
        Opts {
            top: "max_pending_logins = 2".into(),
            ..Opts::default()
        },
    )
    .await;
    start(&t, "github", None).await;
    // An expired row planted after the first cleanup ran: a second start within the minute
    // does not scan again, so it stays.
    sqlx::query(&t.db.s(
        "INSERT INTO @@.pending_logins (state_hash, provider, pkce_verifier, return_to, expires_at)
         VALUES (sha256('planted'), 'github', repeat('v', 52), '/', clock_timestamp() - interval '1 minute')",
    ))
    .execute(&t.db.pool)
    .await
    .unwrap();
    start(&t, "github", None).await;
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.pending_logins WHERE expires_at <= clock_timestamp()"
        )
        .await,
        1
    );
    // Two live sign-ins: the third is refused until one finishes or expires.
    let r = get(&t.app, "/auth/github/start", None).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert!(r.body.contains("Too many sign-ins"));
}

#[tokio::test]
async fn the_rate_limit_counts_real_peer_addresses_and_trusted_forwarded_ones() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url).await;
    let serve = |top: &'static str| {
        let cfg = Config::from_sources(
            &env_for(&t.url, &t.schema),
            Some(
                &toml_for(
                    &t.fake.base,
                    &Opts {
                        top: top.into(),
                        ..Opts::default()
                    },
                )
                .replace("auth_rate_per_minute = 1000", ""),
            ),
            Some("t.toml"),
        )
        .unwrap();
        let app = app_on(&t.db, &cfg);
        let db = t.db.clone();
        async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let opts = barycenter::http::ServeOptions {
                header_read_timeout: Duration::from_secs(5),
                max_connections: 64,
                shutdown_grace: Duration::from_secs(1),
            };
            let _ = db;
            tokio::spawn(barycenter::http::serve(
                listener,
                app,
                opts,
                std::future::pending(),
                Arc::new(Readiness::new(true)),
            ));
            format!("http://{addr}")
        }
    };
    let client = reqwest::Client::new();
    let status = |base: String, xff: Option<&'static str>| {
        let client = client.clone();
        async move {
            let mut req = client.get(format!("{base}/auth/providers"));
            if let Some(x) = xff {
                req = req.header("x-forwarded-for", x);
            }
            req.send().await.unwrap().status().as_u16()
        }
    };
    // No trusted proxy: the TCP peer (127.0.0.1) is the client; X-Forwarded-For is ignored.
    let base = serve("auth_rate_per_minute = 2").await;
    assert_eq!(status(base.clone(), Some("198.51.100.1")).await, 200);
    assert_eq!(status(base.clone(), Some("198.51.100.2")).await, 200);
    assert_eq!(status(base.clone(), Some("198.51.100.3")).await, 429);
    // 127.0.0.1 trusted: each forwarded client has its own bucket.
    let base = serve("auth_rate_per_minute = 2\ntrusted_proxies = [\"127.0.0.1\"]").await;
    for _ in 0..2 {
        assert_eq!(status(base.clone(), Some("198.51.100.1:4000")).await, 200);
    }
    assert_eq!(status(base.clone(), Some("198.51.100.1")).await, 429);
    assert_eq!(status(base.clone(), Some("198.51.100.2")).await, 200);
    // The same IPv6 /64 shares a bucket.
    assert_eq!(status(base.clone(), Some("2001:db8:5:6::1")).await, 200);
    assert_eq!(status(base.clone(), Some("2001:db8:5:6::2")).await, 200);
    assert_eq!(status(base.clone(), Some("2001:db8:5:6::3")).await, 429);
}
