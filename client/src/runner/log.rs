//! The runner's log: one line per entry, `<UTC time> <LEVEL> <text>`, to stderr, to a file with
//! a size cap (`--log-file`, stage M5e) or to a buffer in tests. Every line has control characters removed (text from a server must not move the
//! cursor or forge lines) and every registered secret replaced by `<redacted>`, so even a
//! server that echoes the token back cannot get it into the log.

use std::io::Write;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }
}

struct Inner {
    min: Level,
    out: Mutex<Box<dyn Write + Send>>,
    secrets: Mutex<Vec<String>>,
}

#[derive(Clone)]
pub struct Log(Arc<Inner>);

/// A shared in-memory sink (tests, `--log` capture).
#[derive(Clone, Default)]
pub struct Buffer(pub Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buffer {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).to_string()
    }
}

impl Log {
    pub fn new(out: Box<dyn Write + Send>, debug: bool) -> Log {
        Log(Arc::new(Inner {
            min: if debug { Level::Debug } else { Level::Info },
            out: Mutex::new(out),
            secrets: Mutex::new(Vec::new()),
        }))
    }

    pub fn stderr(debug: bool) -> Log {
        Log::new(Box::new(std::io::stderr()), debug)
    }

    /// Stage M5e: a log into the file `path` (see [`CappedFile`]), for a runner whose stderr
    /// nobody keeps.
    #[cfg(unix)]
    pub fn file(path: &std::path::Path, cap_bytes: u64, debug: bool) -> Result<Log, String> {
        let f = CappedFile::open(path, cap_bytes)
            .map_err(|e| format!("cannot open the log file {}: {e}", path.display()))?;
        Ok(Log::new(Box::new(f), debug))
    }

    /// A log into a buffer, and the buffer.
    pub fn buffer(debug: bool) -> (Log, Buffer) {
        let b = Buffer::default();
        (Log::new(Box::new(b.clone()), debug), b)
    }

    /// Never write `secret` (replaced wherever it appears). Registering one again changes
    /// nothing (stage M4i: the list does not grow with every worker).
    pub fn redact(&self, secret: &str) {
        if secret.len() >= 8 {
            let mut s = self.0.secrets.lock().unwrap_or_else(|e| e.into_inner());
            if !s.iter().any(|x| x == secret) {
                s.push(secret.to_string());
            }
        }
    }

    /// Stop redacting `secret` (stage M4i: a worker's dummy once its proxy is closed).
    pub fn unredact(&self, secret: &str) {
        self.0
            .secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|x| x != secret);
    }

    /// How many secrets are registered (tests).
    pub fn redacted_count(&self) -> usize {
        self.0
            .secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn enabled(&self, l: Level) -> bool {
        l >= self.0.min
    }

    pub fn line(&self, l: Level, text: &str) {
        if !self.enabled(l) {
            return;
        }
        // Redact before the cap, so a cut can never leave the first part of a secret.
        let mut t: String = text.chars().filter(|c| printable_char(*c)).collect();
        for s in self
            .0
            .secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if t.contains(s.as_str()) {
                t = t.replace(s.as_str(), "<redacted>");
            }
        }
        let t = printable(&t);
        let mut out = self.0.out.lock().unwrap_or_else(|e| e.into_inner());
        // One write per line, so a file with a cap never splits one (stage M5e).
        let _ = out.write_all(format!("{} {:<5} {t}\n", utc_now(), l.name()).as_bytes());
        let _ = out.flush();
    }

    pub fn debug(&self, t: impl AsRef<str>) {
        self.line(Level::Debug, t.as_ref())
    }
    pub fn info(&self, t: impl AsRef<str>) {
        self.line(Level::Info, t.as_ref())
    }
    pub fn warn(&self, t: impl AsRef<str>) {
        self.line(Level::Warn, t.as_ref())
    }
    pub fn error(&self, t: impl AsRef<str>) {
        self.line(Level::Error, t.as_ref())
    }
}

