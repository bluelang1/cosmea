//! Stage M4j C-W1: the kind of model sign-in this computer uses, read from
//! `claude auth status` (the runner never reads a credential file or the keychain itself).
//!
//! | what `claude auth status` says                          | kind       |
//! |---------------------------------------------------------|------------|
//! | `authMethod` is exactly one of [`API_KEY_METHODS`]       | `api_key`  |
//! | `authMethod` is exactly one of [`CLOUD_METHODS`]         | `cloud`    |
//! | `subscriptionType` `team` or `enterprise`               | `company`  |
//! | anything else, unknown, unreadable, a non-zero exit,    | `consumer` |
//! | a timeout, more than [`OUTPUT_CAP`] bytes, no program   |            |
//!
//! Not verified: the full list of `authMethod` and `subscriptionType` values (only
//! `subscriptionType = team` was observed, on one machine) and whether the output is JSON
//! without a flag. The parser takes a JSON object anywhere in the output, else `key: value`
//! lines, and fails closed (`consumer`).
//!
//! The output may hold an email address or an organisation's name: it is never logged,
//! stored or sent. Only the derived kind is.

use std::time::Duration;

use serde_json::Value;

/// How long `claude auth status` may take.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// The most output read from it.
pub const OUTPUT_CAP: usize = 16 * 1024;
/// How often a running runner reads it again.
pub const REREAD: Duration = Duration::from_secs(3600);

/// The plan kind presence reports (`planKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanKind {
    ApiKey,
    Cloud,
    Company,
    Consumer,
}

impl PlanKind {
    /// The wire word.
    pub fn name(self) -> &'static str {
        match self {
            PlanKind::ApiKey => "api_key",
            PlanKind::Cloud => "cloud",
            PlanKind::Company => "company",
            PlanKind::Consumer => "consumer",
        }
    }
}

/// A read of the plan kind and how it went (fixed words, never the program's output).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanRead {
    pub kind: PlanKind,
    pub how: &'static str,
}

/// A key as compared: lower case, letters and digits only (`authMethod`, `auth_method` and
/// `Auth method` are the same).
fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Stage M4j C-W1 review: the whole normalized values that name a sign-in kind. Nothing is
/// matched by part: any other value is `consumer`.
pub const API_KEY_METHODS: [&str; 3] = ["apikey", "anthropicapikey", "apikeyhelper"];
pub const CLOUD_METHODS: [&str; 3] = ["bedrock", "vertex", "foundry"];
pub const COMPANY_SUBSCRIPTIONS: [&str; 2] = ["team", "enterprise"];

/// Every value of `key` (normalized) in `v`, at most 4 levels down; a value that is not a
/// string is kept as `None` (unreadable).
fn find_all(v: &Value, key: &str, depth: u32, out: &mut Vec<Option<String>>) {
    let Some(o) = v.as_object() else {
        return;
    };
    for (k, x) in o {
        if norm(k) == key {
            out.push(x.as_str().map(norm));
        } else if depth > 0 {
            find_all(x, key, depth - 1, out);
        }
    }
}

/// The JSON object in the output: the whole text, else from its first `{` to its last `}`.
fn json_object(text: &str) -> Option<Value> {
    serde_json::from_str::<Value>(text.trim())
        .ok()
        .filter(Value::is_object)
        .or_else(|| {
            let (a, b) = (text.find('{')?, text.rfind('}')?);
            (a < b)
                .then(|| serde_json::from_str::<Value>(&text[a..=b]).ok())
                .flatten()
                .filter(Value::is_object)
        })
}

