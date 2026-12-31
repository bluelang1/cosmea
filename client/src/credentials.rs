//! `credentials.toml`: the access token of this computer for each board server.
//!
//! - Directory: `$COSMEA_CONFIG_DIR`, else `$XDG_CONFIG_HOME/cosmea`, else `~/.config/cosmea`.
//!   Created with mode 0700 (and tightened to 0700 when it exists).
//! - File: mode 0600, written to a new temporary file in the same directory (created
//!   exclusively, so it cannot be a link someone planted), flushed to disk, then renamed over
//!   the old one: a crash leaves the old file or the new one, never half of one.
//! - A symbolic link as the directory or the file is refused (reading and writing), so another
//!   user cannot point the token into a file of their choosing. A file that others can read
//!   or write is refused until fixed (`chmod 600`).
//!
//! Entries are keyed by the server's origin (`https://board.example.com`).
//!
//! The token itself is either in the entry (`token = "..."`) or in the operating system's
//! secure store ([`crate::token_store`]; the entry then says `token_store = "keychain"` and
//! has no token), never in both. The secure store is asked only for the entry that is used,
//! and when it cannot give the token that is an error: nothing falls back to another place.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::token_store::{Item, Mode, SecretStore, StoreError, NOT_A_TOKEN, SERVICE};
use crate::Token;

pub const FILE: &str = "credentials.toml";
pub const ENV_DIR: &str = "COSMEA_CONFIG_DIR";
/// The lock file beside the credentials (empty; only locked).
pub const LOCK: &str = ".credentials.lock";
/// Set (to anything) in the environment of an agent worker, which must not use this
/// computer's sign-in.
pub const ENV_WORKER: &str = "COSMEA_WORKER";
/// What the commands that use the sign-in answer in a worker.
pub const IN_WORKER: &str =
    "not signed in: this is an agent worker, which cannot use this computer's sign-in";

/// Whether this program was started by an agent worker (see [`ENV_WORKER`]).
pub fn in_worker() -> bool {
    std::env::var_os(ENV_WORKER).is_some()
}

/// One server's sign-in on this computer, with its token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub token: Token,
    /// The runner (computer) the token belongs to.
    pub runner: String,
    pub runner_uid: String,
    /// The account's nickname at sign-in.
    pub account: String,
}

/// Where an entry's token is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// In the credentials file.
    File(Token),
    /// In the operating system's secure store.
    Keychain,
}

/// One server's sign-in as the file holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "OnDisk", into = "OnDisk")]
pub struct Saved {
    pub place: Place,
    pub runner: String,
    pub runner_uid: String,
    pub account: String,
}

/// The entry's shape in the file: exactly one of `token` and `token_store`.
#[derive(Serialize, Deserialize)]
struct OnDisk {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<Token>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_store: Option<String>,
    runner: String,
    runner_uid: String,
    account: String,
}

/// The only value of `token_store`.
const KEYCHAIN: &str = "keychain";

impl TryFrom<OnDisk> for Saved {
    type Error = &'static str;

    fn try_from(d: OnDisk) -> Result<Saved, &'static str> {
        let place = match (d.token, d.token_store.as_deref()) {
            (Some(t), None) => Place::File(t),
            (None, Some(KEYCHAIN)) => Place::Keychain,
            _ => return Err("an entry needs either a token or token_store = \"keychain\""),
        };
        Ok(Saved {
            place,
            runner: d.runner,
            runner_uid: d.runner_uid,
            account: d.account,
        })
    }
}

impl From<Saved> for OnDisk {
    fn from(s: Saved) -> OnDisk {
        let (token, token_store) = match s.place {
            Place::File(t) => (Some(t), None),
            Place::Keychain => (None, Some(KEYCHAIN.to_string())),
        };
        OnDisk {
            token,
            token_store,
            runner: s.runner,
            runner_uid: s.runner_uid,
            account: s.account,
        }
    }
}

/// Every server's entry. `Debug` shows tokens redacted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credentials {
    #[serde(default)]
    pub servers: BTreeMap<String, Saved>,
}

/// Where the sign-ins are: the file's directory, and the secure store when there is one.
#[derive(Debug, Clone)]
pub struct Store {
    pub dir: PathBuf,
    secrets: Option<Arc<dyn SecretStore>>,
}

/// Where [`Store::keep`] put a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kept {
    /// The secure store's name; None: in the file.
    pub store: Option<&'static str>,
    /// The secure store that was tried first, and why it was not used.
    pub failed: Option<(&'static str, StoreError)>,
    /// The token of the sign-in that was replaced is still in the secure store.
    pub left_behind: bool,
    /// The token is in the file, and a copy may be in the secure store that was tried first.
    pub copy_left: bool,
}

