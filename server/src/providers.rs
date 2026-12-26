//! Identity providers: GitHub (OAuth 2 with PKCE, then `/user` and `/user/emails`) and
//! OpenID Connect (discovery, authorization code with PKCE, ID token checked against the
//! provider's keys). Both end in an [`Identity`]: a stable subject and the provider's
//! **verified** email addresses; nothing unverified leaves this module.
//!
//! ID token rules: signature by a key from the provider's JWKS (RS256 or ES256 only; `none`
//! and HMAC algorithms are refused before any key is looked at), `iss` equal to the configured
//! issuer, `aud` containing the client id (and `azp` equal to it when present or when there are
//! several audiences), `exp` not passed and `iat` not in the future (60 s leeway each way, by
//! the database clock), `iat` at most 10 minutes old, `nonce` equal to the one this sign-in
//! sent, `email_verified` exactly `true`, and `hd` equal to the configured one when set.
//!
//! Keys: the JWKS is fetched on first use and kept for an hour. A token whose key id is not in
//! the cached set makes one refresh (at most one such refresh per 30 s), so a provider's key
//! rotation is picked up without a restart.

use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, JwkSet, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use time::OffsetDateTime;
use url::Url;

use crate::config::{check_provider_url, Config, GithubConfig, OidcConfig, GITHUB_ID};
use crate::membership::normalize_email;
use crate::outbound::{describe, CallError, Http};
use crate::token::ct_eq;

/// How long discovery documents and key sets are kept.
pub const CACHE_FOR: Duration = Duration::from_secs(3600);
/// Least time between two key-set refreshes caused by an unknown key id.
pub const FORCED_REFRESH_EVERY: Duration = Duration::from_secs(30);
/// Clock leeway for `exp`, `iat` and `nbf`.
pub const LEEWAY_SECS: i64 = 60;
/// An ID token issued longer ago than this is refused.
pub const MAX_ID_TOKEN_AGE_SECS: i64 = 600;
/// Signing algorithms accepted for ID tokens.
pub const ALLOWED_ALGS: [Algorithm; 2] = [Algorithm::RS256, Algorithm::ES256];

/// What a provider vouches for after a successful sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub provider: String,
    /// GitHub: the numeric user id; OpenID Connect: `sub`.
    pub subject: String,
    /// Verified addresses only, normalised (lower case), the provider's primary first.
    pub emails: Vec<String>,
    /// The address `trust_email_for` may apply to: GitHub's primary verified address (None
    /// when the primary is not verified); OpenID Connect's verified `email`.
    pub primary: Option<String>,
    /// The provider instance (`accounts.provider_issuer`).
    pub issuer: String,
    /// A nickname to offer at sign-up (GitHub login, `preferred_username`), if it fits.
    pub suggested_nickname: Option<String>,
}

/// Why a sign-in failed after the browser came back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The provider's answer is not acceptable (bad ID token, wrong nonce, …). The text is for
    /// the log; the person sees a fixed message.
    Rejected(String),
    /// The provider has no verified email for this person (text for the log).
    Unverified(String),
    /// The provider could not be reached or answered badly.
    Upstream(String),
}

impl From<CallError> for Failure {
    fn from(e: CallError) -> Self {
        Failure::Upstream(e.0)
    }
}

/// PKCE (RFC 7636) S256 challenge of a verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// A nickname suggestion from a provider's user name: kept only when it already fits the
/// nickname rule.
fn suggestion(name: Option<&str>) -> Option<String> {
    let n = name?.trim();
    crate::accounts::check_nickname(n).ok()?;
    Some(n.to_string())
}

/// One configured provider.
pub enum Provider {
    Github(Box<GithubConfig>),
    Oidc(Box<OidcProvider>),
}

impl Provider {
    pub fn id(&self) -> &str {
        match self {
            Provider::Github(_) => GITHUB_ID,
            Provider::Oidc(o) => &o.cfg.id,
        }
    }

    pub fn display_name(&self) -> &str {
        match self {
            Provider::Github(_) => "GitHub",
            Provider::Oidc(o) => &o.cfg.display_name,
        }
    }

