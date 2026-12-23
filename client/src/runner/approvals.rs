//! Stage M3m: approval requests from the runner (stage M3m design notes, not in this
//! repository; the server side is stage M3g, `server/src/approvals.rs`).
//!
//! When the pre-tool hook refuses an action under an *askable* rule, the runner (never the
//! agent: there is no agent tool for it) may put that exact action to the board:
//!
//! - [`risk`]: which rules may be asked for (the server's risk table; `never.*` and the
//!   whole-tool rules never).
//! - [`askable`]: whether this action may be asked for at all: a tool whose whole input the
//!   decider sees, printable ASCII, not cut, not masked, no secret-looking text, and nothing
//!   never-approvable hidden behind the rule that refused it.
//! - [`action_hash`]: a keyed hash (HMAC-SHA-256 with the runner's own secret, [`load_key`])
//!   over the normalised action, the team, the task and the lease epoch.
//! - [`seen_of`] / [`accepted`]: what became of a request, and whether an approval is the
//!   one this run asked for (its id, its attempt and lease epoch, its hash).

use std::path::{Path, PathBuf};

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;

use crate::api::{explain, Api};
use crate::Token;

use super::profile::{
    check_path, decide_simple, from_container, mask_secrets, path_like, resolved, secret_pattern,
    split_shell, summary, Decision, Profile, Rule, Simple, MAX_SUMMARY, MAX_SUMMARY_BYTES,
};

/// The longest command line put up for approval (a decider reads it at a glance).
pub const MAX_COMMAND: usize = 200;

/// The hook's refusal for a shell line that is not a single plain command (under 200 bytes and
/// starting with `refused`, as `cosmea worker-hook` requires).
pub const COMPOUND_TEXT: &str = "refused: only a single plain command (no ;, &&, |, quotes, variables, globs or redirections) can be put up for approval";

/// The risk class the server gives a rule (its `RISK_TABLE`), for the rules the runner asks
/// about; None: never asked (the `never.*` list, whole tools, the sandbox, the program's own
/// refusals, the runner's own findings).
pub fn risk(rule: Rule) -> Option<&'static str> {
    match rule {
        Rule::CommandNotAllowed => Some("low"),
        Rule::OutsideWorktree
        | Rule::GitDir
        | Rule::Git
        | Rule::Interpreter
        | Rule::EnvAssignment
        | Rule::ShellSyntax
        | Rule::NoShell => Some("high"),
        Rule::Push
        | Rule::DeleteOutside
        | Rule::Credentials
        | Rule::OutsideService
        | Rule::Sudo
        | Rule::Payment
        | Rule::Production
        | Rule::ToolNotAllowed
        | Rule::ProductRule
        | Rule::WorkspaceTampered
        | Rule::SandboxOff => None,
    }
}

/// Why a refusal stays a plain refusal (never posted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotAsked {
    /// The rule is not askable ([`risk`]).
    Rule,
    /// The closed tool list (`none`, stage M3k; write-only, C-W3): nothing there is askable.
    Scratch,
    /// A tool whose summary would not show its whole input (file contents, a second path).
    Tool,
    /// Something never-approvable hides in the action behind the rule that refused it.
    HiddenNever,
    /// The summary would have to be cut.
    Cut,
    /// The summary would be masked or rewritten (a credential-looking word, a home or
    /// worktree path shown short).
    Masked,
    /// A secret-looking pattern in the action.
    Secret,
    /// Not printable ASCII (control, format, invisible or look-alike characters).
    Unprintable,
    /// Not one plain command: operators, quotes, expansions, redirections, an environment
    /// assignment, or more than [`MAX_COMMAND`] characters.
    Compound,
}

/// An action that may be put to the board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub tool: String,
    pub rule: Rule,
    pub risk: &'static str,
    /// What the decider reads: exactly the action (never cut or masked).
    pub summary: String,
    /// The normalised action the hash covers and the allow-once entry matches.
    pub normal: String,
}

