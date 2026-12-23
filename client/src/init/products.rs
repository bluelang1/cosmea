//! Stages M5j2 and M5j3: `init` registers cosmea with Claude Code, Codex and Gemini CLI, each
//! through that product's own command. The rules are in [`super`]'s comment.
//!
//! | product     | reads                                             | changes, only what is missing |
//! |-------------|---------------------------------------------------|-------------------------------|
//! | Claude Code | `plugin marketplace list --json`, `plugin list --json` | `plugin marketplace add <folder>`, `plugin install cosmea@cosmea` |
//! | Codex       | `mcp list --json`                                 | `mcp add cosmea -- <this program> mcp`, then the skill copy ([`crate::skill`]) |
//! | Gemini CLI  | `extensions list -o json`, again after a change   | `extensions install <folder> --consent --skip-settings` |
//!
//! Every list is read before the first change: one that cannot be understood changes nothing.
//! What a product prints is never shown.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Instant;

use super::*;
use crate::doctor::{NotStarted, Product, Program};
use crate::runner::worker::claude::kill_group;
use crate::skill::{self, Copied};

/// The most output kept from a product; the rest is read and thrown away.
const OUTPUT_MAX: usize = 1024 * 1024;
/// How much longer than its limit a stopped product may take to be gone.
const GRACE: Duration = Duration::from_secs(5);

const MARKETPLACES: [&str; 4] = ["plugin", "marketplace", "list", "--json"];
const PLUGINS: [&str; 3] = ["plugin", "list", "--json"];
/// The plugin and its marketplace, by the names in `.claude-plugin/marketplace.json`.
const PLUGIN: &str = "cosmea@cosmea";
const INSTALL: [&str; 3] = ["plugin", "install", PLUGIN];
const SERVERS: [&str; 3] = ["mcp", "list", "--json"];
const EXTENSIONS: [&str; 4] = ["extensions", "list", "-o", "json"];
/// The marketplace, the MCP server and the extension, as the products list them.
const NAME: &str = "cosmea";
/// Where a product runs: not the caller's folder.
const NEUTRAL: &str = "/";

const CLAUDE_UNREADABLE: &str = "could not read Claude Code's list; nothing was changed";
const CODEX_UNREADABLE: &str = "could not read Codex's list; nothing was changed";
const NO_HOME: &str = "the plugin has no public home yet; run `cosmea init` again with `--wrappers <folder>` (a checkout of the Cosmea repository)";
const GEMINI_UNREADABLE: &str = "could not read Gemini CLI's list of extensions";
const NOT_CHOSEN: &str = "not chosen";
const PLUGIN_OFF: &str = "the plugin is installed but turned off; nothing was changed; turn it on with `claude plugin enable cosmea@cosmea`";
const OTHER_SERVER: &str = "an MCP server named cosmea exists with other content (another command, variables or a folder of its own, or turned off); nothing was changed";

fn add_marketplace(folder: &str) -> [&str; 4] {
    ["plugin", "marketplace", "add", folder]
}

fn add_server(exe: &str) -> [&str; 6] {
    ["mcp", "add", NAME, "--", exe, "mcp"]
}

/// A copy (`install`), not a link: `link` would follow every later edit of the folder without
/// asking again. `--consent` answers Gemini CLI's confirmation, which the person's yes covers.
fn add_extension(source: &str) -> [&str; 5] {
    [
        "extensions",
        "install",
        source,
        "--consent",
        "--skip-settings",
    ]
}

fn id(p: Product) -> &'static str {
    match p {
        Product::Claude => "claude_code",
        Product::Codex => "codex",
        Product::Gemini => "gemini",
    }
}

fn title(p: Product) -> &'static str {
    match p {
        Product::Claude => "Claude Code",
        Product::Codex => "Codex",
        Product::Gemini => "Gemini CLI",
    }
}

/// How long a product may take.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// For a command that only reads.
    pub read: Duration,
    /// For one that changes something.
    pub change: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            read: crate::runner::plan::TIMEOUT,
            change: Duration::from_secs(60),
        }
    }
}

/// How a product's step ended.
enum End {
    Done(String),
    Skipped(String),
    Failed(String),
}

/// An entry called [`NAME`] in a product's list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    Missing,
    /// What `init` would have registered.
    Ours,
    Other,
}

/// Claude Code's plugin [`PLUGIN`], installed for the user (what `init` installs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plugin {
    Missing,
    On,
    Off,
}

/// What a product that ended did.
struct Ran {
    ok: bool,
    /// None: more than [`OUTPUT_MAX`].
    out: Option<Vec<u8>>,
}

/// What the product steps go by, whatever the products are.
pub(super) struct Products<'a> {
    pub given: &'a Given,
    /// The `PATH` they are looked up in.
    pub path: OsString,
    /// Another home folder than this process's (tests).
    pub home: Option<PathBuf>,
    /// This program, links followed.
    pub exe: Option<PathBuf>,
    pub limits: Limits,
}