    /// What this provider's verified email is trusted for (`trust_email_for`).
    pub fn trust(&self) -> crate::config::Trust {
        match self {
            Provider::Github(g) => g.trust,
            Provider::Oidc(o) => o.cfg.trust,
        }
    }

    /// The provider instance stored with its accounts (`provider_issuer`).
    pub fn issuer(&self) -> String {
        match self {
            Provider::Github(g) => g.issuer(),
            Provider::Oidc(o) => o.cfg.issuer.clone(),
        }
    }

    pub fn is_oidc(&self) -> bool {
        matches!(self, Provider::Oidc(_))
    }

    /// The URL to send the browser to.
    pub async fn authorize_url(
        &self,
        http: &Http,
        redirect_uri: &str,
        state: &str,
        verifier: &str,
        nonce: Option<&str>,
    ) -> Result<Url, Failure> {
        let challenge = pkce_challenge(verifier);
        match self {
            Provider::Github(g) => {
                let mut u = g.authorize_url.clone();
                u.query_pairs_mut()
                    .append_pair("client_id", &g.client_id)
                    .append_pair("redirect_uri", redirect_uri)
                    .append_pair("scope", "read:user user:email")
                    .append_pair("state", state)
                    .append_pair("code_challenge", &challenge)
                    .append_pair("code_challenge_method", "S256");
                Ok(u)
            }
            Provider::Oidc(o) => {
                let d = o.discovery(http).await?;
                let mut u = d.authorization_endpoint.clone();
                {
                    let mut q = u.query_pairs_mut();
                    q.append_pair("response_type", "code")
                        .append_pair("client_id", &o.cfg.client_id)
                        .append_pair("redirect_uri", redirect_uri)
                        .append_pair("scope", "openid email profile")
                        .append_pair("state", state)
                        .append_pair("nonce", nonce.unwrap_or_default())
                        .append_pair("code_challenge", &challenge)
                        .append_pair("code_challenge_method", "S256");
                    if let Some(hd) = &o.cfg.hd {
                        q.append_pair("hd", hd);
                    }
                }
                Ok(u)
            }
        }
    }

    /// Exchange the code (with the PKCE verifier) and find out who signed in. `now` is the
    /// database clock (ID token times are checked against it).
    pub async fn identify(
        &self,
        http: &Http,
        code: &str,
        redirect_uri: &str,
        verifier: &str,
        nonce: Option<&str>,
        now: OffsetDateTime,
    ) -> Result<Identity, Failure> {
        match self {
            Provider::Github(g) => github_identity(http, g, code, redirect_uri, verifier).await,
            Provider::Oidc(o) => {
                let nonce = nonce.ok_or_else(|| Failure::Rejected("no nonce stored".into()))?;
                o.identify(http, code, redirect_uri, verifier, nonce, now)
                    .await
            }
        }
    }
}

/// Every provider the configuration enables (GitHub first).
pub fn from_config(cfg: &Config) -> Vec<Provider> {
    let mut out = Vec::new();
    if let Some(g) = &cfg.github {
        out.push(Provider::Github(Box::new(g.clone())));
    }
    for o in &cfg.oidc {
        out.push(Provider::Oidc(Box::new(OidcProvider::new(o.clone()))));
    }
    out
}

/// Parse a provider's JSON. The error names only its kind and position: serde's message can
/// quote a value from the answer, which may be a token.
fn json<T: for<'de> Deserialize<'de>>(what: &Url, body: &[u8]) -> Result<T, Failure> {
    serde_json::from_slice(body).map_err(|e| {
        Failure::Upstream(format!(
            "{}: unexpected answer ({:?} error at line {} column {})",
            describe(what),
            e.classify(),
            e.line(),
            e.column()
        ))
    })
}

#[derive(Deserialize)]
struct TokenAnswer {
    access_token: Option<String>,
    id_token: Option<String>,
    error: Option<String>,
}

/// A token endpoint's answer; its `error` code (never a description, which could echo input)
/// in the failure.
fn token_answer(
    url: &Url,
    status: reqwest::StatusCode,
    body: &[u8],
) -> Result<TokenAnswer, Failure> {
    let a: TokenAnswer = json(url, body)?;
    if let Some(e) = &a.error {
        let code: String = e
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(64)
            .collect();
        return Err(Failure::Rejected(format!(
            "{} refused the code: {code}",
            describe(url)
        )));
    }
    if !status.is_success() {
        return Err(Failure::Upstream(format!(
            "{} answered {status}",
            describe(url)
        )));
    }
    Ok(a)
}

