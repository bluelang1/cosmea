//! Stage M4h step 2: the transport of one container worker. The tool server and the hook
//! inside the worker container connect to [`isolation::SOCKET`] on the worker's run volume
//! (a small tmpfs named volume); the worker's gate container (socat, fixed argv) listens there
//! and forwards each connection to a listener the runner opened for this worker only, which
//! serves this worker's key only. Start order: listener, volume, gate, gate running, then the
//! worker. Teardown, after the worker container is confirmed removed: gate (confirmed),
//! volume (confirmed), listener, per-worker directory.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::isolation::{self, ContainerSpec, GateLaunch, TransportKind, Upstream};
use super::worker_api::WorkerApi;

/// One container worker's listener, gate and run volume.
pub struct Transport {
    pub spec: ContainerSpec,
    /// The random part of the worker's, gate's and volume's names.
    pub suffix: String,
    pub gate: GateLaunch,
    serve: tokio::task::AbortHandle,
    /// Stage M4i phase 2: this worker's egress proxy (its count stays readable after the
    /// close) and the dummy the worker holds for it (never the key).
    pub egress: super::egress::EgressProxy,
    pub dummy: super::egress::Secret,
    egress_serve: tokio::task::AbortHandle,
    /// Stage M4i fix round: the worker's env file (its dummy; docker's `--env-file`), in
    /// `env_dir` (`e-<suffix>`, 0700, never mounted; removed at the end).
    pub env_file: PathBuf,
    env_dir: PathBuf,
    /// `unix` transport: the per-worker directory (removed at the end).
    dir: Option<PathBuf>,
    /// Whether the teardown has succeeded (held while it runs: one at a time).
    closed: Mutex<bool>,
}

/// The task directory's name (as the worker container's label and name use it).
pub fn task_of(task_dir: &Path) -> String {
    task_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("task")
        .to_string()
}