fn printable(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// The normalised action for `tool` and `input`, as the profile matcher sees it: a shell
/// command exactly as given (its separators matter, so no re-spelling); a path resolved as
/// [`check_path`] resolves it. None: a tool whose summary does not show its whole input, or an
/// input with keys the decider would not see.
pub fn normal(p: &Profile, tool: &str, input: &Value, cwd: Option<&str>) -> Option<String> {
    let obj = input.as_object()?;
    // Where the call runs, as the hook reports it (resolved; `-` when it does not say): the
    // allow-once entry is for that directory only.
    let at = match cwd.filter(|c| !c.is_empty()) {
        // Stage M4h step 2: a container worker's `/work…` is the worktree on the host.
        Some(c) if c.starts_with('/') && !c.chars().any(char::is_control) => {
            let c = Path::new(c);
            let host = p
                .in_container
                .then(|| from_container(&p.worktree, c))
                .flatten();
            resolved(host.as_deref().unwrap_or(c)).display().to_string()
        }
        Some(_) => return None,
        None => "-".into(),
    };
    let only = |keys: &[&str]| obj.keys().all(|k| keys.contains(&k.as_str()));
    match tool {
        // `description` is the agent's own prose and `timeout` a number: neither runs.
        "Bash" if only(&["command", "description", "timeout"]) => {
            Some(format!("Bash\n{at}\n{}", obj.get("command")?.as_str()?))
        }
        // Which lines of the file are read does not change what is read.
        "Read" if only(&["file_path", "offset", "limit"]) => {
            path_normal(p, tool, &at, obj.get("file_path")?)
        }
        "LS" if only(&["path"]) => path_normal(p, tool, &at, obj.get("path")?),
        "NotebookRead" if only(&["notebook_path"]) => {
            path_normal(p, tool, &at, obj.get("notebook_path")?)
        }
        _ => None,
    }
}

fn path_normal(p: &Profile, tool: &str, at: &str, v: &Value) -> Option<String> {
    Some(format!(
        "{tool}\n{at}\n{}",
        resolve(p, v.as_str()?)?.display()
    ))
}

/// Where `raw` lands, as [`check_path`] resolves it (`~` is the home, a relative path is in the
/// worktree).
fn resolve(p: &Profile, raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let expanded = if raw == "~" {
        p.home.clone()?
    } else if let Some(rest) = raw.strip_prefix("~/") {
        p.home.as_ref()?.join(rest)
    } else if raw.starts_with('~') {
        return None;
    } else {
        PathBuf::from(raw)
    };
    let abs = if expanded.is_absolute() && p.in_container {
        // Stage M4h step 2: `/work` is the worktree; another container place is never asked
        // about (the host cannot judge it, and its host spelling must not reach the agent).
        from_container(&p.worktree, &expanded)?
    } else if expanded.is_absolute() {
        expanded
    } else {
        p.worktree.join(expanded)
    };
    let r = resolved(&abs);
    if p.in_container && !r.starts_with(&p.worktree) {
        return None;
    }
    Some(r)
}

/// The one simple command of `line` when it is a single plain command: one program and its
/// arguments, single spaces, only `A-Z a-z 0-9 . _ / : = @ + , % -` (no operator, quote,
/// expansion, glob, `~` or redirection), no environment assignment first, at most
/// [`MAX_COMMAND`] characters, and the profile's own splitter agrees it is one simple command.
pub fn single_command(line: &str) -> Option<Simple> {
    if line.is_empty() || line.len() > MAX_COMMAND {
        return None;
    }
    let plain = |w: &str| {
        !w.is_empty()
            && w.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'.' | b'_' | b'/' | b':' | b'=' | b'@' | b'+' | b',' | b'%' | b'-'
                    )
            })
    };
    let words: Vec<&str> = line.split(' ').collect();
    if !words.iter().all(|w| plain(w)) || words[0].contains('=') {
        return None;
    }
    let mut parts = split_shell(line).ok()?;
    if parts.len() != 1 {
        return None;
    }
    let s = parts.pop()?;
    (s.redirects.is_empty() && s.words.iter().map(String::as_str).eq(words.iter().copied()))
        .then_some(s)
}