async fn github_identity(
    http: &Http,
    g: &GithubConfig,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<Identity, Failure> {
    let (status, body) = http
        .post_form(
            &g.token_url,
            &[
                ("client_id", g.client_id.as_str()),
                ("client_secret", g.client_secret.expose()),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", verifier),
            ],
            None,
        )
        .await?;
    let access = token_answer(&g.token_url, status, &body)?
        .access_token
        .ok_or_else(|| Failure::Upstream("GitHub sent no access token".into()))?;
    let api = |path: &str| -> Result<Url, Failure> {
        let base = g.api_url.as_str().trim_end_matches('/');
        Url::parse(&format!("{base}{path}"))
            .map_err(|e| Failure::Upstream(format!("GitHub API URL: {e}")))
    };
    const ACCEPT_GH: &str = "application/vnd.github+json";
    #[derive(Deserialize)]
    struct User {
        id: u64,
        login: Option<String>,
    }
    #[derive(Deserialize)]
    struct Email {
        email: String,
        primary: Option<bool>,
        verified: Option<bool>,
    }
    let user_url = api("/user")?;
    let user: User = json(
        &user_url,
        &http.get(&user_url, ACCEPT_GH, Some(&access)).await?,
    )?;
    let emails_url = api("/user/emails")?;
    let list: Vec<Email> = json(
        &emails_url,
        &http.get(&emails_url, ACCEPT_GH, Some(&access)).await?,
    )?;
    let mut verified: Vec<(bool, String)> = list
        .into_iter()
        .filter(|e| e.verified == Some(true))
        .filter_map(|e| Some((e.primary == Some(true), normalize_email(&e.email).ok()?)))
        .collect();
    // Primary first, then GitHub's order.
    verified.sort_by_key(|(primary, _)| !*primary);
    let primary = verified.iter().find(|(p, _)| *p).map(|(_, e)| e.clone());
    let emails: Vec<String> = verified.into_iter().map(|(_, e)| e).collect();
    if emails.is_empty() {
        return Err(Failure::Unverified(
            "GitHub lists no verified email for this user".into(),
        ));
    }
    Ok(Identity {
        provider: GITHUB_ID.into(),
        subject: user.id.to_string(),
        emails,
        primary,
        issuer: g.issuer(),
        suggested_nickname: suggestion(user.login.as_deref()),
    })
}

#[derive(Debug, Clone)]
struct Discovery {
    authorization_endpoint: Url,
    token_endpoint: Url,
    jwks_uri: Url,
    /// `client_secret_basic` (the default) or `client_secret_post` only.
    basic_auth: bool,
}

#[derive(Default)]
struct Keys {
    set: Option<(Instant, JwkSet)>,
    last_forced: Option<Instant>,
}

/// A failed discovery is remembered this long, so a provider outage does not turn every
/// sign-in attempt into another outbound call.
pub const FAILED_DISCOVERY_FOR: Duration = Duration::from_secs(10);

/// An OpenID Connect provider with its cached discovery document and keys.
pub struct OidcProvider {
    pub cfg: OidcConfig,
    /// Locks are held only to read or store, never across a provider call.
    discovery: Mutex<Option<(Instant, Result<Discovery, String>)>>,
    keys: Mutex<Keys>,
    /// Key-set downloads so far (tests check the refresh rule with it).
    pub jwks_fetches: std::sync::atomic::AtomicU64,
}

/// The claims `verify` reads. The time claims are typed integers on purpose: a token whose
/// `exp`, `iat` or `nbf` has another JSON type (a string, a float, null, an object) fails to
/// deserialize and is refused, whatever the JWT library makes of it.
#[derive(Debug, Deserialize)]
struct IdClaims {
    /// Read only for its type: OpenID Connect makes `iss` a single string, and the library
    /// alone would accept an array holding the configured issuer. Its value is checked by the
    /// library against the configured issuer.
    #[allow(dead_code)]
    iss: String,
    sub: String,
    aud: Value,
    exp: i64,
    iat: i64,
    /// Optional, but when present it must be an integer: an explicit `null` is refused too.
    #[serde(default, deserialize_with = "present_i64")]
    nbf: Option<i64>,
    nonce: Option<String>,
    azp: Option<String>,
    email: Option<String>,
    #[serde(default)]
    email_verified: Value,
    hd: Option<String>,
    preferred_username: Option<String>,
}

/// An optional integer claim that, when the key is there, must hold an integer (not null).
fn present_i64<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    i64::deserialize(d).map(Some)
}

