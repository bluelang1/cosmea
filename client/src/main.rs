use std::process::ExitCode;

use clap::{Parser, Subcommand};
use cosmea::credentials::{self, Store};
use cosmea::login::{self, LoggedOut, SystemBrowser};
use cosmea::token_store;

/// cosmea: the Cosmea client.
#[derive(Parser)]
#[command(name = "cosmea", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sign this computer in to a board server: shows a code to approve in the browser, then
    /// keeps this computer's token in the system's secure store or the credentials file.
    Login {
        /// The board server, like https://board.example.com (http only to this computer).
        #[arg(long)]
        server: String,
        /// The name this computer gets on the server (default: its host name).
        #[arg(long)]
        name: Option<String>,
        /// Do not try to open a browser; only print the address and the code.
        #[arg(long)]
        no_browser: bool,
        /// Where the token goes: `file`, `keychain` (the system's secure store or nothing) or
        /// `auto` (the secure store when it works, else the file). Default: COSMEA_TOKEN_STORE,
        /// else file.
        #[arg(long, value_name = "auto|file|keychain")]
        token_store: Option<String>,
    },
    /// Show who this computer is signed in as.
    Whoami {
        /// Which server (needed when signed in to several).
        #[arg(long)]
        server: Option<String>,
    },
    /// Remove this computer from the server (its token stops working) and forget the token.
    Logout {
        /// Which server (needed when signed in to several).
        #[arg(long)]
        server: Option<String>,
        /// Only forget the token on this computer; leave the server as it is.
        #[arg(long)]
        local: bool,
    },
    /// The runner: watches the board for this computer and, with `workers = true` in its
    /// settings, runs a pool of agent workers on matching tasks. macOS and Linux only.
    Runner {
        #[command(subcommand)]
        command: RunnerCommand,
    },
    /// Show this program's version and what the running runner is doing (as `runner status`).
    /// macOS and Linux only.
    Status {
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        config: Option<std::path::PathBuf>,
        /// Print the runner's status answer as one JSON object (the same as `runner status`).
        #[arg(long)]
        json: bool,
    },
    /// Check this computer's setup and say how to fix what is wrong. It changes nothing.
    /// macOS and Linux only.
    Doctor {
        /// Which server (default: `server` in the settings, else the only signed-in one).
        #[arg(long)]
        server: Option<String>,
        /// The settings file (default: runner.toml beside the credentials).
        #[arg(long)]
        config: Option<std::path::PathBuf>,
        /// Print the report as one JSON object (camelCase keys).
        #[arg(long)]
        json: bool,
    },
    /// Set this computer up: sign in when needed, ask whether it offers agent workers and in which
    /// repository, write a first runner.toml when there is none, register cosmea with the agent
    /// products you say yes to, offer the runner as a service, then run `doctor`. Prints every
    /// step. A runner.toml that exists only ever gets a repository added at its end, after a yes.
    /// macOS and Linux only.
    Init {
        /// The board server (default: the one this computer is signed in to, else asked).
        #[arg(long)]
        server: Option<String>,
        /// Whether this computer offers agent workers. With `no` no runner.toml is written.
        #[arg(long, value_name = "yes|no", value_parser = ["yes", "no"])]
        workers: Option<String>,
        /// A product the workers use (repeatable; only `claude` is available as a worker yet).
        #[arg(long = "product", value_name = "PRODUCT")]
        products: Vec<String>,
        /// A team whose tasks this computer takes (repeatable).
        #[arg(long = "team", value_name = "TEAM")]
        teams: Vec<String>,
        /// A task type it takes, like `implement` (repeatable).
        #[arg(long = "type", value_name = "TYPE")]
        types: Vec<String>,
        /// How many workers may run at once per product (1-64).
        #[arg(long, value_name = "N")]
        pool: Option<u32>,
        /// A git checkout the workers may work in (its absolute path), for the new runner.toml or
        /// added at the end of the one that exists. With --yes that is the yes to adding it.
        #[arg(long, value_name = "FOLDER")]
        repository: Option<std::path::PathBuf>,
        /// The name tasks call that repository by (default: the folder's name).
        #[arg(long, value_name = "NAME")]
        repository_name: Option<String>,
        /// A command a worker may run in that repository, like `cargo test` (repeatable). Without
        /// one, workers can change files there and run nothing.
        #[arg(long = "command", value_name = "COMMAND")]
        commands: Vec<String>,
        /// An agent product to register cosmea with, through the product's own command:
        /// `claude`, `codex` or `gemini` (repeatable), or `none`.
        #[arg(long, value_name = "PRODUCT")]
        register: Vec<String>,
        /// A local checkout of the Cosmea repository (its absolute path), which Claude Code gets
        /// the plugin from and Gemini CLI the extension. Needed to register with either.
        #[arg(long, value_name = "FOLDER")]
        wrappers: Option<std::path::PathBuf>,
        /// Whether to install the runner as a service of this user, which starts it now and at
        /// every login (as `cosmea runner service install`). Skipped without a runner.toml.
        #[arg(long, value_name = "yes|no", value_parser = ["yes", "no"])]
        service: Option<String>,
        /// Ask nothing. Every choice must then be an option: --server, --workers, --register and
        /// --service, with `--workers yes` also --product, --team, --type and --pool, and with
        /// `--register claude` or `--register gemini` also --wrappers.
        #[arg(long)]
        yes: bool,
        /// Print every step and do nothing: nothing is asked, sent or written.
        #[arg(long)]
        dry_run: bool,
        /// When signing in, do not try to open a browser; only print the address and the code.
        #[arg(long)]
        no_browser: bool,
    },
    /// The board as an MCP server on stdin and stdout, for an agent product (started by its
    /// plugin). It uses this computer's sign-in and offers the lead's tools only; claiming and
    /// working on tasks stays with the runner.
    Mcp {
        /// Which server (needed when signed in to several; default: COSMEA_SERVER).
        #[arg(long)]
        server: Option<String>,
        /// The version of the plugin that starts this program: when its major or minor version
        /// is another than this program's, tool calls say so instead of running.
        #[arg(long)]
        wrapper_version: Option<String>,
    },
    /// The per-worker MCP server (stdio). Started by the runner's agent programs only, with a
    /// one-time worker key; it holds no token.
    #[command(hide = true)]
    WorkerMcp {
        /// The file holding the worker key (written by the runner beside the worktree, 0600;
        /// the key is in no environment).
        #[arg(long)]
        key_file: Option<std::path::PathBuf>,
        /// The tool descriptions of a write-only job (no commit, no push).
        #[arg(long)]
        closed: bool,
    },
    /// The security review worker's MCP server (stdio): one tool,
    /// `review_verdict`, whose every call is appended to `--out` (started by the issuer's
    /// runner only; it holds no token and reaches nothing else).
    #[command(hide = true)]
    ReviewMcp {
        #[arg(long)]
        out: std::path::PathBuf,
    },
    /// The agent program's pre-tool hook. Started by the runner's agent programs
    /// only: it asks the runner over the worker socket and refuses when it cannot.
    #[command(hide = true)]
    WorkerHook {
        /// The file holding the worker key (written by the runner beside the worktree; the
        /// key is not in the agent's environment).
        #[arg(long)]
        key_file: Option<std::path::PathBuf>,
    },
    /// Print the version.
    Version,
}

