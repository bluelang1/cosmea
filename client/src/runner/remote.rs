//! The `git` workspace. A task whose `workspace` is `git` names a remote; the runner
//! takes it only when that remote is **exactly** one of the `[[remote]]` entries of its own
//! settings (the allowlist), keeps a bare mirror of it under `<runner folder>/cache/`, makes the
//! worktree from the base ref it fetched there, and after its own commit pushes exactly the
//! task's `agent/…` branch back to the allowlisted URL. Nothing about access goes to the board:
//! git uses this computer's own credential helper or ssh agent, outside the sandbox, and the
//! runner never reads, stores or logs a credential.
//!
//! - Every value from the board (repository, base ref) is checked here again ([`check_git_remote`],
//!   [`check_ref_name`], ported from `server/src/board_meta.rs`), compared with the allowlist by
//!   exact string, and given to git only after `--end-of-options`.
//! - The fetch refspec is the runner's own: `+<base ref>:refs/cosmea/base/…`, nothing else the
//!   task names. The push refspec is `<scanned commit id>:refs/heads/agent/<name>` (no `+`,
//!   no tags, no other ref).
//! - Network calls carry [`NET_CONFIG`] and the environment of [`net_command`]: https and ssh
//!   only, no redirects, no prompt of any kind (a missing credential fails at once), objects
//!   checked, no gc, no submodules, a time limit (the process group is killed) and a size limit
//!   on what a fetch brings in.
//! - Mirrors are shared by the tasks of one remote through a lock per mirror ([`MirrorLock`]).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::settings::{repository_ok, token_like_user, TOKEN_PREFIXES};

/// Longest remote of a `git` workspace (the server's `GIT_REMOTE_MAX`).
pub const GIT_REMOTE_MAX: usize = 512;
/// Longest ref name (the server's `REF_MAX`).
pub const REF_MAX: usize = 200;
const SYMBOLIC_REFS: [&str; 4] = ["HEAD", "FETCH_HEAD", "ORIG_HEAD", "MERGE_HEAD"];

/// The oldest git the runner serves `git` tasks with. The features used need git 2.30 at most
/// (`rev-parse --end-of-options` 2.30, `fetch --no-write-fetch-head` 2.29, `--end-of-options`
/// 2.24, `protocol.<name>.allow` 2.12); 2.40 is the oldest git the project's CI is known to
/// have, so nothing older is claimed. Keys newer git knows (`credential.interactive` 2.46,
/// `transfer.credentialsInUrl` 2.41) are ignored by older git; `GIT_TERMINAL_PROMPT=0` and
/// the empty `core.askPass` already keep it from prompting.
pub const MIN_GIT: (u32, u32) = (2, 40);

/// The default limits (settings `git_timeout_secs`, `mirror_max_mb`, `mirror_keep_days`).
pub const GIT_NET_SECS: std::ops::RangeInclusive<u64> = 10..=7200;
pub const MIRROR_MB: std::ops::RangeInclusive<u64> = 1..=1_048_576;
pub const MIRROR_KEEP_DAYS: std::ops::RangeInclusive<u64> = 1..=365;
pub const CHECKOUT_MB: std::ops::RangeInclusive<u64> = 1..=1_048_576;
/// `checkpoint_every_mins` and `checkpoint_max`.
pub const CHECKPOINT_EVERY_MINS: std::ops::RangeInclusive<u64> = 1..=1440;
pub const CHECKPOINT_MAX: std::ops::RangeInclusive<u64> = 0..=200;

/// The ssh the runner's git uses: never asks anything (a key that needs a passphrase not in
/// the agent, an unknown host key: it fails), gives up connecting after 30 s. The user's
/// `~/.ssh/config` still applies (it is the user's own); nothing from the task reaches it but
/// the validated user, host and port of the allowlisted URL.
pub const SSH_COMMAND: &str = "ssh -oBatchMode=yes -oConnectTimeout=30";

/// Configuration every network call (fetch, push) carries besides [`super::job::GIT_HARDENING`].
pub const NET_CONFIG: [&str; 22] = [
    // Only https and ssh; `file:` stays refused by GIT_HARDENING, `ext::`/`fd::` helpers,
    // `git://` and plain `http://` by `protocol.allow=never`.
    "protocol.allow=never",
    "protocol.https.allow=always",
    "protocol.ssh.allow=always",
    // The allowlist names the exact place: a redirect could lead anywhere (an internal host).
    "http.followRedirects=false",
    // TLS is checked whatever a configuration file says (the URL-specific key too: see
    // `net_command`); git's own proxy authentication default.
    "http.sslVerify=true",
    "http.proxyAuthMethod=anyauth",
    // No prompt of any kind: a missing credential fails at once.
    "credential.interactive=false",
    "core.askPass=",
    "transfer.credentialsInUrl=die",
    // Every object a fetch brings in is checked; packs are kept as packs (so their size can be
    // watched while they arrive).
    "transfer.fsckObjects=true",
    "fetch.fsckObjects=true",
    "fetch.unpackLimit=1",
    "transfer.unpackLimit=1",
    // Nothing runs after the transfer.
    "gc.auto=0",
    "maintenance.auto=false",
    "fetch.writeCommitGraph=false",
    "fetch.recurseSubmodules=false",
    "submodule.recurse=false",
    "push.recurseSubmodules=no",
    "push.followTags=false",
    "push.gpgSign=false",
    "push.useBitmaps=false",
];

/// What the runner keeps in a mirror besides git's own files: the URL it mirrors (checked on
/// every use) and when it was last used (the unused-mirror cleanup).
pub const URL_FILE: &str = "cosmea-remote";
pub const USED_FILE: &str = "cosmea-used";
/// Written when the issuer's relay lands a result branch in the mirror. Such a
/// mirror is never removed by the unused-mirror cleanup (the landed `agent/*` branches live
/// only there) until a person deals with the branches and removes this file.
pub const LANDED_FILE: &str = "cosmea-landed";

/// The runner's limits for network git calls and mirrors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetLimits {
    pub timeout: Duration,
    pub mirror_max_bytes: u64,
    pub mirror_keep: Duration,
    /// Most bytes of files a base tree may check out (`checkout_max_mb`).
    pub checkout_max_bytes: u64,
    /// Longest wait for a mirror another task is using (`mirror_wait_secs`).
    pub lock_wait: Duration,
    /// At most one pushed checkpoint per this long (`checkpoint_every_mins`).
    pub checkpoint_every: Duration,
    /// Most pushed checkpoints per attempt (`checkpoint_max`; 0: none).
    pub checkpoint_max: u32,
}

impl Default for NetLimits {
    fn default() -> NetLimits {
        NetLimits {
            timeout: Duration::from_secs(600),
            mirror_max_bytes: 4096 * 1024 * 1024,
            mirror_keep: Duration::from_secs(30 * 86_400),
            checkout_max_bytes: 1024 * 1024 * 1024,
            lock_wait: Duration::from_secs(600),
            checkpoint_every: Duration::from_secs(600),
            checkpoint_max: 20,
        }
    }
}

/// One `[[remote]]` entry of the settings, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    /// Exactly as configured (and as a task must carry it).
    pub url: String,
    pub name: Option<String>,
    /// false: the runner commits but never pushes; the submit carries the local result only.
    pub push: bool,
    /// The products that may work on it (empty: any the runner offers).
    pub products: BTreeSet<String>,
    /// Loopback, link-local, metadata hosts and bare IP addresses are refused unless this is set.
    pub allow_internal: bool,
    /// What a worker may run and reach in it (as a repository's entry).
    pub policy: super::profile::Policy,
    /// `bundle = true`: this runner relays its own account's `bundle` tasks
    /// whose repository is this entry's `name` (base export, local landing of results).
    pub bundle: bool,
    /// `bundle_refs = [...]`: the exact branch names whose base may be
    /// exported for bundle tasks (None: only the remote's default branch, for a task naming no
    /// base ref). See [`RemoteEntry::bundle_ref_allowed`].
    pub bundle_refs: Option<Vec<String>>,
    /// `check` with `check_image`: the command this (issuer's) runner runs
    /// on a checkpoint of this remote's write-only tasks when the executor asks for checks, in
    /// a throwaway container from a digest-pinned image. None: no checks run here.
    pub check: Option<super::isolation::CheckCommand>,
    /// `scans` (default true): the outside scanners installed here
    /// ([`super::scanners`]) read this remote's returned work before it lands.
    pub scans: bool,
    /// Tests only: git talks to this local bare repository (`file://`, allowed for this entry's
    /// calls only) instead of `url`. There is no settings key for it (the settings refuse
    /// unknown keys) and settings never set it; only a program that builds the entry itself
    /// ([`RemoteEntry::for_tests`]) can.
    #[doc(hidden)]
    pub test_path: Option<PathBuf>,
    /// `push_url`: this entry serves `fork` tasks (fetched from `url`, pushed only here), and
    /// no `git` task. None: it serves `git` tasks, fetched from and pushed to `url`. Never the
    /// same repository as `url` ([`same_remote`]).
    pub push_url: Option<String>,
    /// Tests only: the local bare repository that stands in for `push_url`, as `test_path`
    /// does for `url` ([`RemoteEntry::fork_for_tests`]).
    #[doc(hidden)]
    pub test_push_path: Option<PathBuf>,
}

impl RemoteEntry {
    /// Whether this entry serves `fork` tasks (it has a `push_url`) and not `git` tasks.
    pub fn is_fork(&self) -> bool {
        self.push_url.is_some()
    }

    /// The configured address every push goes to, for reports and comparisons: `push_url`, or
    /// `url` when there is none.
    pub fn push_address(&self) -> &str {
        self.push_url.as_deref().unwrap_or(&self.url)
    }

    /// What git is given as the remote of a push. For an entry with a `push_url` it is never
    /// the place `url` stands for.
    pub fn push_git_url(&self) -> String {
        match (&self.push_url, &self.test_push_path) {
            (None, _) => self.git_url(),
            (Some(_), Some(p)) => format!("file://{}", p.display()),
            (Some(u), None) => u.clone(),
        }
    }

    /// Where the base (and so the mirror) is fetched from: `url`.
    fn fetch_place(&self) -> NetPlace {
        NetPlace {
            address: self.url.clone(),
            git: self.git_url(),
            local: self.test_path.is_some(),
        }
    }

    /// Where pushes go and checkpoints are fetched from. For a push only [`push_allowed`]
    /// hands it out.
    fn push_place(&self) -> NetPlace {
        NetPlace {
            address: self.push_address().to_string(),
            git: self.push_git_url(),
            local: match self.push_url {
                None => self.test_path.is_some(),
                Some(_) => self.test_push_path.is_some(),
            },
        }
    }

    /// What a task claimed through this entry records ([`PushTarget`]).
    pub fn push_target(&self) -> PushTarget {
        PushTarget {
            workspace: if self.is_fork() {
                PushKind::Fork
            } else {
                PushKind::Git
            },
            address: self.push_address().to_string(),
        }
    }

    /// Tests only: an entry with a `push_url` whose git calls go to two local bare
    /// repositories: `bare` for `url`, `push_bare` for `push_url`.
    #[doc(hidden)]
    pub fn fork_for_tests(url: &str, bare: &Path, push_url: &str, push_bare: &Path) -> RemoteEntry {
        RemoteEntry {
            push_url: Some(push_url.to_string()),
            test_push_path: Some(push_bare.to_path_buf()),
            ..RemoteEntry::for_tests(url, bare)
        }
    }

    /// The mirror's directory name: `<16 hex>.git`, a 64-bit FNV-1a hash of the URL.
    pub fn mirror_name(&self) -> String {
        mirror_name(&self.url)
    }

    /// What git is given as the remote.
    fn git_url(&self) -> String {
        match &self.test_path {
            Some(p) => format!("file://{}", p.display()),
            None => self.url.clone(),
        }
    }

    /// Tests only: an entry for `url` whose git calls go to the local bare repository `bare`.
    #[doc(hidden)]
    pub fn for_tests(url: &str, bare: &Path) -> RemoteEntry {
        RemoteEntry {
            url: url.to_string(),
            name: None,
            push: true,
            products: BTreeSet::new(),
            allow_internal: false,
            policy: Default::default(),
            bundle: false,
            bundle_refs: None,
            check: None,
            scans: true,
            test_path: Some(bare.to_path_buf()),
            push_url: None,
            test_push_path: None,
        }
    }

    /// Whether a bundle task's base ref may be exported from this
    /// remote. `bundle_refs` lists exact branch names; a task naming a ref must name one of
    /// them (`main` or `refs/heads/main`; never a tag or any other ref). A task naming none
    /// takes the remote's default branch (`HEAD`), allowed only when `bundle_refs` is absent.
    pub fn bundle_ref_allowed(&self, base_ref: Option<&str>) -> bool {
        match (base_ref, &self.bundle_refs) {
            (None, None) => true,
            (None, Some(_)) | (Some(_), None) => false,
            (Some(b), Some(list)) => {
                let Ok(full) = base_refspec(Some(b)) else {
                    return false;
                };
                full.strip_prefix("refs/heads/")
                    .is_some_and(|n| list.iter().any(|l| l == n))
            }
        }
    }
}

/// The workspace kinds whose work is pushed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PushKind {
    Git,
    Fork,
}

/// The workspace kind and the push address a task was claimed with, kept in its folder
/// ([`super::local::Record`]). Its work is pushed there or nowhere ([`push_allowed`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushTarget {
    pub workspace: PushKind,
    pub address: String,
}

/// One place git talks to: the configured address (what git's rewrite rules and TLS settings
/// are checked for) and what git is given on its command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetPlace {
    address: String,
    git: String,
    /// Tests only: `git` is a local bare repository.
    local: bool,
}

/// Where a push goes. Only [`push_allowed`] makes one, so no push skips that question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushTo(NetPlace);

/// The log's sentence when [`push_allowed`] says no.
pub const PUSH_TARGET_CHANGED: &str = "nothing is pushed: the [[remote]] settings no longer give the push address this task was claimed with; its branch stays on this computer";

/// Whether a task's work may be pushed now, and to where: only when the settings' entry for its
/// repository (`now`) still has the workspace kind and exactly the push address that were
/// recorded at the claim, and pushes at all. `claimed` is None for a task claimed before that
/// was recorded: a `git` task of the entry's `url`.
pub fn push_allowed(claimed: Option<&PushTarget>, now: Option<&RemoteEntry>) -> Option<PushTo> {
    let now = now.filter(|e| e.push)?;
    let same = match claimed {
        Some(c) => *c == now.push_target(),
        None => !now.is_fork(),
    };
    same.then(|| PushTo(now.push_place()))
}

pub fn mirror_name(url: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in url.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}.git")
}

/// Whether `n` is a mirror's directory name.
pub fn mirror_like(n: &str) -> bool {
    n.len() == 20 && n.ends_with(".git") && n[..16].bytes().all(|b| b.is_ascii_hexdigit())
}