/// All values of the two fields from the output: a JSON object ([`json_object`]), else
/// `key: value` / `key = value` lines.
fn values(text: &str) -> (Vec<Option<String>>, Vec<Option<String>>) {
    let (mut method, mut sub) = (Vec::new(), Vec::new());
    if let Some(v) = json_object(text) {
        find_all(&v, "authmethod", 4, &mut method);
        find_all(&v, "subscriptiontype", 4, &mut sub);
        return (method, sub);
    }
    for line in text.lines().take(400) {
        let Some((k, val)) = line.split_once(':').or_else(|| line.split_once('=')) else {
            continue;
        };
        let val = val
            .trim()
            .trim_matches(|c| c == '"' || c == '\'' || c == ',');
        match norm(k).as_str() {
            "authmethod" => method.push(Some(norm(val))),
            "subscriptiontype" => sub.push(Some(norm(val))),
            _ => {}
        }
    }
    (method, sub)
}

/// The one value of a field: None when absent, unreadable, or given twice with different
/// values (fails closed).
fn single(vals: &[Option<String>]) -> Option<&str> {
    let first = vals.first()?.as_deref()?;
    vals.iter()
        .all(|v| v.as_deref() == Some(first))
        .then_some(first)
}

/// The kind from a successful run's output (pure; the table in the module notes). Values are
/// compared whole, never by part.
pub fn kind_of(output: &[u8]) -> PlanKind {
    let text = String::from_utf8_lossy(output);
    let (methods, subs) = values(&text);
    // A field given twice with different values (or unreadable): nothing is trusted.
    if (!methods.is_empty() && single(&methods).is_none())
        || (!subs.is_empty() && single(&subs).is_none())
    {
        return PlanKind::Consumer;
    }
    let method = single(&methods).unwrap_or("");
    if API_KEY_METHODS.contains(&method) {
        return PlanKind::ApiKey;
    }
    if CLOUD_METHODS.contains(&method) {
        return PlanKind::Cloud;
    }
    match single(&subs) {
        Some(s) if COMPANY_SUBSCRIPTIONS.contains(&s) => PlanKind::Company,
        _ => PlanKind::Consumer,
    }
}

/// What one finished run means: only a zero exit with output within the cap is read.
pub fn kind_of_run(run: Result<Option<(bool, Vec<u8>)>, &'static str>) -> PlanRead {
    let consumer = |how| PlanRead {
        kind: PlanKind::Consumer,
        how,
    };
    match run {
        Err(how) => consumer(how),
        Ok(None) => consumer("its output was over 16 KiB"),
        Ok(Some((false, _))) => consumer("it exited with an error"),
        Ok(Some((true, out))) => {
            let kind = kind_of(&out);
            PlanRead {
                kind,
                how: if kind == PlanKind::Consumer {
                    "read (no API key, cloud or company plan named)"
                } else {
                    "read"
                },
            }
        }
    }
}

/// Run `<command> auth status` with the worker's allow-listed environment, [`TIMEOUT`] and
/// [`OUTPUT_CAP`], and map it. Blocking: call it off the runtime thread.
#[cfg(unix)]
pub fn read(command: &std::path::Path) -> PlanRead {
    let mut cmd = std::process::Command::new(command);
    cmd.args(AUTH_STATUS)
        .env_clear()
        .envs(super::worker::claude::child_env(std::env::vars(), &[]));
    kind_of_run(probe(cmd))
}

/// The arguments that make Claude Code tell its sign-in.
pub const AUTH_STATUS: [&str; 2] = ["auth", "status"];

/// What a finished probe gave: whether it exited with 0, and its output (None: over the cap);
/// Err: a fixed word on why there is none.
pub type Probe = Result<Option<(bool, Vec<u8>)>, &'static str>;

/// Run a prepared command (arguments, environment and directory set by the caller) with no
/// input, [`TIMEOUT`] and [`OUTPUT_CAP`]. Blocking: call it off the runtime thread.
#[cfg(unix)]
pub fn probe(cmd: std::process::Command) -> Probe {
    match super::remote::run_capped(cmd, OUTPUT_CAP, std::time::Instant::now() + TIMEOUT) {
        Ok(Some(o)) => Ok(Some((o.status.success(), o.stdout))),
        Ok(None) => Ok(None),
        Err(super::job::GitError::TimedOut) => Err("it timed out"),
        Err(_) => Err("it could not be run"),
    }
}