/// The ID token's signature, algorithm, issuer and audience, and the claims as `IdClaims`.
/// Times are not checked here: `verify` checks them against the database clock.
fn decode_id_claims(
    id_token: &str,
    key: &DecodingKey,
    alg: Algorithm,
    issuer: &str,
    client_id: &str,
) -> Result<IdClaims, Failure> {
    // Installed once at start-up (`SignIn::from_config`); without it, nothing is accepted.
    if !crate::jwt_ring::installed() {
        return Err(Failure::Upstream(
            "the JWT verifier is not installed".into(),
        ));
    }
    let mut v = Validation::new(alg);
    v.validate_exp = false;
    v.validate_nbf = false;
    v.leeway = 0;
    // Every claim `verify` relies on must be present and of the right type; `iat` and `nbf`
    // (which the library does not know as required) are enforced by `IdClaims`' types.
    v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    v.set_issuer(&[issuer]);
    v.set_audience(&[client_id]);
    // A fixed text per kind: some error kinds carry claim values or token parts.
    jsonwebtoken::decode::<IdClaims>(id_token, key, &v)
        .map(|data| data.claims)
        .map_err(|e| {
            use jsonwebtoken::errors::ErrorKind as K;
            let why = match e.kind() {
                K::InvalidSignature => "bad signature",
                K::InvalidIssuer => "wrong issuer",
                K::InvalidAudience => "wrong audience",
                // `Json`: the payload does not fit `IdClaims` (or is not JSON at all).
                K::MissingRequiredClaim(_) | K::InvalidClaimFormat(_) | K::Json(_) => {
                    "a claim is missing or has the wrong type"
                }
                K::InvalidAlgorithm | K::InvalidAlgorithmName => "algorithm not allowed",
                K::InvalidToken | K::Base64(_) | K::Utf8(_) => "malformed",
                _ => "not valid",
            };
            Failure::Rejected(format!("the ID token was refused: {why}"))
        })
}

impl OidcProvider {
    pub fn new(cfg: OidcConfig) -> OidcProvider {
        OidcProvider {
            cfg,
            discovery: Mutex::new(None),
            keys: Mutex::new(Keys::default()),
            jwks_fetches: std::sync::atomic::AtomicU64::new(0),
        }
    }