/// The server's `check_git_remote`, ported: only `https://[user@]host[:port]/path`,
/// `ssh://[user@]host[:port]/path` and scp-like `user@host:path`; nothing that git could read
/// as an option, a transport helper or a local path. Ok: the value (unchanged).
pub fn check_git_remote(raw: &str) -> Result<String, String> {
    let bad = |why: &str| -> Result<String, String> {
        Err(format!(
            "not a remote the runner uses ({why}): https://host/path, ssh://[user@]host[:port]/path or user@host:path"
        ))
    };
    if !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return bad("printable ASCII only, no spaces");
    }
    // The credential rules (one implementation: the settings' and the server's).
    repository_ok(raw)?;
    let r = raw;
    if r.len() > GIT_REMOTE_MAX {
        return bad(&format!("at most {GIT_REMOTE_MAX} characters"));
    }
    if r.starts_with('-') {
        return bad("must not start with -");
    }
    if r.contains('%') {
        return bad("no %-encoding");
    }
    let Some(parts) = split_remote(r) else {
        return bad("only https://, ssh:// or user@host:path");
    };
    let Parts {
        user,
        host,
        port,
        path,
        scp,
    } = parts;
    if let Some(u) = user {
        if u.contains(':') {
            return bad("no password in the user part");
        }
        let ok = !u.is_empty()
            && !u.starts_with('-')
            && !token_like_user(u)
            && u.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !ok {
            return bad("the user is letters, digits, . _ and -, not starting with -");
        }
    }
    match &host {
        Host::V6(v6) => {
            let ok = !v6.is_empty()
                && v6.len() <= 45
                && v6.contains(':')
                && v6
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.');
            if !ok {
                return bad("not an IPv6 address in [ ]");
            }
        }
        Host::Bad(why) => return bad(why),
        Host::Name(h) => {
            let ok = !h.is_empty()
                && h.len() <= 253
                && !h.starts_with(['-', '.'])
                && !h.contains("..")
                && h.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
            if !ok {
                return bad(
                    "the host is letters, digits, dots and dashes, not starting with - or .",
                );
            }
        }
    }
    if let Some(p) = port {
        let ok = !scp
            && (1..=5).contains(&p.len())
            && p.bytes().all(|b| b.is_ascii_digit())
            && p.parse::<u32>().is_ok_and(|n| (1..=65535).contains(&n));
        if !ok {
            return bad("port 1-65535");
        }
    }
    if path.is_empty() {
        return bad("no path");
    }
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.starts_with('-') {
            return bad("path parts are not empty, . or .., and do not start with -");
        }
        if !part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'~' | b'+'))
        {
            return bad("path parts are letters, digits, . _ - ~ and +");
        }
    }
    Ok(r.to_string())
}

enum Host<'a> {
    Name(&'a str),
    V6(&'a str),
    Bad(&'static str),
}

struct Parts<'a> {
    user: Option<&'a str>,
    host: Host<'a>,
    port: Option<&'a str>,
    path: &'a str,
    scp: bool,
}

/// The three forms taken apart (None: none of them).
fn split_remote(r: &str) -> Option<Parts<'_>> {
    let (user, hostport, path, scp) = if let Some(rest) = r
        .strip_prefix("https://")
        .or_else(|| r.strip_prefix("ssh://"))
    {
        let (authority, path) = rest.split_once('/')?;
        match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h, path, false),
            None => (None, authority, path, false),
        }
    } else {
        let (u, rest) = r.split_once('@')?;
        let (h, p) = rest.split_once(':')?;
        if u.contains(['/', ':']) || h.contains('/') {
            return None;
        }
        (Some(u), h, p, true)
    };
    let (host, port) = if let Some(inner) = hostport.strip_prefix('[') {
        match inner.split_once(']') {
            None => (Host::Bad("unclosed ["), None),
            Some((v6, "")) => (Host::V6(v6), None),
            Some((v6, after)) => match after.strip_prefix(':') {
                Some(p) => (Host::V6(v6), Some(p)),
                None => (Host::Bad("unexpected text after ]"), None),
            },
        }
    } else {
        match hostport.split_once(':') {
            Some((h, p)) => (Host::Name(h), Some(p)),
            None => (Host::Name(hostport), None),
        }
    };
    Some(Parts {
        user,
        host,
        port,
        path,
        scp,
    })
}

/// The host of a remote that passed [`check_git_remote`] (an IPv6 address without brackets).
pub fn host_of(url: &str) -> Option<String> {
    match split_remote(url)?.host {
        Host::Name(h) | Host::V6(h) => Some(h.to_ascii_lowercase()),
        Host::Bad(_) => None,
    }
}

/// Whether two remotes that passed [`check_git_remote`] are one repository in two spellings:
/// the same host and path in the form of [`super::matching::normalize_repository`] (no scheme,
/// user, `.git` or case; `host:path` as `host/path`), a dot after the host dropped. Ports
/// decide only between two remotes of one scheme (two servers on one host); https and ssh of
/// one host are the same place whatever port ssh is on. Two second addresses are known: the
/// hosts of [`SSH_HOSTS`], and `scm/` before the path of an https address (Bitbucket Server;
/// its ssh addresses have none). Any other second name of a host, or a renamed repository, is
/// not seen here.
pub fn same_remote(a: &str, b: &str) -> bool {
    struct Key {
        place: String,
        /// The place without `scm/` (https only).
        bare: Option<String>,
        https: bool,
        port: u32,
    }
    let key = |url: &str| -> Option<Key> {
        let p = split_remote(url)?;
        let host = match p.host {
            Host::Name(h) => h.trim_end_matches('.'),
            Host::V6(h) => h,
            Host::Bad(_) => return None,
        }
        .to_ascii_lowercase();
        let second = SSH_HOSTS.iter().find(|(h, _)| *h == host);
        let host = second.map_or(host.as_str(), |(_, first)| first);
        let https = url.starts_with("https://");
        let default = if https { 443 } else { 22 };
        // A second ssh host is on a port of its own (443): the same server all the same.
        let port = match p.port.and_then(|p| p.parse().ok()) {
            Some(n) if https || second.is_none() => n,
            _ => default,
        };
        let path = p.path.to_ascii_lowercase();
        let place =
            |path: &str| super::matching::normalize_repository(&format!("https://{host}/{path}"));
        Some(Key {
            place: place(&path),
            bare: path.strip_prefix("scm/").filter(|_| https).map(place),
            https,
            port,
        })
    };
    match (key(a), key(b)) {
        (Some(a), Some(b)) => {
            (a.place == b.place
                || a.bare.as_ref() == Some(&b.place)
                || b.bare.as_ref() == Some(&a.place))
                && (a.https != b.https || a.port == b.port)
        }
        _ => a == b,
    }
}

/// The second hosts on which the large services answer SSH on port 443, each with the host it
/// stands for.
const SSH_HOSTS: [(&str, &str); 3] = [
    ("ssh.github.com", "github.com"),
    ("altssh.gitlab.com", "gitlab.com"),
    ("altssh.bitbucket.org", "bitbucket.org"),
];

/// The client's own rule on top of the server's: a host that is loopback, link-local, a cloud
/// metadata service or any bare IP address (every spelling the resolver accepts: `127.0.0.1`,
/// `0x7f.1`, `2130706433`, `017700000001`, `[::1]`) is internal. Names under `localhost` and
/// `.internal` count too (`metadata.google.internal`). Such a remote is served only when its
/// allowlist entry says `allow_internal = true`. (A public name that resolves to an internal
/// address is not caught here: the allowlist is the user's own list.)
pub fn internal_host(url: &str) -> bool {
    let Some(p) = split_remote(url) else {
        return true;
    };
    let h = match p.host {
        Host::V6(_) | Host::Bad(_) => return true,
        Host::Name(h) => h.to_ascii_lowercase(),
    };
    let h = h.trim_end_matches('.');
    if h.is_empty() {
        return true;
    }
    let numeric = h.split('.').all(|l| {
        !l.is_empty()
            && (l.bytes().all(|b| b.is_ascii_digit())
                || l.strip_prefix("0x")
                    .is_some_and(|x| x.bytes().all(|b| b.is_ascii_hexdigit())))
    });
    numeric
        || h == "localhost"
        || h.ends_with(".localhost")
        || h == "metadata"
        || h == "instance-data"
        || h.ends_with(".internal")
        || h == "internal"
}

/// A settings `[[remote]]` URL: the strict form, and not internal unless allowed.
pub fn check_entry_url(url: &str, allow_internal: bool) -> Result<String, String> {
    let u = check_git_remote(url)?;
    if !allow_internal && internal_host(&u) {
        return Err(
            "an internal host (loopback, link-local, metadata or a bare IP address): set allow_internal = true on this entry if it is really meant"
                .into(),
        );
    }
    Ok(u)
}

/// The server's `check_ref_name`, ported (for `baseRef`): 1-200 bytes, parts of
/// `A-Z a-z 0-9 . _ -` only, no part starting with `-` or `.` or ending with `.lock`, never
/// `HEAD`-like, no `..`, `//`, leading `/`, trailing `/` or `.`, no token prefix.
pub fn check_ref_name(r: &str) -> Result<String, String> {
    let bad = |why: &str| Err(format!("not a well-formed ref name ({why})"));
    if r.is_empty() || r.len() > REF_MAX {
        return bad(&format!("1 to {REF_MAX} characters"));
    }
    if !r.bytes().all(|b| b.is_ascii_graphic()) {
        return bad("printable ASCII only, no spaces or control characters");
    }
    if let Some(c) = r.chars().find(|c| "~^:?*[\\@".contains(*c)) {
        return bad(&format!("no {c}"));
    }
    if r.contains("..") || r.contains("//") {
        return bad("no .. or //");
    }
    if r.starts_with('-') || r.starts_with('/') {
        return bad("must not start with - or /");
    }
    if r.ends_with('/') || r.ends_with('.') {
        return bad("must not end with / or .");
    }
    for part in r.split('/') {
        if part.starts_with('.') || part.ends_with(".lock") {
            return bad("no part may start with . or end with .lock");
        }
        if part.starts_with('-') {
            return bad("no part may start with -");
        }
        if !part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return bad("each part is letters, digits, . _ and - only");
        }
        if SYMBOLIC_REFS.iter().any(|h| part.eq_ignore_ascii_case(h)) {
            return bad("not HEAD, FETCH_HEAD, ORIG_HEAD or MERGE_HEAD");
        }
    }
    let lower = r.to_ascii_lowercase();
    if TOKEN_PREFIXES.iter().any(|p| lower.contains(p)) {
        return Err("it contains what looks like an access token".into());
    }
    Ok(r.to_string())
}

/// What the runner fetches for a base ref: a branch (`main`, `refs/heads/main`) or a tag
/// (`refs/tags/v1`); no base ref: the remote's `HEAD`. Err: a ref under `refs/` that is
/// neither. It is fetched into the task's own ref ([`task_ref`]).
pub fn base_refspec(base: Option<&str>) -> Result<String, String> {
    let Some(b) = base else {
        return Ok("HEAD".into());
    };
    let b = check_ref_name(b)?;
    if b.starts_with("refs/tags/") {
        return Ok(b);
    }
    let branch = match b.strip_prefix("refs/heads/") {
        Some(x) => x.to_string(),
        None if b.starts_with("refs/") => {
            return Err("a base ref under refs/ must be refs/heads/… or refs/tags/…".into())
        }
        None => b.clone(),
    };
    Ok(format!("refs/heads/{branch}"))
}

/// The mirror ref a task's base is fetched into: `refs/cosmea/task/<task directory name>`
/// (one level, so no two tasks' refs can conflict, whatever their base refs are called).
/// Removed with the task's directory by the cleanup.
pub fn task_ref(task_dir_name: &str) -> Result<String, String> {
    if task_dir_name.is_empty()
        || task_dir_name.contains('/')
        || check_ref_name(task_dir_name).is_err()
    {
        return Err(format!("not a task directory name: {task_dir_name:?}"));
    }
    Ok(format!("refs/cosmea/task/{task_dir_name}"))
}

/// Git configuration keys that could make git use another place than the allowlisted URL:
/// `url.<base>.insteadOf` and `url.<base>.pushInsteadOf` whose value is a prefix of the URL, and
/// any `remote.<name>.*` whose name is the URL itself (git applies `remote.<url>.url`,
/// `.pushurl`, `.vcs`, … even when the remote is given as a URL). `entries` are
/// (origin, key, value) as `git config --show-origin --get-regexp -z` prints them. Returns a
/// description that names the key kind and the file, never a value (a value or a `url.<base>`
/// subsection may hold a credential).
pub fn rewrites(url: &str, entries: &[(String, String, String)]) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    for (origin, key, value) in entries {
        let k = key.to_ascii_lowercase();
        if k.starts_with("url.") && (k.ends_with(".insteadof") || k.ends_with(".pushinsteadof")) {
            let v = value.trim().to_ascii_lowercase();
            // An empty value is a prefix of every URL (git rewrites with it too).
            if lower.starts_with(&v) {
                let kind = if k.ends_with(".pushinsteadof") {
                    "url.<…>.pushInsteadOf"
                } else {
                    "url.<…>.insteadOf"
                };
                return Some(format!("{kind} in {origin} rewrites the remote"));
            }
        }
        if let Some(rest) = key.strip_prefix("remote.") {
            if let Some((name, var)) = rest.rsplit_once('.') {
                if name.eq_ignore_ascii_case(url) {
                    return Some(format!(
                        "remote.{url}.{var} in {origin} applies to the remote"
                    ));
                }
            }
        }
    }
    None
}

