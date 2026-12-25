//! `cosmea login`, `whoami` and `logout`.
//!
//! Login is the device flow (RFC 8628): ask the server for a code, show it with the address to
//! open (and try to open a browser there), then poll every `interval` seconds until the person
//! approves or denies in the browser; `slow_down` adds 5 s to the interval. The token that comes
//! back is stored in the system's secure store or the credentials file and never printed.

use std::io::Write;
use std::time::Duration;

use serde_json::{json, Value};

use crate::api::{explain, Api, CLIENT_NAME, VERSION};
use crate::credentials::{by_hand, copy_left, Entry, Removed, Store};
use crate::token_store::Mode;
use crate::Token;

/// RFC 8628 section 3.4.
pub const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// Added to the interval on `slow_down` (RFC 8628 section 3.5).
pub const SLOW_DOWN_STEP: u64 = 5;

/// What the server handed out for one login (the device code is the CLI's secret: no Debug).
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    pub interval: u64,
}

/// Shows the person where to go. `open` gets the address with the code filled in (the person
/// still approves there); it returns whether a browser was started.
pub trait Prompt {
    fn open(&mut self, url: &str, user_code: &str) -> bool;
}

/// The real one: `open` (macOS), `xdg-open` (Linux and others), `start` (Windows); or nothing
/// with `--no-browser`.
pub struct SystemBrowser {
    pub enabled: bool,
}

impl Prompt for SystemBrowser {
    fn open(&mut self, url: &str, _: &str) -> bool {
        if !self.enabled {
            return false;
        }
        let mut cmd = if cfg!(target_os = "macos") {
            let mut c = std::process::Command::new("open");
            c.arg(url);
            c
        } else if cfg!(windows) {
            // No shell: `cmd /C start` would read `&` and the like in the URL as commands.
            let mut c = std::process::Command::new("rundll32");
            c.args(["url.dll,FileProtocolHandler", url]);
            c
        } else {
            let mut c = std::process::Command::new("xdg-open");
            c.arg(url);
            c
        };
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// Longest a login may wait, whatever the server says (RFC 8628 suggests minutes).
pub const MAX_EXPIRES_IN: u64 = 1800;
/// Longest wait between two polls, whatever the server says.
pub const MAX_INTERVAL: u64 = 60;
/// Network errors in a row while polling before the login gives up.
pub const MAX_POLL_ERRORS: u32 = 5;

/// `s` without control characters (C0, DEL, C1) and without the bidirectional marks,
/// embeddings, overrides and isolates (U+061C, U+200E, U+200F, U+202A-U+202E, U+2066-U+2069):
/// what a server sends is printed to a terminal, where such characters could move the cursor,
/// rewrite earlier lines or show a line in another order than it is read. Other format
/// characters (zero-width joiners, which some scripts need) are kept.
pub fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
        .collect()
}

/// Whether the browser may be sent to `url`: it parses, is http or https, and has the same
/// origin as the server the user named. Anything else is only printed.
pub fn safe_to_open(url: &str, server: &str) -> bool {
    match url::Url::parse(url) {
        Ok(u) => {
            matches!(u.scheme(), "http" | "https") && u.origin().ascii_serialization() == server
        }
        Err(_) => false,
    }
}

/// The result of a login (no token: it is where [`Mode`] put it).
#[derive(Debug, Clone)]
pub struct LoggedIn {
    pub server: String,
    pub account: String,
    pub runner: String,
    pub token_prefix: Option<String>,
}

fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str, String> {
    v[k].as_str()
        .ok_or_else(|| format!("the server's answer has no {k}"))
}

/// Ask for a device code.
pub async fn start(api: &Api, name: &str) -> Result<DeviceCode, String> {
    let r = api
        .post_json(
            "/auth/device/code",
            &json!({ "runner_name": name, "client_name": CLIENT_NAME, "client_version": VERSION }),
        )
        .await?;
    if !r.status.is_success() {
        return Err(format!(
            "the server refused to start a login: {}",
            explain(&r)
        ));
    }
    let b = &r.body;
    Ok(DeviceCode {
        device_code: field(b, "device_code")?.to_string(),
        user_code: clean(field(b, "user_code")?),
        verification_uri: clean(field(b, "verification_uri")?),
        verification_uri_complete: b["verification_uri_complete"].as_str().map(clean),
        expires_in: b["expires_in"]
            .as_u64()
            .unwrap_or(600)
            .clamp(1, MAX_EXPIRES_IN),
        interval: b["interval"].as_u64().unwrap_or(5).clamp(1, MAX_INTERVAL),
    })
}

/// Poll until approved, denied or expired; `sleep` waits (tests may pass a shorter one; it is
/// given the interval the server asked for).
pub async fn wait<F, Fut>(api: &Api, d: &DeviceCode, mut sleep: F) -> Result<Value, String>
where
    F: FnMut(Duration) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut interval = d.interval.clamp(1, MAX_INTERVAL);
    let deadline = std::time::Instant::now()
        + Duration::from_secs(d.expires_in.min(MAX_EXPIRES_IN).saturating_add(30));
    let mut errors = 0;
    loop {
        if std::time::Instant::now() > deadline {
            return Err(
                "the login expired before it was approved: run `cosmea login` again".into(),
            );
        }
        sleep(Duration::from_secs(interval)).await;
        let r = match api
            .post_json(
                "/auth/device/token",
                &json!({ "device_code": d.device_code, "grant_type": GRANT_TYPE }),
            )
            .await
        {
            Ok(r) => {
                errors = 0;
                r
            }
            // A dropped connection or a timeout: try again at the next interval.
            Err(e) => {
                errors += 1;
                if errors >= MAX_POLL_ERRORS {
                    return Err(format!("{e} ({errors} times in a row)"));
                }
                continue;
            }
        };
        if r.status.is_success() {
            return Ok(r.body);
        }
        match r.error() {
            "authorization_pending" => {}
            "slow_down" => {
                let asked = r.body["interval"].as_u64().unwrap_or(0);
                let waited = r.retry_after.unwrap_or(0);
                interval = interval
                    .saturating_add(SLOW_DOWN_STEP)
                    .max(asked)
                    .max(waited)
                    .min(MAX_INTERVAL);
            }
            "access_denied" => {
                return Err(match r.description() {
                    Some(d) => format!("the login was not approved: {}", clean(d)),
                    None => "the login was denied in the browser".into(),
                })
            }
            "expired_token" => {
                return Err(
                    "the login expired before it was approved: run `cosmea login` again".into(),
                )
            }
            _ => return Err(format!("the login failed: {}", explain(&r))),
        }
    }
}

