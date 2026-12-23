//! The operating system's secure store as a place for this computer's token (stage M5c).
//!
//! - macOS: the login keychain, through `/usr/bin/security`. Linux: the Secret Service
//!   (GNOME Keyring, KWallet), through `/usr/bin/secret-tool` when it is installed.
//! - The helper is started by its fixed absolute path (never looked up in `PATH`), and the
//!   token reaches it only on stdin and comes back only on stdout: never in arguments, which
//!   other processes can list, nor in the environment, nor in any error text.
//! - Every failure is one of the fixed texts below; what a helper printed is never passed on.
//!
//! Which place an entry uses is decided in [`crate::credentials`]; only `main.rs` connects the
//! real store ([`platform`]), so library code and tests never reach it by accident.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::Token;

/// The name every item is stored under; its account is the server's origin.
pub const SERVICE: &str = "cosmea";
pub const SECURITY: &str = "/usr/bin/security";
pub const SECRET_TOOL: &str = "/usr/bin/secret-tool";
/// The longest one helper call may take; then it is killed.
pub const TIMEOUT: Duration = Duration::from_secs(15);
/// The environment variable that chooses the place when `--token-store` is not given.
pub const ENV_MODE: &str = "COSMEA_TOKEN_STORE";

// Why a store cannot be used (fixed texts, continuing "the store ...:").
pub const NO_HELPER: &str = "its helper program is not installed";
pub const NOT_STARTED: &str = "its helper program could not be started";
pub const TIMED_OUT: &str = "it did not answer in time";
pub const REFUSED: &str = "it refused the request (it may be locked or not running)";
pub const NOT_A_TOKEN: &str = "what it returned is not a Cosmea token";
pub const NOT_KEPT: &str = "it did not return what was just stored";
pub const NOT_DELETED: &str = "it still has the item after it was told to delete it";
pub const BAD_TOKEN: &str = "the token has characters that cannot be passed to it";
pub const BAD_ACCOUNT: &str = "the server's address has characters that cannot be passed to it";

const BAD_MODE: &str =
    "the token store (`--token-store` or COSMEA_TOKEN_STORE) must be auto, file or keychain";

/// The most read from a helper's stdout or stderr.
const MAX_OUTPUT: u64 = 4096;
const MAX_ACCOUNT: usize = 300;

/// Where `cosmea login` puts the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The secure store when it works, else the file.
    Auto,
    /// The credentials file.
    File,
    /// The secure store or nothing.
    Keychain,
}

impl std::str::FromStr for Mode {
    type Err = String;

    fn from_str(s: &str) -> Result<Mode, String> {
        match s {
            "auto" => Ok(Mode::Auto),
            "file" => Ok(Mode::File),
            "keychain" => Ok(Mode::Keychain),
            _ => Err(BAD_MODE.into()),
        }
    }
}