/// Stage M5d: whether Claude Code is signed in, as `cosmea doctor` shows it (nothing else
/// is decided by it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    In,
    Out,
    /// With a fixed word on why it is not known, never the program's output.
    Unknown(&'static str),
}

/// Every `loggedIn` in `v`, at most 4 levels down (None: not true or false).
fn find_logged_in(v: &Value, depth: u32, out: &mut Vec<Option<bool>>) {
    for (k, x) in v.as_object().into_iter().flatten() {
        if norm(k) == "loggedin" {
            out.push(x.as_bool());
        } else if depth > 0 {
            find_logged_in(x, depth - 1, out);
        }
    }
}

/// The sign-in from the output of `claude auth status`: the `loggedIn` field of its JSON
/// object, else a `logged in: true` or a plain `Logged in` / `Not logged in` line. Absent,
/// unreadable or given twice with different values: unknown. Pure.
pub fn signed_in_of(output: &[u8]) -> SignIn {
    let text = String::from_utf8_lossy(output);
    let mut found = Vec::new();
    if let Some(v) = json_object(&text) {
        find_logged_in(&v, 4, &mut found);
    } else {
        // Plain lines only: broken or other JSON says nothing.
        let plain = |l: &&str| {
            l.chars()
                .all(|c| c.is_ascii_alphanumeric() || " .:=_-".contains(c))
        };
        for line in text.lines().take(400).filter(plain) {
            match norm(line).as_str() {
                "loggedin" | "loggedintrue" | "loggedinyes" => found.push(Some(true)),
                "notloggedin" | "loggedinfalse" | "loggedinno" => found.push(Some(false)),
                _ => {}
            }
        }
    }
    match found.first() {
        Some(Some(first)) if found.iter().all(|f| f == &Some(*first)) => {
            if *first {
                SignIn::In
            } else {
                SignIn::Out
            }
        }
        _ => SignIn::Unknown("its answer does not say it"),
    }
}

/// What one finished `claude auth status` means. Signed in only with a zero exit; "not signed
/// in" is also taken from a run that exited with an error.
pub fn signed_in_of_run(run: Probe) -> SignIn {
    match run {
        Err(why) => SignIn::Unknown(why),
        Ok(None) => SignIn::Unknown("its output was over 16 KiB"),
        Ok(Some((ok, out))) => match signed_in_of(&out) {
            SignIn::Out => SignIn::Out,
            s if ok => s,
            _ => SignIn::Unknown("it exited with an error"),
        },
    }
}