/// The cap of `--log-file` (stage M5e): with the one old file kept, at most twice this on disk.
pub const FILE_CAP: u64 = 10 * 1024 * 1024;

/// The old file kept beside the log file `path`: `<path>.1`.
#[cfg(unix)]
pub fn old_file(path: &std::path::Path) -> std::path::PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".1");
    s.into()
}

/// Stage M5e: a log file (mode 0600, its folder made 0700) that is renamed to [`old_file`]
/// (replacing the one before) when the next line would take it past `cap` bytes. A link at
/// `path` is refused, and so is anything that is not a plain file.
#[cfg(unix)]
struct CappedFile {
    path: std::path::PathBuf,
    cap: u64,
    /// None after a failed reopen; the next line tries again.
    file: Option<std::fs::File>,
    len: u64,
}

#[cfg(unix)]
impl CappedFile {
    fn open(path: &std::path::Path, cap: u64) -> std::io::Result<CappedFile> {
        use std::os::unix::fs::DirBuilderExt;
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let mut f = CappedFile {
            path: path.to_path_buf(),
            cap,
            file: None,
            len: 0,
        };
        f.reopen()?;
        Ok(f)
    }

    fn reopen(&mut self) -> std::io::Result<()> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            // Never through a link, and never waiting for the reader of a pipe.
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)?;
        let m = file.metadata()?;
        if !m.is_file() {
            return Err(std::io::Error::other("not a plain file"));
        }
        if m.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        self.len = m.len();
        self.file = Some(file);
        Ok(())
    }
}