/// [`login_with`], with the token in the credentials file.
pub async fn login<F, Fut>(
    server: &str,
    name: &str,
    store: &Store,
    prompt: &mut dyn Prompt,
    out: &mut dyn Write,
    sleep: F,
) -> Result<LoggedIn, String>
where
    F: FnMut(Duration) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    login_with(server, name, store, Mode::File, prompt, out, sleep).await
}

/// The whole login: code, prompt, polling, then the token into `store` under `server`, in the
/// place `mode` says.
pub async fn login_with<F, Fut>(
    server: &str,
    name: &str,
    store: &Store,
    mode: Mode,
    prompt: &mut dyn Prompt,
    out: &mut dyn Write,
    sleep: F,
) -> Result<LoggedIn, String>
where
    F: FnMut(Duration) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // Fail on a bad credentials file, or on a secure store that is wanted and does not
    // answer, before asking anyone to approve anything.
    store.load()?;
    store.ready_for(server, mode)?;
    let api = Api::new(server)?;
    let d = start(&api, name).await?;
    let w = |out: &mut dyn Write, s: String| {
        let _ = writeln!(out, "{s}");
        let _ = out.flush();
    };
    w(
        out,
        format!("Signing in this computer as \"{name}\" to {server}."),
    );
    w(
        out,
        format!(
            "Open {} and enter this code:\n\n    {}\n",
            d.verification_uri, d.user_code
        ),
    );
    let link = d
        .verification_uri_complete
        .clone()
        .unwrap_or_else(|| d.verification_uri.clone());
    if safe_to_open(&link, server) && prompt.open(&link, &d.user_code) {
        w(
            out,
            "A browser window was opened; check that it shows the same code.".into(),
        );
    }
    w(
        out,
        format!(
            "Waiting for approval (the code expires in {} minutes)...",
            d.expires_in.div_ceil(60)
        ),
    );
    let ok = wait(&api, &d, sleep).await?;
    let token = Token::new(field(&ok, "access_token")?);
    let entry = Entry {
        runner: clean(ok["runner"]["name"].as_str().unwrap_or(name)),
        runner_uid: ok["runner"]["uid"]
            .as_str()
            .filter(|u| is_uuid(u))
            .unwrap_or("")
            .to_string(),
        account: clean(ok["account"]["nickname"].as_str().unwrap_or("")),
        token,
    };
    let done = LoggedIn {
        server: server.to_string(),
        account: entry.account.clone(),
        runner: entry.runner.clone(),
        token_prefix: entry.token.prefix().map(str::to_string),
    };
    let (token, uid) = (entry.token.clone(), entry.runner_uid.clone());
    let kept = match store.keep(server, entry, mode) {
        Ok(k) => k,
        Err(e) => {
            // Every login makes a new computer on the server; nothing here can use this one.
            let gone = !uid.is_empty()
                && api
                    .delete_authed(&format!("/v1/me/runners/{uid}"), &token)
                    .await
                    .is_ok_and(|r| r.status.is_success());
            return Err(if gone {
                format!(
                    "{e}. The new computer \"{}\" was removed from the server again",
                    done.runner
                )
            } else {
                format!(
                    "{e}. The server has already registered the new computer \"{}\": remove it at {server}/account/computers",
                    done.runner
                )
            });
        }
    };
    let place = match (kept.store, kept.failed) {
        (Some(name), _) => format!("the {name}"),
        (None, Some((name, why))) => format!(
            "{} (the {name} was not used: {why})",
            store.path().display()
        ),
        (None, None) if mode == Mode::Auto => format!(
            "{} (there is no secure store here that cosmea can use)",
            store.path().display()
        ),
        (None, None) => store.path().display().to_string(),
    };
    w(
        out,
        format!(
            "Signed in as {} on computer \"{}\". The token is in {place}.",
            done.account, done.runner,
        ),
    );
    if kept.copy_left {
        w(out, format!("{}.", copy_left(store.store_name(), server)));
    }
    if kept.left_behind {
        w(
            out,
            format!(
                "The token of the earlier sign-in is still in the {}. {}.",
                store.store_name(),
                by_hand(server)
            ),
        );
    }
    Ok(done)
}