/// Every rule that refuses the simple command `s`, the strictest kept: None when any of them is
/// not askable (a never-approvable one included); else a high one before the low one.
pub fn strictest(p: &Profile, s: &Simple) -> Option<Rule> {
    let mut rules = Vec::new();
    if let Decision::Deny(r) = decide_simple(p, s) {
        rules.push(r);
    }
    // Every path argument on its own (decide_simple stops at the first refusal).
    for w in s.words.iter().skip(1) {
        let v = w.split_once('=').map(|(_, v)| v).unwrap_or(w);
        for x in [path_like(w), path_like(v)].into_iter().flatten() {
            if let Err(r) = check_path(p, x) {
                rules.push(r);
            }
        }
    }
    if let Some(r) = hidden_never(p, &s.words.join(" ")) {
        rules.push(r);
    }
    if rules.is_empty() || rules.iter().any(|r| risk(*r).is_none()) {
        return None;
    }
    rules
        .iter()
        .find(|r| risk(**r) == Some("high"))
        .or(rules.first())
        .copied()
}

/// A path as the decider reads it: the worktree as `.`, the home as `~`.
fn shown(p: &Profile, path: &Path) -> String {
    if let Ok(rest) = path.strip_prefix(&p.worktree) {
        let r = rest.display().to_string();
        return if r.is_empty() {
            ".".into()
        } else {
            format!("./{r}")
        };
    }
    if let Some(h) = &p.home {
        if let Ok(rest) = path.strip_prefix(h) {
            let r = rest.display().to_string();
            return if r.is_empty() {
                "~".into()
            } else {
                format!("~/{r}")
            };
        }
    }
    path.display().to_string()
}

/// A never-approvable action anywhere in a shell line, behind whatever refused it first
/// (`X=1 sudo …`, `sh -c 'git push'`, `npm x ~/.ssh/id_rsa`): every word, quotes and shell
/// punctuation taken as spaces, is tried as the start of a simple command. `cosmea` further on
/// counts as a program only when the line starts with something that runs its arguments (`env`,
/// an assignment, `find -exec`); else it is a name like any other.
pub fn hidden_never(p: &Profile, line: &str) -> Option<Rule> {
    let lowered = line.replace(
        [
            '|', ';', '&', '\n', '(', ')', '`', '$', '<', '>', '"', '\'', '\\', '{', '}',
        ],
        " ",
    );
    let words: Vec<String> = lowered.split_whitespace().map(String::from).collect();
    if words.is_empty() {
        return None;
    }
    let refused = |words: Vec<String>| {
        let redirects = Vec::new();
        match decide_simple(p, &Simple { words, redirects }) {
            Decision::Deny(r) => Some(r),
            Decision::Allow => None,
        }
    };
    let whole = refused(words.clone());
    let runs_words = matches!(whole, Some(Rule::Interpreter | Rule::EnvAssignment));
    (0..words.len()).find_map(|i| {
        let mut rest = words[i..].to_vec();
        if i > 0 && !runs_words && super::profile::names_cosmea(&words[i]) {
            // As an argument: its path is still checked.
            rest.insert(0, "ls".into());
        }
        refused(rest).filter(|r| r.never())
    })
}