/// What [`Store::remove`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removed {
    /// There was no entry.
    Nothing,
    Entry,
    /// The entry had its token in the file and is gone, but the secure store did not answer:
    /// a copy from an interrupted or failed login may be there.
    EntryCopyUnknown,
}

const NONE_HERE: &str = "there is no secure store here that cosmea can use";
const NO_STORE: &str = "the token was not stored: there is no secure store here that cosmea can use (`--token-store file` keeps the token in the credentials file)";

fn not_kept(store: &str, why: StoreError) -> String {
    format!(
        "the token was not stored: the {store} cannot be used: {why} (`--token-store file` keeps the token in the credentials file)"
    )
}

/// How a person removes a token that `cosmea` could not delete.
pub fn by_hand(server: &str) -> String {
    format!("Delete the item \"{SERVICE}\" with the account {server} there yourself")
}

/// That a copy of the token may be in the secure store `store`, and what to do about it.
pub fn copy_left(store: &str, server: &str) -> String {
    format!(
        "A copy of the token may be left in the {store}. {}",
        by_hand(server)
    )
}

/// The error `why` of a failed [`Store::keep`], with what it left behind: `item` in the secure
/// store, where the `earlier` sign-in had its token or not.
fn undone(why: String, store: &str, server: &str, item: Item, earlier: bool) -> String {
    let mut all = why;
    if item == Item::MayRemain {
        all = format!("{all}. {}", copy_left(store, server));
    }
    if earlier && item != Item::Untouched {
        all = format!(
            "{all}. The earlier sign-in to {server} on this computer is gone: run `cosmea login --server {server}` again"
        );
    }
    all
}