/// Where the token for `server` is, as `whoami` prints it.
pub fn token_line(server: &str, store: &Store) -> Result<String, String> {
    let (_, saved) = store.find(Some(server))?;
    Ok(format!("token: {}", store.place_of(&saved)))
}

/// `GET /v1/me` with the stored token.
pub async fn whoami(server: Option<&str>, store: &Store) -> Result<(String, Value), String> {
    let (server, e) = store.pick(server)?;
    let api = Api::new(&server)?;
    let r = api.get_authed("/v1/me", &e.token).await?;
    if r.status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(format!(
            "{server} no longer accepts this computer's token (revoked or replaced): run `cosmea login --server {server}`"
        ));
    }
    if !r.status.is_success() {
        return Err(format!("{server}: {}", explain(&r)));
    }
    Ok((server, r.body))
}

/// What `logout` did.
#[derive(Debug, PartialEq, Eq)]
pub enum LoggedOut {
    /// The runner was revoked on the server and the local entry removed.
    Revoked { server: String, runner: String },
    /// The server no longer accepted the token; only the local entry was removed.
    AlreadyInvalid { server: String },
    /// `--local`: only the local entry was removed.
    LocalOnly { server: String },
}

/// Revoke this computer's runner on the server (`DELETE /v1/me/runners/{uid}`, the uid from
/// `/v1/me`), then forget the token. With `local_only`, only forget it. The second value is a
/// note for the person: that the secure store may still have a copy of the token.
pub async fn logout(
    server: Option<&str>,
    store: &Store,
    local_only: bool,
) -> Result<(LoggedOut, Option<String>), String> {
    let forget = |server: &str| -> Result<Option<String>, String> {
        Ok(match store.remove(server)? {
            Removed::Nothing | Removed::Entry => None,
            Removed::EntryCopyUnknown => {
                Some(format!("{}.", copy_left(store.store_name(), server)))
            }
        })
    };
    if local_only {
        // Needs no token, so it works when the secure store cannot be read.
        let (server, _) = store.find(server)?;
        let note = forget(&server)?;
        return Ok((LoggedOut::LocalOnly { server }, note));
    }
    let (server, _) = store.find(server)?;
    let (server, e) = store.pick(Some(&server)).map_err(|e| {
        format!("{e} (nothing removed; use --local to forget the sign-in here anyway)")
    })?;
    let api = Api::new(&server)?;
    let me = api.get_authed("/v1/me", &e.token).await?;
    if me.status == reqwest::StatusCode::UNAUTHORIZED {
        let note = forget(&server)
            .map_err(|e| format!("{server} no longer accepts this computer's token; {e}"))?;
        return Ok((LoggedOut::AlreadyInvalid { server }, note));
    }
    if !me.status.is_success() {
        return Err(format!(
            "{server}: {} (nothing removed; use --local to forget the token anyway)",
            explain(&me)
        ));
    }
    let uid = me.body["runner"]["uid"]
        .as_str()
        .filter(|u| is_uuid(u))
        .ok_or("the server did not say which computer this token belongs to")?
        .to_string();
    let r = api
        .delete_authed(&format!("/v1/me/runners/{uid}"), &e.token)
        .await?;
    if !r.status.is_success() {
        return Err(format!(
            "{server}: {} (nothing removed; use --local to forget the token anyway)",
            explain(&r)
        ));
    }
    let runner = clean(me.body["runner"]["name"].as_str().unwrap_or(""));
    let note = forget(&server).map_err(|e| {
        format!(
            "computer \"{runner}\" was removed from {server} and its token no longer works; {e}"
        )
    })?;
    Ok((LoggedOut::Revoked { server, runner }, note))
}