/// Whether the refusal of `tool` with `input` under `rule` may become an approval request, and
/// the action it would name.
pub fn askable(
    p: &Profile,
    tool: &str,
    input: &Value,
    rule: Rule,
    cwd: Option<&str>,
) -> Result<Action, NotAsked> {
    risk(rule).ok_or(NotAsked::Rule)?;
    // Stage M4j C-W3: never under the closed tool list (`none`, and write-only: another
    // account's task, whose refusals are final).
    if p.closed {
        return Err(NotAsked::Scratch);
    }
    let normal = normal(p, tool, input, cwd).ok_or(NotAsked::Tool)?;
    // A shell line: one plain command only, sent under the strictest rule that refuses it.
    let rule = if tool == "Bash" {
        let line = input["command"].as_str().unwrap_or("");
        let s = single_command(line).ok_or(NotAsked::Compound)?;
        strictest(p, &s).ok_or(NotAsked::HiddenNever)?
    } else {
        rule
    };
    let risk = risk(rule).ok_or(NotAsked::Rule)?;
    let (text, summary_text) = if tool == "Bash" {
        let cmd = input["command"].as_str().unwrap_or("");
        (cmd.to_string(), format!("Bash: {cmd}"))
    } else {
        let key = match tool {
            "Read" => "file_path",
            "LS" => "path",
            _ => "notebook_path",
        };
        let raw = input[key].as_str().unwrap_or("");
        // The path the decider reads is where the call lands, not how the agent spelled it.
        let at = resolve(p, raw).ok_or(NotAsked::Unprintable)?;
        if let Err(r) = check_path(p, raw) {
            if r.never() {
                return Err(NotAsked::HiddenNever);
            }
        }
        let s = shown(p, &at);
        (s.clone(), format!("{tool}: {s}"))
    };
    if !printable(&text) || text.trim() != text {
        return Err(NotAsked::Unprintable);
    }
    if summary_text.chars().count() > MAX_SUMMARY || summary_text.len() > MAX_SUMMARY_BYTES {
        return Err(NotAsked::Cut);
    }
    if secret_pattern(&text).is_some() {
        return Err(NotAsked::Secret);
    }
    if mask_secrets(&text) != text {
        return Err(NotAsked::Masked);
    }
    if tool == "Bash" {
        if hidden_never(p, &text).is_some() {
            return Err(NotAsked::HiddenNever);
        }
        // What the task's record shows must be the same line (no path shown short).
        if summary(tool, input, &p.worktree, p.home.as_deref()) != summary_text {
            return Err(NotAsked::Masked);
        }
    }
    Ok(Action {
        tool: tool.to_string(),
        rule,
        risk,
        summary: summary_text,
        normal,
    })
}

// ── The keyed hash ───────────────────────────────────────────────────────

/// The runner's secret for action hashes: 32 random bytes, kept as hex in a 0600 file in the
/// runner's own folder (next to its worker socket), never sent anywhere. Made on first use; a
/// file another user could read, or one that is not 64 hex digits, is refused (then nothing is
/// ever asked).
pub fn load_key(path: &Path, mine: &Path) -> Result<Vec<u8>, String> {
    use std::io::{Read, Write};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let read = |path: &Path| -> Result<Vec<u8>, String> {
        // Opened without following a link; the checks are on the open file itself.
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| format!("approval key: {e}"))?;
        let m = f.metadata().map_err(|e| format!("approval key: {e}"))?;
        // The current user: the owner of `mine`, a file this process made (no unsafe code
        // for getuid in this crate).
        let uid = std::fs::metadata(mine)
            .map_err(|e| format!("approval key: {e}"))?
            .uid();
        if !m.file_type().is_file() || m.mode() & 0o777 != 0o600 || m.uid() != uid {
            return Err("approval key: not a regular file of this user with mode 0600".into());
        }
        let mut t = String::new();
        f.read_to_string(&mut t)
            .map_err(|e| format!("approval key: {e}"))?;
        let t = t.trim();
        if t.len() != 64 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("approval key: not 64 hex digits".into());
        }
        Ok((0..32)
            .map(|i| u8::from_str_radix(&t[i * 2..i * 2 + 2], 16).unwrap_or(0))
            .collect())
    };
    if std::fs::symlink_metadata(path).is_ok() {
        return read(path);
    }
    let hex = super::worker::random_hex(32)?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)
    {
        Ok(mut f) => {
            f.write_all(hex.as_bytes())
                .and_then(|_| f.sync_all())
                .map_err(|e| format!("approval key: {e}"))?;
            read(path)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read(path),
        Err(e) => Err(format!("approval key: {e}")),
    }
}

/// Lowercase hex HMAC-SHA-256 with `key` over the normalised action, the team, the task and the
/// lease epoch (so the same action in another task or attempt has another hash).
pub fn action_hash(key: &[u8], team: &str, seq: i64, epoch: i64, normal: &str) -> String {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("any key length");
    m.update(format!("cosmea-approval-v1\0{team}\0{seq}\0{epoch}\0{normal}").as_bytes());
    m.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ── What the board says ──────────────────────────────────────────────────

/// The request this run posted (its id and attempt from the board, its hash from the runner).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub id: i64,
    pub attempt: Option<i64>,
    pub hash: String,
    pub rule: Rule,
    pub risk: &'static str,
    pub summary: String,
}