/// `--token-store`, else `COSMEA_TOKEN_STORE` (empty counts as not set), else `file`.
///
/// The default is the file, not `auto` (the plan's Q3): the file is known to sit behind a host
/// worker's sandbox, and whether a worker's build script can reach the secure store has not
/// been measured (stage M5c design notes, not in this repository). The secure store is an
/// explicit choice.
pub fn mode_choice(flag: Option<&str>, env: Option<&OsStr>) -> Result<Mode, String> {
    match (flag, env.filter(|e| !e.is_empty())) {
        (Some(f), _) => f.parse(),
        (None, Some(e)) => e.to_str().ok_or(BAD_MODE)?.parse(),
        (None, None) => Ok(Mode::File),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreError {
    /// The store cannot be used now; the text is fixed.
    Unusable(&'static str),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let StoreError::Unusable(why) = self;
        f.write_str(why)
    }
}

/// A place of the operating system that keeps one token per account (the server's origin).
pub trait SecretStore: fmt::Debug + Send + Sync {
    /// What people call it.
    fn name(&self) -> &'static str;

    /// Add or replace the item. Callers use [`SecretStore::put`], which also checks it.
    fn write(&self, account: &str, token: &Token) -> Result<(), StoreError>;

    /// The item's token; None: there is no such item.
    fn get(&self, account: &str) -> Result<Option<Token>, StoreError>;

    /// Delete the item; whether there was one.
    fn delete(&self, account: &str) -> Result<bool, StoreError>;

    /// Store the token and read it back. When that fails, an item that may have been written
    /// is deleted again; the error says whether that worked.
    fn put(&self, account: &str, token: &Token) -> Result<(), NotPut> {
        let why = match self.write(account, token) {
            Ok(()) => match self.get(account) {
                Ok(Some(t)) if t == *token => return Ok(()),
                Ok(_) => StoreError::Unusable(NOT_KEPT),
                Err(e) => e,
            },
            // Killed on the way: it may have written the item.
            Err(e @ StoreError::Unusable(TIMED_OUT)) => e,
            Err(why) => {
                let item = Item::Untouched;
                return Err(NotPut { why, item });
            }
        };
        let item = self.clean_up(account);
        Err(NotPut { why, item })
    }

    /// Delete an item that must not stay; what became of it.
    fn clean_up(&self, account: &str) -> Item {
        match self.delete(account) {
            Ok(_) => Item::Deleted,
            Err(_) => Item::MayRemain,
        }
    }
}

/// What became of the account's item when a token was not stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    /// As it was before.
    Untouched,
    /// There is none now, also not the one from before.
    Deleted,
    /// It could not be deleted: a copy of the token may be there.
    MayRemain,
}

/// Why [`SecretStore::put`] did not store a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotPut {
    pub why: StoreError,
    pub item: Item,
}

/// This system's secure store, if there is one `cosmea` can use.
pub fn platform() -> Option<Box<dyn SecretStore>> {
    if cfg!(target_os = "macos") {
        Some(Box::new(MacKeychain::system()))
    } else if cfg!(target_os = "linux") && Path::new(SECRET_TOOL).is_file() {
        Some(Box::new(SecretTool::system()))
    } else {
        None
    }
}

/// Before a helper is started: `security -i` parses its input as a command line, so a quote or
/// a line break in either value would be a command of its own.
fn check_account(account: &str) -> Result<(), StoreError> {
    let ok = !account.is_empty()
        && account.len() <= MAX_ACCOUNT
        && !account.starts_with('-')
        && account
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~:/@[]-".contains(&b));
    ok.then_some(()).ok_or(StoreError::Unusable(BAD_ACCOUNT))
}

fn is_token(t: &str) -> bool {
    (1..=200).contains(&t.len())
        && t.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The token a helper printed (with or without a line end).
fn read_token(stdout: Vec<u8>) -> Result<Token, StoreError> {
    let text = String::from_utf8(stdout).map_err(|_| StoreError::Unusable(NOT_A_TOKEN))?;
    let text = text.strip_suffix('\n').unwrap_or(&text);
    if !is_token(text) {
        return Err(StoreError::Unusable(NOT_A_TOKEN));
    }
    Ok(Token::new(text))
}

/// How a helper ended. Not `Debug`: `stdout` may hold the token.
struct Ended {
    /// None: ended by a signal.
    code: Option<i32>,
    stdout: Vec<u8>,
    /// Whether it wrote anything to stderr (the text itself is not kept).
    complained: bool,
}

/// Read `from` to its end on a thread of its own, so that a full pipe cannot block the helper.
fn collect(from: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let _ = from.take(MAX_OUTPUT).read_to_end(&mut kept);
        let _ = tx.send(kept);
    });
    rx
}

/// Run `program` with `input` on its stdin, for at most `timeout`.
fn run(
    program: &Path,
    args: &[&str],
    input: &[u8],
    timeout: Duration,
) -> Result<Ended, StoreError> {
    let deadline = Instant::now() + timeout;
    let mut child = Command::new(program)
        .args(args)
        // GLib prints debug messages where the answer is read from.
        .env_remove("G_MESSAGES_DEBUG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => StoreError::Unusable(NO_HELPER),
            _ => StoreError::Unusable(NOT_STARTED),
        })?;
    let out = child.stdout.take().map(collect);
    let err = child.stderr.take().map(collect);
    if let Some(mut stdin) = child.stdin.take() {
        // Far smaller than a pipe holds, so this does not wait. A helper that ended without
        // reading it says so with its exit code; dropping `stdin` ends the input.
        let _ = stdin.write_all(input);
    }
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            other => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(StoreError::Unusable(match other {
                    Ok(_) => TIMED_OUT,
                    Err(_) => REFUSED,
                }));
            }
        }
    };
    // It has ended, but something it started may still hold the pipes.
    let read = |rx: Option<mpsc::Receiver<Vec<u8>>>| {
        let left = deadline.saturating_duration_since(Instant::now());
        rx.and_then(|rx| rx.recv_timeout(left.max(Duration::from_secs(1))).ok())
            .ok_or(StoreError::Unusable(TIMED_OUT))
    };
    Ok(Ended {
        code,
        stdout: read(out)?,
        complained: !read(err)?.is_empty(),
    })
}