    async fn discovery(&self, http: &Http) -> Result<Discovery, Failure> {
        {
            let cache = self.discovery.lock().unwrap_or_else(|e| e.into_inner());
            match cache.as_ref() {
                Some((at, Ok(d))) if at.elapsed() < CACHE_FOR => return Ok(d.clone()),
                Some((at, Err(m))) if at.elapsed() < FAILED_DISCOVERY_FOR => {
                    return Err(Failure::Upstream(format!("{m} (remembered)")))
                }
                _ => {}
            }
        }
        // Fetched without the lock: two sign-ins at once may both fetch; that is fine.
        let r = self.fetch_discovery(http).await;
        let stored = match &r {
            Ok(d) => Ok(d.clone()),
            Err(Failure::Upstream(m) | Failure::Rejected(m) | Failure::Unverified(m)) => {
                Err(m.clone())
            }
        };
        *self.discovery.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), stored));
        r
    }

    async fn fetch_discovery(&self, http: &Http) -> Result<Discovery, Failure> {
        let url = Url::parse(&format!(
            "{}/.well-known/openid-configuration",
            self.cfg.issuer.trim_end_matches('/')
        ))
        .map_err(|e| Failure::Upstream(format!("issuer URL: {e}")))?;
        #[derive(Deserialize)]
        struct Doc {
            issuer: String,
            authorization_endpoint: String,
            token_endpoint: String,
            jwks_uri: String,
            token_endpoint_auth_methods_supported: Option<Vec<String>>,
        }
        let doc: Doc = json(&url, &http.get(&url, "application/json", None).await?)?;
        // OpenID Connect Discovery 4.3: the document's issuer is exactly the configured one.
        if doc.issuer != self.cfg.issuer {
            return Err(Failure::Upstream(format!(
                "{}: the discovery document names another issuer",
                describe(&url)
            )));
        }
        let endpoint = |raw: &str, what: &str| {
            discovered_endpoint(&self.cfg.issuer, raw, &format!("{} {what}", self.cfg.id))
                .map_err(Failure::Upstream)
        };
        let methods = doc
            .token_endpoint_auth_methods_supported
            .unwrap_or_default();
        let basic_auth = methods.is_empty() || methods.iter().any(|m| m == "client_secret_basic");
        if !basic_auth && !methods.iter().any(|m| m == "client_secret_post") {
            return Err(Failure::Upstream(format!(
                "{}: supports neither client_secret_basic nor client_secret_post",
                self.cfg.id
            )));
        }
        Ok(Discovery {
            authorization_endpoint: endpoint(
                &doc.authorization_endpoint,
                "authorization_endpoint",
            )?,
            token_endpoint: endpoint(&doc.token_endpoint, "token_endpoint")?,
            jwks_uri: endpoint(&doc.jwks_uri, "jwks_uri")?,
            basic_auth,
        })
    }

    async fn fetch_keys(&self, http: &Http, d: &Discovery) -> Result<JwkSet, Failure> {
        self.jwks_fetches
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        json(
            &d.jwks_uri,
            &http.get(&d.jwks_uri, "application/json", None).await?,
        )
    }

    /// The key for `kid` / `alg`: from the cache, else after one refresh (see the module
    /// notes for when a refresh is allowed). The lock is never held across a download.
    async fn key_for(
        &self,
        http: &Http,
        d: &Discovery,
        kid: Option<&str>,
        alg: Algorithm,
    ) -> Result<DecodingKey, Failure> {
        let lock = || self.keys.lock().unwrap_or_else(|e| e.into_inner());
        let cached = {
            let keys = lock();
            keys.set
                .as_ref()
                .filter(|(at, _)| at.elapsed() < CACHE_FOR)
                .map(|(_, set)| set.clone())
        };
        let fresh = cached.is_some();
        let set = match cached {
            Some(set) => set,
            None => {
                let set = self.fetch_keys(http, d).await?;
                lock().set = Some((Instant::now(), set.clone()));
                set
            }
        };
        if let Some(k) = pick_key(&set, kid, alg)? {
            return Ok(k);
        }
        // Decide (and record) a forced refresh under the lock, download without it.
        let may_refresh = fresh && {
            let mut keys = lock();
            let ok = keys
                .last_forced
                .is_none_or(|t| t.elapsed() >= FORCED_REFRESH_EVERY);
            if ok {
                keys.last_forced = Some(Instant::now());
            }
            ok
        };
        if may_refresh {
            let set = self.fetch_keys(http, d).await?;
            lock().set = Some((Instant::now(), set.clone()));
            if let Some(k) = pick_key(&set, kid, alg)? {
                return Ok(k);
            }
        }
        Err(Failure::Rejected(
            "the ID token's key is not in the provider's key set".into(),
        ))
    }

    async fn identify(
        &self,
        http: &Http,
        code: &str,
        redirect_uri: &str,
        verifier: &str,
        nonce: &str,
        now: OffsetDateTime,
    ) -> Result<Identity, Failure> {
        let d = self.discovery(http).await?;
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
        ];
        let basic = if d.basic_auth {
            Some((self.cfg.client_id.as_str(), &self.cfg.client_secret))
        } else {
            form.push(("client_id", &self.cfg.client_id));
            form.push(("client_secret", self.cfg.client_secret.expose()));
            None
        };
        let (status, body) = http.post_form(&d.token_endpoint, &form, basic).await?;
        let id_token = token_answer(&d.token_endpoint, status, &body)?
            .id_token
            .ok_or_else(|| Failure::Upstream("the token answer has no id_token".into()))?;
        let claims = self.verify(http, &d, &id_token, nonce, now).await?;
        let email = claims
            .email
            .as_deref()
            .ok_or_else(|| Failure::Unverified("the ID token carries no email".into()))?;
        let email = normalize_email(email)
            .map_err(|e| Failure::Rejected(format!("the ID token's email: {e}")))?;
        Ok(Identity {
            provider: self.cfg.id.clone(),
            subject: claims.sub,
            emails: vec![email.clone()],
            primary: Some(email),
            issuer: self.cfg.issuer.clone(),
            suggested_nickname: suggestion(claims.preferred_username.as_deref()),
        })
    }

    /// Check an ID token fully (see the module notes).
    async fn verify(
        &self,
        http: &Http,
        d: &Discovery,
        id_token: &str,
        nonce: &str,
        now: OffsetDateTime,
    ) -> Result<IdClaims, Failure> {
        let reject = |m: &str| Failure::Rejected(m.to_string());
        // Fails for `alg: none` (not an algorithm jsonwebtoken knows) and malformed tokens.
        let header = jsonwebtoken::decode_header(id_token)
            .map_err(|_| reject("the ID token is malformed"))?;
        if !ALLOWED_ALGS.contains(&header.alg) {
            return Err(reject(&format!(
                "the ID token is signed with {:?}; only RS256 and ES256 are accepted",
                header.alg
            )));
        }
        let key = self
            .key_for(http, d, header.kid.as_deref(), header.alg)
            .await?;
        // Times are checked below against the database clock.
        let c = decode_id_claims(
            id_token,
            &key,
            header.alg,
            &self.cfg.issuer,
            &self.cfg.client_id,
        )?;
        check_times(&c, now.unix_timestamp()).map_err(reject)?;
        let several_audiences = c.aud.as_array().is_some_and(|a| a.len() > 1);
        match c.azp.as_deref() {
            Some(azp) if azp != self.cfg.client_id => {
                return Err(reject("the ID token was issued to another client (azp)"))
            }
            None if several_audiences => {
                return Err(reject("the ID token has several audiences and no azp"))
            }
            _ => {}
        }
        let sent = c.nonce.as_deref().unwrap_or("");
        if !ct_eq(sent.as_bytes(), nonce.as_bytes()) {
            return Err(reject("the ID token's nonce does not match this sign-in"));
        }
        if c.email_verified != Value::Bool(true) {
            return Err(Failure::Unverified(
                "the ID token's email_verified is not true".into(),
            ));
        }
        if let Some(want) = &self.cfg.hd {
            if c.hd.as_deref().map(str::to_ascii_lowercase).as_deref() != Some(want.as_str()) {
                return Err(reject(
                    "the ID token's hosted domain (hd) is not the configured one",
                ));
            }
        }
        if c.sub.is_empty() || c.sub.len() > 255 {
            return Err(reject("the ID token's subject is empty or too long"));
        }
        Ok(c)
    }
}