/// What became of a request, as the board says.
#[derive(Debug, Clone, PartialEq)]
pub enum Seen {
    Open,
    Approved {
        by: String,
        kind: String,
        reason: String,
    },
    Denied {
        by: String,
        kind: String,
        reason: String,
    },
    /// No decision in time (the server's sweeper).
    Expired,
    /// Closed undecided (`attempt_ended`, `unblocked`, `task_deleted`).
    Withdrawn(String),
}

/// What `view` (one entry of `GET …/approvals`) says.
pub fn seen_of(view: &Value) -> Seen {
    let by = || view["decidedBy"]["name"].as_str().unwrap_or("").to_string();
    let kind = || view["decidedBy"]["kind"].as_str().unwrap_or("").to_string();
    let reason = || view["reason"].as_str().unwrap_or("").to_string();
    match view["state"].as_str().unwrap_or("") {
        "open" => Seen::Open,
        "approved" => Seen::Approved {
            by: by(),
            kind: kind(),
            reason: reason(),
        },
        "denied" => Seen::Denied {
            by: by(),
            kind: kind(),
            reason: reason(),
        },
        "expired" => Seen::Expired,
        other => Seen::Withdrawn(
            crate::login::clean(view["closeReason"].as_str().unwrap_or(other))
                .chars()
                .take(40)
                .collect(),
        ),
    }
}

/// Whether `view` is exactly the request `mine` names, in this attempt and lease epoch, with
/// this run's own hash (the board shows the hash to the asking runner only). Anything else, an
/// approved row of an earlier attempt or of another request included, is never acted on.
pub fn accepted(view: &Value, mine: &Pending, epoch: i64) -> bool {
    view["id"].as_i64() == Some(mine.id)
        && view["leaseEpoch"].as_i64() == Some(epoch)
        && mine.attempt.is_some()
        && view["attempt"].as_i64() == mine.attempt
        && view["actionHash"].as_str() == Some(mine.hash.as_str())
        && view["rule"].as_str() == Some(mine.rule.id())
}

/// Every request of `team#seq`, as the board lists them.
pub async fn list(api: &Api, token: &Token, team: &str, seq: i64) -> Result<Vec<Value>, String> {
    let path = format!("/v1/teams/{team}/tasks/{seq}/approvals");
    let r = api.get_authed(&path, token).await?;
    if !r.status.is_success() {
        return Err(explain(&r));
    }
    Ok(r.body["approvals"]
        .as_array()
        .or_else(|| r.body.as_array())
        .cloned()
        .unwrap_or_default())
}