/// Not read on this platform (other accounts' tasks are refused here anyway).
#[cfg(not(unix))]
pub fn read(_command: &std::path::Path) -> PlanRead {
    PlanRead {
        kind: PlanKind::Consumer,
        how: "not read on this platform",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mapping_table() {
        let k = |s: &str| kind_of(s.as_bytes());
        for (out, want) in [
            // JSON, as observed (other fields and values invented).
            (
                r#"{"loggedIn": true, "authMethod": "claude.ai", "subscriptionType": "team"}"#,
                PlanKind::Company,
            ),
            (
                r#"{"authMethod": "oauth", "subscriptionType": "Enterprise"}"#,
                PlanKind::Company,
            ),
            (
                r#"{"authMethod": "oauth", "subscriptionType": "pro"}"#,
                PlanKind::Consumer,
            ),
            (
                r#"{"authMethod": "oauth", "subscriptionType": "max"}"#,
                PlanKind::Consumer,
            ),
            (r#"{"authMethod": "oauth"}"#, PlanKind::Consumer),
            (r#"{"authMethod": "api_key"}"#, PlanKind::ApiKey),
            (
                r#"{"authMethod": "apiKey", "subscriptionType": "pro"}"#,
                PlanKind::ApiKey,
            ),
            (r#"{"authMethod": "ANTHROPIC_API_KEY"}"#, PlanKind::ApiKey),
            (r#"{"authMethod": "bedrock"}"#, PlanKind::Cloud),
            (r#"{"authMethod": "vertex"}"#, PlanKind::Cloud),
            (r#"{"authMethod": "foundry"}"#, PlanKind::Cloud),
            // Review fix: values are compared whole. Prose and near-misses are consumer.
            (
                "Auth method: Claude subscription (no API key configured)\n",
                PlanKind::Consumer,
            ),
            (
                r#"{"authMethod": "claude.ai (no api key)"}"#,
                PlanKind::Consumer,
            ),
            (r#"{"authMethod": "cloud"}"#, PlanKind::Consumer),
            (r#"{"authMethod": "icloud"}"#, PlanKind::Consumer),
            (r#"{"authMethod": "not-bedrock"}"#, PlanKind::Consumer),
            (
                r#"{"authMethod": "vertex-ai-via-proxy"}"#,
                PlanKind::Consumer,
            ),
            (r#"{"authMethod": "api_key_missing"}"#, PlanKind::Consumer),
            (r#"{"subscriptionType": "teams"}"#, PlanKind::Consumer),
            (
                r#"{"subscriptionType": "team trial ended"}"#,
                PlanKind::Consumer,
            ),
            (
                "Subscription type: Team (expired, now Pro)\n",
                PlanKind::Consumer,
            ),
            // The same field twice with different values: consumer; the same value: read.
            (
                r#"{"authMethod": "api_key", "account": {"authMethod": "oauth"}}"#,
                PlanKind::Consumer,
            ),
            (
                r#"{"subscriptionType": "team", "org": {"subscriptionType": "pro"}}"#,
                PlanKind::Consumer,
            ),
            (
                r#"{"subscriptionType": "team", "org": {"subscriptionType": "Team"}}"#,
                PlanKind::Company,
            ),
            (
                "Auth method: api_key\nauthMethod: oauth\n",
                PlanKind::Consumer,
            ),
            (
                r#"{"authMethod": null, "subscriptionType": "team"}"#,
                PlanKind::Consumer,
            ),
            // Nested, and with text around it.
            (
                r#"{"account": {"subscriptionType": "team"}}"#,
                PlanKind::Company,
            ),
            (
                "Status:\n{\"authMethod\": \"api_key\"}\ndone",
                PlanKind::ApiKey,
            ),
            // Text lines.
            ("Auth method: API key\n", PlanKind::ApiKey),
            ("auth_method = bedrock\n", PlanKind::Cloud),
            ("Logged in.\nSubscription type: Team\n", PlanKind::Company),
            ("subscriptionType: \"enterprise\",\n", PlanKind::Company),
            // Unknown and unreadable: consumer.
            (r#"{"subscriptionType": "teams-plus"}"#, PlanKind::Consumer),
            (r#"{"subscriptionType": 3}"#, PlanKind::Consumer),
            (r#"["team"]"#, PlanKind::Consumer),
            ("{not json", PlanKind::Consumer),
            ("", PlanKind::Consumer),
            ("team enterprise api_key", PlanKind::Consumer),
            ("Not logged in", PlanKind::Consumer),
        ] {
            assert_eq!(k(out), want, "{out}");
        }
        assert_eq!(kind_of(&[0xff, 0xfe, b'{']), PlanKind::Consumer);
        assert_eq!(PlanKind::ApiKey.name(), "api_key");
        assert_eq!(PlanKind::Consumer.name(), "consumer");
    }

    #[test]
    fn the_sign_in_is_read_or_unknown() {
        let unknown = SignIn::Unknown("its answer does not say it");
        for (out, want) in [
            (
                r#"{"loggedIn": true, "authMethod": "claude.ai", "subscriptionType": "team"}"#,
                SignIn::In,
            ),
            (r#"{"loggedIn": false}"#, SignIn::Out),
            (
                "Status:\n{\"account\": {\"logged_in\": true}}\ndone",
                SignIn::In,
            ),
            ("Logged in.\nSubscription type: Team\n", SignIn::In),
            ("Not logged in", SignIn::Out),
            ("Logged in: false\n", SignIn::Out),
            // Said twice with different values, not a boolean, or not said.
            (r#"{"loggedIn": true, "a": {"loggedIn": false}}"#, unknown),
            ("Logged in\nNot logged in\n", unknown),
            (r#"{"loggedIn": "true"}"#, unknown),
            (r#"{"authMethod": "api_key"}"#, unknown),
            ("You are logged in as a@example.com", unknown),
            (r#"["loggedIn"]"#, unknown),
            ("{not json", unknown),
            ("", unknown),
        ] {
            assert_eq!(signed_in_of(out.as_bytes()), want, "{out}");
        }
        assert_eq!(signed_in_of(&[0xff, 0xfe, b'{']), unknown);
    }

    #[test]
    fn a_failed_run_is_never_signed_in() {
        let yes = br#"{"loggedIn": true}"#.to_vec();
        let no = br#"{"loggedIn": false}"#.to_vec();
        assert_eq!(signed_in_of_run(Ok(Some((true, yes.clone())))), SignIn::In);
        assert_eq!(signed_in_of_run(Ok(Some((true, no.clone())))), SignIn::Out);
        assert_eq!(signed_in_of_run(Ok(Some((false, no)))), SignIn::Out);
        for r in [Ok(Some((false, yes))), Ok(None), Err("it timed out")] {
            assert!(matches!(signed_in_of_run(r), SignIn::Unknown(_)));
        }
    }

    #[test]
    fn a_failed_run_is_consumer() {
        let team = br#"{"subscriptionType": "team"}"#.to_vec();
        assert_eq!(
            kind_of_run(Ok(Some((true, team.clone())))),
            PlanRead {
                kind: PlanKind::Company,
                how: "read"
            }
        );
        for r in [
            Ok(Some((false, team))),
            Ok(None),
            Err("it timed out"),
            Err("it could not be run"),
        ] {
            assert_eq!(kind_of_run(r).kind, PlanKind::Consumer);
        }
    }

    #[cfg(unix)]
    fn script(body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!(
            "cosmea-plan-{}",
            super::super::worker::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("fake-claude");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[cfg(unix)]
    #[test]
    fn reading_a_fake_program() {
        // Only `auth status` is asked; the environment is the worker's allow-list.
        let p = script(
            "[ \"$1 $2\" = \"auth status\" ] || exit 9\n[ -z \"$COSMEA_PLAN_SECRET\" ] || exit 8\necho '{\"authMethod\": \"api_key\"}'",
        );
        std::env::set_var("COSMEA_PLAN_SECRET", "x");
        assert_eq!(read(&p).kind, PlanKind::ApiKey);
        let p = script("echo '{\"subscriptionType\": \"team\"}'; exit 1");
        assert_eq!(read(&p).how, "it exited with an error");
        let p = script("head -c 40000 /dev/zero | tr '\\0' 'a'");
        assert_eq!(read(&p).how, "its output was over 16 KiB");
        let p = script("echo garbage");
        assert_eq!(read(&p).kind, PlanKind::Consumer);
        let missing = std::path::Path::new("/nonexistent/cosmea-test/claude");
        assert_eq!(read(missing).how, "it could not be run");
    }

    #[cfg(unix)]
    #[test]
    fn a_hanging_program_times_out() {
        let p = script("exec sleep 30");
        let t = std::time::Instant::now();
        assert_eq!(read(&p).how, "it timed out");
        assert!(t.elapsed() < Duration::from_secs(20));
    }
}