#[cfg(unix)]
impl Write for CappedFile {
    /// Writes all of `line` (one call is one line).
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        if self.file.is_none() {
            self.reopen()?;
        }
        let n = line.len() as u64;
        if self.len > 0 && self.len.saturating_add(n) > self.cap {
            match std::fs::rename(&self.path, old_file(&self.path)) {
                Ok(()) => {
                    self.file = None;
                    self.reopen()?;
                }
                // Somebody removed it: start again.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.file = None;
                    self.reopen()?;
                }
                // It cannot be moved aside: the cap still holds.
                Err(_) => {
                    if let Some(f) = &self.file {
                        f.set_len(0)?;
                    }
                    self.len = 0;
                }
            }
        }
        if let Some(f) = self.file.as_mut() {
            f.write_all(line)?;
            self.len += n;
        }
        Ok(line.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Longest text of one log line, in characters (server text can be long).
pub const MAX_LINE_CHARS: usize = 2000;

/// Whether `c` may be printed: no control characters (C0, DEL, C1), no bidirectional controls
/// and no invisible format characters (zero-width ones, tag characters, the BOM) that could
/// make a line read differently from what it holds.
fn printable_char(c: char) -> bool {
    !(c.is_control()
        || matches!(c,
            '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{061C}'
            | '\u{00AD}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'))
}

/// `text` as one safe line: only printable characters, at most [`MAX_LINE_CHARS`] of them
/// (then `…`).
pub fn printable(text: &str) -> String {
    let mut out = String::new();
    for (n, c) in text.chars().filter(|c| printable_char(*c)).enumerate() {
        if n == MAX_LINE_CHARS {
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}

/// Now as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn utc_now() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    utc(d.as_secs() as i64, d.subsec_millis())
}

/// Seconds since the epoch as a UTC time (days to a civil date: H. Hinnant's algorithm).
pub fn utc(secs: i64, millis: u32) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_utc() {
        assert_eq!(utc(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc(1_795_000_000, 5), "2026-11-18T11:06:40.005Z");
    }

    #[test]
    fn direction_and_invisible_characters_are_removed_and_lines_capped() {
        assert_eq!(
            printable("a\u{202e}b\u{2066}c\u{200b}d\u{e0041}e\u{feff}f"),
            "abcdef"
        );
        let long = printable(&"x".repeat(5000));
        assert_eq!(long.chars().count(), MAX_LINE_CHARS + 1);
        assert!(long.ends_with('…'));
        let (log, buf) = Log::buffer(false);
        log.info("y".repeat(5000));
        assert!(buf.text().len() < 2100);
    }

    #[test]
    fn lines_lose_control_characters_and_secrets() {
        let (log, buf) = Log::buffer(false);
        log.redact("tok-of-t1-very-secret");
        log.info("a\x1b[2Jb tok-of-t1-very-secret\r\nforged");
        log.debug("hidden");
        let t = buf.text();
        assert!(t.contains("INFO  a[2Jb <redacted>forged"), "{t}");
        assert!(!t.contains("hidden"));
        assert_eq!(t.lines().count(), 1);
    }

    #[cfg(unix)]
    mod file {
        use super::*;
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::path::{Path, PathBuf};

        struct Dir(PathBuf);
        impl Dir {
            fn new() -> Dir {
                let d = std::env::temp_dir()
                    .join(format!("cosmea-log-{}", uuid::Uuid::new_v4().simple()));
                std::fs::create_dir_all(&d).unwrap();
                Dir(d)
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn mode(p: &Path) -> u32 {
            std::fs::metadata(p).unwrap().permissions().mode() & 0o777
        }
        fn text(p: &Path) -> String {
            std::fs::read_to_string(p).unwrap()
        }

        #[test]
        fn many_lines_stay_under_twice_the_cap_with_one_old_file() {
            let d = Dir::new();
            let p = d.0.join("log/runner.log");
            let cap = 2000;
            let log = Log::file(&p, cap, false).unwrap();
            for i in 0..500 {
                log.info(format!("line {i}"));
                assert!(std::fs::metadata(&p).unwrap().len() <= cap);
            }
            let names: Vec<_> = std::fs::read_dir(d.0.join("log"))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(names.len(), 2, "{names:?}");
            assert!(std::fs::metadata(old_file(&p)).unwrap().len() <= cap);
            // The newest lines are kept, in order, none split.
            let all = text(&old_file(&p)) + &text(&p);
            let seen: Vec<u32> = all
                .lines()
                .map(|l| l.split("INFO  line ").nth(1).unwrap().parse().unwrap())
                .collect();
            assert_eq!(*seen.last().unwrap(), 499);
            assert!(seen.windows(2).all(|w| w[1] == w[0] + 1), "{seen:?}");
        }

        #[test]
        fn a_file_is_private_and_continued_and_its_folder_made_private() {
            let d = Dir::new();
            let p = d.0.join("log/runner.log");
            Log::file(&p, FILE_CAP, false).unwrap().info("one");
            assert_eq!((mode(&p), mode(p.parent().unwrap())), (0o600, 0o700));
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            let log = Log::file(&p, FILE_CAP, false).unwrap();
            log.redact("tok-of-t1-very-secret");
            log.error("two\n tok-of-t1-very-secret");
            assert_eq!(mode(&p), 0o600);
            let t = text(&p);
            assert_eq!(t.lines().count(), 2, "{t}");
            assert!(
                t.contains("INFO  one\n") && t.contains("ERROR two <redacted>\n"),
                "{t}"
            );
        }

        #[test]
        fn a_link_or_a_folder_at_the_path_is_refused() {
            let d = Dir::new();
            let (p, target) = (d.0.join("runner.log"), d.0.join("target"));
            std::fs::write(&target, "kept").unwrap();
            symlink(&target, &p).unwrap();
            assert!(Log::file(&p, FILE_CAP, false).is_err());
            assert_eq!(text(&target), "kept");
            assert!(Log::file(&d.0, FILE_CAP, false).is_err());
        }

        #[test]
        fn the_cap_holds_when_the_old_file_cannot_be_replaced() {
            let d = Dir::new();
            let p = d.0.join("runner.log");
            std::fs::create_dir_all(old_file(&p).join("full")).unwrap();
            let log = Log::file(&p, 1000, false).unwrap();
            for i in 0..100 {
                log.info(format!("line {i}"));
            }
            assert!(std::fs::metadata(&p).unwrap().len() <= 1000);
            assert!(text(&p).ends_with("line 99\n"));
        }
    }
}