/// The ID token's `exp`, `iat` and `nbf` against `now` (Unix seconds), with `LEEWAY_SECS` of
/// clock skew. Saturating arithmetic: claims at the ends of the i64 range are judged, never
/// overflowed.
fn check_times(c: &IdClaims, now: i64) -> Result<(), &'static str> {
    if c.exp.saturating_add(LEEWAY_SECS) <= now {
        return Err("the ID token has expired");
    }
    if c.iat > now.saturating_add(LEEWAY_SECS) || c.iat < now.saturating_sub(MAX_ID_TOKEN_AGE_SECS)
    {
        return Err("the ID token's issue time is too far from now");
    }
    if c.nbf
        .is_some_and(|nbf| nbf > now.saturating_add(LEEWAY_SECS))
    {
        return Err("the ID token is not valid yet");
    }
    Ok(())
}

/// An endpoint named by a discovery document: https, or plain http only when the issuer
/// itself is a plain-http loopback (tests, a provider on this computer). An https issuer
/// cannot point Barycenter at an http endpoint, loopback or not.
pub fn discovered_endpoint(issuer: &str, raw: &str, what: &str) -> Result<Url, String> {
    let u = check_provider_url(raw, what)?;
    if u.scheme() != "https" && issuer.starts_with("https://") {
        return Err(format!("{what} must be https, as the issuer is"));
    }
    Ok(u)
}