impl Products<'_> {
    /// Every product's step. The titles of those that were chosen and failed.
    pub async fn register(
        &self,
        ask: &mut dyn Ask,
        out: &mut dyn Write,
    ) -> Result<Vec<&'static str>, String> {
        let mut failed = Vec::new();
        for p in [Product::Claude, Product::Codex, Product::Gemini] {
            let end = match p {
                Product::Claude => self.claude(ask, out).await?,
                Product::Codex => self.codex(ask, out).await?,
                Product::Gemini => self.gemini(ask, out).await?,
            };
            let (state, text) = match &end {
                End::Done(t) => ("done", t),
                End::Skipped(t) => ("skipped", t),
                End::Failed(t) => {
                    failed.push(title(p));
                    ("failed", t)
                }
            };
            step(out, state, id(p), text);
        }
        Ok(failed)
    }

    /// `--dry-run`: what the steps would do. Nothing is looked up or started.
    pub fn would(&self, out: &mut dyn Write) {
        for p in [Product::Claude, Product::Codex, Product::Gemini] {
            let name = p.command();
            let chosen = self.chosen(p);
            if chosen == Some(false) {
                step(out, "would", id(p), "skip this: not chosen");
                continue;
            }
            let commands = match p {
                Product::Claude => match &self.given.wrappers {
                    Some(folder) => claude_commands(name, folder),
                    None => {
                        step(out, "would", id(p), &format!("skip this: {NO_HOME}"));
                        continue;
                    }
                },
                Product::Gemini => match &self.given.extension {
                    Ok(e) => gemini_commands(name, &e.source),
                    Err(why) => {
                        step(out, "would", id(p), &format!("skip this: {why}"));
                        continue;
                    }
                },
                Product::Codex => match (self.exe(), self.home()) {
                    (Ok(exe), Ok(home)) => codex_commands(name, &exe, &home),
                    (Err(why), _) | (_, Err(why)) => {
                        step(out, "would", id(p), &format!("fail: {why}"));
                        continue;
                    }
                },
            };
            let asked = if chosen.is_none() { "ask, then " } else { "" };
            let text = format!("look for `{name}` on PATH, {asked}do what is missing of:");
            step(out, "would", id(p), &text);
            for c in commands {
                line(out, &c);
            }
        }
    }

    /// Whether `--register` names it; None: it has to be asked.
    fn chosen(&self, p: Product) -> Option<bool> {
        self.given.register.as_ref().map(|all| all.contains(&p))
    }

    /// The product by `doctor`'s rules; Err: why it is not started.
    fn find(&self, p: Product) -> Result<Program, String> {
        doctor::locate(p.command(), &self.path, doctor::current_uid()).map_err(|e| match e {
            NotStarted::Missing => "not found on PATH".to_string(),
            NotStarted::Unsafe(text, fix) => format!("{}; {}", text.line(), fix.line()),
        })
    }

    /// The product found as [`Self::find`] does, to be started for the registration. Its group
    /// must not be able to change it either: `doctor` only notes that, and with `--yes` nobody
    /// reads the note before the product would be started.
    fn startable(&self, p: Product) -> Result<Program, String> {
        let program = self.find(p)?;
        let Some(g) = &program.group else {
            return Ok(program);
        };
        Err(doctor::visible(&format!(
            "{} was not started: the group of {} can change it ({} to close it)",
            program.found.display(),
            g.display(),
            doctor::run_on("chmod g-w", g)
        )))
    }

    /// The program's path and every line of `commands` are shown, then the question is asked
    /// when no option has answered it.
    fn agreed(
        &self,
        p: Product,
        program: &Program,
        commands: Vec<String>,
        ask: &mut dyn Ask,
        out: &mut dyn Write,
    ) -> Result<bool, String> {
        line(out, &format!("{}: {}", title(p), place(program)));
        line(
            out,
            "  What can happen now (a change only when it is missing):",
        );
        for c in commands {
            line(out, &c);
        }
        let yes = match self.chosen(p) {
            Some(yes) => yes,
            None => ask_for(
                ask,
                out,
                Question::Register(p),
                &format!("Register cosmea with {}? [y/N] ", title(p)),
                yes_no,
            )?,
        };
        if yes {
            step(out, "now", id(p), "registering cosmea");
        }
        Ok(yes)
    }

    /// Run the product in `folder`; its output, None when it was over [`OUTPUT_MAX`]. Err: a text
    /// without anything the product printed.
    async fn call(
        &self,
        p: &Program,
        args: &[&str],
        folder: &str,
        limit: Duration,
    ) -> Result<Option<Vec<u8>>, String> {
        let safe = doctor::safe_path(&self.path, doctor::current_uid());
        let home = self.home.as_deref().and_then(Path::to_str);
        let mut c = doctor::product_command(p, &safe, args, home);
        // The product is not a worker: the marker would only make a `cosmea` it starts refuse
        // this computer's sign-in.
        c.env_remove(crate::credentials::ENV_WORKER)
            .current_dir(folder);
        let run = tokio::task::spawn_blocking(move || run_to_end(c, Instant::now() + limit));
        let why = match tokio::time::timeout(limit + GRACE, run).await {
            Ok(Ok(Ok(Some(ran)))) if ran.ok => return Ok(ran.out),
            Ok(Ok(Ok(Some(_)))) => "exited with an error (run it yourself to see why)".to_string(),
            Err(_) | Ok(Ok(Ok(None))) => {
                format!("did not end within {} s and was stopped", limit.as_secs())
            }
            Ok(_) => "could not be run".into(),
        };
        Err(format!("{} {why}", quoted(p, args)))
    }

    /// The answer of a command that only reads.
    async fn list(&self, p: &Program, args: &[&str]) -> Result<Vec<u8>, String> {
        self.call(p, args, NEUTRAL, self.limits.read)
            .await?
            .ok_or_else(|| format!("{} printed more than 1 MiB", quoted(p, args)))
    }

    /// A command that changes something. How much it prints does not matter.
    async fn change(&self, p: &Program, args: &[&str]) -> Result<(), String> {
        self.change_in(NEUTRAL, p, args).await
    }

    async fn change_in(&self, folder: &str, p: &Program, args: &[&str]) -> Result<(), String> {
        self.call(p, args, folder, self.limits.change)
            .await
            .map(|_| ())
    }

    // ---- Claude Code ----

    async fn claude(&self, ask: &mut dyn Ask, out: &mut dyn Write) -> Result<End, String> {
        const P: Product = Product::Claude;
        if self.chosen(P) == Some(false) {
            return Ok(End::Skipped(NOT_CHOSEN.into()));
        }
        let program = match self.startable(P) {
            Ok(p) => p,
            Err(why) => return Ok(End::Skipped(why)),
        };
        let Some(folder) = &self.given.wrappers else {
            return Ok(End::Skipped(format!(
                "{} was not started: {NO_HOME}",
                place(&program)
            )));
        };
        let commands = claude_commands(&program.found.display().to_string(), folder);
        if !self.agreed(P, &program, commands, ask, out)? {
            return Ok(End::Skipped(NOT_CHOSEN.into()));
        }
        Ok(self
            .claude_plugin(&program, folder)
            .await
            .unwrap_or_else(End::Failed))
    }

    async fn claude_plugin(&self, p: &Program, folder: &str) -> Result<End, String> {
        let listed = self.list(p, &MARKETPLACES).await?;
        let marketplace =
            match marketplace_in(&listed, Path::new(folder)) {
                None => return Err(CLAUDE_UNREADABLE.into()),
                Some(Entry::Other) => return Ok(End::Skipped(
                    "a marketplace named cosmea exists with another source; nothing was changed"
                        .into(),
                )),
                Some(e) => e,
            };
        let listed = self.list(p, &PLUGINS).await?;
        let plugin = plugin_in(&listed).ok_or(CLAUDE_UNREADABLE)?;
        if plugin == Plugin::Off {
            return Ok(End::Skipped(PLUGIN_OFF.into()));
        }
        let mut done = Vec::new();
        if marketplace == Entry::Missing {
            self.change(p, &add_marketplace(folder)).await?;
            done.push("the marketplace cosmea was added");
        }
        if plugin == Plugin::Missing {
            if let Err(e) = self.change(p, &INSTALL).await {
                done.push("the plugin was not installed");
                return Err(format!("{}: {e}", done.join(", ")));
            }
            done.push("the plugin was installed");
        }
        Ok(if done.is_empty() {
            End::Skipped("the plugin is installed already".into())
        } else {
            End::Done(done.join(", "))
        })
    }

    // ---- Codex ----

    /// This program, as the text Codex gets. Codex will start it again and again, so it has to
    /// pass the rule for the program of a service.
    fn exe(&self) -> Result<String, String> {
        let exe = self
            .exe
            .as_deref()
            .filter(|p| p.is_absolute())
            .and_then(Path::to_str)
            .filter(|s| doctor::visible(s) == *s)
            .ok_or("the absolute path of this program is not known; nothing was changed")?;
        doctor::current_uid()
            .ok_or_else(|| NO_USER.to_string())
            .and_then(|me| service::safe_path("this program", Path::new(exe), me))
            .map_err(|why| format!("{why}; nothing was changed"))?;
        Ok(exe.to_string())
    }

    fn home(&self) -> Result<PathBuf, String> {
        self.home
            .clone()
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .filter(|h| h.is_absolute())
            .ok_or_else(|| "HOME is not an absolute path; nothing was changed".into())
    }

    async fn codex(&self, ask: &mut dyn Ask, out: &mut dyn Write) -> Result<End, String> {
        const P: Product = Product::Codex;
        if self.chosen(P) == Some(false) {
            return Ok(End::Skipped(NOT_CHOSEN.into()));
        }
        let program = match self.startable(P) {
            Ok(p) => p,
            Err(why) => return Ok(End::Skipped(why)),
        };
        let (exe, home) = match (self.exe(), self.home()) {
            (Ok(e), Ok(h)) => (e, h),
            (Err(why), _) | (_, Err(why)) => return Ok(End::Failed(why)),
        };
        let commands = codex_commands(&program.found.display().to_string(), &exe, &home);
        if !self.agreed(P, &program, commands, ask, out)? {
            return Ok(End::Skipped(NOT_CHOSEN.into()));
        }
        Ok(self
            .codex_server(&program, &exe, &home)
            .await
            .unwrap_or_else(End::Failed))
    }

    async fn codex_server(&self, p: &Program, exe: &str, home: &Path) -> Result<End, String> {
        let listed = self.list(p, &SERVERS).await?;
        let added = match server_in(&listed, exe) {
            None => return Err(CODEX_UNREADABLE.into()),
            Some(Entry::Other) => return Ok(End::Skipped(OTHER_SERVER.into())),
            Some(Entry::Ours) => false,
            Some(Entry::Missing) => {
                self.change(p, &add_server(exe)).await?;
                true
            }
        };
        let server = if added {
            "the MCP server cosmea was added"
        } else {
            "the MCP server cosmea is registered already"
        };
        let folder = doctor::visible(&skill::folder(home).display().to_string());
        let (written, said) = match skill::install(home) {
            Ok(Copied::Same) => (false, format!("the skill is in {folder} already")),
            Ok(Copied::Written) => (true, format!("the skill was written to {folder}")),
            Ok(Copied::LeftAlone(why)) => (
                false,
                format!("the skill was not copied and nothing there was changed: {why}"),
            ),
            Err(e) => return Err(format!("{server}, but the skill was not copied whole: {e}")),
        };
        let text = format!("{server}; {said}");
        Ok(if added || written {
            End::Done(text)
        } else {
            End::Skipped(text)
        })
    }

    // ---- Gemini CLI ----

    async fn gemini(&self, ask: &mut dyn Ask, out: &mut dyn Write) -> Result<End, String> {
        const P: Product = Product::Gemini;
        if self.chosen(P) == Some(false) {
            return Ok(End::Skipped(NOT_CHOSEN.into()));
        }
        let program = match self.startable(P) {
            Ok(p) => p,
            Err(why) => return Ok(End::Skipped(why)),
        };
        let extension = match &self.given.extension {
            Ok(e) => e,
            Err(why) => {
                let found = place(&program);
                return Ok(End::Skipped(format!("{found} was not started: {why}")));
            }
        };
        // The install runs in the extension's folder (below), so an `.env` there or above it
        // would set variables for Gemini CLI that the yes says nothing about.
        if let Some(env) = env_file_above(Path::new(&extension.source)) {
            return Ok(End::Skipped(format!(
                "{} was not started: Gemini CLI would load {} into its own environment, as it runs in the extension's folder; nothing was changed; to register it anyway, run {} yourself in a terminal, in the extension's folder",
                place(&program),
                doctor::visible(&env.display().to_string()),
                quoted(&program, &add_extension(&extension.source))
            )));
        }
        let commands = gemini_commands(&program.found.display().to_string(), &extension.source);
        if !self.agreed(P, &program, commands, ask, out)? {
            return Ok(End::Skipped(NOT_CHOSEN.into()));
        }
        Ok(self
            .gemini_extension(&program, extension)
            .await
            .unwrap_or_else(End::Failed))
    }

    async fn gemini_extension(&self, p: &Program, e: &Extension) -> Result<End, String> {
        let install = add_extension(&e.source);
        let uninstall = quoted(p, &["extensions", "uninstall", NAME]);
        let by_hand = format!(
            "run {} yourself in a terminal, in the extension's folder (--consent can make Gemini CLI trust the folder it runs in)",
            quoted(p, &install)
        );
        let listed = self
            .list(p, &EXTENSIONS)
            .await
            .and_then(|out| extension_in(&out, e).ok_or_else(|| GEMINI_UNREADABLE.into()))
            .map_err(|why| format!("{why}; nothing was changed; to register it, {by_hand}"))?;
        match listed {
            Entry::Ours => {
                return Ok(End::Skipped("the extension is registered already".into()));
            }
            Entry::Other => {
                return Ok(End::Skipped(format!(
                    "an extension named cosmea exists with another source, type or version; nothing was changed; to replace it, run {uninstall}, then {by_hand}"
                )));
            }
            Entry::Missing => {}
        }
        // Where folder trust is on, `--consent` also makes Gemini CLI keep the folder it runs in
        // as trusted, for good: in `/` that would be every folder. In the extension's own folder
        // nothing is added, because Gemini CLI goes on only when that one is trusted already.
        let ran = self.change_in(&e.source, p, &install).await;
        // Also after a failure: it may have been stopped with its work done.
        let now = self.list(p, &EXTENSIONS).await;
        let there = now.is_ok_and(|out| extension_in(&out, e) == Some(Entry::Ours));
        if let Err(why) = ran {
            if there {
                return Ok(End::Done(format!(
                    "the extension is registered, although {why}"
                )));
            }
            return Err(format!("{why}; Gemini CLI may not have registered the extension; it may have asked something init does not answer, like whether you trust its folder (--consent does not answer that); {by_hand}; if it says already installed, run {uninstall} first"));
        }
        if !there {
            return Err(format!(
                "{} ran, but not confirmed: Gemini CLI's list does not show the extension as expected; look with `gemini extensions list`",
                quoted(p, &install)
            ));
        }
        Ok(End::Done("the extension was installed".into()))
    }
}