impl Transport {
    /// Open the per-worker listener (serving `key` only), then create the run volume and start
    /// the gate (blocking docker calls on a blocking thread, each bounded). Any failure undoes
    /// what was made and is an error: the worker is not started. `state_dir`: where a `unix`
    /// transport makes its directory (the runner's own state directory).
    pub async fn open(
        api: WorkerApi,
        key: &str,
        spec: &ContainerSpec,
        task_dir: &Path,
        state_dir: &Path,
    ) -> Result<Arc<Transport>, String> {
        // Stage M4i phase 2: no worker without its egress proxy (the settings refuse container
        // mode without a key; this is the same rule where the worker starts).
        let Some(e) = &spec.egress else {
            return Err(super::settings::API_KEY_NEEDED_IN_CONTAINER.to_string());
        };
        let suffix = super::worker::random_hex(4)?;
        let cache_id = super::worker::random_hex(8)?;
        let task = task_of(task_dir);
        // This worker's own dummy and proxy (a dummy works on its own proxy only).
        let dummy = super::egress::new_dummy()?;
        let proxy = super::egress::EgressProxy::new(
            &e.upstream,
            e.key.clone(),
            dummy.clone(),
            api.log.clone(),
        )?;
        let made = async {
            Ok::<_, String>(match spec.transport {
                TransportKind::Tcp => {
                    let tcp = || async {
                        let l = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                            .await
                            .map_err(|e| format!("cannot open the worker's listener: {e}"))?;
                        let port = l
                            .local_addr()
                            .map_err(|e| format!("the worker's listener: {e}"))?
                            .port();
                        Ok::<_, String>((l, port))
                    };
                    let (l, port) = tcp().await?;
                    let (el, eport) = tcp().await?;
                    let h = tokio::spawn(api.serve_on(l, Some(key.to_string())));
                    let eh = tokio::spawn(proxy.clone().serve(el));
                    (
                        h.abort_handle(),
                        Upstream::Tcp(port),
                        eh.abort_handle(),
                        Upstream::Tcp(eport),
                        None,
                    )
                }
                TransportKind::Unix => {
                    let dir = state_dir.join(format!("g-{suffix}"));
                    let (l, _sock) = unix_listener(&dir)?;
                    let el = bind_private(&dir, isolation::EGRESS_UP_SOCKET).inspect_err(|_| {
                        let _ = std::fs::remove_dir_all(&dir);
                    })?;
                    let h = tokio::spawn(api.serve_on(l, Some(key.to_string())));
                    let eh = tokio::spawn(proxy.clone().serve(el));
                    (
                        h.abort_handle(),
                        Upstream::Unix(dir.clone()),
                        eh.abort_handle(),
                        Upstream::Unix(dir.clone()),
                        Some(dir),
                    )
                }
            })
        }
        .await;
        let (serve, upstream, egress_serve, egress_upstream, dir) = match made {
            Ok(x) => x,
            Err(e) => {
                proxy.close();
                return Err(e);
            }
        };
        // Fix round: the dummy reaches the worker by a private env file, never by argv.
        let (env_dir, env_file) = match write_env_file(state_dir, &suffix, &dummy) {
            Ok(x) => x,
            Err(e) => {
                serve.abort();
                egress_serve.abort();
                proxy.close();
                if let Some(d) = &dir {
                    let _ = std::fs::remove_dir_all(d);
                }
                return Err(e);
            }
        };
        let gate = GateLaunch {
            name: isolation::gate_name(&spec.runner_id, &task, &suffix),
            volume: isolation::volume_name(&spec.runner_id, &task, &suffix),
            task: isolation::sanitize(&task, 80),
            upstream,
            egress: Some(isolation::EgressGate {
                name: isolation::egress_gate_name(&spec.runner_id, &task, &suffix),
                upstream: egress_upstream,
            }),
            // Stage M4h step 5: this worker's own build cache, named by fresh randomness only.
            cache: Some(isolation::cache_volume_name(&spec.runner_id, &cache_id)),
        };
        let t = Arc::new(Transport {
            spec: spec.clone(),
            suffix,
            gate,
            serve,
            egress: proxy,
            dummy,
            egress_serve,
            env_file,
            env_dir,
            dir,
            closed: Mutex::new(false),
        });
        // If this future is dropped while the gate starts (the job is cancelled), what is made
        // is still removed: by the start itself once it ends, or by the guard if it ended.
        let phase = Arc::new(Mutex::new(Phase::Starting));
        let guard = OpenGuard {
            t: Some(t.clone()),
            phase: phase.clone(),
        };
        let t2 = t.clone();
        let started = tokio::task::spawn_blocking(move || {
            let r = isolation::start_gate(&t2.spec, &t2.gate);
            let mut p = phase.lock().unwrap_or_else(|e| e.into_inner());
            if *p == Phase::Abandoned {
                drop(p);
                if r.is_ok() {
                    t2.close();
                } else {
                    t2.close_listener();
                }
            } else {
                *p = Phase::Ended(r.is_ok());
            }
            r
        })
        .await
        .map_err(|_| "the worker's gate start did not finish".to_string())
        .and_then(|r| r);
        guard.disarm();
        if let Err(e) = started {
            // `start_gate` removed what it made; the listener and directory go here.
            t.close_listener();
            return Err(e);
        }
        Ok(t)
    }

    /// Remove the gate, then the run volume (each confirmed), then close the listener and
    /// remove the per-worker directory. Call only once the worker container is confirmed
    /// removed. True once all of it is done (then again at once); false: try again later (the
    /// reaper at the next start removes what is left). Blocking.
    pub fn close(&self) -> bool {
        let mut done = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *done {
            return true;
        }
        // The egress gate, then the gate and the volume (each confirmed), then the listeners.
        if !isolation::remove_gates(&self.spec, &self.gate) {
            return false;
        }
        self.close_listener();
        *done = true;
        true
    }

    fn close_listener(&self) {
        self.serve.abort();
        // Fix round: aborting the proxy's serve task aborts its exchanges in flight too (their
        // upstream calls included); then its dummy leaves the log's redaction.
        self.egress_serve.abort();
        self.egress.close();
        let _ = std::fs::remove_dir_all(&self.env_dir);
        if let Some(d) = &self.dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// [`Transport::close`] as [`isolation::remove_in_background`]'s `after`.
    pub fn after(self: &Arc<Self>) -> isolation::After {
        let t = self.clone();
        Arc::new(move || t.close())
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        // Never left serving (the docker objects are the reaper's if `close` never succeeded).
        self.serve.abort();
        self.egress_serve.abort();
        self.egress.close();
        // The env file holds the dummy; the worker's docker CLI read it long ago.
        let _ = std::fs::remove_dir_all(&self.env_dir);
    }
}

/// Stage M4i fix round: a fresh 0700 directory `e-<suffix>` in `state_dir` (never mounted
/// in any container) with the 0600 env file holding the worker's dummy
/// ([`isolation::egress_env_file_text`]); (directory, file).
fn write_env_file(
    state_dir: &Path,
    suffix: &str,
    dummy: &super::egress::Secret,
) -> Result<(PathBuf, PathBuf), String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = state_dir.join(format!("e-{suffix}"));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let file = dir.join(isolation::EGRESS_ENV_FILE);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&file)
        .and_then(|mut f| f.write_all(isolation::egress_env_file_text(dummy.expose()).as_bytes()));
    if let Err(e) = written {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(format!("cannot write {}: {e}", file.display()));
    }
    Ok((dir, file))
}