/// The open request asked under lease epoch `epoch`, if any; with `hash`, only one naming this
/// run's action (a request the board made although its reply never reached the runner).
pub fn open_of_epoch<'a>(list: &'a [Value], epoch: i64, hash: Option<&str>) -> Option<&'a Value> {
    list.iter().find(|a| {
        a["state"] == "open"
            && a["leaseEpoch"].as_i64() == Some(epoch)
            && hash.is_none_or(|h| a["actionHash"].as_str() == Some(h))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn profile(commands: &[&[&str]]) -> (Profile, PathBuf) {
        let d = std::env::temp_dir().join(format!(
            "cosmea-approvals-{}-{}",
            std::process::id(),
            super::super::worker::random_hex(4).unwrap()
        ));
        let wt = d.join("wt");
        let home = d.join("home");
        std::fs::create_dir_all(wt.join(".git")).unwrap();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let fixed = super::super::profile::Fixed {
            worktree: wt.clone(),
            checkout: d.join("checkout"),
            home: Some(resolved(&home)),
            deny_dirs: vec![],
            other_tasks: vec![],
            other_checkouts: vec![],
        };
        let policy = super::super::profile::Policy {
            commands: commands
                .iter()
                .map(|c| c.iter().map(|w| w.to_string()).collect())
                .collect(),
            ..Default::default()
        };
        (super::super::profile::profile(&policy, &fixed), d)
    }

    fn deny(p: &Profile, tool: &str, input: &Value) -> Rule {
        match super::super::profile::decide(p, tool, input) {
            Decision::Deny(r) => r,
            Decision::Allow => panic!("allowed: {input}"),
        }
    }

    #[test]
    fn the_askable_rules_follow_the_servers_risk_table_and_never_rules_are_never_asked() {
        let classes: Vec<(&str, Option<&str>)> = super::super::profile::RULES
            .iter()
            .map(|r| (r.id(), risk(*r)))
            .collect();
        for (id, class) in &classes {
            if id.starts_with("never.") {
                assert_eq!(*class, None, "{id}");
            }
        }
        assert_eq!(risk(Rule::CommandNotAllowed), Some("low"));
        let high: Vec<&str> = classes
            .iter()
            .filter(|c| c.1 == Some("high"))
            .map(|c| c.0)
            .collect();
        assert_eq!(high.len(), 7, "{high:?}");
        // The server's table, read from its source: low and high rows only.
        let server = include_str!("../../../server/src/approvals.rs");
        for (id, class) in classes {
            let row = server
                .lines()
                .find(|l| l.contains(&format!("(\"{id}\", Class::")))
                .unwrap_or_else(|| panic!("{id} not in the server's table"));
            let want = if row.contains("Class::Low") {
                Some("low")
            } else if row.contains("Class::High") {
                Some("high")
            } else {
                None
            };
            assert_eq!(class, want, "{id}");
        }
    }

    #[test]
    fn a_refused_command_becomes_an_action_with_its_exact_text() {
        let (p, d) = profile(&[&["cargo", "test"]]);
        let input = json!({ "command": "npm install", "description": "deps" });
        let r = deny(&p, "Bash", &input);
        assert_eq!(r, Rule::CommandNotAllowed);
        let a = askable(&p, "Bash", &input, r, None).unwrap();
        assert_eq!(a.summary, "Bash: npm install");
        assert_eq!(a.normal, "Bash\n-\nnpm install");
        assert_eq!(a.risk, "low");
        // The working directory the hook reports is part of the action.
        let wt = p.worktree.display().to_string();
        let at = normal(&p, "Bash", &input, Some(&wt)).unwrap();
        assert_ne!(at, a.normal);
        assert_eq!(at, format!("Bash\n{wt}\nnpm install"));
        assert_eq!(normal(&p, "Bash", &input, Some("relative")), None);
        // The description does not change the action; another key (background) is not askable.
        let other = json!({ "command": "npm install", "description": "other" });
        assert_eq!(normal(&p, "Bash", &other, None), Some(a.normal.clone()));
        let bg = json!({ "command": "npm install", "run_in_background": false });
        assert_eq!(normal(&p, "Bash", &bg, None), None);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn never_rules_compound_lines_secrets_and_masked_actions_are_not_asked() {
        let (p, d) = profile(&[&["cargo", "test"]]);
        let ask = |cmd: &str| {
            let input = json!({ "command": cmd });
            let r = deny(&p, "Bash", &input);
            askable(&p, "Bash", &input, r, None).map(|a| a.risk)
        };
        assert_eq!(ask("git push origin main"), Err(NotAsked::Rule));
        assert_eq!(ask("sudo ls"), Err(NotAsked::Rule));
        assert_eq!(ask("npm x ~/.ssh/id_rsa"), Err(NotAsked::Rule));
        // Not one plain command: never asked (review M3m: a compound line was sent under the
        // first part's low rule).
        for line in [
            "npm install && python3 evil.py",
            "npm install && cat /etc/hosts",
            "npm install; git commit --amend",
            "npm install | sh",
            "npm install > out.txt",
            "npm install  x",
            "npm install *",
            "cd x && npm install",
            "X=1 sudo ls",
            "X=1 npm install",
            "sh -c 'git push origin main'",
            "env A=1 rm -rf ~/",
            "npm install caf\u{e9}",
            "npm install\u{200b} x",
        ] {
            assert_eq!(ask(line), Err(NotAsked::Compound), "{line}");
        }
        // Too long to read at a glance.
        assert_eq!(
            ask(&format!("npm install {}", "a".repeat(200))),
            Err(NotAsked::Compound)
        );
        // A never-approvable program further on in one plain command.
        assert_eq!(ask("env sudo ls"), Err(NotAsked::HiddenNever));
        // Secret-looking or masked.
        let tok = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789");
        assert_eq!(ask(&format!("npm install {tok}")), Err(NotAsked::Secret));
        assert_eq!(ask("npm login --password hunter2"), Err(NotAsked::Masked));
        assert_eq!(
            ask("npm i abcdefghij0123456789abcdef"),
            Err(NotAsked::Masked)
        );
        // A simple command refused under several rules is sent under the strictest.
        let simple = |w: &[&str]| Simple {
            words: w.iter().map(|x| x.to_string()).collect(),
            redirects: vec![],
        };
        assert_eq!(
            strictest(&p, &simple(&["npm", "install"])),
            Some(Rule::CommandNotAllowed)
        );
        assert_eq!(
            strictest(&p, &simple(&["npm", "install", "/etc/hosts"])),
            Some(Rule::OutsideWorktree)
        );
        let key = format!("{}/.ssh/id_rsa", p.home.as_ref().unwrap().display());
        assert_eq!(
            strictest(&p, &simple(&["npm", "install", "/etc/hosts", &key])),
            None
        );
        // Ordinary ones.
        assert_eq!(ask("npm install"), Ok("low"));
        assert_eq!(ask("npm install /etc/hosts"), Ok("high"));
        assert_eq!(ask("git status"), Ok("high"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn tools_whose_input_the_decider_cannot_see_whole_and_none_workspaces_are_not_asked() {
        let (mut p, d) = profile(&[]);
        let outside = "/etc/hosts";
        for (tool, input) in [
            ("Write", json!({ "file_path": outside, "content": "x" })),
            (
                "Edit",
                json!({ "file_path": outside, "old_string": "a", "new_string": "b" }),
            ),
            ("Glob", json!({ "pattern": "*", "path": outside })),
            ("Grep", json!({ "pattern": "x", "path": outside })),
        ] {
            let r = deny(&p, tool, &input);
            assert_eq!(
                askable(&p, tool, &input, r, None),
                Err(NotAsked::Tool),
                "{tool}"
            );
        }
        let input = json!({ "file_path": outside, "offset": 3 });
        let a = askable(&p, "Read", &input, Rule::OutsideWorktree, None).unwrap();
        assert_eq!(a.risk, "high");
        assert!(a.summary.starts_with("Read: /"), "{}", a.summary);
        // Credentials never.
        let cred = json!({ "file_path": "~/.ssh/id_rsa" });
        let r = deny(&p, "Read", &cred);
        assert_eq!(askable(&p, "Read", &cred, r, None), Err(NotAsked::Rule));
        // Stage M4j C-W3: a write-only profile (closed, with a repository) asks nothing
        // either: another account's refusals are final.
        let mut wo = p.clone();
        wo.closed = true;
        assert!(wo.write_only());
        assert_eq!(
            askable(&wo, "Read", &input, Rule::OutsideWorktree, None),
            Err(NotAsked::Scratch)
        );
        p.scratch = true;
        p.closed = true;
        assert_eq!(
            askable(&p, "Read", &input, Rule::OutsideWorktree, None),
            Err(NotAsked::Scratch)
        );
        assert_eq!(
            askable(&p, "Bash", &json!({ "command": "ls" }), Rule::NoShell, None),
            Err(NotAsked::Scratch)
        );
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_hash_is_keyed_and_bound_to_the_team_task_epoch_and_exact_action() {
        let k1 = [1u8; 32];
        let k2 = [2u8; 32];
        let h = action_hash(&k1, "core", 3, 7, "Bash\nnpm install");
        assert_eq!(h.len(), 64);
        assert!(h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(h, action_hash(&k1, "core", 3, 7, "Bash\nnpm install"));
        for other in [
            action_hash(&k2, "core", 3, 7, "Bash\nnpm install"),
            action_hash(&k1, "corf", 3, 7, "Bash\nnpm install"),
            action_hash(&k1, "core", 4, 7, "Bash\nnpm install"),
            action_hash(&k1, "core", 3, 8, "Bash\nnpm install"),
            action_hash(&k1, "core", 3, 7, "Bash\nnpm install x"),
            action_hash(&k1, "core", 3, 7, "Bash\nnpm"),
        ] {
            assert_ne!(h, other);
        }
        // RFC 4231 test case 2 pins the HMAC itself.
        let mut m = <Hmac<Sha256> as Mac>::new_from_slice(b"Jefe").unwrap();
        m.update(b"what do ya want for nothing?");
        let out: String = m
            .finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            out,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn the_key_file_is_made_private_once_and_a_shared_one_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!(
            "cosmea-approval-key-{}-{}",
            std::process::id(),
            super::super::worker::random_hex(4).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("runner.approval-key");
        let k = load_key(&f, &d).unwrap();
        assert_eq!(k.len(), 32);
        assert_eq!(
            std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(load_key(&f, &d).unwrap(), k, "kept");
        for mode in [0o644, 0o640, 0o400, 0o700] {
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(load_key(&f, &d).is_err(), "{mode:o}");
        }
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        // A link to a good key file is refused (O_NOFOLLOW), and no new key is made there.
        let link = d.join("link.approval-key");
        std::os::unix::fs::symlink(&f, &link).unwrap();
        assert!(load_key(&link, &d).is_err());
        let dangling = d.join("dangling.approval-key");
        std::os::unix::fs::symlink(d.join("nowhere"), &dangling).unwrap();
        assert!(load_key(&dangling, &d).is_err());
        assert!(!d.join("nowhere").exists());
        std::fs::write(&f, "short").unwrap();
        assert!(load_key(&f, &d).is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn only_this_runs_own_request_in_its_attempt_with_its_hash_is_accepted() {
        let mine = Pending {
            id: 9,
            attempt: Some(4),
            hash: "a".repeat(64),
            rule: Rule::CommandNotAllowed,
            risk: "low",
            summary: "Bash: npm install".into(),
        };
        let ok = json!({ "id": 9, "state": "approved", "leaseEpoch": 2, "attempt": 4,
            "actionHash": "a".repeat(64), "rule": "profile.command_not_allowed" });
        assert!(accepted(&ok, &mine, 2));
        let with = |k: &str, v: Value| {
            let mut x = ok.clone();
            x[k] = v;
            x
        };
        assert!(
            !accepted(&with("id", json!(8)), &mine, 2),
            "another request"
        );
        assert!(
            !accepted(&with("attempt", json!(3)), &mine, 2),
            "earlier attempt"
        );
        assert!(!accepted(&ok, &mine, 3), "another lease epoch");
        assert!(!accepted(
            &with("actionHash", json!("b".repeat(64))),
            &mine,
            2
        ));
        assert!(
            !accepted(&with("actionHash", Value::Null), &mine, 2),
            "no hash shown"
        );
        assert!(!accepted(&with("rule", json!("profile.git")), &mine, 2));
        let unknown = Pending {
            attempt: None,
            ..mine.clone()
        };
        assert!(!accepted(&ok, &unknown, 2));
        // What became of a request.
        assert_eq!(seen_of(&json!({ "state": "open" })), Seen::Open);
        assert_eq!(seen_of(&json!({ "state": "expired" })), Seen::Expired);
        assert_eq!(
            seen_of(&json!({ "state": "withdrawn", "closeReason": "unblocked" })),
            Seen::Withdrawn("unblocked".into())
        );
        assert_eq!(
            seen_of(&json!({ "state": "denied", "reason": "no",
                "decidedBy": { "name": "bob", "kind": "agent" } })),
            Seen::Denied {
                by: "bob".into(),
                kind: "agent".into(),
                reason: "no".into()
            }
        );
        // A lost reply: the open request of this epoch with this hash.
        let list = vec![
            json!({ "id": 1, "state": "denied", "leaseEpoch": 2, "actionHash": "a".repeat(64) }),
            json!({ "id": 2, "state": "open", "leaseEpoch": 1, "actionHash": "a".repeat(64) }),
            json!({ "id": 3, "state": "open", "leaseEpoch": 2, "actionHash": "a".repeat(64) }),
        ];
        assert_eq!(
            open_of_epoch(&list, 2, Some(&"a".repeat(64))).unwrap()["id"],
            3
        );
        assert!(open_of_epoch(&list, 2, Some(&"b".repeat(64))).is_none());
        assert_eq!(open_of_epoch(&list, 2, None).unwrap()["id"], 3);
        assert!(open_of_epoch(&list, 5, None).is_none());
    }
}