/// The macOS login keychain through `security`.
#[derive(Debug, Clone)]
pub struct MacKeychain {
    pub program: PathBuf,
    pub timeout: Duration,
}

impl MacKeychain {
    /// `security`'s exit code for "no such item" (errSecItemNotFound).
    const ABSENT: i32 = 44;

    pub fn system() -> MacKeychain {
        MacKeychain {
            program: SECURITY.into(),
            timeout: TIMEOUT,
        }
    }

    // No keychain is ever named: with a path that does not exist, `security` silently uses
    // the login keychain, so naming one would only look like a choice.
    fn item(&self, command: &[&str], account: &str, more: &[&str]) -> Result<Ended, StoreError> {
        check_account(account)?;
        let args = [command, &["-s", SERVICE, "-a", account], more].concat();
        run(&self.program, &args, b"", self.timeout)
    }
}

impl SecretStore for MacKeychain {
    fn name(&self) -> &'static str {
        "macOS Keychain"
    }

    fn write(&self, account: &str, token: &Token) -> Result<(), StoreError> {
        check_account(account)?;
        let t = token.expose();
        if !is_token(t) {
            return Err(StoreError::Unusable(BAD_TOKEN));
        }
        let line = format!("add-generic-password -U -s {SERVICE} -a \"{account}\" -w {t}\n");
        match run(&self.program, &["-i"], line.as_bytes(), self.timeout)?.code {
            Some(0) => Ok(()),
            _ => Err(StoreError::Unusable(REFUSED)),
        }
    }

    fn get(&self, account: &str) -> Result<Option<Token>, StoreError> {
        let e = self.item(&["find-generic-password"], account, &["-w"])?;
        match e.code {
            Some(0) => read_token(e.stdout).map(Some),
            Some(Self::ABSENT) => Ok(None),
            _ => Err(StoreError::Unusable(REFUSED)),
        }
    }

    fn delete(&self, account: &str) -> Result<bool, StoreError> {
        match self.item(&["delete-generic-password"], account, &[])?.code {
            Some(0) => Ok(true),
            Some(Self::ABSENT) => Ok(false),
            _ => Err(StoreError::Unusable(REFUSED)),
        }
    }
}

/// The Secret Service through `secret-tool` (libsecret).
#[derive(Debug, Clone)]
pub struct SecretTool {
    pub program: PathBuf,
    pub timeout: Duration,
}

impl SecretTool {
    pub fn system() -> SecretTool {
        SecretTool {
            program: SECRET_TOOL.into(),
            timeout: TIMEOUT,
        }
    }

    fn item(&self, command: &[&str], account: &str, input: &[u8]) -> Result<Ended, StoreError> {
        check_account(account)?;
        let args = [command, &["service", SERVICE, "account", account]].concat();
        run(&self.program, &args, input, self.timeout)
    }

    /// Whether the item was there: `secret-tool` ends with 1 both when it was not (silently)
    /// and when the service cannot be reached (with a message).
    fn found(e: &Ended) -> Result<bool, StoreError> {
        match e.code {
            Some(0) => Ok(true),
            Some(1) if !e.complained => Ok(false),
            _ => Err(StoreError::Unusable(REFUSED)),
        }
    }
}

