use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use barycenter::accounts::{self, Actor};
use barycenter::clock::{rfc3339_us, Ctx};
use barycenter::config::{Config, LogFormat};
use barycenter::db::{Db, Mode};
use barycenter::membership::mask_email;
use barycenter::{http, migrate, token};
use clap::{Parser, Subcommand};
use sqlx::Connection;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing_subscriber::EnvFilter;

/// Barycenter: the Cosmea board server.
#[derive(Parser)]
#[command(name = "barycenter", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the HTTP server.
    Serve,
    /// Create or upgrade the database schema (shows the SQL first, then applies it).
    Migrate {
        /// Only print the SQL that would run; change nothing.
        #[arg(long)]
        plan: bool,
    },
    /// Print the version of this binary and the schema versions it knows.
    Version,
    /// Configuration commands.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Exit 0 when the server at ADDR answers /health (for container health checks).
    HealthCheck {
        /// Address to check; defaults to the configured `listen` (an unspecified IP means loopback).
        #[arg(long)]
        addr: Option<String>,
    },
    /// Accounts, for operators (talks to the database directly).
    Account {
        #[command(subcommand)]
        command: AccountCommand,
    },
    /// Access tokens, for operators (talks to the database directly).
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// Delete expired browser sessions, pending sign-ins, pending sign-ups, device logins and
    /// change rows past their retention (the server also does this as it goes; this is for a
    /// quiet server or a cron job).
    Cleanup,
}

#[derive(Subcommand)]
enum AccountCommand {
    /// Create an account (provider `local-cli`) with one runner and print its token once on
    /// stdout. The account is admin when its email is in `admin_emails`.
    Create {
        #[arg(long)]
        email: String,
        #[arg(long)]
        nickname: String,
        /// Name of the runner (computer) the token is for.
        #[arg(long, default_value = accounts::DEFAULT_RUNNER)]
        runner: String,
    },
    /// List accounts (emails masked unless --show-emails).
    List {
        #[arg(long)]
        show_emails: bool,
    },
    /// Give the account with EMAIL another sign-in: from now on it signs in through PROVIDER
    /// (`github` or an `[[oidc]]` id) as SUBJECT (GitHub: the numeric user id; OpenID Connect:
    /// the `sub` claim). Its old sign-in stops working and its browser sessions end. Written
    /// to the audit log.
    Link {
        #[arg(long)]
        email: String,
        #[arg(long)]
        provider: String,
        #[arg(long)]
        subject: String,
    },
    /// Make the account with EMAIL an admin or a member. Demoting the last active admin is
    /// refused. Written to the audit log.
    SetRole {
        #[arg(long)]
        email: String,
        /// admin or member
        #[arg(long)]
        role: String,
    },
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Revoke the live token with PREFIX (the 8 characters after `cosmea_`, as runner lists
    /// show them). Its runner stays; a new token comes from rotating it.
    Revoke { prefix: String },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Print the effective settings with secrets redacted.
    Check,
}

fn init_logs(cfg: &Config) -> Result<(), String> {
    // A bare level keeps sqlx quiet (it logs every statement at info).
    let directive = if cfg.log.contains('=') || cfg.log.contains(',') {
        cfg.log.clone()
    } else {
        format!("{},sqlx=warn", cfg.log)
    };
    let filter = EnvFilter::try_new(&directive).map_err(|e| format!("BARYCENTER_LOG: {e}"))?;
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()));
    match cfg.log_format {
        LogFormat::Json => builder.json().init(),
        LogFormat::Text => builder.init(),
    }
    Ok(())
}

async fn load() -> Result<Config, String> {
    Config::load().await
}