fn is_symlink(p: &Path) -> std::io::Result<bool> {
    match fs::symlink_metadata(p) {
        Ok(m) => Ok(m.file_type().is_symlink()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

impl Store {
    /// The credentials in `dir`, without a secure store.
    pub fn new(dir: impl Into<PathBuf>) -> Store {
        Store {
            dir: dir.into(),
            secrets: None,
        }
    }

    /// The same directory with this secure store (the program passes
    /// [`crate::token_store::platform`]).
    pub fn with_secrets(self, secrets: Option<Box<dyn SecretStore>>) -> Store {
        Store {
            secrets: secrets.map(Arc::from),
            ..self
        }
    }

    /// The directory from the environment (see the module notes), without a secure store.
    pub fn from_env() -> Result<Store, String> {
        if let Some(d) = std::env::var_os(ENV_DIR).filter(|d| !d.is_empty()) {
            return Ok(Store::new(d));
        }
        if let Some(x) = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
            return Ok(Store::new(PathBuf::from(x).join("cosmea")));
        }
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|d| !d.is_empty())
            .ok_or("cannot find the home directory: set COSMEA_CONFIG_DIR")?;
        Ok(Store::new(
            PathBuf::from(home).join(".config").join("cosmea"),
        ))
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(FILE)
    }

    fn refuse_links(&self) -> Result<(), String> {
        for p in [self.dir.clone(), self.path()] {
            if is_symlink(&p).map_err(|e| format!("cannot inspect {}: {e}", p.display()))? {
                return Err(format!(
                    "{} is a symbolic link; refusing to use it for credentials (replace it with a plain {})",
                    p.display(),
                    if p == self.dir { "directory" } else { "file" }
                ));
            }
        }
        Ok(())
    }

    /// The stored credentials (empty when there is no file yet).
    pub fn load(&self) -> Result<Credentials, String> {
        self.refuse_links()?;
        let path = self.path();
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Credentials::default()),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path)
                .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?
                .permissions()
                .mode();
            if mode & 0o077 != 0 {
                return Err(format!(
                    "{} can be read or written by other users (mode {:o}); run `chmod 600 {}` and try again",
                    path.display(),
                    mode & 0o777,
                    path.display()
                ));
            }
        }
        // toml's error can quote the text it failed on, which may hold a token: kind only.
        toml::from_str(&text).map_err(|_| {
            format!(
                "{} is not a valid credentials file; fix or remove it",
                path.display()
            )
        })
    }

    /// Write `c` atomically (see the module notes).
    pub fn save(&self, c: &Credentials) -> Result<(), String> {
        self.refuse_links()?;
        fs::create_dir_all(&self.dir)
            .map_err(|e| format!("cannot create {}: {e}", self.dir.display()))?;
        // Created just now or already there: it must still not be a link.
        self.refuse_links()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("cannot set permissions of {}: {e}", self.dir.display()))?;
        }
        let text = toml::to_string(c).map_err(|e| format!("cannot write credentials: {e}"))?;
        let tmp = self.dir.join(format!(
            ".{FILE}.{}.{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let written = (|| -> std::io::Result<()> {
            let mut f = opts.open(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(format!("cannot write {}: {e}", tmp.display()));
        }
        if let Err(e) = fs::rename(&tmp, self.path()) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("cannot replace {}: {e}", self.path().display()));
        }
        // The rename itself reaches the disk with the directory.
        #[cfg(unix)]
        if let Ok(d) = fs::File::open(&self.dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }

    /// An exclusive lock on `.credentials.lock` beside the file, held until dropped, so two
    /// `cosmea` processes changing entries at once do not lose one's update (read, change,
    /// write happen under it).
    fn lock(&self) -> Result<fs::File, String> {
        self.refuse_links()?;
        fs::create_dir_all(&self.dir)
            .map_err(|e| format!("cannot create {}: {e}", self.dir.display()))?;
        self.refuse_links()?;
        let path = self.dir.join(LOCK);
        if is_symlink(&path).map_err(|e| format!("cannot inspect {}: {e}", path.display()))? {
            return Err(format!(
                "{} is a symbolic link; refusing it",
                path.display()
            ));
        }
        let mut opts = fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let f = opts
            .open(&path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        f.lock()
            .map_err(|e| format!("cannot lock {}: {e}", path.display()))?;
        Ok(f)
    }

    /// Add or replace one server's entry, with the token in the file.
    pub fn put(&self, server: &str, e: Entry) -> Result<(), String> {
        self.keep(server, e, Mode::File).map(|_| ())
    }

    /// Before a sign-in with `mode` starts: [`Mode::Keychain`] needs a secure store that
    /// answers.
    pub fn ready_for(&self, server: &str, mode: Mode) -> Result<(), String> {
        if mode != Mode::Keychain {
            return Ok(());
        }
        let s = self.secrets.as_ref().ok_or(NO_STORE)?;
        match s.get(server) {
            // Something else under this name: the new token replaces it.
            Ok(_) | Err(StoreError::Unusable(NOT_A_TOKEN)) => Ok(()),
            Err(e) => Err(not_kept(s.name(), e)),
        }
    }

    /// Add or replace one server's entry, with the token where `mode` says. The secure store
    /// is written (and read back) first, so that the file never points at a token that is not
    /// there. An error says what the attempt left behind or destroyed.
    pub fn keep(&self, server: &str, e: Entry, mode: Mode) -> Result<Kept, String> {
        let _lock = self.lock()?;
        let mut c = self.load()?;
        let was_in_store = c
            .servers
            .get(server)
            .is_some_and(|s| s.place == Place::Keychain);
        let mut saved = Saved {
            place: Place::Keychain,
            runner: e.runner,
            runner_uid: e.runner_uid,
            account: e.account,
        };
        let mut failed = None;
        let mut item = Item::Untouched;
        let undone = |why, item| undone(why, self.store_name(), server, item, was_in_store);
        match &self.secrets {
            _ if mode == Mode::File => {}
            None if mode == Mode::Keychain => return Err(NO_STORE.into()),
            None => {}
            Some(s) => match s.put(server, &e.token) {
                Ok(()) => {
                    c.servers.insert(server.to_string(), saved);
                    if let Err(e) = self.save(&c) {
                        return Err(undone(e, s.clean_up(server)));
                    }
                    return Ok(Kept {
                        store: Some(s.name()),
                        failed: None,
                        left_behind: false,
                        copy_left: false,
                    });
                }
                Err(e) if mode == Mode::Keychain => {
                    return Err(undone(not_kept(s.name(), e.why), e.item))
                }
                Err(e) => {
                    failed = Some((s.name(), e.why));
                    item = e.item;
                }
            },
        }
        saved.place = Place::File(e.token);
        c.servers.insert(server.to_string(), saved);
        self.save(&c).map_err(|e| undone(e, item))?;
        Ok(Kept {
            store: None,
            failed,
            left_behind: was_in_store
                && item == Item::Untouched
                && self.delete_secret(server).is_err(),
            copy_left: item == Item::MayRemain,
        })
    }

    /// Remove one server's entry and its token in the secure store. For an entry with its
    /// token in the file the secure store is asked too: a login that was interrupted or could
    /// not clean up may have left a copy there. An error can mean that the entry is gone and
    /// its token in the secure store is not; it says so.
    pub fn remove(&self, server: &str) -> Result<Removed, String> {
        let _lock = self.lock()?;
        let mut c = self.load()?;
        let Some(old) = c.servers.remove(server) else {
            return Ok(Removed::Nothing);
        };
        self.save(&c)?;
        match (old.place, self.delete_secret(server)) {
            (_, Ok(_)) => Ok(Removed::Entry),
            (Place::File(_), Err(_)) if self.secrets.is_none() => Ok(Removed::Entry),
            (Place::File(_), Err(_)) => Ok(Removed::EntryCopyUnknown),
            (Place::Keychain, Err(why)) => Err(format!(
                "the entry for {server} was removed, but its token is still in the {}: {why}. {}",
                self.store_name(),
                by_hand(server)
            )),
        }
    }

    fn delete_secret(&self, server: &str) -> Result<bool, StoreError> {
        match &self.secrets {
            Some(s) => s.delete(server),
            None => Err(StoreError::Unusable(NONE_HERE)),
        }
    }

    /// The secure store as people know it.
    pub fn store_name(&self) -> &'static str {
        self.secrets.as_ref().map_or("secure store", |s| s.name())
    }

    /// Where the token of `s` is, for people: `in the ...`.
    pub fn place_of(&self, s: &Saved) -> String {
        match s.place {
            Place::File(_) => format!("in the credentials file {}", self.path().display()),
            Place::Keychain => format!("in the {}", self.store_name()),
        }
    }

    /// The entry for `server` (an origin), or the only entry when `server` is None, with its
    /// token. Only this entry's token is asked for in the secure store.
    pub fn pick(&self, server: Option<&str>) -> Result<(String, Entry), String> {
        let (server, s) = self.find(server)?;
        let token = match s.place {
            Place::File(t) => t,
            Place::Keychain => {
                let found = match &self.secrets {
                    Some(k) => k.get(&server),
                    None => Err(StoreError::Unusable(NONE_HERE)),
                };
                let why = match found {
                    Ok(Some(t)) => Ok(t),
                    Ok(None) => Err("it has no such item"),
                    Err(StoreError::Unusable(why)) => Err(why),
                };
                why.map_err(|why| {
                    format!(
                        "cannot read the token for {server} from the {}: {why}. Unlock the store, or run `cosmea login --server {server}` again (`cosmea login --token-store file --server {server}` keeps the token in the credentials file)",
                        self.store_name()
                    )
                })?
            }
        };
        let entry = Entry {
            token,
            runner: s.runner,
            runner_uid: s.runner_uid,
            account: s.account,
        };
        Ok((server, entry))
    }

    /// As [`Store::pick`], as the file holds it: the secure store is not asked.
    pub fn find(&self, server: Option<&str>) -> Result<(String, Saved), String> {
        // `doctor` says the same in the person's language; an error is English.
        use crate::help_i18n::Lang::En;
        use crate::msg_i18n as msg;
        let c = self.load()?;
        match server {
            Some(s) => c
                .servers
                .get(s)
                .cloned()
                .map(|e| (s.to_string(), e))
                .ok_or_else(|| {
                    let what = msg::not_signed_in_to(En, s);
                    format!("{what}: run `cosmea login --server {s}`")
                }),
            None => match c.servers.len() {
                0 => {
                    let what = msg::not_signed_in_anywhere(En);
                    Err(format!("{what}: run `cosmea login --server <url>`"))
                }
                1 => Ok(c.servers.into_iter().next().expect("one entry")),
                _ => {
                    let servers: Vec<_> = c.servers.keys().cloned().collect();
                    Err(msg::several_servers(En, servers.join(", ")))
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token_store::{FakeStore, REFUSED};

    /// A fresh directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            use std::hash::{BuildHasher, Hasher};
            use std::sync::atomic::{AtomicUsize, Ordering};
            static N: AtomicUsize = AtomicUsize::new(0);
            // RandomState is seeded randomly per process: a random part beside the counter.
            let random = std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish();
            let p = std::env::temp_dir().join(format!(
                "cosmea-test-{}-{}-{random:016x}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            fs::create_dir(&p).unwrap();
            TempDir(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn entry(n: &str) -> Entry {
        Entry {
            token: Token::new(format!("cosmea_abcdefgh_{}", n.repeat(52))),
            runner: "box".into(),
            runner_uid: "00000000-0000-7000-8000-000000000000".into(),
            account: "someone".into(),
        }
    }

    /// The same sign-in with its token in the file.
    impl PartialEq<Entry> for Saved {
        fn eq(&self, e: &Entry) -> bool {
            self.place == Place::File(e.token.clone())
                && (&self.runner, &self.runner_uid, &self.account)
                    == (&e.runner, &e.runner_uid, &e.account)
        }
    }

    const A: &str = "https://a.example.com";
    const B: &str = "https://b.example.com";

    fn with_fake(t: &TempDir) -> (Store, FakeStore) {
        let fake = FakeStore::default();
        let s = Store::new(t.0.join("cosmea")).with_secrets(Some(Box::new(fake.clone())));
        (s, fake)
    }

    fn text(s: &Store) -> String {
        fs::read_to_string(s.path()).unwrap()
    }

    /// Neither the secret part of a token of [`entry`] nor the token marker is in `shown`.
    fn no_token(shown: &str) {
        for n in ["a", "b", "c"] {
            assert!(!shown.contains(&n.repeat(52)), "{shown}");
        }
        assert!(!shown.contains("cosmea_"), "{shown}");
    }

    #[test]
    fn a_file_entry_keeps_its_old_shape() {
        let t = TempDir::new();
        let (s, fake) = with_fake(&t);
        let old = format!(
            "[servers.\"{A}\"]\ntoken = \"cosmea_abcdefgh_{}\"\nrunner = \"box\"\nrunner_uid = \"00000000-0000-7000-8000-000000000000\"\naccount = \"someone\"\n",
            "a".repeat(52)
        );
        s.put(A, entry("a")).unwrap();
        assert_eq!(text(&s), old);
        assert_eq!(s.pick(None).unwrap(), (A.to_string(), entry("a")));
        assert_eq!(fake.asked(), Vec::<String>::new());
    }

    #[test]
    fn an_entry_has_its_token_in_exactly_one_place() {
        let t = TempDir::new();
        let (s, _) = with_fake(&t);
        s.put(A, entry("a")).unwrap();
        let rest = "runner = \"box\"\nrunner_uid = \"\"\naccount = \"x\"\n";
        let token = format!("token = \"cosmea_abcdefgh_{}\"\n", "a".repeat(52));
        for (places, ok) in [
            (token.clone(), true),
            ("token_store = \"keychain\"\n".into(), true),
            (format!("{token}token_store = \"keychain\"\n"), false),
            (format!("{token}token_store = \"elsewhere\"\n"), false),
            ("token_store = \"elsewhere\"\n".into(), false),
            (String::new(), false),
        ] {
            fs::write(s.path(), format!("[servers.\"{A}\"]\n{places}{rest}")).unwrap();
            match s.load() {
                Ok(_) => assert!(ok, "{places}"),
                Err(e) => {
                    assert!(!ok && e.contains("not a valid credentials file"), "{e}");
                    no_token(&e);
                }
            }
        }
    }

    #[test]
    fn a_working_store_takes_the_token_out_of_the_file() {
        let t = TempDir::new();
        let (s, fake) = with_fake(&t);
        // A sign-in from before, in the file: reading it moves nothing.
        s.put(A, entry("a")).unwrap();
        s.pick(None).unwrap();
        assert!(text(&s).contains(&"a".repeat(52)));
        for mode in [Mode::Auto, Mode::Keychain] {
            s.ready_for(A, mode).unwrap();
            let k = s.keep(A, entry("b"), mode).unwrap();
            assert_eq!(k.store, Some("macOS Keychain"));
            assert_eq!((k.failed, k.left_behind), (None, false));
            let text = text(&s);
            no_token(&text);
            assert!(text.contains("token_store = \"keychain\""), "{text}");
            assert_eq!(fake.item(A), Some(entry("b").token));
            assert_eq!(s.pick(None).unwrap(), (A.to_string(), entry("b")));
        }
    }

    #[test]
    fn auto_uses_the_file_when_the_store_does_not_work() {
        let t = TempDir::new();
        let (s, fake) = with_fake(&t);
        fake.set_unusable(Some(REFUSED));
        let k = s.keep(A, entry("a"), Mode::Auto).unwrap();
        let failed = Some(("macOS Keychain", StoreError::Unusable(REFUSED)));
        assert_eq!((k.store, k.failed), (None, failed));
        assert!(!k.left_behind);
        assert_eq!(s.pick(None).unwrap().1, entry("a"));
        // No secure store at all.
        let s = Store::new(t.0.join("other"));
        let k = s.keep(A, entry("a"), Mode::Auto).unwrap();
        assert_eq!((k.store, k.failed), (None, None));
        assert_eq!(s.pick(None).unwrap().1, entry("a"));
    }

    #[test]
    fn keychain_without_a_working_store_changes_nothing() {
        let t = TempDir::new();
        let (s, fake) = with_fake(&t);
        s.put(A, entry("a")).unwrap();
        let before = fs::read(s.path()).unwrap();
        fake.set_unusable(Some(REFUSED));
        let none = Store::new(s.dir.clone());
        for (s, why) in [(&s, REFUSED), (&none, "no secure store")] {
            for server in [A, B] {
                let e = s.ready_for(server, Mode::Keychain).unwrap_err();
                assert!(e.contains(why), "{e}");
                let e = s.keep(server, entry("b"), Mode::Keychain).unwrap_err();
                assert!(e.contains(why) && e.contains("not stored"), "{e}");
                no_token(&e);
            }
        }
        assert_eq!(fs::read(s.path()).unwrap(), before);
        // The same when it only seems to work.
        fake.set_unusable(None);
        fake.set_loses_writes(true);
        assert!(s.keep(B, entry("b"), Mode::Keychain).is_err());
        assert_eq!(fs::read(s.path()).unwrap(), before);
        assert_eq!((fake.item(A), fake.item(B)), (None, None));
    }

    #[test]
    fn a_token_in_the_file_again_leaves_the_store() {
        let t = TempDir::new();
        let (s, fake) = with_fake(&t);
        s.keep(A, entry("a"), Mode::Keychain).unwrap();
        let k = s.keep(A, entry("b"), Mode::File).unwrap();
        assert!(!k.left_behind);
        assert_eq!(fake.item(A), None);
        assert_eq!(s.pick(None).unwrap().1, entry("b"));
        // It says so when that did not work.
        s.keep(A, entry("a"), Mode::Keychain).unwrap();
        fake.set_unusable(Some(REFUSED));
        assert!(s.keep(A, entry("b"), Mode::Auto).unwrap().left_behind);
        assert_eq!(s.pick(None).unwrap().1, entry("b"));
    }

    #[test]
    fn removing_leaves_the_token_in_neither_place() {
        let t = TempDir::new();
        let (s, fake) = with_fake(&t);
        s.keep(A, entry("a"), Mode::Keychain).unwrap();
        assert_eq!(s.remove(A), Ok(Removed::Entry));
        assert_eq!(fake.item(A), None);
        assert!(s.load().unwrap().servers.is_empty());
        assert_eq!(s.remove(A), Ok(Removed::Nothing));
        // An item someone deleted already is no error.
        s.keep(A, entry("a"), Mode::Keychain).unwrap();
        fake.delete(A).unwrap();
        assert_eq!(s.remove(A), Ok(Removed::Entry));
        // A store that does not delete it is reported.
        s.keep(A, entry("a"), Mode::Keychain).unwrap();
        fake.set_delete_fails(Some(REFUSED));
        let e = s.remove(A).unwrap_err();
        assert!(e.contains("still in the macOS Keychain") && e.contains(REFUSED));
        no_token(&e);
        assert!(s.load().unwrap().servers.is_empty());
    }

    #[test]
    fn removing_a_file_entry_also_removes_a_copy_in_the_store() {
        let t = TempDir::new();
        let (s, fake) = with_fake(&t);
        // As after a crash between writing the store and saving the file.
        s.put(A, entry("a")).unwrap();
        fake.write(A, &entry("b").token).unwrap();
        assert_eq!(s.remove(A), Ok(Removed::Entry));
        assert_eq!(fake.item(A), None);
        // No copy, or no secure store at all: nothing to say.
        s.put(A, entry("a")).unwrap();
        assert_eq!(s.remove(A), Ok(Removed::Entry));
        s.put(A, entry("a")).unwrap();
        assert_eq!(Store::new(s.dir.clone()).remove(A), Ok(Removed::Entry));
        // A store that does not answer does not stop it, and that is told.
        s.put(A, entry("a")).unwrap();
        fake.set_unusable(Some(REFUSED));
        assert_eq!(s.remove(A), Ok(Removed::EntryCopyUnknown));
        assert!(s.load().unwrap().servers.is_empty());
    }

    #[test]
    fn a_copy_that_may_stay_in_the_store_is_told() {
        let t = TempDir::new();
        let (s, fake) = with_fake(&t);
        fake.set_read_back_fails(Some(REFUSED));
        fake.set_delete_fails(Some(REFUSED));
        let k = s.keep(A, entry("a"), Mode::Auto).unwrap();
        let failed = Some(("macOS Keychain", StoreError::Unusable(REFUSED)));
        assert_eq!((k.store, k.failed), (None, failed));
        assert_eq!((k.copy_left, k.left_behind), (true, false));
        assert!(fake.item(A).is_some());
        assert!(text(&s).contains(&"a".repeat(52)));

        let e = s.keep(B, entry("b"), Mode::Keychain).unwrap_err();
        assert!(
            e.contains("not stored") && e.contains(&copy_left("macOS Keychain", B)),
            "{e}"
        );
        assert!(!e.contains("earlier sign-in"), "{e}");
        no_token(&e);
        // Cleaned up: nothing is left, nothing is said.
        fake.set_delete_fails(None);
        assert!(!s.keep(A, entry("a"), Mode::Auto).unwrap().copy_left);
        let e = s.keep(B, entry("b"), Mode::Keychain).unwrap_err();
        assert!(!e.contains("copy of the token"), "{e}");
        assert_eq!((fake.item(A), fake.item(B)), (None, None));
    }

    #[test]
    fn a_failed_login_says_that_the_earlier_sign_in_is_gone() {
        let gone = format!("The earlier sign-in to {A} on this computer is gone: run `cosmea login --server {A}` again");
        let t = TempDir::new();
        let (s, fake) = with_fake(&t);
        s.keep(A, entry("a"), Mode::Keychain).unwrap();
        // Refused before anything was written: the earlier one still works.
        fake.set_unusable(Some(REFUSED));
        let e = s.keep(A, entry("b"), Mode::Keychain).unwrap_err();
        assert!(!e.contains("earlier sign-in"), "{e}");
        fake.set_unusable(None);
        assert_eq!(s.pick(None).unwrap().1, entry("a"));

        fake.set_loses_writes(true);
        let e = s.keep(A, entry("b"), Mode::Keychain).unwrap_err();
        assert!(e.contains(&gone), "{e}");
        no_token(&e);
        assert!(s.pick(None).is_err());
        // Another server's entry, or one with its token in the file, is not affected.
        s.put(B, entry("b")).unwrap();
        for server in [B, "https://c.example.com"] {
            let e = s.keep(server, entry("c"), Mode::Keychain).unwrap_err();
            assert!(!e.contains("earlier sign-in"), "{e}");
        }
        assert_eq!(s.pick(Some(B)).unwrap().1, entry("b"));
    }

    #[test]
    fn a_store_that_cannot_be_read_is_an_error_and_nothing_else_is_tried() {
        let t = TempDir::new();
        let (s, fake) = with_fake(&t);
        s.keep(A, entry("a"), Mode::Keychain).unwrap();
        let none = Store::new(s.dir.clone());
        let check = |s: &Store, why: &str| {
            let e = s.pick(None).unwrap_err();
            for part in [A, why, "Unlock the store", "--token-store file"] {
                assert!(e.contains(part), "{e}");
            }
            no_token(&e);
        };
        fake.set_unusable(Some(REFUSED));
        check(&s, REFUSED);
        check(&none, NONE_HERE);
        fake.set_unusable(None);
        fake.delete(A).unwrap();
        check(&s, "no such item");
        // What needs no token still works.
        let (server, saved) = none.find(None).unwrap();
        assert_eq!((server.as_str(), saved.place), (A, Place::Keychain));
    }

    #[test]
    fn the_store_is_asked_only_for_the_entry_that_is_used() {
        let t = TempDir::new();
        let (s, fake) = with_fake(&t);
        s.keep(A, entry("a"), Mode::Keychain).unwrap();
        s.keep(B, entry("b"), Mode::Keychain).unwrap();
        let before = fake.asked().len();
        s.load().unwrap();
        s.find(Some(A)).unwrap();
        assert!(s.pick(None).unwrap_err().contains("several servers"));
        assert!(s.pick(Some("https://c.example.com")).is_err());
        assert_eq!(fake.asked().len(), before);
        assert_eq!(s.pick(Some(B)).unwrap().1, entry("b"));
        assert_eq!(fake.asked()[before..], [format!("get {B}")]);
    }

    /// Makes saving the file fail once the token is in the store.
    #[cfg(unix)]
    #[derive(Debug)]
    struct Breaks(FakeStore, PathBuf);

    #[cfg(unix)]
    impl SecretStore for Breaks {
        fn name(&self) -> &'static str {
            self.0.name()
        }
        fn write(&self, account: &str, token: &Token) -> Result<(), StoreError> {
            fs::remove_file(&self.1).unwrap();
            std::os::unix::fs::symlink("elsewhere", &self.1).unwrap();
            self.0.write(account, token)
        }
        fn get(&self, account: &str) -> Result<Option<Token>, StoreError> {
            self.0.get(account)
        }
        fn delete(&self, account: &str) -> Result<bool, StoreError> {
            self.0.delete(account)
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_saved_takes_the_token_out_of_the_store_again() {
        let t = TempDir::new();
        let fake = FakeStore::default();
        let plain = Store::new(t.0.join("cosmea"));
        plain.put(B, entry("b")).unwrap();
        let breaks = Breaks(fake.clone(), plain.path());
        let s = plain.with_secrets(Some(Box::new(breaks)));
        let e = s.keep(A, entry("a"), Mode::Auto).unwrap_err();
        assert!(e.contains("symbolic link"), "{e}");
        no_token(&e);
        assert!(!e.contains("earlier sign-in"), "{e}");
        assert!(fake.asked().contains(&format!("write {A}")));
        assert_eq!(fake.item(A), None);
    }

    /// Saving fails, with the earlier token in the store: whether or not the new one could be
    /// stored there, the earlier one is gone. The error says so, and what could not be deleted.
    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_saved_says_what_is_gone_and_what_is_left() {
        for (loses, sticks) in [(false, false), (true, false), (false, true)] {
            let t = TempDir::new();
            let (plain, fake) = with_fake(&t);
            plain.keep(A, entry("a"), Mode::Keychain).unwrap();
            let breaks = Breaks(fake.clone(), plain.path());
            let s = plain.with_secrets(Some(Box::new(breaks)));
            fake.set_loses_writes(loses);
            fake.set_delete_fails(sticks.then_some(REFUSED));
            if loses {
                // Without the earlier item, so that nothing can be read back.
                fake.delete(A).unwrap();
            }
            let e = s.keep(A, entry("b"), Mode::Auto).unwrap_err();
            assert!(e.contains("symbolic link"), "{e}");
            assert!(e.contains("earlier sign-in"), "{e}");
            assert_eq!(e.contains(&copy_left("macOS Keychain", A)), sticks, "{e}");
            assert_eq!(fake.item(A).is_some(), sticks);
            no_token(&e);
        }
    }

    #[test]
    fn entries_for_several_servers_are_kept_apart() {
        let t = TempDir::new();
        let s = Store::new(t.0.join("cosmea"));
        assert_eq!(s.load().unwrap(), Credentials::default());
        assert!(s.pick(None).unwrap_err().contains("not signed in"));
        s.put("https://a.example.com", entry("a")).unwrap();
        assert_eq!(s.pick(None).unwrap().0, "https://a.example.com");
        s.put("https://b.example.com", entry("b")).unwrap();
        assert!(s.pick(None).unwrap_err().contains("several servers"));
        assert_eq!(s.pick(Some("https://b.example.com")).unwrap().1, entry("b"));
        // Replacing one leaves the other.
        let mut e = entry("c");
        e.runner = "other".into();
        s.put("https://a.example.com", e.clone()).unwrap();
        let c = s.load().unwrap();
        assert_eq!(c.servers["https://a.example.com"], e);
        assert_eq!(c.servers["https://b.example.com"], entry("b"));
        assert_eq!(s.remove("https://a.example.com"), Ok(Removed::Entry));
        assert_eq!(s.remove("https://a.example.com"), Ok(Removed::Nothing));
        assert_eq!(s.load().unwrap().servers.len(), 1);
        // No temporary files are left behind.
        let names: Vec<_> = fs::read_dir(&s.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names.contains(&FILE.to_string()) && names.contains(&LOCK.to_string()));
        // Debug of the whole store never shows a token.
        let shown = format!("{:?}", s.load().unwrap());
        assert!(!shown.contains(&"b".repeat(52)), "{shown}");
    }

    #[cfg(unix)]
    #[test]
    fn the_directory_is_0700_and_the_file_0600() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new();
        let dir = t.0.join("cosmea");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let s = Store::new(dir.clone());
        s.put("https://a.example.com", entry("a")).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&s.path()), 0o600);
        // A file others can read is refused until fixed.
        fs::set_permissions(s.path(), fs::Permissions::from_mode(0o644)).unwrap();
        let e = s.load().unwrap_err();
        assert!(e.contains("chmod 600"), "{e}");
        fs::set_permissions(s.path(), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(s.load().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_are_refused() {
        use std::os::unix::fs::symlink;
        let t = TempDir::new();
        // The file is a link to somewhere else.
        let dir = t.0.join("cosmea");
        fs::create_dir_all(&dir).unwrap();
        let target = t.0.join("elsewhere.toml");
        fs::write(&target, "").unwrap();
        symlink(&target, dir.join(FILE)).unwrap();
        let s = Store::new(dir.clone());
        assert!(s.load().unwrap_err().contains("symbolic link"));
        assert!(s
            .put("https://a.example.com", entry("a"))
            .unwrap_err()
            .contains("symbolic link"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "");
        // The directory is a link.
        let real = t.0.join("real");
        fs::create_dir_all(&real).unwrap();
        let linked = t.0.join("linked");
        symlink(&real, &linked).unwrap();
        let s = Store::new(linked);
        assert!(s
            .put("https://a.example.com", entry("a"))
            .unwrap_err()
            .contains("symbolic link"));
        assert!(fs::read_dir(&real).unwrap().next().is_none());
    }

    #[test]
    fn two_writers_at_once_lose_no_entry() {
        let t = TempDir::new();
        let s = Store::new(t.0.join("cosmea"));
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let s = s.clone();
                std::thread::spawn(move || {
                    for j in 0..10 {
                        s.put(&format!("https://s{i}-{j}.example.com"), entry("a"))
                            .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(s.load().unwrap().servers.len(), 80);
    }

    #[test]
    fn a_damaged_file_is_reported_without_its_content() {
        let t = TempDir::new();
        let s = Store::new(t.0.clone());
        let secret = format!("cosmea_abcdefgh_{}", "z".repeat(52));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(s.path()).unwrap();
        f.write_all(format!("servers = \"{secret}\" [").as_bytes())
            .unwrap();
        drop(f);
        let e = s.load().unwrap_err();
        assert!(e.contains("not a valid credentials file"), "{e}");
        assert!(!e.contains(&"z".repeat(52)), "{e}");
    }

    #[test]
    fn the_directory_comes_from_the_environment() {
        // Only checks the shape; tests do not change the process environment.
        let s = Store::from_env().unwrap();
        assert!(s.path().ends_with(FILE));
    }
}