/// The JWK for `kid` (or the only usable key when the token names none) that fits `alg`.
fn pick_key(
    set: &JwkSet,
    kid: Option<&str>,
    alg: Algorithm,
) -> Result<Option<DecodingKey>, Failure> {
    let fits = |k: &&jsonwebtoken::jwk::Jwk| {
        let family_ok = match (&k.algorithm, alg) {
            (AlgorithmParameters::RSA(_), Algorithm::RS256) => true,
            (AlgorithmParameters::EllipticCurve(p), Algorithm::ES256) => {
                p.curve == EllipticCurve::P256
            }
            _ => false,
        };
        let alg_ok = k
            .common
            .key_algorithm
            .is_none_or(|ka| format!("{ka:?}") == format!("{alg:?}"));
        let use_ok = k
            .common
            .public_key_use
            .as_ref()
            .is_none_or(|u| *u == PublicKeyUse::Signature);
        family_ok && alg_ok && use_ok
    };
    let candidates: Vec<&jsonwebtoken::jwk::Jwk> = set
        .keys
        .iter()
        .filter(|k| match kid {
            Some(kid) => k.common.key_id.as_deref() == Some(kid),
            None => true,
        })
        .filter(fits)
        .collect();
    let k = match (kid, candidates.as_slice()) {
        (_, []) => return Ok(None),
        (Some(_), [k, ..]) => *k,
        (None, [k]) => *k,
        (None, _) => {
            return Err(Failure::Rejected(
                "the ID token names no key and the provider has several".into(),
            ))
        }
    };
    DecodingKey::from_jwk(k)
        .map(Some)
        .map_err(|_| Failure::Upstream("the provider's key set holds an unusable key".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ES256 ID token over `claims`, and the key that verifies it.
    fn es256_token(claims: &Value) -> (String, DecodingKey) {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let p = kp.public_key().as_ref();
        let key = DecodingKey::from_ec_components(
            &URL_SAFE_NO_PAD.encode(&p[1..33]),
            &URL_SAFE_NO_PAD.encode(&p[33..65]),
        )
        .unwrap();
        let signed = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"ES256","typ":"JWT"}"#),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let sig = kp.sign(&rng, signed.as_bytes()).unwrap();
        (
            format!("{signed}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref())),
            key,
        )
    }

    #[test]
    fn id_tokens_with_mistyped_time_claims_are_refused_with_a_clear_reason() {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let good = serde_json::json!({
            "iss": "https://idp.example", "aud": "client", "sub": "s1",
            "iat": now, "exp": now + 300,
        });
        let decode = |c: &Value| decode_es256(c);
        let c = decode(&good).expect("a well-typed token decodes");
        assert_eq!((c.exp, c.iat, c.nbf), (now + 300, now, None));
        let mut with_nbf = good.clone();
        with_nbf["nbf"] = serde_json::json!(now);
        assert_eq!(decode(&with_nbf).unwrap().nbf, Some(now));

        // Of these, jsonwebtoken 10.3 by itself counts only a float `exp` as present (a
        // string, null, object or negative `exp` is a missing required claim to it), and with
        // its own time checks off it would let that float through. In practice `IdClaims`
        // refuses first: the library deserialises the claims type before it validates, and
        // `IdClaims`' integer types refuse every one of these.
        let want = "the ID token was refused: a claim is missing or has the wrong type";
        let cases = [
            ("exp", Some(serde_json::json!((now + 300).to_string()))),
            ("exp", Some(Value::Null)),
            ("exp", Some(serde_json::json!((now + 300) as f64 + 0.5))),
            ("exp", Some(serde_json::json!({ "at": now + 300 }))),
            ("exp", None),
            ("nbf", Some(serde_json::json!((now + 600).to_string()))),
            ("nbf", Some(Value::Null)),
            ("nbf", Some(serde_json::json!({ "at": now + 600 }))),
            ("nbf", Some(serde_json::json!(now as f64 + 0.5))),
            ("iat", Some(serde_json::json!(now.to_string()))),
            ("iat", Some(Value::Null)),
            ("iat", Some(serde_json::json!(now as f64 + 0.5))),
            ("iat", Some(serde_json::json!({ "at": now }))),
            ("iat", None),
            // OpenID Connect: `iss` is one string, even an array holding the right issuer.
            ("iss", Some(serde_json::json!(["https://idp.example"]))),
        ];
        for (claim, value) in cases {
            let mut c = good.clone();
            match &value {
                Some(v) => c[claim] = v.clone(),
                None => drop(c.as_object_mut().unwrap().remove(claim)),
            }
            match decode(&c) {
                Err(Failure::Rejected(m)) => assert_eq!(m, want, "{claim} = {value:?}"),
                Err(e) => panic!("{claim} = {value:?}: {e:?}"),
                Ok(_) => panic!("{claim} = {value:?}: accepted"),
            }
        }
    }

    /// Decode an ES256 token over `claims` for issuer `https://idp.example`, client `client`.
    fn decode_es256(claims: &Value) -> Result<IdClaims, Failure> {
        assert!(crate::jwt_ring::install());
        let (token, key) = es256_token(claims);
        decode_id_claims(
            &token,
            &key,
            Algorithm::ES256,
            "https://idp.example",
            "client",
        )
    }

    #[test]
    fn time_claims_at_the_ends_of_the_range_are_judged_without_overflow() {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let claims = |exp: i64, iat: i64, nbf: Option<i64>| {
            let mut c = serde_json::json!({
                "iss": "https://idp.example", "aud": "client", "sub": "s1",
                "iat": iat, "exp": exp,
            });
            if let Some(nbf) = nbf {
                c["nbf"] = serde_json::json!(nbf);
            }
            // Straight into `IdClaims`: the library refuses a negative `exp` itself.
            serde_json::from_value::<IdClaims>(c).expect("well-typed claims")
        };
        assert_eq!(check_times(&claims(now + 300, now, Some(now)), now), Ok(()));
        // An `exp` at i64::MAX is far in the future: not expired. Through the library too.
        assert_eq!(check_times(&claims(i64::MAX, now, None), now), Ok(()));
        let through = decode_es256(&serde_json::json!({
            "iss": "https://idp.example", "aud": "client", "sub": "s1",
            "iat": now, "exp": i64::MAX, "nbf": i64::MAX,
        }))
        .expect("decodes");
        assert_eq!(
            check_times(&through, now),
            Err("the ID token is not valid yet")
        );
        assert_eq!(
            check_times(&claims(i64::MIN, now, None), now),
            Err("the ID token has expired")
        );
        assert_eq!(
            check_times(&claims(now + 300, now, Some(i64::MAX)), now),
            Err("the ID token is not valid yet")
        );
        assert_eq!(
            check_times(&claims(now + 300, now, Some(i64::MIN)), now),
            Ok(())
        );
        for iat in [i64::MIN, i64::MAX] {
            assert_eq!(
                check_times(&claims(now + 300, iat, None), now),
                Err("the ID token's issue time is too far from now"),
                "iat = {iat}"
            );
        }
        // A clock at the ends of the range does not overflow either.
        for clock in [i64::MIN, i64::MAX] {
            let _ = check_times(&claims(i64::MAX, now, Some(i64::MAX)), clock);
            let _ = check_times(&claims(i64::MIN, i64::MIN, Some(i64::MIN)), clock);
        }
    }

    #[test]
    fn the_pkce_challenge_is_rfc_7636_s256() {
        // RFC 7636 appendix B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn discovered_endpoints_follow_the_issuers_scheme() {
        let https = "https://idp.example.com";
        assert!(discovered_endpoint(https, "https://idp.example.com/token", "t").is_ok());
        assert!(discovered_endpoint(https, "http://127.0.0.1:9000/token", "t").is_err());
        assert!(discovered_endpoint(https, "http://idp.example.com/token", "t").is_err());
        let local = "http://127.0.0.1:9000/oidc";
        assert!(discovered_endpoint(local, "http://127.0.0.1:9000/token", "t").is_ok());
        assert!(discovered_endpoint(local, "http://idp.example.com/token", "t").is_err());
    }

    #[test]
    fn suggestions_must_already_be_valid_nicknames() {
        assert_eq!(suggestion(Some("octo-cat")).as_deref(), Some("octo-cat"));
        assert_eq!(suggestion(Some("o")), None);
        assert_eq!(suggestion(Some("some one")), None);
        assert_eq!(suggestion(None), None);
    }
}