async fn serve(cfg: Config) -> Result<(), String> {
    init_logs(&cfg)?;
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        listen = %cfg.listen,
        database = %cfg.database_url,
        schema = %cfg.schema,
        pool_max = cfg.pool_max,
        "starting barycenter"
    );
    if let Some(w) = cfg.database_url.tls_warning() {
        tracing::warn!("{w}");
    }
    if let Some(w) = cfg.price_warning() {
        tracing::warn!("{w}");
    }
    // Stage M4c: the artifact store is made here only (absent or empty `dir` and
    // `init_if_empty`); otherwise it must already hold its marker, or it stays unavailable.
    if let Some(a) = &cfg.artifacts {
        match barycenter::artifacts::init(a) {
            Ok(what) => tracing::info!(dir = %a.dir.display(), state = what, "artifact store"),
            Err(e) => tracing::error!(error = %e, "artifact store unavailable"),
        }
    }
    let db = Arc::new(Db::connect_lazy(&cfg, Mode::Serve));
    let verified = migrate::startup_check(&db).await?;
    let ready = Arc::new(http::Readiness::new(verified));
    // The change listener and its poll (one per process; see changes.rs).
    barycenter::changes::Hub::start(&db);
    // The sweeper: expiry without readers and rescue of dead runners' tasks (sweeper.rs).
    barycenter::sweeper::start(&db);
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", cfg.listen))?;
    let signin = barycenter::web::SignIn::from_config(&cfg)?;
    match &signin {
        Some(si) => tracing::info!(
            public_url = %si.public.origin,
            providers = ?si.providers.iter().map(|p| p.id()).collect::<Vec<_>>(),
            "browser sign-in on"
        ),
        None => tracing::info!("browser sign-in off (no public_url): bearer tokens only"),
    }
    let app = http::router_with(
        http::AppState {
            db: db.clone(),
            ready: ready.clone(),
        },
        http::Limits {
            request_timeout: cfg.request_timeout,
            body_limit: cfg.body_limit,
        },
        signin,
    );
    tracing::info!(listen = %cfg.listen, max_connections = cfg.max_connections, "listening");
    let opts = http::ServeOptions {
        header_read_timeout: cfg.header_read_timeout,
        max_connections: cfg.max_connections,
        shutdown_grace: cfg.shutdown_grace,
    };
    http::serve(listener, app, opts, http::shutdown_signal(), ready).await;
    db.pool.close().await;
    tracing::info!("stopped");
    Ok(())
}

async fn run_migrate(cfg: Config, plan_only: bool) -> Result<(), String> {
    init_logs(&cfg)?;
    if let Some(w) = cfg.database_url.tls_warning() {
        tracing::warn!("{w}");
    }
    let db = Db::connect_lazy(&cfg, Mode::Migrate);
    println!(
        "Barycenter migrate on {} ({})",
        db.label(),
        if plan_only {
            "plan only"
        } else {
            "plan, then apply"
        }
    );
    let plan = migrate::plan(&db).await?;
    print!("{}", plan.render());
    if plan_only {
        println!("\nNothing applied (--plan).");
    } else if plan.up_to_date() {
        println!("\nUp to date: nothing to apply.");
    } else {
        let done = migrate::apply(&db).await?;
        if done.up_to_date() {
            println!(
                "\nUp to date: another migrate applied it while this one waited for the lock."
            );
        } else {
            println!(
                "\nApplied: board tables {} step(s), Barycenter tables {} step(s); schema version {} (board {}).",
                done.board_steps.len(),
                done.steps.len(),
                migrate::SCHEMA_VERSION,
                migrate::BOARD_SCHEMA_VERSION
            );
        }
    }
    db.pool.close().await;
    Ok(())
}

/// A serving handle on a database whose schema matches this binary (operator commands).
async fn open_current(cfg: &Config) -> Result<Db, String> {
    let db = Db::connect_lazy(cfg, Mode::Serve);
    match migrate::check(&db).await {
        migrate::Check::Ready => Ok(db),
        migrate::Check::Newer(m) => Err(m),
        migrate::Check::NotReady { reason } => Err(format!("{reason} ({})", db.label())),
    }
}

/// One operator change in one transaction, with the database clock read first.
async fn in_tx<T>(
    db: &Db,
    f: impl for<'c> FnOnce(
        &'c Db,
        &'c mut sqlx::PgConnection,
        &'c Ctx,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = accounts::Result<T>> + Send + 'c>,
    >,
) -> Result<T, String> {
    let mut c = db.pool.acquire().await.map_err(|e| db.err(e))?;
    let mut tx = c.begin().await.map_err(|e| db.err(e))?;
    let ctx = Ctx::read(&mut tx, format!("cli-{}", uuid::Uuid::new_v4()))
        .await
        .map_err(|e| db.err(e))?;
    let out = f(db, &mut tx, &ctx)
        .await
        .map_err(|e| e.operator_message(db))?;
    tx.commit().await.map_err(|e| db.err(e))?;
    Ok(out)
}

async fn account_create(
    cfg: Config,
    email: String,
    nickname: String,
    runner: String,
) -> Result<(), String> {
    init_logs(&cfg)?;
    let db = open_current(&cfg).await?;
    let admin = cfg.membership.is_admin(&email);
    let email = barycenter::membership::normalize_email(&email)?;
    if !barycenter::membership::admits(&email, &cfg.membership) {
        eprintln!(
            "warning: {} is not admitted by the membership rule (allowed_email_domains, invited_emails, admin_emails); creating the account anyway, as the operator asked",
            mask_email(&email)
        );
    }
    let (account, runner, token) = in_tx(&db, |db, c, ctx| {
        Box::pin(async move {
            // The operator's CLI: no actor account; the provider subject is the email.
            let a = accounts::create_account(
                db,
                c,
                ctx,
                Actor::default(),
                &email,
                &nickname,
                accounts::PROVIDER_LOCAL_CLI,
                &email,
                admin,
            )
            .await?;
            let (r, t) =
                accounts::create_runner(db, c, ctx, Actor::default(), a.uid, &runner).await?;
            Ok((a, r, t))
        })
    })
    .await?;
    db.pool.close().await;
    eprintln!(
        "created account {} ({}, {}, {}) with runner {} ({}); its token follows on stdout and is shown only now",
        account.nickname,
        account.uid,
        account.role,
        mask_email(&account.email),
        runner.name,
        runner.uid
    );
    println!("{}", token.expose());
    Ok(())
}