/// A leftover env directory is removed only once older than this: a live runner sharing the
/// state directory needs its env file only until its worker's `docker run` has read it.
pub const ENV_DIR_KEEP: std::time::Duration = std::time::Duration::from_secs(600);

/// Where [`Transport::open`]'s gate start is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting,
    /// The open was dropped before the start ended: the start removes what it made.
    Abandoned,
    /// The start ended (true: the gate runs) and nobody has taken the result yet.
    Ended(bool),
}

/// Armed while [`Transport::open`] awaits the gate start; dropped armed (the open future was
/// dropped), it hands the removal on: to the start if it is still running, else to a thread.
struct OpenGuard {
    t: Option<Arc<Transport>>,
    phase: Arc<Mutex<Phase>>,
}

impl OpenGuard {
    fn disarm(mut self) {
        self.t = None;
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        let Some(t) = self.t.take() else { return };
        let mut p = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        match *p {
            Phase::Starting => *p = Phase::Abandoned,
            Phase::Abandoned => {}
            Phase::Ended(ok) => {
                drop(p);
                std::thread::spawn(move || {
                    if ok {
                        t.close();
                    } else {
                        t.close_listener();
                    }
                });
            }
        }
    }
}

/// Stage M4h step 2 (`unix` transport): remove the per-worker directories (`g-<8 hex>`, as
/// [`Transport::open`] names them) a runner that died left in `state_dir`, at the start after
/// the reaper. Only real directories (never a link) whose socket does not answer: a live
/// runner sharing the state directory keeps its own. The count removed. Blocking.
pub fn sweep_leftover_dirs(state_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(state_dir) else {
        return 0;
    };
    let mut n = 0;
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        // Fix round: a worker's env directory (`e-<8 hex>`, [`write_env_file`]) once older
        // than [`ENV_DIR_KEEP`]; never through a link.
        if name.strip_prefix("e-").is_some_and(is_hex8) {
            let old = std::fs::symlink_metadata(e.path()).is_ok_and(|m| {
                m.file_type().is_dir()
                    && m.modified()
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age > ENV_DIR_KEEP)
            });
            if old && std::fs::remove_dir_all(e.path()).is_ok() {
                n += 1;
            }
            continue;
        }
        if !is_up_dir_name(name) {
            continue;
        }
        let dir = e.path();
        // `symlink_metadata`: a link is never followed (nor removed as a directory).
        if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_dir()) {
            continue;
        }
        let sock = dir.join(isolation::UP_SOCKET);
        let is_socket = std::fs::symlink_metadata(&sock).is_ok_and(|m| {
            use std::os::unix::fs::FileTypeExt;
            m.file_type().is_socket()
        });
        if is_socket && std::os::unix::net::UnixStream::connect(&sock).is_ok() {
            continue;
        }
        if std::fs::remove_dir_all(&dir).is_ok() {
            n += 1;
        }
    }
    n
}

/// `g-` and 8 lowercase hex digits ([`super::worker::random_hex`] of 4 bytes).
fn is_up_dir_name(name: &str) -> bool {
    name.strip_prefix("g-").is_some_and(is_hex8)
}