impl SecretStore for SecretTool {
    fn name(&self) -> &'static str {
        "Secret Service"
    }

    fn write(&self, account: &str, token: &Token) -> Result<(), StoreError> {
        let t = token.expose();
        if !is_token(t) {
            return Err(StoreError::Unusable(BAD_TOKEN));
        }
        // It stores its input to the end: no line break after the token.
        let store = ["store", "--label=Cosmea runner token"];
        match self.item(&store, account, t.as_bytes())?.code {
            Some(0) => Ok(()),
            _ => Err(StoreError::Unusable(REFUSED)),
        }
    }

    fn get(&self, account: &str) -> Result<Option<Token>, StoreError> {
        let e = self.item(&["lookup"], account, b"")?;
        if !Self::found(&e)? {
            return Ok(None);
        }
        read_token(e.stdout).map(Some)
    }

    fn delete(&self, account: &str) -> Result<bool, StoreError> {
        let was_there = Self::found(&self.item(&["clear"], account, b"")?)?;
        // Its exit code does not say that the item is gone: look.
        if Self::found(&self.item(&["lookup"], account, b"")?)? {
            return Err(StoreError::Unusable(NOT_DELETED));
        }
        Ok(was_there)
    }
}

/// A store in memory, for tests. Clones share their items.
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct FakeStore(Arc<Mutex<Fake>>);

#[derive(Debug, Default)]
struct Fake {
    items: BTreeMap<String, Token>,
    unusable: Option<&'static str>,
    delete_fails: Option<&'static str>,
    loses_writes: bool,
    read_back_fails: Option<&'static str>,
    /// There was a write since `read_back_fails` was set.
    written: bool,
    asked: Vec<String>,
}

impl FakeStore {
    fn state(&self) -> MutexGuard<'_, Fake> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every call fails with this reason from now on (None: works again).
    pub fn set_unusable(&self, why: Option<&'static str>) {
        self.state().unusable = why;
    }

    /// Only `delete` fails with this reason from now on.
    pub fn set_delete_fails(&self, why: Option<&'static str>) {
        self.state().delete_fails = why;
    }

    /// Writes seem to work but keep nothing.
    pub fn set_loses_writes(&self, on: bool) {
        self.state().loses_writes = on;
    }

    /// From the next write on, `get` fails with this reason (the item is there).
    pub fn set_read_back_fails(&self, why: Option<&'static str>) {
        let mut s = self.state();
        (s.read_back_fails, s.written) = (why, false);
    }

    /// The item of `account`, without asking the store.
    pub fn item(&self, account: &str) -> Option<Token> {
        self.state().items.get(account).cloned()
    }

    /// The calls so far, like `get https://board.example.com`.
    pub fn asked(&self) -> Vec<String> {
        self.state().asked.clone()
    }

    fn call(&self, what: &str, account: &str) -> Result<MutexGuard<'_, Fake>, StoreError> {
        let mut s = self.state();
        s.asked.push(format!("{what} {account}"));
        match s.unusable {
            Some(why) => Err(StoreError::Unusable(why)),
            None => Ok(s),
        }
    }
}