async fn account_list(cfg: Config, show_emails: bool) -> Result<(), String> {
    init_logs(&cfg)?;
    let db = open_current(&cfg).await?;
    let mut c = db.pool.acquire().await.map_err(|e| db.err(e))?;
    let mut after = None;
    println!(
        "{:<36}  {:<20}  {:<6}  {:<28}  {:>7}  {:<27}  state",
        "uid", "nickname", "role", "email", "runners", "created"
    );
    loop {
        let page = accounts::list_accounts(&db, &mut c, after, 500)
            .await
            .map_err(|e| e.operator_message(&db))?;
        for (a, live) in &page {
            let email = if show_emails {
                a.email.clone()
            } else {
                mask_email(&a.email)
            };
            let state = match (&a.revoked_at, &a.suspended_until) {
                (Some(t), _) => format!("revoked {}", rfc3339_us(t)),
                (None, Some(t)) => format!("suspended until {}", rfc3339_us(t)),
                (None, None) => "active".into(),
            };
            println!(
                "{:<36}  {:<20}  {:<6}  {:<28}  {:>7}  {:<27}  {state}",
                a.uid,
                a.nickname,
                a.role,
                email,
                live,
                rfc3339_us(&a.created_at)
            );
        }
        match page.last() {
            Some((a, _)) if page.len() == 500 => after = Some(a.uid),
            _ => break,
        }
    }
    drop(c);
    db.pool.close().await;
    Ok(())
}

async fn account_link(
    cfg: Config,
    email: String,
    provider: String,
    subject: String,
) -> Result<(), String> {
    init_logs(&cfg)?;
    let provider = provider.trim().to_string();
    let subject = subject.trim().to_string();
    let issuer = match (&cfg.github, provider.as_str()) {
        (Some(g), barycenter::config::GITHUB_ID) => {
            barycenter::config::check_github_subject(&subject)?;
            g.issuer()
        }
        _ => cfg
            .oidc
            .iter()
            .find(|o| o.id == provider)
            .map(|o| o.issuer.clone())
            .ok_or_else(|| {
                format!(
                    "provider {provider} is not configured here (github needs [github]; others an [[oidc]] entry with that id)"
                )
            })?,
    };
    let email = barycenter::membership::normalize_email(&email)?;
    let db = open_current(&cfg).await?;
    let (before, after) = in_tx(&db, |db, c, ctx| {
        Box::pin(async move {
            let a = accounts::lock_by_email(db, c, &email)
                .await?
                .ok_or(accounts::Error::NotFound("account with this email"))?;
            let b = accounts::link(
                db,
                c,
                ctx,
                Actor::default(),
                a.uid,
                &provider,
                &issuer,
                &subject,
            )
            .await?;
            Ok((a, b))
        })
    })
    .await?;
    db.pool.close().await;
    println!(
        "linked account {} ({}): sign-in {} -> {}; its browser sessions were ended",
        after.nickname, after.uid, before.provider, after.provider
    );
    Ok(())
}

async fn account_set_role(cfg: Config, email: String, role: String) -> Result<(), String> {
    init_logs(&cfg)?;
    let email = barycenter::membership::normalize_email(&email)?;
    let role = role.trim().to_ascii_lowercase();
    let db = open_current(&cfg).await?;
    let a = in_tx(&db, |db, c, ctx| {
        Box::pin(async move {
            let a = accounts::lock_by_email(db, c, &email)
                .await?
                .ok_or(accounts::Error::NotFound("account with this email"))?;
            accounts::set_role(db, c, ctx, Actor::default(), a.uid, &role).await
        })
    })
    .await?;
    db.pool.close().await;
    println!("account {} ({}) is {}", a.nickname, a.uid, a.role);
    Ok(())
}