/// `8-4-4-4-12` hexadecimal digits (before a uid goes into a request path).
pub fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_same_origin_web_addresses_are_opened() {
        let srv = "https://board.example.com";
        assert!(safe_to_open(
            "https://board.example.com/auth/device?code=BCDF-GHJK",
            srv
        ));
        for bad in [
            "https://evil.example/auth/device",
            "https://board.example.com.evil.example/",
            "http://board.example.com/auth/device",
            "file:///etc/passwd",
            "/etc/passwd",
            "C:\\Windows\\System32\\calc.exe",
            "myapp://open?x=1",
            "javascript:alert(1)",
            "https://evil.example/&calc",
            "&calc",
            "",
        ] {
            assert!(!safe_to_open(bad, srv), "{bad}");
        }
    }

    #[test]
    fn control_characters_are_removed_from_what_is_printed() {
        assert_eq!(
            clean("ab\u{1b}[2J\u{7}c\u{7f}d\u{9b}31me\r\n"),
            "ab[2Jcd31me"
        );
        assert_eq!(clean("BCDF-GHJK"), "BCDF-GHJK");
    }

    #[test]
    fn bidirectional_characters_are_removed_and_joiners_kept() {
        for c in [
            '\u{61c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
            '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ] {
            assert_eq!(clean(&format!("a{c}b")), "ab", "U+{:04X}", c as u32);
        }
        assert_eq!(clean("BCDF\u{202e}KHJG"), "BCDFKHJG");
        // Zero-width non-joiner and joiner stay: some scripts need them.
        assert_eq!(clean("a\u{200c}b\u{200d}c"), "a\u{200c}b\u{200d}c");
        assert_eq!(clean("\u{202d}\u{2069}"), "");
    }

    #[test]
    fn uids_are_checked_before_they_go_into_a_path() {
        assert!(is_uuid("01a2030f-e998-70d0-96a2-441d68fad863"));
        for bad in [
            "",
            "../../v1/admin",
            "01a2030f-e998-70d0-96a2-441d68fad86",
            "01a2030f/e998-70d0-96a2-441d68fad863",
        ] {
            assert!(!is_uuid(bad), "{bad}");
        }
    }
}