#[derive(Subcommand)]
enum RunnerCommand {
    /// Run in the foreground until Ctrl-C, SIGTERM or `cosmea runner stop`.
    Run {
        /// Which server (default: `server` in the settings, else the only signed-in one).
        #[arg(long)]
        server: Option<String>,
        /// The settings file (default: runner.toml beside the credentials).
        #[arg(long)]
        config: Option<std::path::PathBuf>,
        /// Also log why each task is not taken.
        #[arg(long, short)]
        verbose: bool,
        /// Log to this file (0600, at most 10 MiB and one old file) instead of stderr.
        #[arg(long)]
        log_file: Option<std::path::PathBuf>,
    },
    /// Run the runner as a service of this user: a launchd agent (macOS) or a systemd user
    /// unit (Linux). Never system-wide.
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// Show what the running runner is doing. With `--task`, where that task's work is on this
    /// computer instead.
    Status {
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        config: Option<std::path::PathBuf>,
        /// Print the runner's status answer as one JSON object (camelCase keys; see README).
        #[arg(long)]
        json: bool,
        /// A task as `<team>#<n>`: print only its repository, that repository's local path
        /// from the settings' `[[repositories]]`, and the result's branch and commit. Reads the
        /// settings file and the task from the board; needs no running runner.
        #[arg(long, value_name = "TEAM#N")]
        task: Option<String>,
    },
    /// Ask the running runner to stop.
    Stop {
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        config: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
enum ServiceCommand {
    /// Write the unit for this program and start it now and at every sign-in.
    Install {
        #[arg(long)]
        server: Option<String>,
        /// The settings file, as an absolute path (default: runner.toml beside the credentials).
        #[arg(long)]
        config: Option<std::path::PathBuf>,
        /// One more folder for the service's PATH, absolute (repeatable). The folders of
        /// claude, git, docker and ssh are found by themselves.
        #[arg(long)]
        path_dir: Vec<std::path::PathBuf>,
    },
    /// Stop the service and remove its unit and its logs.
    Uninstall {
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        config: Option<std::path::PathBuf>,
    },
    /// Show whether the service is installed, what it starts and whether it runs.
    Status {
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        config: Option<std::path::PathBuf>,
        /// Print one JSON object (camelCase keys).
        #[arg(long)]
        json: bool,
    },
}

fn origin(raw: Option<&str>) -> Result<Option<String>, String> {
    raw.map(cosmea::server::origin).transpose()
}

#[cfg(unix)]
mod runner_cli {
    use std::path::PathBuf;

    use cosmea::credentials::Store;
    use cosmea::runner::log::Log;
    use cosmea::runner::settings::{self, Settings};
    use cosmea::runner::{control, Runner, Timing};
    use tokio::signal::unix::{signal, SignalKind};
    use tokio::sync::watch;

    use super::RunnerCommand;

    /// How workers run: Claude Code, worktrees under the work directory, the worker socket
    /// beside the control socket, and this program as `cosmea worker-mcp`.
    fn work_setup(
        store: &Store,
        server: &str,
        w: &settings::Workers,
        repos: &[settings::Repo],
    ) -> Result<cosmea::runner::job::WorkSetup, String> {
        use std::sync::Arc;
        use std::time::Duration;
        let exe =
            std::env::current_exe().map_err(|e| format!("cannot find this program's path: {e}"))?;
        let (_, sock) = control::paths(&store.dir, server);
        let work_dir = match &w.work_dir {
            Some(d) => d.clone(),
            None => cosmea::runner::job::default_work_dir(|k| std::env::var(k).ok())?,
        };
        cosmea::runner::job::check_work_dir(&work_dir, &store.dir)?;
        cosmea::runner::job::check_placement(&work_dir, |k| std::env::var(k).ok())?;
        let socket = sock.with_extension("workers.sock");
        let mut claude = cosmea::runner::worker::claude::ClaudeCode::new(
            w.claude_command.clone(),
            w.claude_model.clone(),
        );
        // `[isolation] mode = "container"`: every worker in its own
        // container (the start refuses when the docker CLI does not answer).
        {
            use cosmea::runner::isolation::{self, ContainerSpec, Isolation, Mode};
            let i = &w.isolation;
            if i.mode == Mode::Container {
                let (uid, gid) = isolation::current_ids()?;
                // The daemon as the user's configuration finds it (a local
                // unix socket only), then a clean configuration for every worker-side call.
                let host =
                    isolation::daemon_host(&i.docker, &[], std::env::vars(), isolation::CALL_SECS)?;
                let config = isolation::clean_config_dir(&socket.with_extension("dockercfg"))?;
                // The model key, loaded once here and held only by the
                // runner's egress proxies (the settings refuse container mode without one).
                let key_source = w
                    .egress
                    .key
                    .as_ref()
                    .ok_or(cosmea::runner::settings::API_KEY_NEEDED_IN_CONTAINER)?;
                let key = cosmea::runner::egress::load_api_key(key_source, &store.dir)?;
                claude.isolation = Isolation::Container(Box::new(ContainerSpec {
                    docker: i.docker.clone(),
                    docker_launcher_args: Vec::new(),
                    image: i.image.clone().ok_or("isolation.image is not set")?,
                    runner_id: isolation::runner_id(&socket.display().to_string()),
                    uid,
                    gid,
                    cpus: i.cpus,
                    memory_mb: i.memory_mb,
                    pids: i.pids,
                    tmp_mb: i.tmp_mb,
                    home_mb: i.home_mb,
                    cache_mb: i.cache_mb,
                    call_secs: isolation::CALL_SECS,
                    allow_unreleased_image: i.allow_unreleased_image,
                    transport: i.transport,
                    // The worker image holds socat unless another is set.
                    gate_image: i
                        .gate_image
                        .clone()
                        .or_else(|| i.image.clone())
                        .ok_or("isolation.image is not set")?,
                    clean_cli: Some(Box::new(isolation::CleanCli { config, host })),
                    egress: Some(Box::new(isolation::EgressSpec {
                        upstream: w.egress.upstream.clone(),
                        key,
                    })),
                }));
            }
        }
        Ok(cosmea::runner::job::WorkSetup {
            product: Arc::new(claude),
            work_dir,
            socket,
            worker_mcp: vec![exe.display().to_string(), "worker-mcp".into()],
            hook: vec![exe.display().to_string(), "worker-hook".into()],
            home: std::env::var_os("HOME").map(std::path::PathBuf::from),
            allow_temp_work_dir: false,
            lease_ms: cosmea::runner::settings::LEASE_SECS as i64 * 1000,
            tick: Duration::from_secs(cosmea::runner::lease::TICK_SECS),
            self_stop: Duration::from_secs(w.self_stop_secs),
            tampered_keep_max: w.tampered_keep_max as usize,
            tampered_keep: Duration::from_secs(w.tampered_keep_days * 86_400),
            turn_timeout: Duration::from_secs(w.turn_timeout_secs),
            retry_after: Duration::from_secs(600),
            commit_identity: w.commit_identity.clone(),
            // The credentials directory, Claude Code's own and gh's configuration where the
            // environment moves them. The credentials directory is made absolute against the
            // current directory (a relative `COSMEA_CONFIG_DIR` is where this runner reads it),
            // so it is not dropped below.
            deny_dirs: {
                let mut d =
                    vec![std::path::absolute(&store.dir).unwrap_or_else(|_| store.dir.clone())];
                if let Some(c) = std::env::var_os("CLAUDE_CONFIG_DIR") {
                    d.push(std::path::PathBuf::from(c));
                }
                if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
                    let x = std::path::PathBuf::from(x);
                    d.push(x.join("gh"));
                    d.push(x.join("cosmea"));
                }
                d.retain(|p| p.is_absolute());
                d
            },
            checkouts: repos.iter().map(|r| r.path.clone()).collect(),
            commit_timeout: Duration::from_secs(w.commit_timeout_secs),
            commit_max_bytes: w.commit_max_mb.saturating_mul(1024 * 1024),
            grow_cooldown: Duration::from_secs(w.pool_grow_secs),
            pool_idle: Duration::from_secs(w.pool_idle_secs),
            limit_backoff: Duration::from_secs(w.limit_backoff_secs),
            more_products: Vec::new(),
            budget: w.budget,
            product_budgets: [("claude".to_string(), w.claude_budget)]
                .into_iter()
                .collect(),
            prices: cosmea::runner::usage::Prices::with(&w.prices),
            worker_idle: Duration::from_secs(w.worker_idle_secs),
            task_deadline: w.task_deadline_secs.map(Duration::from_secs),
            shutdown_timeout: Duration::from_secs(w.shutdown_timeout_secs),
            commit_hold: None,
            net: w.net.clone(),
            answer_wait: Duration::from_secs(w.answer_wait_secs),
            answer_wait_total: Duration::from_secs(w.answer_wait_total_secs),
            answer_poll: cosmea::runner::answers::ANSWER_POLL,
            answer_grace: cosmea::runner::answers::ANSWER_GRACE,
            approval_requests_max: w.approval_requests_max as u32,
            check_wait: Duration::from_secs(w.check_wait_secs),
            foreign_hold: Duration::from_secs(w.foreign_hold_secs),
            check_submit_margin: Duration::from_secs(w.check_submit_margin_secs),
            check_min_left: cosmea::runner::job::CHECK_MIN_LEFT,
            safe_tools: Default::default(),
        })
    }

    fn settings_path(store: &Store, config: Option<PathBuf>) -> PathBuf {
        config.unwrap_or_else(|| store.dir.join(settings::FILE))
    }

    /// The server: `--server`, else the settings' `server`, else the only signed-in one.
    fn server_of(
        store: &Store,
        server: Option<String>,
        settings: Option<&Settings>,
    ) -> Result<String, String> {
        let wanted = match server {
            Some(s) => Some(cosmea::server::origin(&s)?),
            None => settings.and_then(|s| s.server.clone()),
        };
        // Only the name: `status` and `stop` need no token.
        Ok(store.find(wanted.as_deref())?.0)
    }

    /// `runner service …`: the real surroundings for `cosmea::runner::service`.
    fn service(cmd: super::ServiceCommand, store: &Store) -> Result<(), String> {
        use super::ServiceCommand;
        use cosmea::runner::service::{self, Request, Surroundings};
        let Surroundings { host, manager } =
            service::surroundings(store.dir.clone(), service::current_uid)?;
        let manager = &*manager;
        // As `server_of`, but a server that is named needs no sign-in: a service must stay
        // removable after `cosmea logout` (`install` checks the sign-in itself).
        let server_of = |server: Option<String>, settings: Option<&Settings>| match server
            .map(|s| cosmea::server::origin(&s))
            .transpose()?
            .or_else(|| settings.and_then(|s| s.server.clone()))
        {
            Some(s) => Ok(s),
            None => Ok::<_, String>(store.pick(None)?.0),
        };
        match cmd {
            ServiceCommand::Install {
                server,
                config,
                path_dir,
            } => {
                let s = Settings::load(&settings_path(store, config.clone()))?;
                let req = Request {
                    server: server_of(server, Some(&s))?,
                    config,
                    path_dirs: path_dir,
                };
                for l in service::install(&host, manager, &req)?.lines() {
                    println!("{l}");
                }
            }
            ServiceCommand::Uninstall { server, config } => {
                let path = settings_path(store, config);
                let s = service::settings_for_server(&path, server.is_some())?;
                let server = server_of(server, s.as_ref())?;
                let removed = service::uninstall(&host, manager, &server)?;
                if removed.is_empty() {
                    println!("no service is installed for {server}");
                }
                for p in removed {
                    println!("removed {}", cosmea::login::clean(&p.to_string_lossy()));
                }
            }
            ServiceCommand::Status {
                server,
                config,
                json,
            } => {
                let path = settings_path(store, config.clone());
                let s = service::settings_for_server(&path, server.is_some())?;
                let server = server_of(server, s.as_ref())?;
                let info = service::inspect(&host, manager, &server, config.as_deref());
                if json {
                    println!("{}", serde_json::json!(info));
                } else {
                    for l in info.lines() {
                        println!("{l}");
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn run(cmd: RunnerCommand) -> Result<(), String> {
        // With `--log-file` the error that ends the run is in the file too (a
        // service's stderr goes nowhere).
        let (log, to_file) = match &cmd {
            RunnerCommand::Run {
                log_file: Some(f),
                verbose,
                ..
            } => (Log::file(f, cosmea::runner::log::FILE_CAP, *verbose)?, true),
            RunnerCommand::Run { verbose, .. } => (Log::stderr(*verbose), false),
            _ => (Log::stderr(false), false),
        };
        let r = run_with(cmd, log.clone()).await;
        if let (true, Err(e)) = (to_file, &r) {
            log.error(e);
        }
        r
    }

    async fn run_with(cmd: RunnerCommand, log: Log) -> Result<(), String> {
        let store = super::store()?;
        match cmd {
            RunnerCommand::Service { command } => service(command, &store),
            RunnerCommand::Run { server, config, .. } => {
                let settings = Settings::load(&settings_path(&store, config))?;
                let wanted = match server {
                    Some(s) => Some(cosmea::server::origin(&s)?),
                    None => settings.server.clone(),
                };
                let (server, entry) = store.pick(wanted.as_deref())?;
                let held = control::hold(&store.dir, &server)?;
                let timing = Timing::from_settings(&settings);
                let secret = entry.token.expose().to_string();
                let workers = settings.workers.clone();
                let repos = settings.repositories.clone();
                let safe_tools = settings.accept.tools.clone();
                let mut runner =
                    Runner::new(&server, entry.token, settings, timing, log.clone()).await?;
                if workers.enabled {
                    let mut setup = work_setup(&store, &server, &workers, &repos)?;
                    // The model key is redacted from the log once, here (each
                    // worker's proxy registers only its own dummy, and removes it at close).
                    if let Some(e) = setup.product.container().and_then(|c| c.egress.as_ref()) {
                        log.redact(e.key.expose());
                    }
                    // `[accept.tools]` for write-only jobs' `check_files`.
                    // Review: the settings check only a written `work_dir`; the default one
                    // is known here, so a tool inside it stops the start.
                    let mut dirs = vec![setup.work_dir.clone()];
                    dirs.extend(setup.checkouts.iter().cloned());
                    for (k, p) in safe_tools.configured() {
                        cosmea::runner::safe_tools::tool_path_ok(
                            &format!("accept.tools.{k}"),
                            p,
                            &dirs,
                        )?;
                    }
                    setup.safe_tools = safe_tools;
                    runner.enable_work(setup);
                }
                let status = runner.status();
                let (tx, rx) = watch::channel(false);
                let mut term = signal(SignalKind::terminate())
                    .map_err(|e| format!("cannot watch for SIGTERM: {e}"))?;
                let mut int = signal(SignalKind::interrupt())
                    .map_err(|e| format!("cannot watch for SIGINT: {e}"))?;
                let signals = {
                    let (tx, mut rx, log) = (tx.clone(), rx.clone(), log.clone());
                    async move {
                        tokio::select! {
                            _ = term.recv() => log.info("SIGTERM: stopping"),
                            _ = int.recv() => log.info("SIGINT: stopping"),
                            _ = cosmea::runner::wait_true(&mut rx) => return,
                        }
                        let _ = tx.send(true);
                    }
                };
                let work = {
                    let tx = tx.clone();
                    let rx = rx.clone();
                    async move {
                        let r = runner.run(rx).await;
                        let _ = tx.send(true);
                        r.map_err(|e| cosmea::runner::redacted(&e, &secret))
                    }
                };
                let (r, (), ()) = tokio::join!(
                    work,
                    control::serve(&held.listener, status, tx.clone(), rx.clone()),
                    signals
                );
                drop(held);
                r
            }
            RunnerCommand::Status {
                server,
                config,
                json,
                task: Some(task),
            } => task_path(&store, server, config, &task, json).await,
            RunnerCommand::Status {
                server,
                config,
                json,
                task: None,
            } => status(&store, server, config, json, false).await,
            RunnerCommand::Stop { server, config } => {
                let s = Settings::load(&settings_path(&store, config)).ok();
                let server = server_of(&store, server, s.as_ref())?;
                match control::ask(&store.dir, &server, "stop").await? {
                    None => println!("no runner is running for {server} on this computer"),
                    Some(_) => println!("asked the runner for {server} to stop"),
                }
                Ok(())
            }
        }
    }

    /// `cosmea runner status`; `with_version`: `cosmea status`.
    pub async fn status(
        store: &Store,
        server: Option<String>,
        config: Option<PathBuf>,
        json: bool,
        with_version: bool,
    ) -> Result<(), String> {
        let s = Settings::load(&settings_path(store, config)).ok();
        let server = server_of(store, server, s.as_ref())?;
        let lang = cosmea::help_i18n::lang_from_env();
        control::show_status(&store.dir, &server, json, with_version, lang).await
    }

    /// `cosmea runner status --task <team>#<n>`: the settings must be readable (they are where
    /// the path comes from); the task is read from the board with this computer's sign-in.
    async fn task_path(
        store: &Store,
        server: Option<String>,
        config: Option<PathBuf>,
        task: &str,
        json: bool,
    ) -> Result<(), String> {
        use cosmea::runner::task_path;
        // A bad task is said before anything is read.
        task_path::parse_task(task)?;
        let path = settings_path(store, config);
        let s = Settings::load(&path)?;
        let wanted = match server {
            Some(s) => Some(cosmea::server::origin(&s)?),
            None => s.server.clone(),
        };
        let (server, entry) = store.pick(wanted.as_deref())?;
        let found = task_path::lookup(&server, &entry.token, task, &s.repositories, &path).await?;
        if json {
            println!("{}", found.json());
        } else {
            for l in found.lines(cosmea::help_i18n::lang_from_env()) {
                println!("{l}");
            }
        }
        Ok(())
    }
}

/// This computer's credentials with the system's secure store (the only place that connects
/// the real one).
fn store() -> Result<Store, String> {
    Ok(Store::from_env()?.with_secrets(token_store::platform()))
}

async fn run(cli: Cli) -> Result<(), String> {
    // Before anything is read. `mcp` starts and answers as without a sign-in instead.
    let uses_sign_in = matches!(
        cli.command,
        Command::Login { .. }
            | Command::Whoami { .. }
            | Command::Logout { .. }
            | Command::Runner { .. }
            | Command::Status { .. }
            | Command::Doctor { .. }
            | Command::Init { .. }
    );
    if uses_sign_in && credentials::in_worker() {
        return Err(credentials::IN_WORKER.into());
    }
    match cli.command {
        #[cfg(unix)]
        Command::Runner { command } => runner_cli::run(command).await,
        #[cfg(not(unix))]
        Command::Runner { .. } => {
            Err("`cosmea runner` is not supported on this system yet (macOS and Linux only)".into())
        }
        #[cfg(unix)]
        Command::Status {
            server,
            config,
            json,
        } => runner_cli::status(&store()?, server, config, json, true).await,
        #[cfg(unix)]
        Command::Doctor {
            server,
            config,
            json,
        } => {
            let lang = cosmea::help_i18n::lang_from_env();
            cosmea::doctor::command(store(), server, config, json, lang).await
        }
        #[cfg(unix)]
        Command::Init {
            server,
            workers,
            products,
            teams,
            types,
            pool,
            repository,
            repository_name,
            commands,
            register,
            wrappers,
            service,
            yes,
            dry_run,
            no_browser,
        } => {
            let flags = cosmea::init::Flags {
                server,
                workers: workers.map(|w| w == "yes"),
                products,
                teams,
                types,
                pool,
                repository,
                repository_name,
                commands,
                register,
                wrappers,
                service: service.map(|s| s == "yes"),
                yes,
                dry_run,
                no_browser,
            };
            cosmea::init::command(flags, store).await
        }
        #[cfg(not(unix))]
        Command::Status { .. } | Command::Doctor { .. } | Command::Init { .. } => {
            Err("this command is not supported on this system yet (macOS and Linux only)".into())
        }
        #[cfg(unix)]
        Command::ReviewMcp { out } => cosmea::runner::review::serve_mcp(&out),
        #[cfg(not(unix))]
        Command::ReviewMcp { .. } => {
            Err("`cosmea review-mcp` is not supported on this system yet".into())
        }
        Command::Mcp {
            server,
            wrapper_version,
        } => {
            use cosmea::mcp;
            let env = std::env::var_os(mcp::ENV_SERVER).map(|v| v.to_string_lossy().into_owned());
            let mut opts = mcp::Options::new(store().ok());
            opts.in_worker = credentials::in_worker();
            opts.server = mcp::server_choice(server, env);
            opts.wrapper_version = wrapper_version;
            let (input, out, err) = (tokio::io::stdin(), tokio::io::stdout(), tokio::io::stderr());
            mcp::serve(opts, input, out, err).await
        }
        #[cfg(unix)]
        Command::WorkerMcp { key_file, closed } => {
            cosmea::worker_mcp::run_with(key_file.as_deref(), closed).await
        }
        #[cfg(not(unix))]
        Command::WorkerMcp { .. } => {
            Err("`cosmea worker-mcp` is not supported on this system yet".into())
        }
        // Answered in `main` (its exit code is the decision).
        Command::WorkerHook { .. } => Err("worker-hook".into()),
        Command::Version => {
            println!("cosmea {}", cosmea::api::VERSION);
            Ok(())
        }
        Command::Login {
            server,
            name,
            no_browser,
            token_store,
        } => {
            let env = std::env::var_os(token_store::ENV_MODE);
            let mode = token_store::mode_choice(token_store.as_deref(), env.as_deref())?;
            let server = cosmea::server::origin(&server)?;
            let name = match name {
                Some(n) => n.trim().to_string(),
                None => cosmea::default_computer_name(),
            };
            let store = store()?;
            let mut browser = SystemBrowser {
                enabled: !no_browser,
            };
            let mut out = std::io::stdout();
            login::login_with(
                &server,
                &name,
                &store,
                mode,
                &mut browser,
                &mut out,
                tokio::time::sleep,
            )
            .await
            .map(|_| ())
        }
        Command::Whoami { server } => {
            let store = store()?;
            let (server, me) = login::whoami(origin(server.as_deref())?.as_deref(), &store).await?;
            let a = &me["account"];
            let c = |v: &serde_json::Value| cosmea::login::clean(v.as_str().unwrap_or("?"));
            println!("server:   {server}");
            println!(
                "account:  {} ({}, {})",
                c(&a["nickname"]),
                c(&a["role"]),
                c(&a["email"])
            );
            if let Some(r) = me["runner"].as_object() {
                println!(
                    "computer: {} (token cosmea_{}_...)",
                    c(r.get("name").unwrap_or(&serde_json::Value::Null)),
                    c(r.get("tokenPrefix").unwrap_or(&serde_json::Value::Null))
                );
            }
            println!("{}", login::token_line(&server, &store)?);
            Ok(())
        }
        Command::Logout { server, local } => {
            let store = store()?;
            let server = origin(server.as_deref())?;
            let (done, note) = login::logout(server.as_deref(), &store, local).await?;
            match done {
                LoggedOut::Revoked { server, runner } => println!(
                    "Removed computer \"{runner}\" from {server}; its token no longer works and was deleted here."
                ),
                LoggedOut::AlreadyInvalid { server } => println!(
                    "{server} no longer accepted this computer's token; it was deleted here."
                ),
                LoggedOut::LocalOnly { server } => println!(
                    "Deleted the token for {server} on this computer. The computer stays listed on the server until you remove it there."
                ),
            }
            if let Some(note) = note {
                println!("{note}");
            }
            Ok(())
        }
    }
}

/// [`Cli::parse`], with the help text in the language `COSMEA_LANG` or the locale asks for
/// (English by default). Parse errors stay English.
fn parse_cli() -> Cli {
    use clap::{CommandFactory, FromArgMatches};
    let lang = cosmea::help_i18n::lang_from_env();
    let mut matches = cosmea::help_i18n::localize(Cli::command(), lang).get_matches();
    Cli::from_arg_matches_mut(&mut matches).unwrap_or_else(|e| e.format(&mut Cli::command()).exit())
}

fn main() -> ExitCode {
    let cli = parse_cli();
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("cosmea: cannot start: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Command::WorkerHook { key_file } = &cli.command {
        #[cfg(unix)]
        let code = rt.block_on(cosmea::worker_mcp::hook(key_file.as_deref()));
        #[cfg(not(unix))]
        let _ = key_file;
        #[cfg(not(unix))]
        let code = {
            // No runner can be asked here: refuse, in both forms the agent program reads.
            println!("{{\"hookSpecificOutput\":{{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"refused: workers are not supported on this system\"}}}}");
            eprintln!("refused: workers are not supported on this system");
            2
        };
        return ExitCode::from(code as u8);
    }
    let r = rt.block_on(run(cli));
    // A blocking step still running (a git command the runner's stop did not wait for) does
    // not keep the process: it ends within a few seconds.
    rt.shutdown_timeout(std::time::Duration::from_secs(5));
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cosmea: {e}");
            // The server refuses this version (2 is a usage error, from clap).
            if e.contains(cosmea::api::TOO_OLD_TEXT) {
                return ExitCode::from(3);
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::Cli;

    /// Every command and argument with English help has Korean and Japanese text, and the
    /// table names no command or argument that is gone: a new option cannot ship without them.
    #[test]
    fn every_help_text_is_translated() {
        let problems = cosmea::help_i18n::untranslated(Cli::command());
        assert!(
            problems.is_empty(),
            "help translations:\n{}",
            problems.join("\n")
        );
    }

    #[test]
    fn the_cli_is_valid_in_every_language() {
        use cosmea::help_i18n::{localize, Lang};
        for lang in [Lang::En, Lang::Ko, Lang::Ja] {
            localize(Cli::command(), lang).debug_assert();
        }
    }
}