async fn cleanup(cfg: Config) -> Result<(), String> {
    init_logs(&cfg)?;
    let db = open_current(&cfg).await?;
    let idle = cfg.session_idle;
    let ((s, l, u), (d, a), ch, ik) = in_tx(&db, |db, c, ctx| {
        Box::pin(async move {
            let sessions = barycenter::session::cleanup(db, c, ctx.now, idle).await?;
            let devices = barycenter::device::cleanup(db, c, ctx.now).await?;
            let changes = barycenter::changes::cleanup(db, c, ctx.now).await?;
            let keys = barycenter::idempotency::cleanup(db, c, ctx.now).await?;
            Ok((sessions, devices, changes, keys))
        })
    })
    .await?;
    db.pool.close().await;
    println!("deleted {s} expired session(s), {l} pending sign-in(s), {u} pending sign-up(s), {d} device login(s), {a} old wrong-code attempt(s), {ch} old change row(s), {ik} old idempotency key(s)");
    Ok(())
}

async fn token_revoke(cfg: Config, prefix: String) -> Result<(), String> {
    init_logs(&cfg)?;
    let prefix = token::prefix_of(&prefix).ok_or_else(|| {
        format!(
            "not a token prefix: expected {} characters a-z, 2-7 (as in cosmea_<prefix>_…)",
            token::PREFIX_LEN
        )
    })?;
    let db = open_current(&cfg).await?;
    let (t, r, a) = in_tx(&db, |db, c, ctx| {
        Box::pin(async move {
            accounts::revoke_token_by_prefix(db, c, ctx, Actor::default(), &prefix).await
        })
    })
    .await?;
    db.pool.close().await;
    println!(
        "revoked token {} of runner {} ({}) of account {} ({})",
        t.prefix, r.name, r.uid, a.nickname, a.uid
    );
    Ok(())
}

/// Minimal HTTP/1.0 GET of /health, so the runtime image needs no curl.
async fn health_check(addr: Option<String>) -> Result<(), String> {
    let mut addr: SocketAddr = match addr {
        Some(raw) => raw
            .trim()
            .parse()
            .map_err(|_| format!("not an address with a port: {raw}"))?,
        // BARYCENTER_LISTEN, else `listen` in the BARYCENTER_CONFIG file, else the default.
        None => Config::load_listen().await?,
    };
    if addr.ip().is_unspecified() {
        addr.set_ip(match addr.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    let check = async {
        let mut s = tokio::net::TcpStream::connect(addr)
            .await
            .map_err(|e| format!("cannot connect to {addr}: {e}"))?;
        s.write_all(b"GET /health HTTP/1.0\r\nHost: localhost\r\n\r\n")
            .await
            .map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.map_err(|e| e.to_string())?;
        let head = String::from_utf8_lossy(&buf);
        let status = head.lines().next().unwrap_or("").to_string();
        if status.split_whitespace().nth(1) == Some("200") {
            Ok(())
        } else {
            Err(format!("unhealthy: {status}"))
        }
    };
    tokio::time::timeout(Duration::from_secs(3), check)
        .await
        .map_err(|_| "no answer within 3 s".to_string())?
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Version => {
            println!(
                "{}",
                serde_json::to_string_pretty(&http::version_body()).unwrap_or_default()
            );
            Ok(())
        }
        Command::HealthCheck { addr } => health_check(addr).await,
        Command::Config {
            command: ConfigCommand::Check,
        } => load().await.map(|cfg| print!("{}", cfg.describe())),
        Command::Migrate { plan } => match load().await {
            Ok(cfg) => run_migrate(cfg, plan).await,
            Err(e) => Err(e),
        },
        Command::Serve => match load().await {
            Ok(cfg) => serve(cfg).await,
            Err(e) => Err(e),
        },
        Command::Account { command } => match (load().await, command) {
            (Err(e), _) => Err(e),
            (
                Ok(cfg),
                AccountCommand::Create {
                    email,
                    nickname,
                    runner,
                },
            ) => account_create(cfg, email, nickname, runner).await,
            (Ok(cfg), AccountCommand::List { show_emails }) => account_list(cfg, show_emails).await,
            (
                Ok(cfg),
                AccountCommand::Link {
                    email,
                    provider,
                    subject,
                },
            ) => account_link(cfg, email, provider, subject).await,
            (Ok(cfg), AccountCommand::SetRole { email, role }) => {
                account_set_role(cfg, email, role).await
            }
        },
        Command::Cleanup => match load().await {
            Ok(cfg) => cleanup(cfg).await,
            Err(e) => Err(e),
        },
        Command::Token {
            command: TokenCommand::Revoke { prefix },
        } => match load().await {
            Ok(cfg) => token_revoke(cfg, prefix).await,
            Err(e) => Err(e),
        },
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("barycenter: {e}");
            tracing::error!(error = %e, "exiting");
            ExitCode::FAILURE
        }
    }
}