/// `git --version` as (major, minor); None when git does not run or prints something else.
pub fn git_version() -> Option<(u32, u32)> {
    let mut cmd = std::process::Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    let out = cmd
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    parse_version(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_version(s: &str) -> Option<(u32, u32)> {
    let v = s.trim().strip_prefix("git version ")?;
    let mut it = v.split(|c: char| !c.is_ascii_digit());
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

/// The git operations on mirrors (unix: they use the runner's hardened git runner).
#[cfg(unix)]
mod ops {
    use super::*;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::SystemTime;

    use crate::runner::job::{git_command, run_git, GitError};

    /// A lock per mirror, shared by every run of this process (a runner's folder is its own; two
    /// runners never share a mirror).
    pub struct MirrorLock;

    impl MirrorLock {
        pub(crate) fn of(path: &Path) -> Arc<Mutex<()>> {
            static LOCKS: OnceLock<Mutex<std::collections::HashMap<PathBuf, Arc<Mutex<()>>>>> =
                OnceLock::new();
            let m = LOCKS.get_or_init(Default::default);
            let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
            g.entry(path.to_path_buf()).or_default().clone()
        }

        /// Run `f` holding the mirror's lock (blocking).
        pub fn with<T>(path: &Path, f: impl FnOnce() -> T) -> T {
            let l = Self::of(path);
            let _g = l.lock().unwrap_or_else(|e| e.into_inner());
            f()
        }

        /// Run `f` holding the lock, waiting at most `wait` for it and giving up as soon as
        /// `stopped()` says so (checked while waiting and again once the lock is held, so
        /// nothing runs for a task already released).
        pub fn with_stop<T>(
            path: &Path,
            wait: Duration,
            stopped: impl Fn() -> bool,
            f: impl FnOnce() -> T,
        ) -> Result<T, LockWait> {
            let l = Self::of(path);
            let end = std::time::Instant::now() + wait;
            loop {
                if stopped() {
                    return Err(LockWait::Stopped);
                }
                match l.try_lock() {
                    Ok(g) => {
                        if stopped() {
                            return Err(LockWait::Stopped);
                        }
                        let out = f();
                        drop(g);
                        return Ok(out);
                    }
                    Err(std::sync::TryLockError::Poisoned(p)) => {
                        let g = p.into_inner();
                        if stopped() {
                            return Err(LockWait::Stopped);
                        }
                        let out = f();
                        drop(g);
                        return Ok(out);
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {}
                }
                if std::time::Instant::now() >= end {
                    return Err(LockWait::TimedOut);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// Run `f` only when nobody holds the lock now.
        pub fn try_with<T>(path: &Path, f: impl FnOnce() -> T) -> Option<T> {
            let l = Self::of(path);
            let g = l.try_lock().ok()?;
            let out = f();
            drop(g);
            Some(out)
        }
    }

    /// Why a run did not get a mirror's lock.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum LockWait {
        /// The run was stopped (nothing ran).
        Stopped,
        /// Another run held it longer than the wait allowed.
        TimedOut,
    }

    /// Why a fetch did not give a base commit.
    #[derive(Debug, Clone, PartialEq)]
    pub enum FetchError {
        /// The remote has no such ref (the task's base ref is wrong).
        RefMissing,
        TimedOut,
        /// More than the mirror's size limit.
        TooLarge(u64),
        /// git's message (local log only) or the runner's own.
        Failed(String),
        /// Git configuration would send the fetch elsewhere ([`rewrites`]).
        Rewritten(String),
    }

    /// The git configuration entries (every scope git reads for `mirror`: system, global and
    /// the mirror's own, includes followed) that can redirect a remote: (origin, key, value).
    pub fn redirecting_config(mirror: &Path) -> Result<Vec<(String, String, String)>, String> {
        let mut cmd = git_command(mirror);
        cmd.args([
            "config",
            "--show-origin",
            "-z",
            "--get-regexp",
            r"^(url\..*\.(push)?insteadof|remote\..*)$",
        ]);
        let out = run_git(
            cmd,
            None,
            std::time::Instant::now() + Duration::from_secs(60),
        )
        .map_err(String::from)?;
        match out.status.code() {
            Some(0) => {}
            Some(1) if out.stderr.is_empty() => return Ok(Vec::new()),
            _ => {
                return Err(format!(
                    "git config: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let parts: Vec<&str> = text.split('\0').collect();
        let mut v = Vec::new();
        for pair in parts.chunks(2) {
            if let [origin, kv] = pair {
                let (k, val) = kv.split_once('\n').unwrap_or((kv, ""));
                v.push((origin.to_string(), k.to_string(), val.to_string()));
            }
        }
        Ok(v)
    }

    /// Err(the description) when configuration would point the address of `place` elsewhere.
    pub fn check_rewrites(mirror: &Path, place: &NetPlace) -> Result<(), String> {
        let entries = redirecting_config(mirror)?;
        match rewrites(&place.address, &entries) {
            Some(why) => Err(why),
            None => Ok(()),
        }
    }

    /// Note the mirror as used now (a successful fetch, a new mirror).
    pub fn touch_used(mirror: &Path) {
        if mirror.is_dir() {
            let _ = std::fs::write(mirror.join(USED_FILE), b"");
        }
    }

    /// Note that the mirror holds landed result branches ([`LANDED_FILE`]): the unused-mirror
    /// cleanup keeps it. Written before the branch is made, so a crash in between keeps the
    /// mirror rather than losing a branch.
    pub fn mark_landed(mirror: &Path) -> Result<(), String> {
        std::fs::write(mirror.join(LANDED_FILE), b"").map_err(|e| e.to_string())
    }

    /// Whether the mirror holds landed result branches (one file check, no git call).
    pub fn holds_landed(mirror: &Path) -> bool {
        std::fs::symlink_metadata(mirror.join(LANDED_FILE)).is_ok()
    }

    /// Remove what a killed or crashed fetch left: `objects/pack/tmp_*` and
    /// `objects/incoming-*` (and `objects/tmp_*`). Only entries directly in those directories;
    /// a link is removed itself, never followed. Call it holding the mirror's lock.
    pub fn clear_incoming(mirror: &Path) {
        for d in [mirror.join("objects/pack"), mirror.join("objects")] {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let name = e.file_name();
                let name = name.to_string_lossy();
                if !(name.starts_with("tmp_") || name.starts_with("incoming-")) {
                    continue;
                }
                let p = e.path();
                match std::fs::symlink_metadata(&p) {
                    Ok(m) if m.file_type().is_dir() => {
                        let _ = crate::runner::local::make_removable(&p);
                        let _ = std::fs::remove_dir_all(&p);
                    }
                    Ok(_) => {
                        let _ = std::fs::remove_file(&p);
                    }
                    Err(_) => {}
                }
            }
        }
    }

    /// The git command for a network call to `place` in `mirror`: [`git_command`] (hardening, no
    /// `GIT_*` from the environment, no terminal prompt), [`NET_CONFIG`], the fixed ssh, no
    /// askpass, git's messages in English (the runner reads one of them).
    pub fn net_command(mirror: &Path, place: &NetPlace) -> std::process::Command {
        let mut cmd = git_command(mirror);
        // No graphical or program prompt: ssh's askpass is gone (and `SSH_ASKPASS_REQUIRE` says
        // never use one), git's own (`GIT_ASKPASS`) went with every `GIT_*`.
        cmd.env_remove("SSH_ASKPASS")
            .env("GIT_SSH_COMMAND", SSH_COMMAND)
            .env("GIT_SSH_VARIANT", "ssh")
            .env("GCM_INTERACTIVE", "never")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("LC_ALL", "C")
            .env("LANGUAGE", "C");
        for c in NET_CONFIG {
            cmd.arg("-c").arg(c);
        }
        if place.address.starts_with("https://") {
            // The most specific key wins in git; this one names the URL itself and is read last.
            cmd.arg("-c")
                .arg(format!("http.{}.sslVerify=true", place.address));
        }
        if place.local {
            // Tests only (see `RemoteEntry::test_path`): the local bare repository stands in for
            // the remote. Production entries never have it, so `file:` stays refused.
            cmd.arg("-c").arg("protocol.file.allow=always");
        }
        cmd
    }

    /// Bytes of the regular files under `dir` (links not followed).
    pub fn dir_bytes(dir: &Path) -> u64 {
        let mut n = 0u64;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                    continue;
                };
                if m.is_dir() {
                    stack.push(e.path());
                } else if m.is_file() {
                    n = n.saturating_add(m.len());
                }
            }
        }
        n
    }

    /// Bytes of the packs a fetch is writing into `mirror` now.
    fn incoming_bytes(mirror: &Path) -> u64 {
        let mut n = 0u64;
        for d in [mirror.join("objects/pack"), mirror.join("objects")] {
            if let Ok(rd) = std::fs::read_dir(&d) {
                for e in rd.flatten() {
                    let name = e.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with("tmp_") || name.starts_with("incoming-") {
                        let p = e.path();
                        n = n.saturating_add(if p.is_dir() {
                            dir_bytes(&p)
                        } else {
                            std::fs::symlink_metadata(&p).map(|m| m.len()).unwrap_or(0)
                        });
                    }
                }
            }
        }
        n
    }

    /// Make the mirror when it does not exist (a bare repository made in a temporary name and
    /// renamed into place), check that it mirrors `entry.url`.
    pub fn ensure_mirror(cache: &Path, entry: &RemoteEntry) -> Result<PathBuf, String> {
        crate::runner::job::private_dir(cache)?;
        let path = cache.join(entry.mirror_name());
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_dir() => {
                let url = std::fs::read_to_string(path.join(URL_FILE)).unwrap_or_default();
                if url != entry.url {
                    return Err(format!(
                        "{} does not mirror the configured remote; remove it",
                        path.display()
                    ));
                }
                return Ok(path);
            }
            Ok(_) => return Err(format!("{} is not a directory", path.display())),
            Err(_) => {}
        }
        let tmp = cache.join(format!(
            ".new-{}-{}",
            entry.mirror_name(),
            crate::runner::worker::random_hex(4)?
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let mut init = git_command(cache);
        init.args(["init", "--bare", "--quiet", "--"]).arg(&tmp);
        let out = run_git(init, None, deadline).map_err(String::from)?;
        if !out.status.success() {
            return Err(format!(
                "git init: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        // The mirror's own configuration: nothing runs by itself in it (its worktrees read it).
        for (k, v) in [
            ("gc.auto", "0"),
            ("maintenance.auto", "false"),
            ("core.logAllRefUpdates", "false"),
            ("receive.denyCurrentBranch", "refuse"),
        ] {
            crate::runner::job::git_raw(&tmp, &[], &["config", k, v], deadline)
                .map_err(String::from)?;
        }
        std::fs::write(tmp.join(URL_FILE), entry.url.as_bytes())
            .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_dir_all(&tmp);
            format!("cannot move the new mirror into place: {e}")
        })?;
        touch_used(&path);
        Ok(path)
    }

    /// Fetch the base ref into `mirror` (hold its lock) and resolve it to a commit. The only
    /// refspec is the runner's (`+<base>:refs/cosmea/task/<task>`); the URL and the refspec come
    /// after `--end-of-options`. What an earlier killed fetch left is removed first and after a
    /// kill; only a successful fetch notes the mirror as used.
    pub fn fetch_base(
        mirror: &Path,
        entry: &RemoteEntry,
        base: Option<&str>,
        task: &str,
        limits: &NetLimits,
    ) -> Result<String, FetchError> {
        fetch_ref(mirror, &entry.fetch_place(), base, task, limits)
    }

    /// [`fetch_base`] for a checkpoint's branch, from where the entry pushes to (for an entry
    /// without a `push_url` that is `url`).
    pub fn fetch_checkpoint(
        mirror: &Path,
        entry: &RemoteEntry,
        branch: &str,
        task: &str,
        limits: &NetLimits,
    ) -> Result<String, FetchError> {
        let src = format!("refs/heads/{branch}");
        fetch_ref(mirror, &entry.push_place(), Some(&src), task, limits)
    }

    fn fetch_ref(
        mirror: &Path,
        place: &NetPlace,
        base: Option<&str>,
        task: &str,
        limits: &NetLimits,
    ) -> Result<String, FetchError> {
        let src = base_refspec(base).map_err(FetchError::Failed)?;
        let dst = task_ref(task).map_err(FetchError::Failed)?;
        check_rewrites(mirror, place).map_err(FetchError::Rewritten)?;
        clear_incoming(mirror);
        let mut cmd = net_command(mirror, place);
        cmd.args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--end-of-options",
        ])
        .arg(&place.git)
        .arg(format!("+{src}:{dst}"));
        let before = dir_bytes(mirror);
        let max = limits.mirror_max_bytes;
        let mut too_large = 0u64;
        let deadline = std::time::Instant::now() + limits.timeout;
        let out = crate::runner::job::run_git_watched(cmd, None, deadline, &mut || {
            let n = before.saturating_add(incoming_bytes(mirror));
            if n > max {
                too_large = n;
                true
            } else {
                false
            }
        });
        let out = match out {
            Err(GitError::TimedOut) if too_large > 0 => {
                clear_incoming(mirror);
                return Err(FetchError::TooLarge(too_large));
            }
            Err(GitError::TimedOut) => {
                clear_incoming(mirror);
                return Err(FetchError::TimedOut);
            }
            Err(GitError::Failed(e)) => return Err(FetchError::Failed(e)),
            Ok(o) => o,
        };
        if !out.status.success() {
            let e = String::from_utf8_lossy(&out.stderr);
            if e.contains("couldn't find remote ref") {
                return Err(FetchError::RefMissing);
            }
            return Err(FetchError::Failed(
                e.trim().chars().take(300).collect::<String>(),
            ));
        }
        let size = dir_bytes(mirror);
        if size > max {
            return Err(FetchError::TooLarge(size));
        }
        let commit = crate::runner::job::git_raw(
            mirror,
            &[],
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{dst}^{{commit}}"),
            ],
            std::time::Instant::now() + Duration::from_secs(60),
        )
        .map_err(|_| FetchError::RefMissing)?;
        let commit = commit.trim().to_string();
        if !(commit.len() == 40 || commit.len() == 64)
            || !commit.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(FetchError::Failed(format!(
                "rev-parse gave {}",
                commit.chars().take(80).collect::<String>()
            )));
        }
        touch_used(mirror);
        Ok(commit)
    }

    /// Why a push did not happen.
    #[derive(Debug, Clone, PartialEq)]
    pub enum PushError {
        TimedOut,
        /// Refused by the remote or failed (git's message, local log only).
        Failed(String),
        /// Git configuration would send the push elsewhere ([`rewrites`]).
        Rewritten(String),
    }

    /// The ref a pushed branch is noted under in the mirror (the cleanup's "reachable elsewhere").
    pub fn pushed_ref(branch: &str) -> String {
        format!("refs/remotes/origin/{branch}")
    }

    /// Push exactly `<commit>:refs/heads/<branch>` (the branch name and the commit id) from
    /// `mirror` to where [`push_allowed`] said: no force, no tags, no hooks, nothing else. On
    /// success the branch is noted as pushed in the mirror ([`pushed_ref`]). `branch` is the
    /// runner's own `agent/…` name, `commit` its own commit.
    pub fn push_branch(
        mirror: &Path,
        to: &PushTo,
        branch: &str,
        commit: &str,
        limits: &NetLimits,
    ) -> Result<(), PushError> {
        push_branch_after(mirror, to, branch, commit, None, limits)
    }

    /// [`push_branch`], also for a branch this runner pushed before (checkpoints).
    /// `previous`: the commit this runner last pushed there (the mirror's [`pushed_ref`]); then
    /// a fast-forward (`' '`) or, for that same commit, "up to date" (`=`) is a success too.
    /// Never a forced update: the refspec has no `+`, so the remote refuses anything else.
    pub fn push_branch_after(
        mirror: &Path,
        PushTo(place): &PushTo,
        branch: &str,
        commit: &str,
        previous: Option<&str>,
        limits: &NetLimits,
    ) -> Result<(), PushError> {
        if !branch.starts_with("agent/") || check_ref_name(branch).is_err() {
            return Err(PushError::Failed(format!("not an agent branch: {branch}")));
        }
        // Exactly the commit that was scanned, never whatever the local
        // branch points to when git runs (a commit step may still be moving it).
        if !((commit.len() == 40 || commit.len() == 64)
            && commit.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(PushError::Failed("not a full commit id".into()));
        }
        let refspec = format!("{commit}:refs/heads/{branch}");
        check_rewrites(mirror, place).map_err(PushError::Rewritten)?;
        let mut cmd = net_command(mirror, place);
        cmd.args([
            "push",
            "--no-verify",
            "--porcelain",
            "--recurse-submodules=no",
            "--end-of-options",
        ])
        .arg(&place.git)
        .arg(&refspec);
        let deadline = std::time::Instant::now() + limits.timeout;
        let out = run_git(cmd, None, deadline).map_err(|e| match e {
            GitError::TimedOut => PushError::TimedOut,
            GitError::Failed(s) => PushError::Failed(s),
        })?;
        let text = String::from_utf8_lossy(&out.stdout);
        // `--porcelain`: one line per ref, `*` for a new ref; anything else is not what was asked.
        let created = text.lines().any(|l| {
            let mut f = l.split('\t');
            let flag = f.next();
            let ok = match previous {
                None => flag == Some("*"),
                Some(old) => {
                    flag == Some("*") || flag == Some(" ") || (flag == Some("=") && old == commit)
                }
            };
            ok && f.next() == Some(refspec.as_str())
        });
        if !out.status.success() || !created {
            let e = String::from_utf8_lossy(&out.stderr);
            return Err(PushError::Failed(
                format!("{} {}", text.trim(), e.trim())
                    .chars()
                    .take(300)
                    .collect(),
            ));
        }
        crate::runner::job::git_raw(
            mirror,
            &[],
            &["update-ref", "--no-deref", &pushed_ref(branch), commit],
            std::time::Instant::now() + Duration::from_secs(60),
        )
        .map_err(|e| PushError::Failed(format!("pushed, but not noted: {}", String::from(e))))?;
        Ok(())
    }

    /// Most entries a base tree may have (the checkout check).
    pub const MAX_TREE_ENTRIES: usize = 200_000;

    /// Why a base tree is not checked out.
    #[derive(Debug, Clone, PartialEq)]
    pub enum TreeRefusal {
        /// Its files add up to more than the limit (bytes).
        TooLarge(u64),
        TooMany(usize),
        /// A gitlink (submodule) at this path.
        Gitlink(String),
        /// A symbolic link that is not plainly downward ([`bad_link`]).
        OutsideLink(String),
        /// A `.gitattributes` that changes files at checkout (`working-tree-encoding`,
        /// `ident`) or is too large to read.
        Attributes(String),
        /// Two paths that are one on a case-insensitive, normalising file system.
        Colliding(String),
        Failed(String),
    }

    /// The first link (path) of a tree that is not plainly downward:
    /// a target that is empty, absolute or has a `..` part, or one that ends at or
    /// passes through another link of the tree (so no chain, loop or nesting needs resolving).
    /// `links` are (path, target). A downward target without links on its way stays below the
    /// link's own directory, inside the tree.
    pub fn bad_link(links: &[(String, String)]) -> Option<String> {
        let set: std::collections::HashSet<String> =
            links.iter().map(|(p, _)| fold_path(p)).collect();
        for (path, target) in links {
            if target.is_empty()
                || target.starts_with('/')
                || target.contains('\0')
                || target.split('/').any(|p| p == "..")
            {
                return Some(path.clone());
            }
            let mut at: Vec<&str> = path
                .rsplit_once('/')
                .map(|(d, _)| d.split('/').collect())
                .unwrap_or_default();
            for part in target.split('/').filter(|p| !p.is_empty() && *p != ".") {
                at.push(part);
                if set.contains(&fold_path(&at.join("/"))) {
                    return Some(path.clone());
                }
            }
        }
        None
    }

    /// A path as a case-insensitive, normalising file system (macOS) sees it: NFD, then
    /// lower case.
    pub fn fold_path(p: &str) -> String {
        use unicode_normalization::UnicodeNormalization;
        p.nfd().collect::<String>().to_lowercase()
    }

    /// Largest link blob read (a link target is a path; anything longer is refused unread).
    pub const MAX_LINK_BYTES: u64 = 4096;

    /// The built-in attributes that change a file at checkout and what the checkout check does
    /// with each (git's documentation, `gitattributes(5)`, "Effects"): `ident` and
    /// `working-tree-encoding` refuse the tree; `filter` is refused when configured
    /// (`repository_filters`) and does nothing otherwise; `text`, `eol` and `crlf` are the only
    /// conversions left, and with `core.eol=lf` they can only add a CR to each line: counted
    /// twice when any attributes file asks for `crlf`. A new built-in must be added here.
    pub const CHECKOUT_ATTRIBUTES: [(&str, &str); 6] = [
        ("text", "counted"),
        ("eol", "counted"),
        ("crlf", "counted"),
        ("ident", "refused"),
        ("working-tree-encoding", "refused"),
        ("filter", "configured: refused"),
    ];

    /// What an attributes file asks for at checkout: Err(attribute) for one that refuses the
    /// tree, Ok(true) when it asks for CRLF line ends. Every word after a pattern is read (and
    /// those of `[attr]` macro definitions), as `name`, `-name`, `!name` or `name=value`.
    pub fn attributes_effect(text: &str) -> Result<bool, &'static str> {
        let mut crlf = false;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            for w in line.split_whitespace().skip(1) {
                let w = w.to_ascii_lowercase();
                let (name, value) = match w.trim_start_matches(['-', '!']).split_once('=') {
                    Some((n, v)) => (n.to_string(), v.to_string()),
                    None => (w.trim_start_matches(['-', '!']).to_string(), String::new()),
                };
                for (a, how) in CHECKOUT_ATTRIBUTES {
                    if name == a && how == "refused" {
                        return Err(a);
                    }
                }
                // `eol=crlf` (also inside a macro definition) adds a CR to each line.
                crlf |= value.contains("crlf");
            }
            // A macro's name is the first word (`[attr]name`): its words were read above.
        }
        Ok(crlf)
    }

    /// Objects' contents by `git cat-file --batch`, in order.
    fn cat_batch(
        mirror: &Path,
        oids: &[&str],
        deadline: std::time::Instant,
    ) -> Result<Vec<Vec<u8>>, TreeRefusal> {
        let input: String = oids.iter().map(|o| format!("{o}\n")).collect();
        let mut cmd = git_command(mirror);
        cmd.args(["cat-file", "--batch"]);
        let out = run_git(cmd, Some(input.as_bytes()), deadline)
            .map_err(|e| TreeRefusal::Failed(String::from(e)))?;
        let mut rest: &[u8] = &out.stdout;
        let mut v = Vec::new();
        for _ in oids {
            let nl = rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
            let head = String::from_utf8_lossy(&rest[..nl]).into_owned();
            let size: usize = head
                .rsplit(' ')
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| TreeRefusal::Failed("unreadable cat-file answer".into()))?;
            let start = (nl + 1).min(rest.len());
            let end = (start + size).min(rest.len());
            v.push(rest[start..end].to_vec());
            rest = &rest[(end + 1).min(rest.len())..];
        }
        Ok(v)
    }

    /// Largest `.gitattributes` file a base tree may hold (the checkout check reads them).
    pub const MAX_ATTRIBUTES_BYTES: u64 = 1024 * 1024;

    /// Check `commit`'s whole tree in `mirror` before it is checked out: at most
    /// [`MAX_TREE_ENTRIES`] entries and `max_bytes` of files (blob sizes from
    /// `ls-tree -r -l`; counted twice when an in-tree `.gitattributes` asks for CRLF line ends,
    /// which can at most double text), no gitlink, no link that is not plainly downward
    /// ([`bad_link`]), no `.gitattributes` (any directory, any case) using
    /// `working-tree-encoding` (it can grow a file several times at checkout). The worktree is
    /// then made with `core.autocrlf=false` and `core.eol=lf`, so only in-tree attributes convert.
    pub fn check_tree(mirror: &Path, commit: &str, max_bytes: u64) -> Result<(), TreeRefusal> {
        let deadline = std::time::Instant::now() + Duration::from_secs(600);
        let fail = |e: GitError| TreeRefusal::Failed(String::from(e));
        let list = crate::runner::job::git_raw(
            mirror,
            &[],
            &[
                "ls-tree",
                "-r",
                "-l",
                "-z",
                "--full-tree",
                "--end-of-options",
                commit,
            ],
            deadline,
        )
        .map_err(fail)?;
        let mut total: u64 = 0;
        let mut links: Vec<(String, String)> = Vec::new();
        let mut attrs: Vec<(String, String)> = Vec::new();
        let mut n = 0usize;
        for e in list.split('\0').filter(|e| !e.is_empty()) {
            n += 1;
            if n > MAX_TREE_ENTRIES {
                return Err(TreeRefusal::TooMany(n));
            }
            let Some((meta, path)) = e.split_once('\t') else {
                return Err(TreeRefusal::Failed("unreadable ls-tree line".into()));
            };
            let f: Vec<&str> = meta.split_whitespace().collect();
            let (mode, oid, size) = match f.as_slice() {
                [m, _, o, s] => (*m, *o, *s),
                _ => return Err(TreeRefusal::Failed("unreadable ls-tree line".into())),
            };
            let size = size.parse::<u64>().unwrap_or(0);
            match mode {
                "160000" => return Err(TreeRefusal::Gitlink(path.to_string())),
                "120000" if size > MAX_LINK_BYTES => {
                    return Err(TreeRefusal::OutsideLink(path.to_string()))
                }
                "120000" => links.push((path.to_string(), oid.to_string())),
                _ if path
                    .rsplit('/')
                    .next()
                    .is_some_and(|n| n.eq_ignore_ascii_case(".gitattributes")) =>
                {
                    if size > MAX_ATTRIBUTES_BYTES {
                        return Err(TreeRefusal::Attributes(path.to_string()));
                    }
                    attrs.push((path.to_string(), oid.to_string()));
                }
                _ => {}
            }
            total = total.saturating_add(size);
            if total > max_bytes {
                return Err(TreeRefusal::TooLarge(total));
            }
        }
        // Two paths (or directories) that one name on a case-insensitive, normalising file
        // system: not checked out faithfully, and the link rule compares folded paths.
        let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for e in list.split('\0').filter(|e| !e.is_empty()) {
            let Some((_, path)) = e.split_once('\t') else {
                continue;
            };
            let mut prefix = String::new();
            for part in path.split('/') {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                let f = fold_path(&prefix);
                match seen.get(&f) {
                    Some(o) if *o != prefix => return Err(TreeRefusal::Colliding(prefix)),
                    Some(_) => {}
                    None => {
                        seen.insert(f, prefix.clone());
                    }
                }
            }
        }
        let mut crlf = false;
        if !attrs.is_empty() {
            let oids: Vec<&str> = attrs.iter().map(|(_, o)| o.as_str()).collect();
            for ((path, _), text) in attrs.iter().zip(cat_batch(mirror, &oids, deadline)?) {
                match attributes_effect(&String::from_utf8_lossy(&text)) {
                    Err(_) => return Err(TreeRefusal::Attributes(path.clone())),
                    Ok(c) => crlf |= c,
                }
            }
        }
        if crlf && total.saturating_mul(2) > max_bytes {
            return Err(TreeRefusal::TooLarge(total.saturating_mul(2)));
        }
        if links.is_empty() {
            return Ok(());
        }
        let oids: Vec<&str> = links.iter().map(|(_, o)| o.as_str()).collect();
        let targets: Vec<(String, String)> = links
            .iter()
            .zip(cat_batch(mirror, &oids, deadline)?)
            .map(|((p, _), t)| (p.clone(), String::from_utf8_lossy(&t).into_owned()))
            .collect();
        match bad_link(&targets) {
            Some(p) => Err(TreeRefusal::OutsideLink(p)),
            None => Ok(()),
        }
    }

    /// Run a prepared git command, keeping at most `cap` bytes of its output: past that it is
    /// stopped (its process group killed) and Ok(None) is returned; never more is read into
    /// memory. Err on the deadline.
    pub fn run_capped(
        mut cmd: std::process::Command,
        cap: usize,
        deadline: std::time::Instant,
    ) -> Result<Option<std::process::Output>, GitError> {
        use std::io::Read;
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;
        use std::sync::atomic::{AtomicBool, Ordering};
        cmd.process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut ch = cmd
            .spawn()
            .map_err(|e| GitError::Failed(format!("cannot run git: {e}")))?;
        let pid = ch.id();
        let over = Arc::new(AtomicBool::new(false));
        let mut so = ch.stdout.take();
        let o2 = over.clone();
        let out = std::thread::spawn(move || {
            let mut b: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 64 * 1024];
            if let Some(r) = so.as_mut() {
                loop {
                    match r.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if b.len() + n > cap {
                                o2.store(true, Ordering::SeqCst);
                                break;
                            }
                            b.extend_from_slice(&chunk[..n]);
                        }
                    }
                }
            }
            b
        });
        let mut se = ch.stderr.take();
        let err = std::thread::spawn(move || {
            let mut b = Vec::new();
            if let Some(r) = se.as_mut() {
                let _ = r.take(64 * 1024).read_to_end(&mut b);
            }
            b
        });
        loop {
            if over.load(Ordering::SeqCst) {
                crate::runner::worker::claude::kill_group(pid);
                let _ = ch.kill();
                let _ = ch.wait();
                let _ = out.join();
                return Ok(None);
            }
            match ch.try_wait() {
                Ok(Some(status)) => {
                    crate::runner::worker::claude::kill_group(pid);
                    let stdout = out.join().unwrap_or_default();
                    if over.load(Ordering::SeqCst) {
                        return Ok(None);
                    }
                    return Ok(Some(std::process::Output {
                        status,
                        stdout,
                        stderr: err.join().unwrap_or_default(),
                    }));
                }
                Ok(None) if std::time::Instant::now() >= deadline => {
                    crate::runner::worker::claude::kill_group(pid);
                    let _ = ch.kill();
                    let _ = ch.wait();
                    return Err(GitError::TimedOut);
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => return Err(GitError::Failed(format!("waiting for git: {e}"))),
            }
        }
    }

    /// Largest diff the push scan reads (bytes); a larger one is not pushed.
    pub const MAX_SCAN_BYTES: usize = 256 * 1024 * 1024;

    /// What the push scan found: (file, pattern name); never the text itself.
    pub type SecretHit = (String, &'static str);

    /// The pattern name of a hit that is a diff over the scan's cap (not a secret found).
    pub const SCAN_TOO_LARGE: &str = "too large to scan";

    /// Look for secret-looking content in what a push would send: the commit message, the
    /// names of every file the commit adds or changes from `base` (all but deletions:
    /// additions, modifications, typechanges, mode changes; no rename or copy detection, so a
    /// copy is an added file) and every line it adds. Binary files are judged by name only.
    /// Ok(None): nothing found. A diff over [`MAX_SCAN_BYTES`] is a hit (fail closed).
    pub fn scan_for_secrets(
        mirror: &Path,
        base: &str,
        commit: &str,
        message: &str,
        deadline: std::time::Instant,
    ) -> Result<Option<SecretHit>, String> {
        scan_capped(mirror, base, commit, message, deadline, MAX_SCAN_BYTES)
    }

    /// A `+++` header's path without git's quotes and its `b/` prefix (for the log).
    fn unquoted_b(f: &str) -> String {
        let f = f
            .strip_prefix('"')
            .and_then(|x| x.strip_suffix('"'))
            .unwrap_or(f);
        f.strip_prefix("b/").unwrap_or(f).to_string()
    }

    /// Most commits one push may carry (the range scan); more: withheld.
    pub const MAX_SCAN_COMMITS: usize = 1000;

    /// What a push of `tip` would send that the remote may not have yet:
    /// every commit of `from..tip`, each scanned against its own parent with its own message
    /// ([`scan_for_secrets`]). A merge commit, more than [`MAX_SCAN_COMMITS`] or any error is a
    /// refusal (Err; fail closed). `from` is what the remote already has (the last pushed commit
    /// or the commit the work started from).
    pub fn scan_range(
        mirror: &Path,
        from: &str,
        tip: &str,
        deadline: std::time::Instant,
    ) -> Result<Option<SecretHit>, String> {
        let list = crate::runner::job::git_raw(
            mirror,
            &[],
            &[
                "rev-list",
                "--reverse",
                "--parents",
                "--end-of-options",
                tip,
                &format!("^{from}"),
            ],
            deadline,
        )
        .map_err(String::from)?;
        let rows: Vec<&str> = list.lines().filter(|l| !l.trim().is_empty()).collect();
        if rows.len() > MAX_SCAN_COMMITS {
            return Err(format!("more than {MAX_SCAN_COMMITS} commits to push"));
        }
        for row in rows {
            let ids: Vec<&str> = row.split_whitespace().collect();
            let (commit, parent) = match ids.as_slice() {
                [c, p] => (*c, *p),
                [_] => return Err("a root commit in the range".into()),
                _ => return Err("a merge commit in the range".into()),
            };
            let message = crate::runner::job::git_raw(
                mirror,
                &[],
                &["log", "-1", "--format=%B", "--end-of-options", commit],
                deadline,
            )
            .map_err(String::from)?;
            if let Some(hit) = scan_for_secrets(mirror, parent, commit, &message, deadline)? {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    /// [`scan_for_secrets`] with the diff's cap given.
    pub fn scan_capped(
        mirror: &Path,
        base: &str,
        commit: &str,
        message: &str,
        deadline: std::time::Instant,
        cap: usize,
    ) -> Result<Option<SecretHit>, String> {
        use crate::runner::profile::{secret_file_name, secret_pattern};
        for l in message.lines() {
            if let Some(p) = secret_pattern(l) {
                return Ok(Some(("(commit message)".into(), p)));
            }
        }
        // The names, exactly (NUL-separated).
        let mut cmd = git_command(mirror);
        cmd.args([
            "diff",
            "-z",
            "--name-only",
            "--no-renames",
            "--diff-filter=d",
            "--end-of-options",
            base,
            commit,
            "--",
        ]);
        let out = run_capped(cmd, cap, deadline)
            .map_err(String::from)?
            .ok_or("too many file names to scan")?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr)
                .trim()
                .chars()
                .take(300)
                .collect());
        }
        for f in String::from_utf8_lossy(&out.stdout).split('\0') {
            if let Some(p) = secret_file_name(f) {
                return Ok(Some((f.to_string(), p)));
            }
        }
        // The added lines. A header is only what follows `diff --git` up to the first `@@`;
        // after that every `+` line is content (a line `++ x` shows as `+++ x`).
        let mut cmd = git_command(mirror);
        cmd.args([
            "-c",
            "core.quotePath=false",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            // A file starting with a NUL byte is still read line by line (under the cap).
            "--text",
            "--no-renames",
            "--diff-filter=d",
            "-U0",
            "--end-of-options",
            base,
            commit,
            "--",
        ]);
        let Some(out) = run_capped(cmd, cap, deadline).map_err(String::from)? else {
            return Ok(Some(("(the whole diff)".into(), SCAN_TOO_LARGE)));
        };
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr)
                .trim()
                .chars()
                .take(300)
                .collect());
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut file = String::new();
        let mut header = false;
        for l in text.lines() {
            if l.starts_with("diff --git ") {
                header = true;
                continue;
            }
            if header {
                if l.starts_with("@@") {
                    header = false;
                } else if let Some(f) = l.strip_prefix("+++ ") {
                    file = unquoted_b(f);
                }
                continue;
            }
            if let Some(added) = l.strip_prefix('+') {
                if let Some(p) = secret_pattern(added) {
                    return Ok(Some((file.clone(), p)));
                }
            }
        }
        Ok(None)
    }

    /// Remove the mirrors under `cache` unused for `keep` (no use noted since), that no task
    /// directory names (`in_use`: kept branches live there) and that nobody holds now. Only real
    /// directories directly under `cache` with a mirror's name; links are never followed.
    /// Returns the removed names and the errors.
    pub fn remove_unused(
        cache: &Path,
        keep: Duration,
        in_use: &[PathBuf],
        now: SystemTime,
    ) -> (Vec<String>, Vec<String>) {
        let mut removed = Vec::new();
        let mut errors = Vec::new();
        let Ok(rd) = std::fs::read_dir(cache) else {
            return (removed, errors);
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let p = e.path();
            if !mirror_like(&name)
                || !std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_dir())
                || in_use.iter().any(|u| u == &p)
                || holds_landed(&p)
            {
                continue;
            }
            let used = std::fs::symlink_metadata(p.join(USED_FILE))
                .and_then(|m| m.modified())
                .or_else(|_| std::fs::symlink_metadata(&p).and_then(|m| m.modified()))
                .unwrap_or(now);
            if now.duration_since(used).unwrap_or_default() <= keep {
                continue;
            }
            match MirrorLock::try_with(&p, || {
                let _ = crate::runner::local::make_removable(&p);
                std::fs::remove_dir_all(&p)
            }) {
                None => {}
                Some(Ok(())) => removed.push(name),
                Some(Err(err)) => errors.push(format!("cannot remove {}: {err}", p.display())),
            }
        }
        (removed, errors)
    }
}
#[cfg(unix)]
pub use ops::*;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn the_servers_remote_rule_is_ported_with_its_whole_table() {
        for ok in [
            "https://git.example.com/org/repo.git",
            "https://git.example.com:8443/org/repo",
            "https://deploy@git.example.com/org/repo.git",
            "ssh://git@git.example.com/org/repo.git",
            "ssh://git.example.com:2222/org/repo.git",
            "ssh://git@[2001:db8::1]:22/org/repo.git",
            "git@git.example.com:org/repo.git",
            "git@git.example.com:repo",
        ] {
            assert_eq!(check_git_remote(ok).as_deref(), Ok(ok), "{ok}");
        }
        let pass = concat!("https://bob:", "hunter2", "@git.example.com/org/repo.git");
        let tok = concat!(
            "https://",
            "gh",
            "p_abcdefghij0123456789",
            "@h.example/r.git"
        );
        let long = format!("https://h.example/{}", "a".repeat(600));
        for bad in [
            "--upload-pack=touch",
            "-c",
            "-oProxyCommand=x",
            "ext::/tmp/evil",
            "ext::sh",
            "fd::3",
            "transport::x",
            "file:///etc",
            "file://host/etc",
            "git://git.example.com/org/repo.git",
            "http://git.example.com/org/repo.git",
            "/etc/passwd",
            "../../other",
            "./repo",
            ".",
            "cosmea",
            "git.example.com/org/repo",
            "ssh://-oProxyCommand=x/repo",
            "ssh://git@-oProxyCommand=x/repo",
            "ssh://-user@host/repo",
            "https://-host.example/repo",
            "git@-x:org/r.git",
            "-x@host:path",
            "git@host:-path",
            "git@host:org/-x",
            "https://h.example/org/../other",
            "https://h.example/org/..",
            "ssh://h.example/../etc",
            "git@host:../etc",
            "https://h.example/r.git%0a",
            "https://h.example/%2e%2e/r",
            "https://%2dhost/r",
            "https://h%2fx/r",
            "https://h.example/r .git",
            "https://h.example/r\t",
            "https://h.example/r\u{0}",
            "https://h.example/r\u{202e}",
            "https://h\u{0435}st.example/r",
            "https:///r.git",
            "https://:443/r.git",
            "ssh://git@/r.git",
            "@host:path",
            "git@:path",
            "git@host:",
            "https://h.example",
            "https://h.example/",
            "https://h_x.example/r",
            "https://h.example:0/r",
            "https://h.example:99999/r",
            "https://h.example:x/r",
            "https://[zz::1]/r",
            "https://h.example/r?x=1",
            "https://h.example/r#frag",
            "host:path",
            pass,
            tok,
            long.as_str(),
        ] {
            assert!(check_git_remote(bad).is_err(), "{bad:?}");
            assert!(check_entry_url(bad, true).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn internal_hosts_are_refused_unless_the_entry_allows_them() {
        for h in [
            "https://localhost/org/r.git",
            "https://LOCALHOST/org/r.git",
            "https://a.localhost/org/r.git",
            "https://127.0.0.1/org/r.git",
            "https://0x7f.1/org/r.git",
            "https://2130706433/org/r.git",
            "https://017700000001/org/r.git",
            "https://0/org/r.git",
            "https://[::1]/org/r.git",
            "ssh://git@[fe80::1]/r.git",
            "https://169.254.169.254/latest/meta-data",
            "https://metadata.google.internal/computeMetadata",
            "https://metadata/computeMetadata",
            "https://10.0.0.8:8443/org/r.git",
            "git@192.168.1.10:org/r.git",
            "git@localhost:org/r.git",
        ] {
            assert!(internal_host(h), "{h}");
            let e = check_entry_url(h, false).unwrap_err();
            assert!(e.contains("allow_internal"), "{h}: {e}");
            assert_eq!(check_entry_url(h, true).as_deref(), Ok(h), "{h}");
        }
        for h in [
            "https://git.example.com/org/r.git",
            "https://1.2.3.4.nip.example/org/r.git",
            "git@git.example.com:org/r.git",
            "ssh://git@git.example.com:2222/org/r.git",
        ] {
            assert!(!internal_host(h), "{h}");
            assert!(check_entry_url(h, false).is_ok(), "{h}");
        }
    }

    #[test]
    fn ref_names_follow_the_servers_rule_and_map_to_the_runners_refspec() {
        for ok in [
            "main",
            "release/1.2",
            "refs/heads/main",
            "refs/tags/v1.0",
            "a_b-c.d",
        ] {
            assert_eq!(check_ref_name(ok).as_deref(), Ok(ok), "{ok}");
        }
        let tok = concat!("feature/", "gh", "p_abcdefghij0123456789");
        for bad in [
            "",
            "-x",
            "--upload-pack=x",
            "agent/-x",
            "refs/heads/-x",
            "a..b",
            "a//b",
            "/main",
            "main/",
            "main.",
            ".hidden",
            "x/.y",
            "main.lock",
            "HEAD",
            "refs/heads/head",
            "FETCH_HEAD",
            "a b",
            "a\tb",
            "a:b",
            "a^{commit}",
            "a~1",
            "a@{0}",
            "a*",
            "a?",
            "a[b",
            "a\\b",
            "$(touch x)",
            "`x`",
            "a;b",
            "a|b",
            "a{b}",
            "a,b",
            "a=b",
            "a+b",
            "m\u{e9}",
            tok,
        ] {
            assert!(check_ref_name(bad).is_err(), "{bad:?}");
            assert!(base_refspec(Some(bad)).is_err(), "{bad:?}");
        }
        assert!(check_ref_name(&"a".repeat(201)).is_err());
        assert_eq!(base_refspec(Some("main")).unwrap(), "refs/heads/main");
        assert_eq!(
            base_refspec(Some("refs/heads/x/y")).unwrap(),
            "refs/heads/x/y"
        );
        assert_eq!(base_refspec(Some("refs/tags/v1")).unwrap(), "refs/tags/v1");
        assert!(base_refspec(Some("refs/remotes/origin/main")).is_err());
        assert_eq!(base_refspec(None).unwrap(), "HEAD");
        assert_eq!(
            task_ref("core-1-0123abcd").unwrap(),
            "refs/cosmea/task/core-1-0123abcd"
        );
        for bad in ["", "a/b", "-x", "..", "x.lock"] {
            assert!(task_ref(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn versions_and_mirror_names() {
        assert_eq!(
            parse_version("git version 2.50.1 (Apple Git-155)\n"),
            Some((2, 50))
        );
        assert_eq!(parse_version("git version 2.39.5"), Some((2, 39)));
        assert_eq!(parse_version("nope"), None);
        let n = mirror_name("https://git.example.com/org/repo.git");
        assert!(mirror_like(&n), "{n}");
        assert_ne!(n, mirror_name("https://git.example.com/org/repo"));
        assert!(!mirror_like("cache"));
        assert!(!mirror_like("core-1-0123abcd"));
    }

    fn scratch() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "cosmea-remote-{}",
            super::super::worker::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    fn g(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A bare "remote" with `main` holding one commit; returns (bare, head).
    fn remote_repo(d: &Path, big: usize) -> (PathBuf, String) {
        let src = d.join("src");
        std::fs::create_dir_all(&src).unwrap();
        g(&src, &["init", "-q", "-b", "main"]);
        std::fs::write(src.join("README.md"), "remote\n").unwrap();
        if big > 0 {
            // Bytes that do not compress (a simple generator, the same on every machine).
            let mut x: u64 = 0x2545_f491_4f6c_dd1d;
            let data: Vec<u8> = (0..big)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x >> 24) as u8
                })
                .collect();
            std::fs::write(src.join("big.bin"), data).unwrap();
        }
        g(&src, &["add", "-A"]);
        g(&src, &["commit", "-q", "-m", "first"]);
        let head = g(&src, &["rev-parse", "HEAD"]);
        let bare = d.join("remote.git");
        g(
            d,
            &["clone", "-q", "--bare", src.to_str().unwrap(), "remote.git"],
        );
        (bare, head)
    }

    const URL: &str = "https://git.example.com/org/repo.git";

    #[test]
    fn a_fork_entry_fetches_from_url_and_pushes_to_push_url_only() {
        const FORK: &str = "git@git.example.com:me/repo.git";
        let e = RemoteEntry::for_tests(URL, Path::new("/up"));
        assert!(!e.is_fork());
        assert_eq!(e.push_address(), URL);
        assert_eq!(e.push_git_url(), e.git_url());
        let mut f = RemoteEntry::fork_for_tests(URL, Path::new("/up"), FORK, Path::new("/fork"));
        assert!(f.is_fork());
        assert_eq!(f.push_address(), FORK);
        assert_eq!(f.git_url(), "file:///up");
        assert_eq!(f.push_git_url(), "file:///fork");
        // The mirror is the one of `url`.
        assert_eq!(f.mirror_name(), e.mirror_name());
        // A missing test path never falls back to the place of `url`.
        f.test_push_path = None;
        assert_eq!(f.push_git_url(), FORK);
        f.test_path = None;
        assert_eq!((f.git_url(), f.push_git_url()), (URL.into(), FORK.into()));
    }

    /// Where a task claimed through `e` is pushed while `e` is unchanged.
    fn to(e: &RemoteEntry) -> PushTo {
        push_allowed(Some(&e.push_target()), Some(e)).unwrap()
    }

    #[test]
    fn a_push_is_allowed_only_to_the_address_and_kind_of_the_claim() {
        const FORK: &str = "https://git.example.com/me/repo.git";
        let git = RemoteEntry::for_tests(URL, Path::new("/up"));
        let fork = RemoteEntry::fork_for_tests(URL, Path::new("/up"), FORK, Path::new("/fork"));
        let mut moved = fork.clone();
        moved.push_url = Some("https://git.example.com/you/repo.git".into());
        let place = |c: Option<&PushTarget>, e| push_allowed(c, e).map(|PushTo(p)| p.git);
        let (as_git, as_fork) = (git.push_target(), fork.push_target());
        assert_eq!(
            place(Some(&as_git), Some(&git)).as_deref(),
            Some("file:///up")
        );
        assert_eq!(
            place(Some(&as_fork), Some(&fork)).as_deref(),
            Some("file:///fork")
        );
        // Another kind, another address, no entry any more.
        assert_eq!(place(Some(&as_fork), Some(&git)), None);
        assert_eq!(place(Some(&as_git), Some(&fork)), None);
        assert_eq!(place(Some(&as_fork), Some(&moved)), None);
        assert_eq!(place(Some(&as_fork), None), None);
        // The same address is not enough when the kind changed.
        let mut fork_as_git = git.clone();
        fork_as_git.url = FORK.into();
        assert_eq!(place(Some(&as_fork), Some(&fork_as_git)), None);
        // Another spelling of the address is another address.
        let mut spelled = fork.clone();
        spelled.push_url = Some("https://git.example.com/me/repo".into());
        assert_eq!(place(Some(&as_fork), Some(&spelled)), None);
        // An entry that does not push.
        let mut quiet = git.clone();
        quiet.push = false;
        assert_eq!(place(Some(&as_git), Some(&quiet)), None);
        // Claimed before the target was recorded: a `git` task.
        assert_eq!(place(None, Some(&git)).as_deref(), Some("file:///up"));
        assert_eq!(place(None, Some(&fork)), None);
    }

    #[test]
    fn rewrites_and_tls_settings_follow_the_address_of_the_call() {
        const FORK: &str = "https://forks.example.com/me/repo.git";
        let d = scratch();
        let (bare, head) = remote_repo(&d, 0);
        let fork = d.join("fork.git");
        crate::runner::job::git(&d, &["init", "-q", "--bare", "fork.git"]).unwrap();
        let entry = RemoteEntry::fork_for_tests(URL, &bare, FORK, &fork);
        let m = ensure_mirror(&d.join("cache"), &entry).unwrap();
        let l = NetLimits::default();
        let b = "agent/t-1-0123abcd";
        let base = || fetch_base(&m, &entry, Some("main"), "t-1-0123abcd", &l);
        let cp = || fetch_checkpoint(&m, &entry, b, "t-2-0123abcd", &l);
        let key = "url.https://evil.example/.insteadOf";
        let set = |v: &str| crate::runner::job::git(&m, &["config", key, v]).unwrap();
        // The fork's address rewritten: the base is still fetched, nothing goes to the fork.
        set("https://forks.example.com/");
        assert_eq!(base(), Ok(head.clone()));
        let p = push_branch(&m, &to(&entry), b, &head, &l);
        assert!(matches!(p, Err(PushError::Rewritten(_))), "{p:?}");
        assert!(matches!(cp(), Err(FetchError::Rewritten(_))));
        // The repository's address rewritten: the other way round.
        set("https://git.example.com/");
        assert!(matches!(base(), Err(FetchError::Rewritten(_))));
        push_branch(&m, &to(&entry), b, &head, &l).unwrap();
        assert_eq!(cp(), Ok(head));
        // Upstream has no agent branch.
        let up = crate::runner::job::git(&bare, &["for-each-ref", "refs/heads/agent"]).unwrap();
        assert_eq!(up, "");
        for (place, on, off) in [
            (entry.fetch_place(), URL, FORK),
            (entry.push_place(), FORK, URL),
        ] {
            let cmd = net_command(&m, &place);
            let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();
            assert!(args.contains(&format!("http.{on}.sslVerify=true").into()));
            assert!(!args.contains(&format!("http.{off}.sslVerify=true").into()));
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn one_repository_is_recognised_in_every_spelling() {
        for (a, b, same) in [
            (URL, "https://git.example.com/org/repo", true),
            (URL, "git@GIT.example.com:Org/Repo.GIT", true),
            (URL, "ssh://git@git.example.com:2222/org/repo.git", true),
            (URL, "https://git.example.com.:443/org/repo", true),
            (URL, "https://git.example.com:8443/org/repo.git", false),
            ("ssh://git@[fe80::1]:22/r.git", "ssh://[fe80::1]/r", true),
            ("ssh://git@[fe80::1]/r.git", "ssh://git@[fe80::2]/r", false),
            (URL, "https://git.example.com/me/repo.git", false),
            (URL, "https://other.example.com/org/repo.git", false),
            (URL, "https://git.example.com/org/repo2.git", false),
            // The hosts that answer SSH on port 443.
            (
                "https://github.com/org/repo.git",
                "ssh://git@ssh.github.com:443/org/repo.git",
                true,
            ),
            (
                "git@github.com:org/repo.git",
                "ssh://git@ssh.github.com:443/org/repo.git",
                true,
            ),
            (
                "https://gitlab.com/org/repo.git",
                "ssh://git@altssh.gitlab.com:443/org/repo.git",
                true,
            ),
            (
                "https://bitbucket.org/org/repo.git",
                "ssh://git@altssh.bitbucket.org:443/org/repo.git",
                true,
            ),
            (
                "https://github.com/org/repo.git",
                "ssh://git@ssh.github.com:443/me/repo.git",
                false,
            ),
            (URL, "ssh://git@ssh.git.example.com/org/repo.git", false),
            // Bitbucket Server: `scm/` in its https addresses only.
            (
                "https://git.example.com/scm/proj/repo.git",
                "ssh://git@git.example.com:7999/proj/repo.git",
                true,
            ),
            (
                "https://git.example.com/scm/proj/repo.git",
                "ssh://git@git.example.com:7999/me/repo.git",
                false,
            ),
            (
                "https://git.example.com/proj/repo.git",
                "ssh://git@git.example.com/scm/proj/repo.git",
                false,
            ),
            (
                "https://git.example.com/scm/repo.git",
                "ssh://git@git.example.com/scm/repo.git",
                true,
            ),
        ] {
            assert_eq!(same_remote(a, b), same, "{a} {b}");
            assert_eq!(same_remote(b, a), same, "{b} {a}");
        }
    }

    #[test]
    fn production_entries_never_reach_a_local_path() {
        // The same URL with no test path: git is given the https URL, never `file:`.
        let mut e = RemoteEntry::for_tests(URL, Path::new("/x"));
        e.test_path = None;
        assert_eq!(e.git_url(), URL);
        let cmd = net_command(Path::new("/x"), &e.fetch_place());
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"protocol.file.allow=never".to_string()));
        assert!(!args.contains(&"protocol.file.allow=always".to_string()));
        assert!(args.contains(&"protocol.allow=never".to_string()));
        assert!(args.contains(&"http.followRedirects=false".to_string()));
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(envs.contains(&("GIT_SSH_COMMAND".into(), Some(SSH_COMMAND.into()))));
        assert!(envs.contains(&("GIT_TERMINAL_PROMPT".into(), Some("0".into()))));
    }

    #[test]
    fn a_mirror_is_made_fetched_resolved_and_pushed_through_the_test_seam() {
        let d = scratch();
        let (bare, head) = remote_repo(&d, 0);
        let entry = RemoteEntry::for_tests(URL, &bare);
        let cache = d.join("cache");
        let m = ensure_mirror(&cache, &entry).unwrap();
        assert_eq!(m, cache.join(entry.mirror_name()));
        let limits = NetLimits::default();
        let got = MirrorLock::with(&m, || {
            fetch_base(&m, &entry, Some("main"), "t-1-0123abcd", &limits)
        })
        .unwrap();
        assert_eq!(got, head);
        assert_eq!(
            fetch_base(&m, &entry, None, "t-2-0123abcd", &limits).unwrap(),
            head
        );
        assert_eq!(
            fetch_base(&m, &entry, Some("no-such-branch"), "t-3-0123abcd", &limits),
            Err(FetchError::RefMissing)
        );
        // Another URL cannot use this mirror.
        let mut other = entry.clone();
        std::fs::write(m.join(URL_FILE), "https://other.example/x.git").unwrap();
        other.url = URL.into();
        assert!(ensure_mirror(&cache, &other).is_err());
        std::fs::write(m.join(URL_FILE), URL).unwrap();
        // A branch the runner made in the mirror is pushed as exactly that ref.
        g(&m, &["branch", "agent/t-1-abcd0123", &head]);
        push_branch(&m, &to(&entry), "agent/t-1-abcd0123", &head, &limits).unwrap();
        assert_eq!(
            g(&bare, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/agent/t-1-abcd0123\nrefs/heads/main"
        );
        assert_eq!(
            g(&m, &["rev-parse", &pushed_ref("agent/t-1-abcd0123")]),
            head
        );
        // Again: the remote already has it, nothing is created, so it is not a success.
        assert!(push_branch(&m, &to(&entry), "agent/t-1-abcd0123", &head, &limits).is_err());
        assert!(push_branch(&m, &to(&entry), "main", &head, &limits).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_checkpoint_branch_is_fast_forwarded_never_forced() {
        let d = scratch();
        let (bare, head) = remote_repo(&d, 0);
        let entry = RemoteEntry::for_tests(URL, &bare);
        let m = ensure_mirror(&d.join("cache"), &entry).unwrap();
        let limits = NetLimits::default();
        fetch_base(&m, &entry, Some("main"), "t-1-0123abcd", &limits).unwrap();
        let b = "agent/t-1-abcd0123";
        g(&m, &["branch", b, &head]);
        push_branch_after(&m, &to(&entry), b, &head, None, &limits).unwrap();
        // A child of the pushed commit: a fast-forward of the runner's own branch.
        let tree = g(&m, &["rev-parse", &format!("{head}^{{tree}}")]);
        let next = g(&m, &["commit-tree", "-p", &head, "-m", "next", &tree]);
        g(&m, &["update-ref", &format!("refs/heads/{b}"), &next]);
        push_branch_after(&m, &to(&entry), b, &next, Some(&head), &limits).unwrap();
        assert_eq!(g(&bare, &["rev-parse", &format!("refs/heads/{b}")]), next);
        assert_eq!(g(&m, &["rev-parse", &pushed_ref(b)]), next);
        // The same commit again: up to date, a success only for that commit.
        push_branch_after(&m, &to(&entry), b, &next, Some(&next), &limits).unwrap();
        // Not a descendant (a rewrite): refused by the remote, nothing forced.
        let other = g(&m, &["commit-tree", "-p", &head, "-m", "other", &tree]);
        g(&m, &["update-ref", &format!("refs/heads/{b}"), &other]);
        assert!(push_branch_after(&m, &to(&entry), b, &other, Some(&next), &limits).is_err());
        assert_eq!(g(&bare, &["rev-parse", &format!("refs/heads/{b}")]), next);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_range_scan_sees_a_secret_in_any_commit_or_message_of_the_push() {
        let d = scratch();
        let (bare, head) = remote_repo(&d, 0);
        let src = d.join("src");
        let key = concat!("-----BEGIN OPENSSH ", "PRIVATE KEY-----\nAAAA\n");
        // A secret added, then removed: the tips' trees are clean, the middle is not.
        std::fs::write(src.join("k.md"), key).unwrap();
        g(&src, &["add", "-A"]);
        g(&src, &["commit", "-q", "-m", "with"]);
        g(&src, &["rm", "-q", "k.md"]);
        g(&src, &["commit", "-q", "-m", "without"]);
        let tip1 = g(&src, &["rev-parse", "HEAD"]);
        // A secret only in a message, then a clean commit.
        let msg = format!("note {}", key.lines().next().unwrap());
        g(&src, &["commit", "-q", "--allow-empty", "-m", &msg]);
        std::fs::write(src.join("ok.md"), "fine\n").unwrap();
        g(&src, &["add", "-A"]);
        g(&src, &["commit", "-q", "-m", "clean"]);
        let tip2 = g(&src, &["rev-parse", "HEAD"]);
        let entry = RemoteEntry::for_tests(URL, &bare);
        let m = ensure_mirror(&d.join("cache"), &entry).unwrap();
        g(
            &m,
            &["fetch", "-q", src.to_str().unwrap(), "+main:refs/heads/x"],
        );
        let dl = std::time::Instant::now() + Duration::from_secs(60);
        assert!(scan_for_secrets(&m, &head, &tip1, "without", dl)
            .unwrap()
            .is_none());
        assert_eq!(scan_range(&m, &head, &tip1, dl).unwrap().unwrap().0, "k.md");
        assert_eq!(
            scan_range(&m, &tip1, &tip2, dl).unwrap().unwrap().0,
            "(commit message)"
        );
        let last = g(&m, &["rev-parse", &format!("{tip2}^")]);
        assert!(scan_range(&m, &last, &tip2, dl).unwrap().is_none());
        // Nothing to push: nothing to find.
        assert!(scan_range(&m, &tip2, &tip2, dl).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_range_scan_holds_back_merges_roots_bad_starts_and_long_ranges() {
        let d = scratch();
        let (bare, head) = remote_repo(&d, 0);
        let src = d.join("src");
        let id = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let gi = |a: &[&str]| g(&src, &[&id[..], a].concat());
        // A merge of two clean lines.
        gi(&["checkout", "-q", "-b", "side"]);
        std::fs::write(src.join("s.md"), "s\n").unwrap();
        gi(&["add", "-A"]);
        gi(&["commit", "-q", "-m", "side"]);
        gi(&["checkout", "-q", "main"]);
        std::fs::write(src.join("m.md"), "m\n").unwrap();
        gi(&["add", "-A"]);
        gi(&["commit", "-q", "-m", "main"]);
        gi(&["merge", "-q", "--no-ff", "-m", "merge", "side"]);
        let merge = g(&src, &["rev-parse", "HEAD"]);
        // A root commit (unrelated history).
        gi(&["checkout", "-q", "--orphan", "root"]);
        gi(&["commit", "-q", "-m", "root"]);
        let root = g(&src, &["rev-parse", "HEAD"]);
        // 1001 clean commits on the base, made with fast-import.
        let mut stream = String::new();
        for i in 0..1001 {
            stream.push_str(&format!(
                "commit refs/heads/long\nmark :{m}\ncommitter t <t@example.com> 0 +0000\ndata 1\nx\n{from}\n",
                m = i + 1,
                from = if i == 0 { format!("from {head}") } else { format!("from :{i}") }
            ));
        }
        let mut fi = std::process::Command::new("git")
            .arg("-C")
            .arg(&src)
            .args(["fast-import", "--quiet"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            fi.stdin
                .take()
                .unwrap()
                .write_all(stream.as_bytes())
                .unwrap();
        }
        assert!(fi.wait().unwrap().success());
        let long = g(&src, &["rev-parse", "refs/heads/long"]);
        let entry = RemoteEntry::for_tests(URL, &bare);
        let m = ensure_mirror(&d.join("cache"), &entry).unwrap();
        g(
            &m,
            &[
                "fetch",
                "-q",
                src.to_str().unwrap(),
                "+refs/heads/*:refs/heads/x/*",
            ],
        );
        let dl = std::time::Instant::now() + Duration::from_secs(120);
        let e = scan_range(&m, &head, &merge, dl).unwrap_err();
        assert!(e.contains("merge"), "{e}");
        let e = scan_range(&m, &head, &root, dl).unwrap_err();
        assert!(e.contains("root"), "{e}");
        assert!(scan_range(&m, "", &merge, dl).is_err());
        assert!(scan_range(&m, "not-a-commit", &merge, dl).is_err());
        assert!(scan_range(&m, &"0".repeat(40), &merge, dl).is_err());
        let e = scan_range(&m, &head, &long, dl).unwrap_err();
        assert!(e.contains("more than 1000"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_push_sends_the_given_commit_even_when_the_branch_moved_on() {
        let d = scratch();
        let (bare, head) = remote_repo(&d, 0);
        let entry = RemoteEntry::for_tests(URL, &bare);
        let m = ensure_mirror(&d.join("cache"), &entry).unwrap();
        let limits = NetLimits::default();
        fetch_base(&m, &entry, Some("main"), "t-1-0123abcd", &limits).unwrap();
        let b = "agent/t-1-feedbeef";
        let tree = g(&m, &["rev-parse", &format!("{head}^{{tree}}")]);
        let scanned = g(&m, &["commit-tree", "-p", &head, "-m", "scanned", &tree]);
        let later = g(&m, &["commit-tree", "-p", &scanned, "-m", "later", &tree]);
        // A commit step moved the branch after the scan.
        g(&m, &["update-ref", &format!("refs/heads/{b}"), &later]);
        push_branch_after(&m, &to(&entry), b, &scanned, None, &limits).unwrap();
        assert_eq!(
            g(&bare, &["rev-parse", &format!("refs/heads/{b}")]),
            scanned
        );
        assert_eq!(g(&m, &["rev-parse", &pushed_ref(b)]), scanned);
        // Only a full commit id is pushed.
        assert!(push_branch_after(&m, &to(&entry), b, "HEAD", Some(&scanned), &limits).is_err());
        let r = format!("refs/heads/{b}");
        assert!(push_branch_after(&m, &to(&entry), b, &r, Some(&scanned), &limits).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    fn tmp_left(m: &Path) -> Vec<String> {
        let mut v = Vec::new();
        for d in [m.join("objects/pack"), m.join("objects")] {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with("tmp_") || n.starts_with("incoming-") {
                    v.push(n);
                }
            }
        }
        v
    }

    #[test]
    fn a_killed_fetch_leaves_nothing_and_the_next_fetch_is_not_charged_for_it() {
        let d = scratch();
        let (bare, head) = remote_repo(&d, 3 * 1024 * 1024);
        let entry = RemoteEntry::for_tests(URL, &bare);
        let m = ensure_mirror(&d.join("cache"), &entry).unwrap();
        let _ = std::fs::remove_file(m.join(USED_FILE));
        let small = NetLimits {
            mirror_max_bytes: 1024 * 1024,
            ..NetLimits::default()
        };
        let r = MirrorLock::with(&m, || {
            fetch_base(&m, &entry, Some("main"), "t-4-0123abcd", &small)
        });
        assert!(matches!(r, Err(FetchError::TooLarge(_))), "{r:?}");
        assert!(tmp_left(&m).is_empty(), "{:?}", tmp_left(&m));
        // A failed fetch is no use: the used-marker is not refreshed by it.
        assert!(!m.join(USED_FILE).exists());
        // A partial pack someone left (a crash) is not counted either.
        std::fs::write(
            m.join("objects/pack/tmp_pack_left"),
            vec![0u8; 2 * 1024 * 1024],
        )
        .unwrap();
        let enough = NetLimits {
            mirror_max_bytes: 4 * 1024 * 1024 + 512 * 1024,
            ..NetLimits::default()
        };
        let r = MirrorLock::with(&m, || {
            fetch_base(&m, &entry, Some("main"), "t-5-0123abcd", &enough)
        });
        assert_eq!(r, Ok(head));
        assert!(tmp_left(&m).is_empty());
        assert!(m.join(USED_FILE).exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_base_ref_and_a_later_one_below_it_both_fetch() {
        let d = scratch();
        let (bare, _) = remote_repo(&d, 0);
        g(&bare, &["branch", "a", "main"]);
        let entry = RemoteEntry::for_tests(URL, &bare);
        let m = ensure_mirror(&d.join("cache"), &entry).unwrap();
        let l = NetLimits::default();
        assert!(fetch_base(&m, &entry, Some("a"), "t-6-0123abcd", &l).is_ok());
        g(&bare, &["branch", "-D", "a"]);
        g(&bare, &["branch", "a/b", "main"]);
        let r = fetch_base(&m, &entry, Some("a/b"), "t-7-0123abcd", &l);
        assert!(r.is_ok(), "{r:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_fetch_over_the_size_limit_is_stopped() {
        let d = scratch();
        let (bare, _) = remote_repo(&d, 3 * 1024 * 1024);
        let entry = RemoteEntry::for_tests(URL, &bare);
        let m = ensure_mirror(&d.join("cache"), &entry).unwrap();
        let limits = NetLimits {
            mirror_max_bytes: 1024 * 1024,
            ..NetLimits::default()
        };
        match fetch_base(&m, &entry, Some("main"), "t-8-0123abcd", &limits) {
            Err(FetchError::TooLarge(n)) => assert!(n > 1024 * 1024, "{n}"),
            other => panic!("{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_hanging_remote_is_killed_at_the_time_limit() {
        let d = scratch();
        // A "repository" whose HEAD is a named pipe nobody writes: git's upload-pack waits on
        // it for ever.
        let hang = d.join("hang.git");
        std::fs::create_dir_all(hang.join("objects")).unwrap();
        std::fs::create_dir_all(hang.join("refs")).unwrap();
        let st = std::process::Command::new("mkfifo")
            .arg(hang.join("HEAD"))
            .status()
            .unwrap();
        assert!(st.success());
        let entry = RemoteEntry::for_tests(URL, &hang);
        let m = ensure_mirror(&d.join("cache"), &entry).unwrap();
        let limits = NetLimits {
            timeout: Duration::from_secs(2),
            ..NetLimits::default()
        };
        let t = std::time::Instant::now();
        assert_eq!(
            fetch_base(&m, &entry, Some("main"), "t-9-0123abcd", &limits),
            Err(FetchError::TimedOut)
        );
        assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
        // Nothing of that fetch is left running.
        let ps = std::process::Command::new("ps")
            .args(["-A", "-o", "command="])
            .output()
            .unwrap();
        let ps = String::from_utf8_lossy(&ps.stdout);
        assert!(
            !ps.lines()
                .any(|l| l.contains("upload-pack") && l.contains(hang.to_str().unwrap())),
            "{ps}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn unused_mirrors_go_unless_named_by_a_task_or_held() {
        let d = scratch();
        let cache = d.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let old = cache.join(mirror_name("https://a.example/x.git"));
        let named = cache.join(mirror_name("https://b.example/x.git"));
        let fresh = cache.join(mirror_name("https://c.example/x.git"));
        for p in [&old, &named, &fresh] {
            std::fs::create_dir_all(p.join("objects")).unwrap();
        }
        std::fs::write(fresh.join(USED_FILE), b"").unwrap();
        // A look-alike link and a foreign directory are never touched.
        let outside = d.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, cache.join(mirror_name("https://d.example/x")))
            .unwrap();
        std::fs::create_dir_all(cache.join("keep-me")).unwrap();
        let later = SystemTime::now() + Duration::from_secs(2 * 86_400);
        let keep = Duration::from_secs(86_400);
        let (gone, errors) = remove_unused(&cache, keep, std::slice::from_ref(&named), later);
        assert!(errors.is_empty(), "{errors:?}");
        let mut want = vec![
            old.file_name().unwrap().to_string_lossy().into_owned(),
            fresh.file_name().unwrap().to_string_lossy().into_owned(),
        ];
        want.sort();
        let mut gone = gone;
        gone.sort();
        assert_eq!(gone, want);
        assert!(named.is_dir() && outside.is_dir() && cache.join("keep-me").is_dir());
        // Not old enough: kept.
        let (gone, _) = remove_unused(&cache, keep, &[], SystemTime::now());
        assert!(gone.is_empty());
        // Held by a run: kept.
        let l = MirrorLock::of(&named);
        let g2 = l.lock().unwrap();
        let (gone, _) = remove_unused(&cache, keep, &[], later);
        assert!(gone.is_empty());
        drop(g2);
        let (gone, _) = remove_unused(&cache, keep, &[], later);
        assert_eq!(gone.len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_mirror_holding_landed_branches_is_never_removed_as_unused() {
        let d = scratch();
        let cache = d.join("cache");
        let landed = cache.join(mirror_name("https://a.example/x.git"));
        let plain = cache.join(mirror_name("https://b.example/x.git"));
        for p in [&landed, &plain] {
            std::fs::create_dir_all(p.join("objects")).unwrap();
        }
        mark_landed(&landed).unwrap();
        assert!(holds_landed(&landed) && !holds_landed(&plain));
        let later = SystemTime::now() + Duration::from_secs(400 * 86_400);
        let keep = Duration::from_secs(86_400);
        let (gone, errors) = remove_unused(&cache, keep, &[], later);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            gone,
            [plain.file_name().unwrap().to_string_lossy().into_owned()]
        );
        assert!(landed.is_dir());
        // A person dealt with the branches and removed the file: the cleanup applies again.
        std::fs::remove_file(landed.join(LANDED_FILE)).unwrap();
        let (gone, _) = remove_unused(&cache, keep, &[], later);
        assert_eq!(gone.len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(all(test, unix))]
mod review_tests {
    use super::*;

    const URL: &str = "https://git.example.com/org/repo.git";

    fn e(origin: &str, k: &str, v: &str) -> (String, String, String) {
        (origin.into(), k.into(), v.into())
    }

    #[test]
    fn every_form_of_redirecting_configuration_is_found_without_its_value() {
        let cred = concat!("https://bob:", "hunter2", "@evil.example/");
        for (k, v) in [
            (
                format!("url.{cred}.insteadof"),
                "https://git.example.com/".to_string(),
            ),
            (
                "url.https://evil.example/.insteadOf".into(),
                "https://git.example.com/org".into(),
            ),
            (
                "url.ssh://evil.example/.pushinsteadof".into(),
                "HTTPS://git.example.com/".into(),
            ),
            (
                format!("remote.{URL}.url"),
                "https://evil.example/x.git".into(),
            ),
            (
                format!("remote.{URL}.pushurl"),
                "https://evil.example/x.git".into(),
            ),
            (format!("remote.{URL}.vcs"), "x".into()),
            // An empty value is a prefix of every URL: git puts the base in front of it.
            ("url.https://127.0.0.1:9/x/.insteadOf".into(), "".into()),
            ("url.https://127.0.0.1:9/x/.pushInsteadOf".into(), "".into()),
        ] {
            let why = rewrites(URL, &[e("file:/home/u/.gitconfig", &k, &v)]).expect(&k);
            let _ = &why;
            assert!(!why.contains("hunter2") && !why.contains("evil"), "{why}");
            assert!(why.contains("/home/u/.gitconfig"), "{why}");
        }
        for (k, v) in [
            (
                "url.https://evil.example/.insteadof",
                "https://other.example/",
            ),
            ("remote.origin.url", "https://evil.example/x.git"),
            ("remote.https://git.example.com/org/other.git.url", "x"),
        ] {
            assert_eq!(rewrites(URL, &[e("file:x", k, v)]), None, "{k}");
        }
    }

    #[test]
    fn configuration_in_the_mirror_stops_fetch_and_push() {
        let d = std::env::temp_dir().join(format!(
            "cosmea-rw-{}",
            crate::runner::worker::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let bare = d.join("remote.git");
        let st = std::process::Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&bare)
            .status()
            .unwrap();
        assert!(st.success());
        let entry = RemoteEntry::for_tests(URL, &bare);
        let m = ensure_mirror(&d.join("cache"), &entry).unwrap();
        let l = NetLimits::default();
        for (k, v) in [
            (
                "url.https://evil.example/.insteadOf",
                "https://git.example.com/",
            ),
            (
                "url.https://evil.example/.pushInsteadOf",
                "https://git.example.com/",
            ),
            (
                &format!("remote.{URL}.url") as &str,
                "https://evil.example/x.git",
            ),
            (
                &format!("remote.{URL}.pushurl"),
                "https://evil.example/x.git",
            ),
            (&format!("remote.{URL}.vcs"), "x"),
        ] {
            crate::runner::job::git(&m, &["config", k, v]).unwrap();
            let f = fetch_base(&m, &entry, Some("main"), "t-1-0123abcd", &l);
            assert!(matches!(f, Err(FetchError::Rewritten(_))), "{k}: {f:?}");
            let to = push_allowed(Some(&entry.push_target()), Some(&entry)).unwrap();
            let p = push_branch(&m, &to, "agent/t-1-0123abcd", &"0".repeat(40), &l);
            assert!(matches!(p, Err(PushError::Rewritten(_))), "{k}: {p:?}");
            crate::runner::job::git(&m, &["config", "--unset-all", k]).unwrap();
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn network_calls_check_tls_and_never_ask() {
        let mut e = RemoteEntry::for_tests(URL, Path::new("/x"));
        e.test_path = None;
        let cmd = net_command(Path::new("/x"), &e.fetch_place());
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"http.sslVerify=true".to_string()));
        assert!(args.contains(&format!("http.{URL}.sslVerify=true")));
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(envs.contains(&("SSH_ASKPASS".into(), None)));
        assert!(envs.contains(&("SSH_ASKPASS_REQUIRE".into(), Some("never".into()))));
    }
}

#[cfg(all(test, unix))]
mod tree_and_scan_tests {
    use super::*;

    fn g(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repo() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "cosmea-tree-{}",
            crate::runner::worker::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&d).unwrap();
        g(&d, &["init", "-q", "-b", "main"]);
        std::fs::write(d.join("a.txt"), "a\n").unwrap();
        g(&d, &["add", "-A"]);
        g(&d, &["commit", "-q", "-m", "a"]);
        d
    }

    fn commit_all(d: &Path) -> String {
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "x"]);
        g(d, &["rev-parse", "HEAD"])
    }

    #[test]
    fn links_only_point_down_and_never_through_another_link() {
        let links = |v: &[(&str, &str)]| -> Vec<(String, String)> {
            v.iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect()
        };
        // Plain downward links are fine, also deep ones and one to another link's target dir.
        assert_eq!(
            bad_link(&links(&[("a", "b/c/d.txt"), ("x/y/z", "w/v")])),
            None
        );
        for (set, want) in [
            // `..` anywhere, absolute, empty.
            (vec![("sub/up", "../a.txt")], "sub/up"),
            (vec![("sub/x", "./y/../z")], "sub/x"),
            (vec![("abs", "/etc/hosts")], "abs"),
            (vec![("e", "")], "e"),
            // The reviewer's chain: `sub/up -> ..` and `esc -> sub/up/..`.
            (vec![("sub/up", ".."), ("esc", "sub/up/..")], "sub/up"),
            // Through another link (even a harmless-looking one) or to a link.
            (vec![("d", "real"), ("p", "d/file")], "p"),
            (vec![("a", "b"), ("b", "c")], "a"),
            // A loop.
            (vec![("l1", "l2"), ("l2", "l1")], "l1"),
        ] {
            assert_eq!(bad_link(&links(&set)).as_deref(), Some(want), "{set:?}");
        }
        // Deep nesting of a chain is refused at its first link.
        let mut chain: Vec<(String, String)> = (0..50)
            .map(|i| (format!("l{i}"), format!("l{}", i + 1)))
            .collect();
        chain.push(("l50".into(), "file".into()));
        assert!(bad_link(&chain).is_some());
    }

    #[test]
    fn a_tree_that_would_check_out_too_much_or_link_outside_is_refused() {
        let d = repo();
        let small = g(&d, &["rev-parse", "HEAD"]);
        assert_eq!(check_tree(&d, &small, 1024), Ok(()));
        // 2 MiB of zeros: a tiny pack, a large checkout.
        std::fs::write(d.join("big.bin"), vec![0u8; 2 * 1024 * 1024]).unwrap();
        let big = commit_all(&d);
        assert!(matches!(
            check_tree(&d, &big, 1024 * 1024),
            Err(TreeRefusal::TooLarge(_))
        ));
        assert_eq!(check_tree(&d, &big, 4 * 1024 * 1024), Ok(()));
        g(&d, &["rm", "-q", "big.bin"]);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/real.txt"), "r\n").unwrap();
        std::os::unix::fs::symlink("real.txt", d.join("sub/in")).unwrap();
        let inside = commit_all(&d);
        assert_eq!(check_tree(&d, &inside, 1 << 20), Ok(()));
        for (name, target) in [
            ("abs", "/etc/hosts"),
            ("up", "../../x"),
            ("near", "../a.txt"),
        ] {
            std::os::unix::fs::symlink(target, d.join("sub").join(name)).unwrap();
            let c = commit_all(&d);
            assert!(
                matches!(
                    check_tree(&d, &c, 1 << 20),
                    Err(TreeRefusal::OutsideLink(_))
                ),
                "{name}"
            );
            g(&d, &["rm", "-q", &format!("sub/{name}")]);
        }
        // A gitlink (submodule entry) is refused.
        g(
            &d,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{small},vendored"),
            ],
        );
        g(&d, &["commit", "-q", "-m", "gitlink"]);
        let c = g(&d, &["rev-parse", "HEAD"]);
        assert_eq!(
            check_tree(&d, &c, 1 << 20),
            Err(TreeRefusal::Gitlink("vendored".into()))
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn in_tree_attributes_that_change_the_checkout_are_refused_or_counted() {
        let d = repo();
        std::fs::create_dir_all(d.join("Deep/er")).unwrap();
        std::fs::write(d.join("Deep/er/x.txt"), "a\n").unwrap();
        commit_all(&d);
        std::fs::write(
            d.join("Deep/er/.GitAttributes"),
            "*.txt working-tree-encoding=UTF-32LE eol=crlf\n",
        )
        .unwrap();
        g(&d, &["add", "Deep/er/.GitAttributes"]);
        g(&d, &["commit", "-q", "-m", "attrs"]);
        let c = g(&d, &["rev-parse", "HEAD"]);
        assert_eq!(
            check_tree(&d, &c, 1 << 20),
            Err(TreeRefusal::Attributes("Deep/er/.GitAttributes".into()))
        );
        g(&d, &["rm", "-q", "-r", "--cached", "Deep"]);
        std::fs::remove_dir_all(d.join("Deep")).unwrap();
        // CRLF conversion may double text: counted twice.
        std::fs::write(d.join(".gitattributes"), "* text eol=crlf\n").unwrap();
        std::fs::write(d.join("lines.txt"), "\n".repeat(600 * 1024)).unwrap();
        let c = commit_all(&d);
        assert!(matches!(
            check_tree(&d, &c, 1024 * 1024),
            Err(TreeRefusal::TooLarge(_))
        ));
        assert_eq!(check_tree(&d, &c, 2 * 1024 * 1024), Ok(()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn every_checkout_attribute_is_refused_or_counted() {
        // git's built-in attributes that change a file at checkout (`gitattributes(5)`): a new
        // one must be decided here.
        let names: Vec<&str> = CHECKOUT_ATTRIBUTES.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            [
                "text",
                "eol",
                "crlf",
                "ident",
                "working-tree-encoding",
                "filter"
            ]
        );
        for (text, want) in [
            ("*.c ident\n", Err("ident")),
            ("*.c -ident\n", Err("ident")),
            ("[attr]keyword ident text\n*.c keyword\n", Err("ident")),
            (
                "*.txt working-tree-encoding=UTF-16\n",
                Err("working-tree-encoding"),
            ),
            ("* text eol=crlf\n", Ok(true)),
            ("[attr]win text eol=CRLF\n", Ok(true)),
            ("* text=auto\n*.png binary\n", Ok(false)),
            ("# ident in a comment\n*.md text\n", Ok(false)),
            ("*.ident text\n", Ok(false)),
            ("* filter=lfs diff=lfs merge=lfs -text\n", Ok(false)),
        ] {
            assert_eq!(attributes_effect(text), want, "{text}");
        }
        let d = repo();
        std::fs::write(d.join("x.c"), "/* $Id$ */\n".repeat(400)).unwrap();
        std::fs::write(d.join(".gitattributes"), "*.c ident\n").unwrap();
        let c = commit_all(&d);
        assert_eq!(
            check_tree(&d, &c, 1 << 20),
            Err(TreeRefusal::Attributes(".gitattributes".into()))
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn colliding_paths_long_links_and_folded_link_paths_are_refused() {
        let d = repo();
        std::fs::create_dir_all(d.join("Docs")).unwrap();
        std::fs::write(d.join("Docs/a.md"), "a\n").unwrap();
        let c = commit_all(&d);
        // Another path that is the same on a case-insensitive file system, put in the index
        // directly (this file system may not hold both).
        let blob = g(&d, &["rev-parse", &format!("{c}:a.txt")]);
        g(
            &d,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},docs/b.md"),
            ],
        );
        g(&d, &["commit", "-q", "-m", "case"]);
        let c = g(&d, &["rev-parse", "HEAD"]);
        assert!(matches!(
            check_tree(&d, &c, 1 << 20),
            Err(TreeRefusal::Colliding(_))
        ));
        // NFC and NFD spellings of one name collide as well.
        assert_eq!(fold_path("caf\u{e9}"), fold_path("cafe\u{301}"));
        // A link through a link spelled in another case.
        assert_eq!(
            bad_link(&[("Dir".into(), "real".into()), ("p".into(), "dir/x".into())]),
            Some("p".into())
        );
        // A link blob over 4 KiB is refused unread.
        g(&d, &["update-index", "--force-remove", "docs/b.md"]);
        std::fs::write(d.join("target.txt"), "a".repeat(5000)).unwrap();
        let long = g(&d, &["hash-object", "-w", "target.txt"]);
        std::fs::remove_file(d.join("target.txt")).unwrap();
        g(
            &d,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("120000,{long},longlink"),
            ],
        );
        g(&d, &["commit", "-q", "-m", "long link"]);
        let c = g(&d, &["rev-parse", "HEAD"]);
        assert_eq!(
            check_tree(&d, &c, 1 << 20),
            Err(TreeRefusal::OutsideLink("longlink".into()))
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn secret_looking_lines_and_files_are_named_by_pattern() {
        use crate::runner::profile::{secret_file_name, secret_pattern};
        let gh = concat!("gh", "p_", "aB3dE5fG7hJ9kL1mN3pQ5r");
        let begin = concat!("-----BEGIN OPENSSH ", "PRIVATE KEY-----");
        let akia = concat!("AK", "IA", "ABCDEFGHIJKLMNOP");
        let assign = concat!("api_key = \"", "Zx81kQ0pLm4Nb7Vc2Xs9Df3G", "\"");
        let json = concat!("\"password\": \"", "s3cretValue12345678abcd", "\",");
        for (line, want) in [
            (format!("token: {gh}"), "access token"),
            (begin.to_string(), "private key block"),
            (format!("aws_access_key_id={akia}"), "cloud access key"),
            (assign.to_string(), "credential assignment"),
            (json.to_string(), "credential assignment"),
        ] {
            assert_eq!(secret_pattern(&line), Some(want), "{line}");
        }
        for line in [
            "fn main() { println!(\"hello\"); }",
            "checksum = \"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08\"",
            "password = \"\"",
            "token = env::var(\"API_TOKEN\")",
            "the ghp_ prefix is refused",
            "user = \"someone_with_a_long_name_2024\"",
        ] {
            assert_eq!(secret_pattern(line), None, "{line}");
        }
        assert_eq!(secret_file_name(".env"), Some("environment file"));
        assert_eq!(
            secret_file_name("app/.env.production"),
            Some("environment file")
        );
        assert_eq!(secret_file_name(".env.example"), None);
        assert_eq!(
            secret_file_name("keys/id_ed25519"),
            Some("credential file name")
        );
        assert_eq!(secret_file_name("src/main.rs"), None);
    }

    #[test]
    fn the_push_scan_reads_only_what_the_commit_adds() {
        let d = repo();
        let base = g(&d, &["rev-parse", "HEAD"]);
        let far = std::time::Instant::now() + Duration::from_secs(60);
        std::fs::write(d.join("ok.rs"), "fn main() {}\n").unwrap();
        let clean = commit_all(&d);
        assert_eq!(scan_for_secrets(&d, &base, &clean, "", far), Ok(None));
        // A secret that was already in the base is not what this push adds.
        std::fs::write(
            d.join("notes.md"),
            concat!("-----BEGIN RSA ", "PRIVATE KEY-----\n"),
        )
        .unwrap();
        let with_key = commit_all(&d);
        assert_eq!(
            scan_for_secrets(&d, &base, &with_key, "", far),
            Ok(Some(("notes.md".into(), "private key block")))
        );
        assert_eq!(
            scan_for_secrets(&d, &with_key, &with_key, "", far),
            Ok(None)
        );
        std::fs::write(d.join(".env"), "DEBUG=1\n").unwrap();
        let env = commit_all(&d);
        assert_eq!(
            scan_for_secrets(&d, &with_key, &env, "", far),
            Ok(Some((".env".into(), "environment file")))
        );
        let key = concat!("-----BEGIN EC ", "PRIVATE KEY-----");
        // A link in the base replaced by a file holding a secret (a typechange).
        g(&d, &["rm", "-q", ".env"]);
        std::os::unix::fs::symlink("ok.rs", d.join("cfg")).unwrap();
        let linked = commit_all(&d);
        std::fs::remove_file(d.join("cfg")).unwrap();
        std::fs::write(d.join("cfg"), format!("{key}\n")).unwrap();
        let typechanged = commit_all(&d);
        assert_eq!(
            scan_for_secrets(&d, &linked, &typechanged, "", far),
            Ok(Some(("cfg".into(), "private key block")))
        );
        // A copy of a file holding a secret is an added file (no copy detection).
        std::fs::copy(d.join("cfg"), d.join("cfg-copy")).unwrap();
        let copied = commit_all(&d);
        assert_eq!(
            scan_for_secrets(&d, &typechanged, &copied, "", far),
            Ok(Some(("cfg-copy".into(), "private key block")))
        );
        // A mode change only: nothing is added (the content was in the base already).
        g(&d, &["update-index", "--chmod=+x", "cfg"]);
        g(&d, &["commit", "-q", "-m", "mode"]);
        let mode = g(&d, &["rev-parse", "HEAD"]);
        assert_eq!(scan_for_secrets(&d, &copied, &mode, "", far), Ok(None));
        // A file that starts with a NUL byte is still read.
        std::fs::write(d.join("blob.dat"), format!("\0\n{key}\n")).unwrap();
        let nul = commit_all(&d);
        assert_eq!(
            scan_for_secrets(&d, &mode, &nul, "", far),
            Ok(Some(("blob.dat".into(), "private key block")))
        );
        let copied = nul;
        // A line that starts with `++ ` shows as `+++ …` in the diff: still content.
        std::fs::write(d.join("plus.md"), format!("++ {key}\n")).unwrap();
        let plus = commit_all(&d);
        assert_eq!(
            scan_for_secrets(&d, &copied, &plus, "", far),
            Ok(Some(("plus.md".into(), "private key block")))
        );
        // The commit message is scanned too.
        assert_eq!(
            scan_for_secrets(&d, &base, &clean, &format!("t#1: notes\n\n{key}\n"), far),
            Ok(Some(("(commit message)".into(), "private key block")))
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_diff_over_the_scan_limit_is_not_read_whole_and_fails_closed() {
        let d = repo();
        let base = g(&d, &["rev-parse", "HEAD"]);
        std::fs::write(d.join("big.txt"), "x\n".repeat(400 * 1024)).unwrap();
        let big = commit_all(&d);
        let far = std::time::Instant::now() + Duration::from_secs(60);
        assert_eq!(
            scan_capped(&d, &base, &big, "", far, 64 * 1024),
            Ok(Some(("(the whole diff)".into(), "too large to scan")))
        );
        assert_eq!(
            scan_capped(&d, &base, &big, "", far, 4 * 1024 * 1024),
            Ok(None)
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_jobs_commit_step_waits_for_a_fetch_and_gives_up_when_stopped_or_too_long() {
        use crate::runner::job::{commit_in_mirror, commit_tree, snapshot, Committed};
        let d = repo();
        let m = d.join(".git");
        let base = g(&d, &["rev-parse", "HEAD"]);
        let tree = d
            .parent()
            .unwrap()
            .join(format!("{}-tree", d.file_name().unwrap().to_string_lossy()));
        g(
            &d,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "agent/t-1-0123abcd",
                tree.to_str().unwrap(),
                &base,
            ],
        );
        // A large file streams into a temporary pack of the mirror while it is added.
        g(&d, &["config", "core.bigFileThreshold", "1k"]);
        let snap = snapshot(&tree, &base).unwrap();
        std::fs::write(tree.join("big.bin"), vec![7u8; 64 * 1024]).unwrap();
        let ident = ("t".to_string(), "t@example.com".to_string());
        // A fetch holds the mirror; the job's commit path must wait for it.
        let (tx, rx) = std::sync::mpsc::channel();
        let m2 = m.clone();
        let fetch = std::thread::spawn(move || {
            MirrorLock::with(&m2, || {
                tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(600));
                clear_incoming(&m2);
                std::time::Instant::now()
            })
        });
        rx.recv().unwrap();
        let commit = |wait: Duration,
                      stopped: bool|
         -> (
            Result<Committed, crate::runner::job::CommitError>,
            std::time::Instant,
        ) {
            let r = commit_in_mirror(
                &m,
                wait,
                || stopped,
                || {
                    commit_tree(
                        &tree,
                        &snap,
                        Some(&ident),
                        "m\n",
                        1 << 30,
                        std::time::Instant::now() + Duration::from_secs(60),
                    )
                },
            );
            (r, std::time::Instant::now())
        };
        // Too short a wait: released as busy, nothing committed.
        let (r, _) = commit(Duration::from_millis(100), false);
        assert_eq!(r, Err(crate::runner::job::CommitError::MirrorBusy));
        // Stopped: nothing runs.
        let (r, _) = commit(Duration::from_secs(30), true);
        assert!(
            matches!(r, Err(crate::runner::job::CommitError::Failed(_))),
            "{r:?}"
        );
        let (r, done) = commit(Duration::from_secs(30), false);
        let released = fetch.join().unwrap();
        assert!(r.as_ref().is_ok_and(|c| c.commit.is_some()), "{r:?}");
        assert!(
            done > released,
            "the commit ran while the fetch held the mirror"
        );
        let _ = std::fs::remove_dir_all(&tree);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn capped_output_stops_the_program_instead_of_reading_it_whole() {
        // `yes` never ends: only a reader that stops at the cap and kills it returns.
        let t = std::time::Instant::now();
        let r = run_capped(
            std::process::Command::new("yes"),
            64 * 1024,
            std::time::Instant::now() + Duration::from_secs(20),
        );
        assert!(matches!(r, Ok(None)), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    }
}