impl SecretStore for FakeStore {
    fn name(&self) -> &'static str {
        "macOS Keychain"
    }

    fn write(&self, account: &str, token: &Token) -> Result<(), StoreError> {
        let mut s = self.call("write", account)?;
        s.written = true;
        if !s.loses_writes {
            s.items.insert(account.to_string(), token.clone());
        }
        Ok(())
    }

    fn get(&self, account: &str) -> Result<Option<Token>, StoreError> {
        let s = self.call("get", account)?;
        match s.read_back_fails {
            Some(why) if s.written => Err(StoreError::Unusable(why)),
            _ => Ok(s.items.get(account).cloned()),
        }
    }

    fn delete(&self, account: &str) -> Result<bool, StoreError> {
        let mut s = self.call("delete", account)?;
        match s.delete_fails {
            Some(why) => Err(StoreError::Unusable(why)),
            None => Ok(s.items.remove(account).is_some()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mode_comes_from_the_flag_then_the_environment() {
        let env = |s: &'static str| Some(OsStr::new(s));
        // The secure store is never chosen by default (lead decision, notes-m5c.md).
        assert_eq!(mode_choice(None, None), Ok(Mode::File));
        assert_eq!(mode_choice(None, env("")), Ok(Mode::File));
        assert_eq!(mode_choice(None, env("auto")), Ok(Mode::Auto));
        assert_eq!(mode_choice(None, env("keychain")), Ok(Mode::Keychain));
        assert_eq!(mode_choice(Some("file"), env("keychain")), Ok(Mode::File));
        assert_eq!(mode_choice(Some("auto"), env("odd")), Ok(Mode::Auto));
        for bad in ["", "File", "keyring", "auto "] {
            assert_eq!(mode_choice(Some(bad), None), Err(BAD_MODE.to_string()));
        }
        assert_eq!(mode_choice(None, env("odd")), Err(BAD_MODE.to_string()));
    }

    #[test]
    fn the_real_helpers_have_fixed_paths_and_a_time_limit() {
        // Only looks at the settings; the helpers are not started.
        let (m, s) = (MacKeychain::system(), SecretTool::system());
        assert_eq!(m.program, Path::new("/usr/bin/security"));
        assert_eq!(s.program, Path::new("/usr/bin/secret-tool"));
        assert_eq!((m.timeout, s.timeout), (TIMEOUT, TIMEOUT));
        if cfg!(target_os = "macos") {
            assert_eq!(platform().unwrap().name(), "macOS Keychain");
        }
    }

    #[test]
    fn a_store_that_does_not_keep_the_token_is_not_trusted() {
        let f = FakeStore::default();
        let t = Token::new("cosmea_abcdefgh_x");
        f.set_loses_writes(true);
        let why = StoreError::Unusable(NOT_KEPT);
        let item = Item::Deleted;
        assert_eq!(f.put("a", &t), Err(NotPut { why, item }));
        f.set_delete_fails(Some(REFUSED));
        let item = Item::MayRemain;
        assert_eq!(f.put("a", &t), Err(NotPut { why, item }));
        f.set_loses_writes(false);
        assert_eq!(f.put("a", &t), Ok(()));
        assert_eq!(f.item("a"), Some(t));
    }

    #[cfg(unix)]
    mod helpers {
        use super::*;

        const ACCOUNT: &str = "https://board.example.com:8443";

        fn token() -> Token {
            Token::new(format!("cosmea_abcdefgh_{}", "q7".repeat(26)))
        }

        /// A directory with a fake helper program that records how it was started.
        struct Helper {
            dir: PathBuf,
        }

        impl Drop for Helper {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        impl Helper {
            /// `body` runs after the recording, with the first argument in `$1`.
            fn new(body: &str) -> Helper {
                use std::hash::{BuildHasher, Hasher};
                let random = std::collections::hash_map::RandomState::new()
                    .build_hasher()
                    .finish();
                let dir = std::env::temp_dir().join(format!(
                    "cosmea-helper-{}-{random:016x}",
                    std::process::id()
                ));
                std::fs::create_dir(&dir).unwrap();
                let h = Helper { dir };
                let d = h.dir.display();
                let script = format!(
                    "#!/bin/sh\nps -o command= -p $$ >> '{d}/ps'\nprintf '%s\\n' \"$@\" >> '{d}/argv'\nenv >> '{d}/env'\ncat >> '{d}/stdin'\n{body}\n"
                );
                // Another process writes the file: one started by a test on another thread
                // could otherwise hold it open for writing, and it could not be run.
                let mut c = Command::new("/bin/sh")
                    .args(["-c", "cat > \"$0\" && chmod 700 \"$0\""])
                    .arg(h.program())
                    .stdin(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut stdin = c.stdin.take().unwrap();
                stdin.write_all(script.as_bytes()).unwrap();
                drop(stdin);
                assert!(c.wait().unwrap().success());
                h
            }

            fn program(&self) -> PathBuf {
                self.dir.join("helper")
            }

            fn seen(&self, what: &str) -> String {
                std::fs::read_to_string(self.dir.join(what)).unwrap()
            }

            fn was_started(&self) -> bool {
                self.dir.join("argv").exists()
            }

            fn mac(&self) -> MacKeychain {
                MacKeychain {
                    program: self.program(),
                    timeout: TIMEOUT,
                }
            }

            fn linux(&self) -> SecretTool {
                SecretTool {
                    program: self.program(),
                    timeout: TIMEOUT,
                }
            }

            fn both(&self) -> [Box<dyn SecretStore>; 2] {
                [Box::new(self.mac()), Box::new(self.linux())]
            }

            /// The token is in none of the places other processes can read.
            fn nothing_leaked(&self) {
                let t = token();
                let secret = &t.expose()[16..];
                for place in ["ps", "argv", "env"] {
                    let seen = self.seen(place);
                    assert!(!seen.is_empty(), "{place}");
                    assert!(!seen.contains(secret), "{place}");
                }
            }
        }

        fn unusable<T>(why: &'static str) -> Result<T, StoreError> {
            Err(StoreError::Unusable(why))
        }

        fn put(s: &dyn SecretStore, account: &str, t: &Token) -> Result<(), StoreError> {
            s.put(account, t).map_err(|e| e.why)
        }

        #[test]
        fn macos_gets_the_token_on_stdin_only() {
            let t = token();
            let h = Helper::new(&format!(
                "case \"$1\" in find-generic-password) echo {};; esac",
                t.expose()
            ));
            h.mac().put(ACCOUNT, &t).unwrap();
            assert_eq!(
                h.seen("stdin"),
                format!(
                    "add-generic-password -U -s cosmea -a \"{ACCOUNT}\" -w {}\n",
                    t.expose()
                )
            );
            assert_eq!(
                h.seen("argv"),
                format!("-i\nfind-generic-password\n-s\ncosmea\n-a\n{ACCOUNT}\n-w\n")
            );
            assert!(h.seen("ps").contains("-i"));
            h.nothing_leaked();
        }

        #[test]
        fn linux_gets_the_token_on_stdin_only() {
            let t = token();
            let h = Helper::new(&format!(
                "case \"$1\" in lookup) printf %s {};; esac",
                t.expose()
            ));
            h.linux().put(ACCOUNT, &t).unwrap();
            // Exactly the token: `lookup` gets nothing.
            assert_eq!(h.seen("stdin"), t.expose());
            assert_eq!(
                h.seen("argv"),
                format!("store\n--label=Cosmea runner token\nservice\ncosmea\naccount\n{ACCOUNT}\nlookup\nservice\ncosmea\naccount\n{ACCOUNT}\n")
            );
            assert!(h.seen("ps").contains("store"));
            h.nothing_leaked();
        }

        #[test]
        fn deleting_names_the_item() {
            let h = Helper::new("case \"$1\" in lookup) exit 1;; esac");
            assert_eq!(h.mac().delete(ACCOUNT), Ok(true));
            assert_eq!(h.linux().delete(ACCOUNT), Ok(true));
            assert_eq!(
                h.seen("argv"),
                format!("delete-generic-password\n-s\ncosmea\n-a\n{ACCOUNT}\nclear\nservice\ncosmea\naccount\n{ACCOUNT}\nlookup\nservice\ncosmea\naccount\n{ACCOUNT}\n")
            );
        }

        #[test]
        fn linux_looks_whether_the_item_is_gone() {
            // `clear` seems to work, or to find nothing, but the item is still there.
            for code in [0, 1] {
                let h = Helper::new(&format!(
                    "case \"$1\" in lookup) printf %s {};; clear) exit {code};; esac",
                    token().expose()
                ));
                assert_eq!(h.linux().delete(ACCOUNT), unusable(NOT_DELETED), "{code}");
            }
            // Nor is it gone when that cannot be found out.
            let h = Helper::new("case \"$1\" in lookup) echo no >&2; exit 1;; esac");
            assert_eq!(h.linux().delete(ACCOUNT), unusable(REFUSED));
        }

        #[test]
        fn a_missing_item_is_not_an_error() {
            let h = Helper::new("echo 'could not be found' >&2; exit 44");
            assert_eq!(h.mac().get(ACCOUNT), Ok(None));
            assert_eq!(h.mac().delete(ACCOUNT), Ok(false));
            let h = Helper::new("exit 1");
            assert_eq!(h.linux().get(ACCOUNT), Ok(None));
            assert_eq!(h.linux().delete(ACCOUNT), Ok(false));
        }

        #[test]
        fn any_other_end_is_an_unusable_store() {
            let t = token();
            // What the helper prints never comes back.
            let noise = format!("echo {0}; echo {0} >&2", t.expose());
            for code in [1, 2, 51, 128] {
                let h = Helper::new(&format!("{noise}; exit {code}"));
                for s in h.both() {
                    let name = s.name();
                    assert_eq!(s.get(ACCOUNT), unusable(REFUSED), "{name} {code}");
                    assert_eq!(s.delete(ACCOUNT), unusable(REFUSED), "{name} {code}");
                    assert_eq!(put(&*s, ACCOUNT, &t), unusable(REFUSED), "{name} {code}");
                }
            }
            // Each system's "missing" means nothing to the other one, nor to a write.
            let h = Helper::new("exit 1");
            assert_eq!(h.mac().get(ACCOUNT), unusable(REFUSED));
            assert_eq!(h.linux().write(ACCOUNT, &t), unusable(REFUSED));
            let h = Helper::new("exit 44");
            assert_eq!(h.linux().get(ACCOUNT), unusable(REFUSED));
            assert_eq!(h.mac().write(ACCOUNT, &t), unusable(REFUSED));
            let h = Helper::new("kill -9 $$");
            for s in h.both() {
                assert_eq!(s.get(ACCOUNT), unusable(REFUSED));
            }
        }

        #[test]
        fn a_helper_that_is_not_there_is_an_unusable_store() {
            let h = Helper::new("");
            std::fs::remove_file(h.program()).unwrap();
            for s in h.both() {
                assert_eq!(s.get(ACCOUNT), unusable(NO_HELPER));
                assert_eq!(s.delete(ACCOUNT), unusable(NO_HELPER));
                assert_eq!(put(&*s, ACCOUNT, &token()), unusable(NO_HELPER));
            }
        }

        #[test]
        fn a_helper_that_hangs_is_killed() {
            let h = Helper::new("exec sleep 60");
            let timeout = Duration::from_millis(400);
            let stores: [Box<dyn SecretStore>; 2] = [
                Box::new(MacKeychain { timeout, ..h.mac() }),
                Box::new(SecretTool {
                    timeout,
                    ..h.linux()
                }),
            ];
            let started = Instant::now();
            for s in stores {
                assert_eq!(s.get(ACCOUNT), unusable(TIMED_OUT));
                assert_eq!(put(&*s, ACCOUNT, &token()), unusable(TIMED_OUT));
            }
            assert!(started.elapsed() < Duration::from_secs(30));
        }

        #[test]
        fn what_comes_back_must_be_the_token() {
            let h = Helper::new("echo 'something else'");
            for s in h.both() {
                assert_eq!(s.get(ACCOUNT), unusable(NOT_A_TOKEN));
                assert_eq!(put(&*s, ACCOUNT, &token()), unusable(NOT_A_TOKEN));
            }
            let h = Helper::new("echo cosmea_abcdefgh_other");
            for s in h.both() {
                assert_eq!(put(&*s, ACCOUNT, &token()), unusable(NOT_KEPT));
            }
            // What was written is deleted again.
            assert!(h.seen("argv").contains("delete-generic-password\n"));
            assert!(h.seen("argv").contains("clear\n"));
        }

        #[test]
        fn unsafe_values_never_reach_a_helper() {
            let h = Helper::new("exit 0");
            let long = format!("https://{}", "a".repeat(MAX_ACCOUNT));
            for s in h.both() {
                for bad in [
                    "",
                    "-i",
                    "https://a\" -w x",
                    "https://a\ndelete-keychain",
                    "https://a b",
                    "https://a\\",
                    "https://ü.example.com",
                    long.as_str(),
                ] {
                    assert_eq!(put(&*s, bad, &token()), unusable(BAD_ACCOUNT), "{bad:?}");
                    assert_eq!(s.get(bad), unusable(BAD_ACCOUNT), "{bad:?}");
                    assert_eq!(s.delete(bad), unusable(BAD_ACCOUNT), "{bad:?}");
                }
                let long = "a".repeat(201);
                for bad in ["", "a b", "a\nb", "a\"b", "ABC", "a-b", long.as_str()] {
                    let t = Token::new(bad);
                    assert_eq!(put(&*s, ACCOUNT, &t), unusable(BAD_TOKEN), "{bad:?}");
                }
            }
            assert!(!h.was_started());
            // An IPv6 server is fine.
            assert_eq!(h.mac().delete("http://[::1]:8080"), Ok(true));
        }
    }
}