/// 8 lowercase hex digits.
fn is_hex8(h: &str) -> bool {
    h.len() == 8
        && h.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A fresh 0700 directory with a 0600 socket `worker.sock` in it, bound. The directory must
/// not exist yet (never reuse one), and the socket path must fit (about 100 bytes).
fn unix_listener(dir: &Path) -> Result<(tokio::net::UnixListener, PathBuf), String> {
    use std::os::unix::fs::DirBuilderExt;
    isolation::mount_source_ok(dir)?;
    let sock = dir.join(isolation::UP_SOCKET);
    if sock.as_os_str().len() > 100 {
        return Err(format!(
            "{}: too long for a socket path (about 100 bytes)",
            sock.display()
        ));
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let l = bind_private(dir, isolation::UP_SOCKET).inspect_err(|_| {
        let _ = std::fs::remove_dir_all(dir);
    })?;
    Ok((l, sock))
}

/// A 0600 socket `name` bound in the (runner-made, 0700) directory `dir`. Stage M4i phase 2:
/// also the egress listener ([`isolation::EGRESS_UP_SOCKET`]) beside the worker's.
fn bind_private(dir: &Path, name: &str) -> Result<tokio::net::UnixListener, String> {
    use std::os::unix::fs::PermissionsExt;
    let sock = dir.join(name);
    if sock.as_os_str().len() > 100 {
        return Err(format!(
            "{}: too long for a socket path (about 100 bytes)",
            sock.display()
        ));
    }
    let l = tokio::net::UnixListener::bind(&sock)
        .map_err(|e| format!("cannot open {}: {e}", sock.display()))?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot set permissions of {}: {e}", sock.display()))?;
    Ok(l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_unix_listener_is_private_and_fresh() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "tr-{}",
            super::super::worker::random_hex(4).unwrap()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let dir = base.join("g-1");
        let (_l, sock) = unix_listener(&dir).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&sock), 0o600);
        // Stage M4i phase 2: the egress socket beside it, private too; never bound twice.
        let _el = bind_private(&dir, isolation::EGRESS_UP_SOCKET).unwrap();
        assert_eq!(mode(&dir.join(isolation::EGRESS_UP_SOCKET)), 0o600);
        assert!(bind_private(&dir, isolation::EGRESS_UP_SOCKET).is_err());
        // Never reused.
        assert!(unix_listener(&dir).is_err());
        // Too long a path is refused before anything is made.
        let long = base.join("x".repeat(120));
        assert!(unix_listener(&long).is_err());
        assert!(!long.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Stage M4i fix round: the dummy's env file is private, fresh, and a young one survives
    /// another runner's sweep (an old one is removed: [`ENV_DIR_KEEP`]).
    #[test]
    fn the_env_file_is_private_and_fresh() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "te-{}",
            super::super::worker::random_hex(4).unwrap()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let dummy = super::super::egress::new_dummy().unwrap();
        let (dir, file) = write_env_file(&base, "0123abcd", &dummy).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir, base.join("e-0123abcd"));
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&file), 0o600);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("ANTHROPIC_AUTH_TOKEN={}\n", dummy.expose())
        );
        // Never reused.
        assert!(write_env_file(&base, "0123abcd", &dummy).is_err());
        assert_eq!(sweep_leftover_dirs(&base), 0);
        assert!(file.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn leftover_directories_are_swept_by_exact_name_never_through_links() {
        // A short base (socket paths are limited to about 100 bytes).
        let base = PathBuf::from("/tmp").join(format!(
            "ts-{}",
            super::super::worker::random_hex(4).unwrap()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let mk = |n: &str| {
            let d = base.join(n);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("f"), "x").unwrap();
            d
        };
        // Left by a dead runner: no socket, or a socket nobody listens on.
        let dead = mk("g-0123abcd");
        let dead_sock = base.join("g-89abcdef");
        let (l, _) = unix_listener(&dead_sock).unwrap();
        drop(l);
        // A live one (another runner sharing the state directory) is kept.
        let live = base.join("g-00ff00ff");
        let (_live_l, _) = unix_listener(&live).unwrap();
        // Other names are never touched.
        // (Upper case with no lower-case twin here: macOS file names ignore case.)
        let others: Vec<PathBuf> = ["g-ABCDEF01", "g-0123abc", "g-0123abcde", "x-0123abcd", "g-"]
            .iter()
            .map(|n| mk(n))
            .collect();
        // A link with the right name: not followed, not removed, its target intact.
        let target = mk("target");
        let link = base.join("g-deadbeef");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // A file with the right name: kept.
        let file = base.join("g-cafebabe");
        std::fs::write(&file, "x").unwrap();

        let n = tokio::task::spawn_blocking({
            let base = base.clone();
            move || sweep_leftover_dirs(&base)
        })
        .await
        .unwrap();
        assert_eq!(n, 2);
        assert!(!dead.exists());
        assert!(!dead_sock.exists());
        assert!(live.join(isolation::UP_SOCKET).exists());
        for o in &others {
            assert!(o.join("f").exists(), "{}", o.display());
        }
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert!(target.join("f").exists());
        assert!(file.exists());
        // A state directory that does not exist: nothing.
        assert_eq!(sweep_leftover_dirs(&base.join("nope")), 0);
        let _ = std::fs::remove_dir_all(&base);
    }
}