/// The first `.gemini/.env` or `.env` in `folder` or a folder above it, up to `/`: by the reading
/// of Gemini CLI's `settings.ts` (stage M5j3 design notes, not in this repository), the file it
/// loads into its own environment when it runs in `folder`. Only whether a name is there is
/// looked at (also a link, also one leading nowhere); the file is never opened.
fn env_file_above(folder: &Path) -> Option<PathBuf> {
    folder
        .ancestors()
        .flat_map(|d| [d.join(".gemini/.env"), d.join(".env")])
        .find(|p| std::fs::symlink_metadata(p).is_ok())
}

// ---- One start ----

/// Run `c` without input, in a process group of its own, to its end or to `deadline` (None);
/// at the deadline the group is killed while the product is not yet reaped, so its number cannot
/// have been given to another process. What it writes is taken to the end, so that much output
/// does not end it with a closed pipe (`runner::remote::run_capped` stops it instead).
fn run_to_end(mut c: Command, deadline: Instant) -> std::io::Result<Option<Ran>> {
    let mut child = c
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // Never shown and never judged.
        .stderr(Stdio::null())
        .spawn()?;
    let (send, output) = mpsc::channel();
    if let Some(from) = child.stdout.take() {
        std::thread::spawn(move || send.send(drained(from)));
    }
    let status = loop {
        match child.try_wait()? {
            Some(status) => break Some(status),
            None if Instant::now() >= deadline => break None,
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let Some(status) = status else {
        // Not reaped yet (`try_wait` gave None), so this is still its group.
        kill_group(child.id());
        let _ = child.kill();
        let _ = child.wait();
        return Ok(None);
    };
    // Something it started outside the group may hold the output open for ever.
    let left = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_secs(1));
    Ok(output.recv_timeout(left).ok().map(|out| Ran {
        ok: status.success(),
        out,
    }))
}

/// Everything `from` gives, read to its end; None: it was more than [`OUTPUT_MAX`], of which
/// no more than that is held.
fn drained(mut from: impl Read) -> Option<Vec<u8>> {
    let mut kept = Vec::new();
    let read = (&mut from)
        .take(OUTPUT_MAX as u64 + 1)
        .read_to_end(&mut kept);
    let _ = std::io::copy(&mut from, &mut std::io::sink());
    (read.is_ok() && kept.len() <= OUTPUT_MAX).then_some(kept)
}

// ---- What is shown ----

/// A product's command, for a text about it.
fn quoted(p: &Program, args: &[&str]) -> String {
    let name = p.found.file_name().unwrap_or_default().to_string_lossy();
    format!("`{}`", command_line(&name, args))
}

/// Where a program is, links followed, and who else can change it: as `doctor` says it.
fn place(p: &Program) -> String {
    let mut text = p.found.display().to_string();
    if p.file != p.found {
        text += &format!(" (-> {})", p.file.display());
    }
    if let Some(g) = &p.group {
        text += &format!("; the group of {} can change it", g.display());
    }
    doctor::visible(&text)
}

/// A command as it could be typed in a shell.
fn command_line(program: &str, args: &[&str]) -> String {
    let plain = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "/._-+@:,=".contains(c))
    };
    std::iter::once(&program)
        .chain(args)
        .map(|s| match plain(s) {
            true => s.to_string(),
            false => format!("'{}'", doctor::visible(s).replace('\'', r"'\''")),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn claude_commands(program: &str, folder: &str) -> Vec<String> {
    [
        &MARKETPLACES[..],
        &PLUGINS,
        &add_marketplace(folder),
        &INSTALL,
    ]
    .iter()
    .map(|args| format!("    {}", command_line(program, args)))
    .collect()
}

fn codex_commands(program: &str, exe: &str, home: &Path) -> Vec<String> {
    let folder = skill::folder(home).display().to_string();
    vec![
        format!("    {}", command_line(program, &SERVERS)),
        format!("    {}", command_line(program, &add_server(exe))),
        format!(
            "    and init itself writes the Cosmea skill into {} (Codex has no command for it; the only folder of another product init writes itself)",
            doctor::visible(&folder)
        ),
    ]
}

fn gemini_commands(program: &str, source: &str) -> Vec<String> {
    vec![
        format!("    {}", command_line(program, &EXTENSIONS)),
        format!("    {}", command_line(program, &add_extension(source))),
        "    --consent: a yes here also answers Gemini CLI's own question whether you acknowledge the security risks of installing an extension; Gemini CLI does not ask it again".into(),
        "    the extension starts `cosmea mcp` and carries one skill and one context file (GEMINI.md); Gemini CLI keeps a copy of it".into(),
        "    --skip-settings: the address of the board server is not asked; `gemini extensions config cosmea` sets it later".into(),
        "    the second command runs in the extension's folder, so that --consent makes Gemini CLI trust no other folder".into(),
    ]
}

// ---- What the products answer. None: not the expected form. ----

/// Claude Code's marketplaces: an array of objects with a `name`.
fn marketplace_in(out: &[u8], folder: &Path) -> Option<Entry> {
    let v: Value = serde_json::from_slice(out).ok()?;
    let mut found = Entry::Missing;
    for m in v.as_array()? {
        if m.get("name")?.as_str()? != NAME {
            continue;
        }
        let same = m["source"] == "directory"
            && m["path"]
                .as_str()
                .and_then(|p| std::fs::canonicalize(p).ok())
                .is_some_and(|p| p == folder);
        if !same {
            return Some(Entry::Other);
        }
        found = Entry::Ours;
    }
    Some(found)
}

/// Claude Code's plugins: an array of objects with an `id`, ours also with a known `scope` and
/// with `enabled`. One that is installed for a project only is not the user's.
fn plugin_in(out: &[u8]) -> Option<Plugin> {
    let v: Value = serde_json::from_slice(out).ok()?;
    let mut found = Plugin::Missing;
    for p in v.as_array()? {
        if p.get("id")?.as_str()? != PLUGIN {
            continue;
        }
        let on = p.get("enabled")?.as_bool()?;
        match p.get("scope")?.as_str()? {
            "user" if !on => found = Plugin::Off,
            "user" if found == Plugin::Missing => found = Plugin::On,
            "user" | "project" | "local" | "managed" => {}
            _ => return None,
        }
    }
    Some(found)
}

/// Codex's MCP servers. Its documentation shows no example (read 2026-12-22): an array of
/// objects with a `name`, or an object by name whose values look like servers.
fn server_in(out: &[u8], exe: &str) -> Option<Entry> {
    let v: Value = serde_json::from_slice(out).ok()?;
    let entries: Vec<(&str, &Value)> = match &v {
        Value::Array(all) => all
            .iter()
            .map(|s| Some((s.get("name")?.as_str()?, s)))
            .collect::<Option<_>>()?,
        Value::Object(all) => all
            .iter()
            .map(|(name, s)| {
                // `{"servers": {…}}` is not a server called `servers`.
                ["command", "url", "transport"]
                    .iter()
                    .any(|k| s.get(k).is_some())
                    .then_some((name.as_str(), s))
            })
            .collect::<Option<_>>()?,
        _ => return None,
    };
    let mut found = Entry::Missing;
    for (_, s) in entries.into_iter().filter(|(name, _)| *name == NAME) {
        let how = if s.get("command").is_some() {
            s
        } else {
            &s["transport"]
        };
        let ours = starts(&how["command"], exe) && how["args"] == serde_json::json!(["mcp"]);
        if !ours || altered(s) || altered(&s["transport"]) {
            return Some(Entry::Other);
        }
        found = Entry::Ours;
    }
    Some(found)
}

/// Gemini CLI's extensions (its `GeminiCLIExtension`, read in its source 2026-12-23): an array
/// of objects with a `name`. Ours is a copy of this very folder in this very version.
fn extension_in(out: &[u8], ours: &Extension) -> Option<Entry> {
    let v: Value = serde_json::from_slice(out).ok()?;
    let mut found = Entry::Missing;
    for e in v.as_array()? {
        if e.get("name")?.as_str()? != NAME || found == Entry::Other {
            continue;
        }
        let how = &e["installMetadata"];
        let same = how["type"] == "local"
            && how["source"] == ours.source.as_str()
            && e["version"] == ours.version.as_str();
        found = if same { Entry::Ours } else { Entry::Other };
    }
    Some(found)
}

/// Whether `command` is the program `exe` (links followed), also when it names it by a link.
fn starts(command: &Value, exe: &str) -> bool {
    command.as_str().is_some_and(|c| {
        c == exe
            || Path::new(c).is_absolute()
                && std::fs::canonicalize(c).is_ok_and(|p| p == Path::new(exe))
    })
}

/// Whether a server's entry sets what `init` never does: variables, a folder, or that it is
/// turned off. `null` is not set.
fn altered(s: &Value) -> bool {
    let env = match &s["env"] {
        Value::Null => false,
        Value::Array(all) => !all.is_empty(),
        Value::Object(all) => !all.is_empty(),
        _ => true,
    };
    env || !s["cwd"].is_null()
        || !matches!(s["enabled"], Value::Null | Value::Bool(true))
        || !matches!(s["disabled"], Value::Null | Value::Bool(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_product_that_ended_is_never_signalled_after_it() {
        // It leaves a process of its group behind and ends. Once it is reaped its number may
        // belong to another process, so nothing is sent to that group any more.
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "/bin/sleep 30 >/dev/null 2>&1 & echo $!"]);
        let deadline = Instant::now() + Duration::from_secs(20);
        let ran = run_to_end(c, deadline).unwrap().unwrap();
        assert!(ran.ok);
        let out = String::from_utf8(ran.out.unwrap()).unwrap();
        let left: u32 = out.trim().parse().unwrap();
        // A killed one would be gone by now (its new parent reaps it).
        std::thread::sleep(Duration::from_millis(300));
        let kill = |signal: &str| {
            Command::new("/bin/kill")
                .args([signal, &left.to_string()])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        let alive = kill("-0");
        kill("-KILL");
        assert!(alive, "the group was signalled after its leader was reaped");
    }

    #[test]
    fn only_the_expected_lists_are_understood() {
        let dir = std::fs::canonicalize(env!("CARGO_MANIFEST_DIR")).unwrap();
        let market = |v: Value| marketplace_in(v.to_string().as_bytes(), &dir);
        let ours = json!({ "name": "cosmea", "source": "directory", "path": dir });
        let other = json!({ "name": "other", "source": "github", "repo": "a/b" });
        assert_eq!(market(json!([])), Some(Entry::Missing));
        assert_eq!(market(json!([other])), Some(Entry::Missing));
        assert_eq!(market(json!([other, ours])), Some(Entry::Ours));
        for (source, path) in [
            ("github", json!(dir)),
            ("directory", json!("/no/such")),
            ("directory", Value::Null),
        ] {
            let m = json!({ "name": "cosmea", "source": source, "path": path });
            assert_eq!(market(json!([m])), Some(Entry::Other));
            assert_eq!(market(json!([ours, m])), Some(Entry::Other));
        }
        for odd in [
            json!({}),
            json!(null),
            json!(["cosmea"]),
            json!([ours, {}]),
            json!([{ "name": 1 }]),
        ] {
            assert_eq!(market(odd), None);
        }
        assert_eq!(marketplace_in(b"none yet", &dir), None);

        let plugins = |v: Value| plugin_in(v.to_string().as_bytes());
        let ours = |scope: Value, enabled: Value| json!({ "id": "cosmea@cosmea", "scope": scope, "enabled": enabled });
        let on = ours(json!("user"), json!(true));
        let off = ours(json!("user"), json!(false));
        assert_eq!(plugins(json!([])), Some(Plugin::Missing));
        assert_eq!(
            plugins(json!([{ "id": "cosmea@other" }])),
            Some(Plugin::Missing)
        );
        assert_eq!(plugins(json!([on])), Some(Plugin::On));
        assert_eq!(plugins(json!([off])), Some(Plugin::Off));
        for scope in ["project", "local", "managed"] {
            for enabled in [true, false] {
                let p = ours(json!(scope), json!(enabled));
                assert_eq!(plugins(json!([p])), Some(Plugin::Missing), "{p}");
                assert_eq!(plugins(json!([p, on, p])), Some(Plugin::On), "{p}");
                assert_eq!(plugins(json!([p, off, p])), Some(Plugin::Off), "{p}");
            }
        }
        for odd in [
            json!({ "id": "cosmea@cosmea" }),
            json!({ "id": "cosmea@cosmea", "scope": "user" }),
            json!({ "id": "cosmea@cosmea", "enabled": true }),
            ours(json!(1), json!(true)),
            ours(json!(""), json!(true)),
            ours(json!("user"), json!("true")),
            ours(json!("project"), Value::Null),
        ] {
            assert_eq!(plugins(json!([odd])), None, "{odd}");
            assert_eq!(plugins(json!([on, odd])), None, "{odd}");
        }
        assert_eq!(plugins(json!([on, {}])), None);
        assert_eq!(plugins(on), None);
    }

    #[test]
    fn a_servers_entry_that_was_altered_is_not_ours() {
        let exe = "/opt/cosmea";
        let look = |v: Value| server_in(v.to_string().as_bytes(), exe);
        // `extra` beside the command, beside `transport`, and in it.
        let all = |extra: &Value| {
            let with = |mut v: Value, into: Option<&str>| {
                let at = match into {
                    Some(k) => &mut v[k],
                    None => &mut v,
                };
                for (k, x) in extra.as_object().unwrap() {
                    at[k] = x.clone();
                }
                v
            };
            let flat = json!({ "name": "cosmea", "command": exe, "args": ["mcp"] });
            let below =
                json!({ "name": "cosmea", "transport": { "command": exe, "args": ["mcp"] } });
            [
                with(flat, None),
                with(below.clone(), None),
                with(below, Some("transport")),
            ]
        };
        for same in [
            json!({ "env": null, "cwd": null, "enabled": true, "disabled": null }),
            json!({ "env": {}, "disabled": false }),
            json!({ "env": [], "enabled": null }),
        ] {
            for s in all(&same) {
                assert_eq!(look(json!([s])), Some(Entry::Ours), "{s}");
            }
        }
        for other in [
            json!({ "env": { "COSMEA_CONFIG_DIR": "/x" } }),
            json!({ "env": ["A"] }),
            json!({ "env": "A=b" }),
            json!({ "cwd": "/x" }),
            json!({ "cwd": "" }),
            json!({ "enabled": false }),
            json!({ "enabled": "no" }),
            json!({ "disabled": true }),
        ] {
            for s in all(&other) {
                assert_eq!(look(json!([s])), Some(Entry::Other), "{s}");
                assert_eq!(look(json!({ "cosmea": s })), Some(Entry::Other), "{s}");
            }
        }
    }

    #[test]
    fn codex_servers_are_found_in_every_form_that_is_clear() {
        let exe = "/opt/cosmea";
        let look = |v: Value| server_in(v.to_string().as_bytes(), exe);
        let how = json!({ "command": exe, "args": ["mcp"] });
        let named = json!({ "name": "cosmea", "command": exe, "args": ["mcp"] });
        let below = json!({ "name": "cosmea", "transport": how });
        for all in [
            json!([named]),
            json!([{ "name": "x" }, below]),
            json!({ "cosmea": how }),
            json!({ "cosmea": { "transport": how }, "x": { "url": "https://x.example" } }),
        ] {
            assert_eq!(look(all.clone()), Some(Entry::Ours), "{all}");
        }
        for all in [json!([]), json!({}), json!([{ "name": "cosmea2" }])] {
            assert_eq!(look(all.clone()), Some(Entry::Missing), "{all}");
        }
        for s in [
            json!({ "name": "cosmea", "command": "cosmea", "args": ["mcp"] }),
            json!({ "name": "cosmea", "command": exe, "args": ["mcp", "--server", "x"] }),
            json!({ "name": "cosmea", "command": exe }),
            json!({ "name": "cosmea", "transport": { "url": "https://x.example" } }),
            json!({ "name": "cosmea" }),
        ] {
            assert_eq!(look(json!([s])), Some(Entry::Other), "{s}");
            assert_eq!(look(json!([named, s])), Some(Entry::Other), "{s}");
        }
        for odd in [
            json!("cosmea"),
            json!([how]),
            json!({ "servers": [named] }),
            json!({ "mcp_servers": { "cosmea": how } }),
            json!({ "mcp_servers": {} }),
        ] {
            assert_eq!(look(odd.clone()), None, "{odd}");
        }
        assert_eq!(server_in(b"No MCP servers configured yet.", exe), None);
    }

    #[test]
    fn only_a_copy_of_this_folder_in_this_version_is_our_extension() {
        let e = Extension {
            source: "/a b/plugins/gemini".into(),
            version: "0.1.0".into(),
        };
        let look = |v: Value| extension_in(v.to_string().as_bytes(), &e);
        // With the other fields Gemini CLI's own type has.
        let entry = |kind: &str, source: &str, version: &str| {
            json!({
                "name": "cosmea", "version": version, "isActive": true, "path": "/h/cosmea",
                "contextFiles": [], "id": "x", "settings": [],
                "installMetadata": { "source": source, "type": kind }
            })
        };
        let ours = entry("local", &e.source, &e.version);
        let x = json!({ "name": "x", "version": "0.1.0" });
        for (all, want) in [
            (json!([]), Entry::Missing),
            (json!([x, { "name": "cosmea2" }]), Entry::Missing),
            (json!([x, ours]), Entry::Ours),
        ] {
            assert_eq!(look(all.clone()), Some(want), "{all}");
        }
        for other in [
            entry("link", &e.source, &e.version),
            entry("git", &e.source, &e.version),
            entry("local", "/elsewhere", &e.version),
            entry("local", &e.source, "0.0.9"),
            json!({ "name": "cosmea" }),
            json!({ "name": "cosmea", "version": "0.1.0", "installMetadata": null }),
            json!({ "name": "cosmea", "version": "0.1.0", "installMetadata": "local" }),
        ] {
            assert_eq!(look(json!([other])), Some(Entry::Other), "{other}");
            assert_eq!(look(json!([other, ours])), Some(Entry::Other), "{other}");
            assert_eq!(look(json!([ours, other])), Some(Entry::Other), "{other}");
        }
        for odd in [
            json!({}),
            json!(null),
            json!("cosmea"),
            json!({ "extensions": [ours] }),
            json!(["cosmea"]),
            json!([ours, {}]),
            json!([{ "name": 1 }]),
            json!([entry("link", "/x", "1"), { "version": "1" }]),
        ] {
            assert_eq!(look(odd.clone()), None, "{odd}");
        }
        for text in ["", "No extensions installed.", "[] and more"] {
            assert_eq!(extension_in(text.as_bytes(), &e), None, "{text}");
        }
    }

    #[test]
    fn a_shown_command_can_be_typed() {
        assert_eq!(
            command_line("/bin/codex", &add_server("/a b/it's")),
            r"/bin/codex mcp add cosmea -- '/a b/it'\''s' mcp"
        );
    }
}
