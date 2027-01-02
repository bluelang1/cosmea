//! `cosmea init` (Unix only). This computer's own part: sign in when needed, ask
//! about workers, write a first `runner.toml` when there is none, and end with `doctor`. The
//! other products' part ([`products`]): register cosmea with Claude Code, Codex and
//! Gemini CLI; then ([`service_step`]) offer the runner as a user service (default no).
//!
//! - Every step prints a line ([`STEPS`], in that order), also a step that is skipped, with why.
//! - It writes in cosmea's own folder only: what `cosmea login` writes, and `runner.toml`. A
//!   `runner.toml` that is there only ever gets a repository entry at its end, shown first and
//!   after a yes ([`repository`]); a broken one, or a link, is never touched. A yes to the
//!   service also writes what `cosmea runner service install` writes; a service that is
//!   installed is never changed.
//! - No file of another product is edited: a product changes its own files, through its own
//!   command. The one exception is the skill copy for Codex, `~/.agents/skills/cosmea/`
//!   ([`crate::skill`]). An entry or folder with other content is left alone and reported.
//! - A product is found by its fixed name on `PATH` by `doctor`'s rules (never through a relative
//!   entry, never where others can write) and started with fixed arguments, `doctor`'s
//!   environment, no input and a time limit. Its absolute path and every command are printed
//!   first, and only a yes starts it.
//! - It asks only the questions of [`Question`]. None of them is a secret: the sign-in is the
//!   device flow of `cosmea login`, approved in the browser.
//! - Without a terminal it needs `--yes`, and `--yes` needs every choice as an option of its own
//!   ([`check`]); there is no way to accept the default answers. This stops accidents only: a
//!   program with a shell can pass the options.
//! - `--dry-run` ([`dry_run`]) asks nothing, sends nothing and writes nothing.

use std::ffi::OsString;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::api::{self, Api};
use crate::credentials::Store;
use crate::doctor;
use crate::login::{self, clean, Prompt, SystemBrowser};
use crate::runner::settings::{self, FirstFile, Settings, MAX_TEAMS, POOL_MAX, TASK_TYPES};
use crate::runner::{pool, presence, service};
use crate::token_store::{self, Mode};
use products::Products;
use service::Surroundings;

mod products;
mod repository;
mod service_step;
pub use crate::doctor::Product;
pub use products::Limits;
pub use repository::{NO_CHECKOUT, RESTART};

/// Every step, in the order shown.
pub const STEPS: [&str; 13] = [
    "sign_in",
    "workers",
    "products",
    "teams",
    "types",
    "pool",
    "repository",
    "settings",
    "claude_code",
    "codex",
    "gemini",
    "service",
    "doctor",
];
/// Where `repository` and `settings` are in [`STEPS`]. The steps from `workers` up to the first
/// are asked for a new file only, those up to the second only when workers are offered.
const REPOSITORY: usize = 6;
const SETTINGS: usize = 7;

/// The products a worker can run (those with a `runner::worker` adapter).
pub const WORKER_PRODUCTS: [&str; 1] = ["claude"];
/// The other products cosmea knows.
pub const OTHER_PRODUCTS: [&str; 2] = ["codex", "gemini"];

pub const NOT_A_TERMINAL: &str = "init asks questions and the input is not a terminal: run it in a terminal, or name every choice as an option (see `cosmea init --help`); nothing was done";
pub const INPUT_ENDED: &str =
    "the input ended before the question was answered; run `cosmea init` again (what is done already is skipped)";
/// Ctrl-C at a question (with the line editor; without it, the signal ends the process). The
/// steps shown as done stay done: nothing half-written remains, as a step writes after its
/// questions.
pub const STOPPED: &str =
    "stopped at a question (Ctrl-C); run `cosmea init` again (what is done already is skipped)";
pub const ANSWER_TOO_LONG: &str = "the answer is too long";
pub const NO_USABLE_ANSWER: &str =
    "no usable answer; run `cosmea init` again (what is done already is skipped)";
/// Said when a typed answer is not UTF-8 text; the question is then asked again.
pub const NOT_TEXT: &str = "the answer held bytes that are not UTF-8 text; switch the keyboard to plain Latin input and type it again";
pub const NO_TEXT_ANSWER: &str = "the answer held bytes that are not UTF-8 text each time; switch the keyboard to plain Latin input and run `cosmea init` again (what is done already is skipped)";
/// Said when a typed answer holds control characters (an arrow key leaves ESC `[` `D` in it);
/// the question is then asked again.
pub const CONTROL_CHARS: &str = "the answer held control characters: arrow keys do not work here; use Backspace, or Ctrl-U to clear the line, and type it again";
pub const NO_CONTROL_FREE_ANSWER: &str = "the answer held control characters each time: arrow keys do not work here; use Backspace, or Ctrl-U to clear the line, and run `cosmea init` again (what is done already is skipped)";
/// The same from the line editor (which takes arrow keys): a character pasted or typed with a
/// control key that an answer cannot hold.
pub const EDITED_CONTROL_CHAR: &str =
    "the answer held a character that cannot be used; type it again";
pub const NO_EDITED_ANSWER: &str = "the answer held a character that cannot be used each time; run `cosmea init` again (what is done already is skipped)";
/// When the tries were used up by both kinds of answer.
pub const NO_PLAIN_ANSWER: &str = "the answer held bytes that are not UTF-8 text or control characters each time; type plain Latin text (no arrow keys; Backspace, or Ctrl-U to clear the line) and run `cosmea init` again (what is done already is skipped)";
pub const BAD_SERVER: &str = "that is not a server's address (https, plain http only to this computer; no user name, password or path)";
pub const NOT_A_WORKER_YET: &str =
    "that product is not available as a worker yet (available: claude)";
pub const BAD_TEAM: &str = "a team name is 1-128 of A-Z a-z 0-9 _ -";
pub const BAD_REGISTER: &str = "choose from: claude, codex, gemini, or none alone";
pub const WRAPPERS_NOT_A_FOLDER: &str =
    "that is not the absolute path of a folder (a link does not count)";
pub const WRAPPERS_NO_FILE: &str =
    "that folder holds no file .claude-plugin/marketplace.json (it must be a checkout of the Cosmea repository)";
pub const WRAPPERS_NOT_COSMEA: &str = "that folder's .claude-plugin/marketplace.json does not offer the plugin cosmea (it must be a checkout of the Cosmea repository)";
pub const WRAPPERS_SOURCE: &str = "the plugin cosmea in that folder's .claude-plugin/marketplace.json must come from a folder inside it, named like \"./plugins/claude\", that only you or root can change down to every file in it, with no link inside (`chmod -R go-w` closes it; it must be a checkout of the Cosmea repository)";
pub const WRAPPERS_EXTENSION: &str = "the Gemini CLI extension in that folder must be plugins/gemini as Cosmea ships it: gemini-extension.json that starts only `cosmea mcp`, GEMINI.md, LICENSE, skills/cosmea, nothing else beside them and no link inside, and only you or root may be able to change anything in it (`chmod -R go-w` closes it)";
/// Why the extension is refused when it holds no `LICENSE` at all: a checkout from before the
/// file was added, so updating it is the way out.
pub const WRAPPERS_EXTENSION_NO_LICENSE: &str = "the Gemini CLI extension in that folder has no LICENSE file: that checkout of the Cosmea repository is older than this cosmea; update it (for example `git pull` in it), then run `cosmea init` again";
/// Why the extension is refused when `path` lies in it and is not part of it. The person removes
/// it: `init` deletes nothing in the checkout.
pub fn extension_extra(path: &str) -> String {
    format!(
        "{} is not part of the Gemini CLI extension as Cosmea ships it: remove it, then run `cosmea init` again (Finder on macOS leaves .DS_Store files it does not show; `ls -a` lists them)",
        doctor::visible(path)
    )
}
/// Why there is no extension without `--wrappers`.
const NO_EXTENSION_HOME: &str = "the extension has no public home yet; run `cosmea init` again with `--wrappers <folder>` (a checkout of the Cosmea repository)";
pub const WRAPPERS_INVISIBLE: &str =
    "that folder's path holds characters that cannot be shown; use a folder without them";
pub const WRAPPERS_OPEN: &str = "other users can change that folder, a folder above it or its .claude-plugin/marketplace.json (they must belong to you or root, and `chmod go-w` closes them)";

const NO_USER: &str = "this computer's user is not known";
/// The plugin list of a checkout, for `--wrappers`.
const MARKETPLACE_FILE: &str = ".claude-plugin/marketplace.json";
/// The extension for Gemini CLI in a checkout, as a plugin's source is named, and its manifest.
const EXTENSION: &str = "./plugins/gemini";
const EXTENSION_FILE: &str = "gemini-extension.json";
/// The most of either file that is read (bytes).
const MANIFEST_MAX: u64 = 1024 * 1024;
/// The most entries and levels a folder may hold that is looked at whole.
const TREE_ENTRIES: usize = 200;
const TREE_DEPTH: usize = 6;

/// How often one question is asked before `init` gives up.
const TRIES: usize = 3;
/// The longest answer read (bytes).
const ANSWER_MAX: u64 = 8192;
/// The most teams listed on the terminal, and the longest team title shown (characters).
const TEAMS_SHOWN: usize = 50;
const TITLE_MAX: usize = 60;

/// The options as given.
#[derive(Debug, Clone, Default)]
pub struct Flags {
    pub server: Option<String>,
    pub workers: Option<bool>,
    pub products: Vec<String>,
    pub teams: Vec<String>,
    pub types: Vec<String>,
    pub pool: Option<u32>,
    /// A repository's folder; its name (None: the folder's) and a worker's commands in it.
    pub repository: Option<PathBuf>,
    pub repository_name: Option<String>,
    pub commands: Vec<String>,
    /// The products to register with: `claude`, `codex`, `gemini`, or `none` alone.
    pub register: Vec<String>,
    /// The folder Claude Code gets its plugin from, and Gemini CLI its extension.
    pub wrappers: Option<PathBuf>,
    /// Whether to install the user service.
    pub service: Option<bool>,
    pub yes: bool,
    pub dry_run: bool,
    pub no_browser: bool,
}

pub struct Options {
    pub flags: Flags,
    pub store: Store,
    /// Where a sign-in keeps the token.
    pub mode: Mode,
    /// Whether the input is a terminal.
    pub terminal: bool,
    /// For the products and `doctor`: as [`doctor::Options`].
    pub path: Option<OsString>,
    pub home: Option<PathBuf>,
    /// The program Codex is told to start; None: this one.
    pub exe: Option<PathBuf>,
    pub limits: Limits,
    /// Where the service would be installed, also for `doctor`; Err: why there is none here.
    /// Only tests give other ones than [`command`]: no variable or option does.
    pub service: Result<Surroundings, String>,
}

/// Everything `init` ever asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Question {
    Server,
    Workers,
    Products,
    Teams,
    Types,
    Pool,
    /// A repository's folder, its name, and one command a worker may run in it.
    Repository,
    RepositoryName,
    RepositoryCommand,
    /// Whether to add the repository to the settings file that is there.
    RepositoryAdd,
    /// Whether that repository may be the home folder.
    RepositoryHome,
    /// Whether to register cosmea with this product.
    Register(Product),
    /// Whether to install the user service.
    Service,
}

/// Why a question has no answer, with the text `init` ends with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoAnswer {
    /// Every try was refused. A question `init` can do without may go on.
    Refused(String),
    /// Ctrl-C, the end of the input, or an input that cannot be read: `init` ends.
    Stopped(String),
}

impl From<NoAnswer> for String {
    fn from(n: NoAnswer) -> String {
        match n {
            NoAnswer::Refused(why) | NoAnswer::Stopped(why) => why,
        }
    }
}

/// Who answers: the terminal, or a test.
pub trait Ask {
    /// One line, as typed.
    fn ask(&mut self, q: Question, prompt: &str) -> Result<String, NoAnswer>;
}

/// The question on stdout, the answer from stdin. When both are terminals, a line editor reads
/// the answer (cursor keys, erasing whole characters); otherwise, or when the editor cannot run
/// here, the plain reader ([`ask_line`]) does.
struct Terminal {
    /// Whether the line editor reads the next answer.
    editing: bool,
}

impl Terminal {
    fn new() -> Self {
        let term = std::env::var("TERM").ok();
        let (stdin, stdout) = (
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        );
        Terminal {
            editing: editor_wanted(stdin, stdout, term.as_deref()),
        }
    }
}

impl Ask for Terminal {
    fn ask(&mut self, _: Question, prompt: &str) -> Result<String, NoAnswer> {
        let mut out = std::io::stdout();
        if !self.editing {
            return ask_line(&mut std::io::stdin().lock(), &mut out, prompt);
        }
        let mut plain = || read_answer(&mut std::io::stdin().lock());
        ask_edited(
            &mut out,
            prompt,
            &mut self.editing,
            &mut edit_line,
            &mut plain,
        )
    }
}

/// The terminals the line editor does not drive (as the editor itself judges `TERM`).
const NO_EDITING_TERMS: [&str; 3] = ["dumb", "cons25", "emacs"];

/// Whether the line editor reads answers: only when both stdin and stdout are terminals and
/// `TERM` (None: unset or not text) is not one it cannot drive.
fn editor_wanted(stdin: bool, stdout: bool, term: Option<&str>) -> bool {
    let unsupported =
        term.is_some_and(|t| NO_EDITING_TERMS.iter().any(|n| n.eq_ignore_ascii_case(t)));
    stdin && stdout && !unsupported
}

/// One line as [`read_answer`] gives it: the line (None: not UTF-8 text), or why `init` stops.
type LineRead = Result<Option<String>, String>;

/// What the line editor made of one question.
#[derive(Debug, PartialEq, Eq)]
enum Edited {
    /// The line, or why `init` stops.
    Line(LineRead),
    /// The editor could not run here: the plain reader takes over, also for later questions.
    Unavailable,
}

/// One line from the line editor, which owns the terminal only while it reads it. Nothing is
/// kept between questions or written anywhere (no history, no completion), and no colour.
fn edit_line(prompt: &str) -> Edited {
    let config = rustyline::Config::builder()
        .auto_add_history(false)
        .color_mode(rustyline::ColorMode::Disabled)
        .behavior(rustyline::Behavior::Stdio)
        .enable_signals(false)
        .build();
    match rustyline::DefaultEditor::with_config(config) {
        Ok(mut editor) => edited(editor.readline(prompt)),
        Err(_) => Edited::Unavailable,
    }
}

/// The editor's result as `init`'s: Ctrl-C stops `init` ([`STOPPED`]), Ctrl-D on an empty line
/// is the end of the input, an answer of [`ANSWER_MAX`] bytes or more is too long (as from the
/// plain reader), and an error of the terminal hands the question to the plain reader.
fn edited(result: rustyline::Result<String>) -> Edited {
    use rustyline::error::{ReadlineError, Signal};
    match result {
        Ok(l) if l.len() as u64 >= ANSWER_MAX => Edited::Line(Err(ANSWER_TOO_LONG.into())),
        Ok(l) => Edited::Line(Ok(Some(l))),
        Err(ReadlineError::Interrupted) => Edited::Line(Err(STOPPED.into())),
        Err(ReadlineError::Signal(s)) if !matches!(s, Signal::Resize) => {
            Edited::Line(Err(STOPPED.into()))
        }
        Err(ReadlineError::Eof) => Edited::Line(Err(INPUT_ENDED.into())),
        Err(_) => Edited::Unavailable,
    }
}

/// `prompt` with the line editor `edit`: the lines before its last one are printed as they are
/// and the editor shows the last one, so the bytes on the terminal are those of [`ask_line`].
/// Asked again as there. When the editor is unavailable, `editing` turns false and `plain` reads
/// the answer after the rest of the prompt.
fn ask_edited(
    out: &mut dyn Write,
    prompt: &str,
    editing: &mut bool,
    edit: &mut dyn FnMut(&str) -> Edited,
    plain: &mut dyn FnMut() -> LineRead,
) -> Result<String, NoAnswer> {
    let (head, last) = prompt.split_at(prompt.rfind('\n').map_or(0, |i| i + 1));
    ask_until_plain(out, &mut |out| {
        let _ = write!(out, "{head}");
        let _ = out.flush();
        if *editing {
            match edit(last) {
                Edited::Line(l) => return (l, Reader::Editor),
                Edited::Unavailable => *editing = false,
            }
        }
        let _ = write!(out, "{last}");
        let _ = out.flush();
        (plain(), Reader::Plain)
    })
}

/// Which reader read a line: the hint on a line with a control character fits it (the line
/// editor takes arrow keys; the plain reader does not).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reader {
    Plain,
    Editor,
}

/// `prompt`, then one line from `input`. A line that is not UTF-8 text does not end `init`: an
/// input method can leave such bytes (also when a character it typed is erased on a terminal
/// that erases one byte at a time), so the question is asked again, [`TRIES`] times in all. So
/// is a line with a control character: the line is read as typed, without line editing, and an
/// arrow key puts ESC `[` `D` (and the like) into it. A tab is kept: every answer is trimmed or
/// split on white space.
fn ask_line(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    prompt: &str,
) -> Result<String, NoAnswer> {
    ask_until_plain(out, &mut |out| {
        let _ = write!(out, "{prompt}");
        let _ = out.flush();
        (read_answer(input), Reader::Plain)
    })
}

/// `read` (which asks and reads one line; None: not UTF-8 text) until the line is text without
/// control characters other than a tab, [`TRIES`] times in all, as [`ask_line`] says. The hint
/// on a line with a control character fits the reader that read it.
fn ask_until_plain(
    out: &mut dyn Write,
    read: &mut dyn FnMut(&mut dyn Write) -> (LineRead, Reader),
) -> Result<String, NoAnswer> {
    let (mut left, mut not_text, mut control, mut control_plain) = (TRIES, false, false, false);
    loop {
        match read(out) {
            (Ok(Some(answer)), _) if !answer.chars().any(|c| c.is_control() && c != '\t') => {
                return Ok(answer)
            }
            (Ok(answer), reader) => {
                let hint = match (answer.is_some(), reader) {
                    (true, Reader::Editor) => {
                        control = true;
                        EDITED_CONTROL_CHAR
                    }
                    (true, Reader::Plain) => {
                        (control, control_plain) = (true, true);
                        CONTROL_CHARS
                    }
                    (false, _) => {
                        not_text = true;
                        NOT_TEXT
                    }
                };
                left -= 1;
                if left == 0 {
                    let why = match (not_text, control, control_plain) {
                        (true, true, _) => NO_PLAIN_ANSWER,
                        (true, false, _) => NO_TEXT_ANSWER,
                        (false, _, false) => NO_EDITED_ANSWER,
                        _ => NO_CONTROL_FREE_ANSWER,
                    };
                    return Err(NoAnswer::Refused(why.into()));
                }
                line(out, hint);
            }
            (Err(e), _) => {
                // The error starts on a line of its own.
                let _ = writeln!(out);
                return Err(NoAnswer::Stopped(e));
            }
        }
    }
}

/// One line of at most [`ANSWER_MAX`] bytes, without its `\n` or `\r\n`: the rest of a longer
/// one would answer the next question. None: the line is not UTF-8 text.
fn read_answer(input: &mut dyn BufRead) -> Result<Option<String>, String> {
    let mut line = Vec::new();
    // `read_until` reads again by itself when a read is interrupted.
    input
        .take(ANSWER_MAX)
        .read_until(b'\n', &mut line)
        .map_err(|e| unreadable(&e))?;
    let Some(l) = line.strip_suffix(b"\n") else {
        return Err(if line.len() as u64 >= ANSWER_MAX {
            ANSWER_TOO_LONG.into()
        } else {
            INPUT_ENDED.into()
        });
    };
    let l = l.strip_suffix(b"\r").unwrap_or(l);
    Ok(String::from_utf8(l.to_vec()).ok())
}

/// Why an answer could not be read, naming the error. A read that would block is not tried
/// again: the input is set not to wait, which a retry does not change.
fn unreadable(e: &std::io::Error) -> String {
    let (kind, text) = (e.kind().to_string(), e.to_string());
    if text == kind {
        format!("the answer could not be read: {text}")
    } else {
        format!("the answer could not be read: {kind}: {text}")
    }
}

/// With `--yes`: nothing is asked ([`check`] has seen every choice).
struct Nobody;

impl Ask for Nobody {
    fn ask(&mut self, _: Question, _: &str) -> Result<String, NoAnswer> {
        let why = "a choice was not named as an option; nothing is asked with --yes";
        Err(NoAnswer::Stopped(why.into()))
    }
}

/// The options, checked. None: not given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Given {
    server: Option<String>,
    workers: Option<bool>,
    products: Option<Vec<String>>,
    teams: Option<Vec<String>>,
    types: Option<Vec<String>>,
    pool: Option<u32>,
    repository: Option<settings::RepoEntry>,
    /// Nothing is asked.
    yes: bool,
    register: Option<Vec<Product>>,
    /// Links followed.
    wrappers: Option<String>,
    /// The one in `wrappers`; Err: why Gemini CLI is not registered with.
    extension: Result<Extension, String>,
    service: Option<bool>,
}

/// The Cosmea extension for Gemini CLI in a checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Extension {
    /// Its folder, links followed.
    source: String,
    /// What its manifest says.
    version: String,
}

/// Whether `init` may start at all. It looks at the options only (and at the folder
/// `--wrappers` names), before anything is asked, sent or written. What `--yes` needs does not
/// depend on what is set up already.
pub fn check(f: &Flags, terminal: bool) -> Result<Given, String> {
    if !terminal && !f.yes {
        return Err(NOT_A_TERMINAL.into());
    }
    if f.yes {
        let on = f.workers != Some(false);
        let missing: Vec<&str> = [
            ("--server", f.server.is_none()),
            ("--workers", f.workers.is_none()),
            ("--product", on && f.products.is_empty()),
            ("--team", on && f.teams.is_empty()),
            ("--type", on && f.types.is_empty()),
            ("--pool", on && f.pool.is_none()),
            ("--register", f.register.is_empty()),
            (
                "--wrappers",
                f.wrappers.is_none() && f.register.iter().any(|p| p == "claude" || p == "gemini"),
            ),
            ("--service", f.service.is_none()),
        ]
        .into_iter()
        .filter_map(|(name, missing)| missing.then_some(name))
        .collect();
        if !missing.is_empty() {
            return Err(format!(
                "--yes needs every choice named as an option; missing: {}; nothing was done",
                missing.join(", ")
            ));
        }
    }
    let list = |v: &[String], check: fn(&[String]) -> Result<Vec<String>, String>, name: &str| {
        (!v.is_empty())
            .then(|| check(v))
            .transpose()
            .map_err(|e| format!("{name}: {e}"))
    };
    let mut given = Given {
        server: f
            .server
            .as_deref()
            .map(origin)
            .transpose()
            .map_err(|e| format!("--server: {e}"))?,
        workers: f.workers,
        products: list(&f.products, products_of, "--product")?,
        teams: list(&f.teams, teams_of, "--team")?,
        types: list(&f.types, types_of, "--type")?,
        pool: f
            .pool
            .map(pool_of)
            .transpose()
            .map_err(|e| format!("--pool: {e}"))?,
        repository: repository::from_flags(f)?,
        yes: f.yes,
        register: (!f.register.is_empty())
            .then(|| register_of(&f.register))
            .transpose()
            .map_err(|e| format!("--register: {e}"))?,
        wrappers: f
            .wrappers
            .as_deref()
            .map(wrappers_of)
            .transpose()
            .map_err(|e| format!("--wrappers: {e}"))?,
        extension: Err(NO_EXTENSION_HOME.into()),
        service: f.service,
    };
    if let Some(folder) = &given.wrappers {
        given.extension = extension_of(folder);
        // Without `--register` only Gemini CLI's step is skipped: nobody has asked for it.
        let named = |all: &Vec<Product>| all.contains(&Product::Gemini);
        if let (Err(e), true) = (&given.extension, given.register.as_ref().is_some_and(named)) {
            return Err(format!("--wrappers: {e}"));
        }
    }
    Ok(given)
}

// ---- One answer each. No message quotes the answer. ----------------------------------------

fn origin(raw: &str) -> Result<String, String> {
    crate::server::origin(raw).map_err(|_| BAD_SERVER.into())
}

fn yes_no(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(true),
        "" | "n" | "no" => Ok(false),
        _ => Err("answer yes or no".into()),
    }
}

/// The words of a line, separated by commas or spaces.
fn words(line: &str) -> Vec<String> {
    line.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

fn once_each(v: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    for s in v {
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

fn products_of(v: &[String]) -> Result<Vec<String>, String> {
    if v.iter().any(|p| OTHER_PRODUCTS.contains(&p.as_str())) {
        return Err(NOT_A_WORKER_YET.into());
    }
    if !v
        .iter()
        .all(|p| settings::product_ok(p) && WORKER_PRODUCTS.contains(&p.as_str()))
    {
        return Err(format!("choose from: {}", WORKER_PRODUCTS.join(", ")));
    }
    Ok(once_each(v.iter().cloned()))
}

fn teams_of(v: &[String]) -> Result<Vec<String>, String> {
    if !v.iter().all(|t| settings::team_ok(t)) {
        return Err(BAD_TEAM.into());
    }
    let v = once_each(v.iter().cloned());
    if v.len() > MAX_TEAMS {
        return Err(format!("at most {MAX_TEAMS} teams"));
    }
    Ok(v)
}

fn types_of(v: &[String]) -> Result<Vec<String>, String> {
    let v = once_each(v.iter().map(|t| t.trim().to_ascii_lowercase()));
    if !v.iter().all(|t| TASK_TYPES.contains(&t.as_str())) {
        return Err(format!("choose from: {}", TASK_TYPES.join(", ")));
    }
    Ok(v)
}

fn pool_of(n: u32) -> Result<u32, String> {
    if (1..=POOL_MAX).contains(&n) {
        Ok(n)
    } else {
        Err(format!("a number from 1 to {POOL_MAX}"))
    }
}

/// `none` gives an empty list.
fn register_of(v: &[String]) -> Result<Vec<Product>, String> {
    if v.iter().all(|p| p == "none") {
        return Ok(Vec::new());
    }
    v.iter()
        .map(|p| match p.as_str() {
            "claude" => Ok(Product::Claude),
            "codex" => Ok(Product::Codex),
            "gemini" => Ok(Product::Gemini),
            _ => Err(BAD_REGISTER.to_string()),
        })
        .collect()
}

/// The folder Claude Code is told to read the plugin from, links on the way followed. Nobody
/// else may be able to change what it leads to ([`service::safe_path`]).
fn wrappers_of(raw: &Path) -> Result<String, String> {
    // Without a `/` at the end, which would follow a link.
    let folder: PathBuf = raw.components().collect();
    let visible = |s: &str| doctor::visible(s) == s;
    if !folder.to_str().is_some_and(visible) {
        return Err(WRAPPERS_INVISIBLE.into());
    }
    let is_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    if !folder.is_absolute() || !is_dir(&folder) {
        return Err(WRAPPERS_NOT_A_FOLDER.into());
    }
    let file = folder.join(MARKETPLACE_FILE);
    if !std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file()) {
        return Err(WRAPPERS_NO_FILE.into());
    }
    let me = doctor::current_uid().ok_or(NO_USER)?;
    for p in [&folder, &file] {
        service::safe_path("--wrappers", p, me).map_err(|_| WRAPPERS_OPEN)?;
    }
    let Some(sources) = offers_cosmea(&file) else {
        return Err(WRAPPERS_NOT_COSMEA.into());
    };
    // Claude Code installs the plugin from its source and runs hooks from inside it: that has to
    // be as safe as the list, down to every file. Its content is not compared with anything.
    let closed = |s: &Value| {
        s.as_str()
            .and_then(|s| std::fs::canonicalize(folder.join(s)).ok())
            .is_some_and(|real| closed_tree(&real, me))
    };
    if !sources
        .iter()
        .all(|s| plugin_inside(&folder, s, me) && closed(s))
    {
        return Err(WRAPPERS_SOURCE.into());
    }
    // What is shown is exactly what is run: also where a link on the way led.
    std::fs::canonicalize(&folder)
        .map_err(|_| WRAPPERS_NOT_A_FOLDER)?
        .into_os_string()
        .into_string()
        .ok()
        .filter(|p| visible(p))
        .ok_or_else(|| WRAPPERS_INVISIBLE.into())
}

/// The extension in the checkout `folder` (from [`wrappers_of`]), which Gemini CLI is told to
/// copy: by the rules for the plugin's source, closed to others down to every file, and holding
/// what `init` says it holds.
fn extension_of(folder: &str) -> Result<Extension, String> {
    let bad = || WRAPPERS_EXTENSION.to_string();
    let me = doctor::current_uid().ok_or(NO_USER)?;
    let folder = Path::new(folder);
    if !plugin_inside(folder, &Value::from(EXTENSION), me) {
        return Err(bad());
    }
    let source = std::fs::canonicalize(folder.join(EXTENSION)).map_err(|_| bad())?;
    if !closed_tree(&source, me) {
        return Err(bad());
    }
    match shipped_tree(&source) {
        Err(extra) => return Err(extension_extra(&extra.display().to_string())),
        // No LICENSE at all (not one of the other kind): a checkout from before it was shipped.
        Ok(false) if std::fs::symlink_metadata(source.join("LICENSE")).is_err() => {
            return Err(WRAPPERS_EXTENSION_NO_LICENSE.into());
        }
        Ok(false) => return Err(bad()),
        Ok(true) => {}
    }
    let version = shipped_extension(&source).ok_or_else(bad)?;
    Ok(Extension {
        // What is shown is exactly what is run.
        source: source
            .into_os_string()
            .into_string()
            .ok()
            .filter(|s| doctor::visible(s) == *s)
            .ok_or(WRAPPERS_INVISIBLE)?,
        version,
    })
}

/// The manifest of the extension as Cosmea ships it, for the parts that do not change with the
/// version stamped at a release: its `description` and `settings`.
const SHIPPED_MANIFEST: &str = include_str!("../../plugins/gemini/gemini-extension.json");

/// Every entry of the extension as Cosmea ships it, below its folder: the manifest, the context
/// file, the license text (Gemini CLI does not load it) and the skill, file by file.
fn shipped_entries() -> Vec<PathBuf> {
    let skill = Path::new("skills/cosmea");
    let mut want: Vec<PathBuf> = [
        EXTENSION_FILE,
        "GEMINI.md",
        "LICENSE",
        "skills",
        "skills/cosmea",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    for (file, _) in crate::skill::FILES {
        let p = skill.join(file);
        want.extend(
            p.ancestors()
                .take_while(|a| *a != skill)
                .map(Path::to_path_buf),
        );
    }
    want.sort();
    want.dedup();
    want
}

/// Whether `source` (closed, by [`closed_tree`]) holds exactly [`shipped_entries`], each a folder
/// or a file as shipped. Gemini CLI also loads `hooks/`, `commands/`, `agents/` and `policies/`,
/// which no manifest names, so nothing else may lie anywhere in it. Err: the first entry, in
/// path order, that is not part of it (its folder only, not what is inside); Ok(false): one is
/// missing or of the other kind.
fn shipped_tree(source: &Path) -> Result<bool, PathBuf> {
    let want = shipped_entries();
    let (mut found, mut extra) = (Vec::new(), Vec::new());
    let mut todo = vec![PathBuf::new()];
    while let Some(at) = todo.pop() {
        let Ok(all) = std::fs::read_dir(source.join(&at)) else {
            return Ok(false);
        };
        for e in all {
            let Ok(e) = e else { return Ok(false) };
            let p = at.join(e.file_name());
            if !want.contains(&p) {
                extra.push(p);
                continue;
            }
            let folder = want.iter().any(|w| w.parent() == Some(p.as_path()));
            if e.file_type().map(|t| t.is_dir()).ok() != Some(folder) {
                return Ok(false);
            }
            if folder {
                todo.push(p.clone());
            }
            found.push(p);
        }
    }
    extra.sort();
    if let Some(first) = extra.into_iter().next() {
        return Err(source.join(first));
    }
    found.sort();
    Ok(found == want)
}

/// The version of the extension in `source` when its manifest is what `init` tells the person it
/// is: it starts `cosmea mcp` and nothing else, names one context file, and says and asks what
/// the shipped one does (the yes is Gemini CLI's consent). None: it is something else.
fn shipped_extension(source: &Path) -> Option<String> {
    let shipped: Value = serde_json::from_str(SHIPPED_MANIFEST).ok()?;
    let v = manifest_in(&source.join(EXTENSION_FILE))?;
    let known = [
        "name",
        "version",
        "description",
        "mcpServers",
        "contextFileName",
        "settings",
    ];
    let version = v["version"].as_str().filter(|v| !v.is_empty())?;
    let starts = serde_json::json!({
        "cosmea": { "command": "cosmea", "args": ["mcp", "--wrapper-version", version] }
    });
    let ours = v.as_object()?.keys().all(|k| known.contains(&k.as_str()))
        && v["name"] == "cosmea"
        && v["mcpServers"] == starts
        && v["contextFileName"] == "GEMINI.md"
        && ["description", "settings"]
            .iter()
            .all(|k| v[*k] == shipped[*k]);
    ours.then(|| version.to_string())
}

/// Whether nobody but this user or root can change `folder` or anything in it (the owner and
/// mode of [`service::safe_path`], which looks at the way to `folder`): only folders and regular
/// files, no link, at most [`TREE_ENTRIES`] of them and [`TREE_DEPTH`] levels.
fn closed_tree(folder: &Path, me: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    let mut todo = vec![(folder.to_path_buf(), 0)];
    let mut found = 1;
    while let Some((at, depth)) = todo.pop() {
        let Ok(m) = std::fs::symlink_metadata(&at) else {
            return false;
        };
        let closed = (m.uid() == me || m.uid() == 0) && m.mode() & 0o022 == 0;
        if !closed || !(m.is_dir() || m.is_file()) || depth > TREE_DEPTH {
            return false;
        }
        if m.is_file() {
            continue;
        }
        let Ok(inside) = std::fs::read_dir(&at) else {
            return false;
        };
        for e in inside {
            found += 1;
            let Ok(e) = e else { return false };
            if found > TREE_ENTRIES {
                return false;
            }
            todo.push((e.path(), depth + 1));
        }
    }
    true
}

/// Whether the plugin `source` of the marketplace in `folder` is a folder inside it: `./`, then
/// only plain names (no `..`), leading there also through links, and nobody but this user or
/// root can change it ([`service::safe_path`]). Not a URL, an object or an absolute path.
fn plugin_inside(folder: &Path, source: &Value, me: u32) -> bool {
    use std::path::Component;
    let Some(rest) = source.as_str().and_then(|s| s.strip_prefix("./")) else {
        return false;
    };
    let relative = Path::new(rest);
    let plain = relative
        .components()
        .all(|c| matches!(c, Component::Normal(_)));
    if rest.is_empty() || !plain {
        return false;
    }
    let (Ok(top), Ok(real)) = (
        std::fs::canonicalize(folder),
        std::fs::canonicalize(folder.join(relative)),
    ) else {
        return false;
    };
    real != top
        && real.starts_with(&top)
        && real.is_dir()
        && [folder.join(relative), real]
            .iter()
            .all(|p| service::safe_path("--wrappers", p, me).is_ok())
}

/// The JSON in `file`, a regular one (a link does not count) of at most [`MANIFEST_MAX`].
fn manifest_in(file: &Path) -> Option<Value> {
    use std::os::unix::fs::OpenOptionsExt;
    let read = || -> std::io::Result<Option<Vec<u8>>> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(file)?;
        if !f.metadata()?.is_file() {
            return Ok(None);
        }
        let mut b = Vec::new();
        f.take(MANIFEST_MAX + 1).read_to_end(&mut b)?;
        Ok((b.len() as u64 <= MANIFEST_MAX).then_some(b))
    };
    let Ok(Some(text)) = read() else {
        return None;
    };
    serde_json::from_slice(&text).ok()
}

/// The sources of the plugins cosmea when the plugin list `file` is called cosmea and holds one;
/// None: it does not.
fn offers_cosmea(file: &Path) -> Option<Vec<Value>> {
    let v = manifest_in(file)?;
    let sources: Vec<Value> = (v["name"] == "cosmea")
        .then(|| v["plugins"].as_array())
        .flatten()?
        .iter()
        .filter(|p| p["name"] == "cosmea")
        .map(|p| p["source"].clone())
        .collect();
    (!sources.is_empty()).then_some(sources)
}

// ---- What is shown -------------------------------------------------------------------------

fn line(out: &mut dyn Write, text: &str) {
    let _ = writeln!(out, "{}", clean(text));
    let _ = out.flush();
}

/// One line for one step. `state`: `done`, `chosen`, `skipped`, `failed`, `would`, or `now`
/// (before a step that prints lines of its own).
fn step(out: &mut dyn Write, state: &str, id: &str, text: &str) {
    debug_assert!(STEPS.contains(&id));
    line(out, &format!("{state:<8} {id:<11} {text}"));
}

fn file_text(out: &mut dyn Write, text: &str) {
    for l in text.lines() {
        line(out, &format!("    {l}"));
    }
}

/// `prompt` until `parse` takes the answer.
fn ask_for<T>(
    ask: &mut dyn Ask,
    out: &mut dyn Write,
    q: Question,
    prompt: &str,
    parse: impl Fn(&str) -> Result<T, String>,
) -> Result<T, NoAnswer> {
    for _ in 0..TRIES {
        match parse(&ask.ask(q, prompt)?) {
            Ok(v) => return Ok(v),
            Err(e) => line(out, &e),
        }
    }
    Err(NoAnswer::Refused(NO_USABLE_ANSWER.into()))
}

// ---- The sign-in ---------------------------------------------------------------------------

/// The server `init` is about, from the options and the files here. Nothing is asked or sent.
enum Known {
    SignedIn(String),
    SignedOut(String),
    /// Signed in to several, none of them named.
    Several(Vec<String>),
    /// No server is named anywhere.
    None,
}

fn known(store: &Store, given: &Given, file: &Path) -> Result<Known, String> {
    let servers = store.load()?.servers;
    let wanted = given
        .server
        .clone()
        .or_else(|| Settings::load(file).ok().and_then(|s| s.server));
    Ok(match wanted {
        Some(s) if servers.contains_key(&s) => Known::SignedIn(s),
        Some(s) => Known::SignedOut(s),
        None => {
            let mut all: Vec<String> = servers.into_keys().collect();
            match all.len() {
                0 => Known::None,
                1 => Known::SignedIn(all.remove(0)),
                _ => Known::Several(all),
            }
        }
    })
}

/// Whether something is at `path`; a link that leads nowhere counts.
fn exists(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot inspect {}: {e}", path.display())),
    }
}

// ---- The teams -----------------------------------------------------------------------------

struct Team {
    id: String,
    title: String,
}

/// Why there is no list of teams.
enum NoList {
    /// The server no longer accepts the token (HTTP 401).
    SignInRefused,
    /// Anything else: a team can still be named.
    Other(String),
}

/// The teams this account sees on the server (`GET /v1/teams`), and how many of them have a
/// name the settings cannot hold. The outer error ends `init` (the server refuses this version
/// of cosmea).
async fn offered(
    store: &Store,
    server: &str,
) -> Result<Result<(Vec<Team>, usize), NoList>, String> {
    let asked = async {
        let (server, entry) = store.pick(Some(server))?;
        Api::new(&server)?
            .get_authed("/v1/teams", &entry.token)
            .await
    };
    let r = match asked.await {
        Ok(r) => r,
        Err(e) => return Ok(Err(NoList::Other(e))),
    };
    if api::is_too_old(&r) {
        return Err(api::explain(&r));
    }
    if r.status == reqwest::StatusCode::UNAUTHORIZED {
        return Ok(Err(NoList::SignInRefused));
    }
    if !r.status.is_success() {
        let why = format!("the server answered {}", r.status);
        return Ok(Err(NoList::Other(why)));
    }
    let Some(all) = r.body["teams"].as_array() else {
        let why = "the server's answer has no list of teams";
        return Ok(Err(NoList::Other(why.into())));
    };
    // The name goes into a file, the title only to the terminal, as plain visible characters.
    let title = |v: &Value| -> String {
        clean(v.as_str().unwrap_or(""))
            .chars()
            .filter(|c| c.is_alphanumeric() || c.is_ascii_graphic() || *c == ' ')
            .take(TITLE_MAX)
            .collect()
    };
    let teams: Vec<Team> = all
        .iter()
        .filter_map(|t| {
            let id = t["team"].as_str().filter(|id| settings::team_ok(id))?;
            Some(Team {
                id: id.to_string(),
                title: title(&t["teamName"]),
            })
        })
        .collect();
    let odd = all.len() - teams.len();
    Ok(Ok((teams, odd)))
}

/// None: the server no longer accepts the sign-in, and nothing was asked.
async fn ask_teams(
    store: &Store,
    server: &str,
    ask: &mut dyn Ask,
    out: &mut dyn Write,
) -> Result<Option<Vec<String>>, String> {
    let listed = match offered(store, server).await? {
        Err(NoList::SignInRefused) => return Ok(None),
        Err(NoList::Other(why)) => {
            line(out, &format!("The teams could not be listed: {why}."));
            None
        }
        Ok((teams, odd)) => {
            if teams.is_empty() {
                line(out, "The server lists no team yet.");
            } else {
                line(out, "Teams on the server:");
            }
            for t in teams.iter().take(TEAMS_SHOWN) {
                if t.title.is_empty() {
                    line(out, &format!("    {}", t.id));
                } else {
                    line(out, &format!("    {}  ({})", t.id, t.title));
                }
            }
            if teams.len() > TEAMS_SHOWN {
                line(out, &format!("    and {} more", teams.len() - TEAMS_SHOWN));
            }
            if odd > 0 {
                line(
                    out,
                    &format!("{odd} more with a name the settings cannot hold."),
                );
            }
            Some(teams)
        }
    };
    let chosen = ask_for(
        ask,
        out,
        Question::Teams,
        "Whose tasks should this computer take? Team names, separated by commas: ",
        |a| teams_of(&words(a)),
    )?;
    if let Some(listed) = listed {
        for t in chosen
            .iter()
            .filter(|t| !listed.iter().any(|l| l.id == **t))
        {
            line(out, &format!("Note: {t} is not in the server's list."));
        }
    }
    Ok(Some(chosen))
}

// ---- The settings file ---------------------------------------------------------------------

/// `text` as a new file. False: something is there already, and it was left alone (the file
/// system decides, so a file made meanwhile is safe too).
pub(crate) fn write_new(path: &Path, text: &str, mode: u32) -> Result<bool, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let failed = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    let mut f = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(failed(e)),
    };
    if let Err(e) = f.write_all(text.as_bytes()).and_then(|()| f.sync_all()) {
        // Made just above: a half of it would stop the runner and every later `init`.
        let _ = std::fs::remove_file(path);
        return Err(failed(e));
    }
    Ok(true)
}

fn suggestion() -> (u32, String) {
    let cores = std::thread::available_parallelism().ok().map(|n| n.get());
    pool::suggested_max(cores, presence::memory().1, pool::PER_WORKER_BYTES)
}

/// The questions about workers. Err: why no file can be written (a text for its step).
async fn questions(
    store: &Store,
    server: &str,
    given: &Given,
    ask: &mut dyn Ask,
    out: &mut dyn Write,
) -> Result<Result<FirstFile, String>, String> {
    let not_written = |why: &str| Ok(Err(format!("not written: {why}")));
    let skip_from = |out: &mut dyn Write, first: usize, why: &str| {
        for id in &STEPS[first..SETTINGS] {
            step(out, "skipped", id, why);
        }
    };
    let workers = match given.workers {
        Some(w) => w,
        None => ask_for(
            ask,
            out,
            Question::Workers,
            "Should this computer offer agent workers? They take tasks from the board and run an agent here, with your own agent sign-in. [y/N] ",
            yes_no,
        )?,
    };
    step(out, "chosen", "workers", if workers { "yes" } else { "no" });
    if !workers {
        skip_from(out, 2, "this computer offers no workers");
        return not_written(
            "only a computer that offers workers needs it (run `cosmea init` again to offer them)",
        );
    }

    line(
        out,
        &format!(
            "Products: {} (Claude Code). Not available as a worker yet: {}.",
            WORKER_PRODUCTS.join(", "),
            OTHER_PRODUCTS.join(", ")
        ),
    );
    let products = match &given.products {
        Some(p) => p.clone(),
        None => ask_for(
            ask,
            out,
            Question::Products,
            "Which products? [claude] ",
            |a| match words(a) {
                w if w.is_empty() => Ok(WORKER_PRODUCTS.map(String::from).to_vec()),
                w => products_of(&w),
            },
        )?,
    };
    step(out, "chosen", "products", &products.join(", "));

    let teams = match &given.teams {
        Some(t) => t.clone(),
        None => match ask_teams(store, server, ask, out).await? {
            Some(t) => t,
            None => {
                let why = format!("{server} no longer accepts this computer's sign-in");
                skip_from(out, 3, &why);
                return not_written(&format!(
                    "{why}: run `cosmea login --server {server}`, then `cosmea init` again"
                ));
            }
        },
    };
    if teams.is_empty() {
        step(out, "skipped", "teams", "none was named");
        skip_from(out, 4, "no team was named");
        return not_written("the runner needs at least one team");
    }
    step(out, "chosen", "teams", &teams.join(", "));

    let types = match &given.types {
        Some(t) => t.clone(),
        None => {
            line(out, &format!("Task types: {}.", TASK_TYPES.join(", ")));
            ask_for(
                ask,
                out,
                Question::Types,
                "Which types should it take (for example: implement, test)? ",
                |a| types_of(&words(a)),
            )?
        }
    };
    if types.is_empty() {
        step(out, "skipped", "types", "none was named");
        skip_from(out, 5, "no task type was named");
        return not_written("the runner needs at least one task type");
    }
    step(out, "chosen", "types", &types.join(", "));

    let pool_max = match given.pool {
        Some(n) => n,
        None => {
            let (n, why) = suggestion();
            line(out, &format!("Suggested pool size: {n} ({why})."));
            ask_for(
                ask,
                out,
                Question::Pool,
                &format!("How many workers may run at once per product? [{n}] "),
                |a| match a.trim() {
                    "" => Ok(n),
                    a => pool_of(a.parse().unwrap_or(0)),
                },
            )?
        }
    };
    step(out, "chosen", "pool", &pool_max.to_string());
    Ok(Ok(FirstFile {
        server: server.to_string(),
        teams,
        products,
        types,
        pool_max,
        // Chosen next ([`repository::choose`]).
        repository: None,
    }))
}

// ---- The command ---------------------------------------------------------------------------

/// `cosmea init`. `store` is called only when the options are fine.
pub async fn command(
    flags: Flags,
    store: impl FnOnce() -> Result<Store, String>,
) -> Result<(), String> {
    let terminal = std::io::stdin().is_terminal();
    check(&flags, terminal)?;
    // As `cosmea login` without `--token-store`.
    let env = std::env::var_os(token_store::ENV_MODE);
    let mode = token_store::mode_choice(None, env.as_deref())?;
    let mut browser = SystemBrowser {
        enabled: !flags.no_browser,
    };
    let store = store()?;
    // Not `service::current_uid`: it makes a file, and a dry run writes nothing.
    let me = || doctor::current_uid().ok_or_else(|| NO_USER.to_string());
    let o = Options {
        flags,
        service: service::surroundings(store.dir.clone(), me),
        store,
        mode,
        terminal,
        path: None,
        home: None,
        exe: None,
        limits: Limits::default(),
    };
    run(
        o,
        &mut Terminal::new(),
        &mut browser,
        &mut std::io::stdout(),
        tokio::time::sleep,
    )
    .await
}

/// Every step. `sleep` is the sign-in's ([`login::login_with`]).
pub async fn run<F, Fut>(
    o: Options,
    ask: &mut dyn Ask,
    browser: &mut dyn Prompt,
    out: &mut dyn Write,
    sleep: F,
) -> Result<(), String>
where
    F: FnMut(Duration) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let given = check(&o.flags, o.terminal)?;
    let places = repository::Places::new(&o.store.dir, o.home.as_deref());
    places.check(&given)?;
    let file = o.store.dir.join(settings::FILE);
    let products = Products {
        given: &given,
        path: (o.path.clone())
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default(),
        home: o.home.clone(),
        // One path for this program, however it was started.
        exe: (o.exe)
            .or_else(|| std::env::current_exe().ok())
            .and_then(|p| std::fs::canonicalize(p).ok()),
        limits: o.limits,
    };
    if o.flags.dry_run {
        // The manager stays here.
        let host = o.service.as_ref().map(|s| &s.host).map_err(String::as_str);
        return dry_run(&o.store, o.mode, &given, &file, &products, host, out);
    }
    let mut nobody = Nobody;
    let ask: &mut dyn Ask = if o.flags.yes { &mut nobody } else { ask };

    let (server, signed_in) = match known(&o.store, &given, &file)? {
        Known::SignedIn(s) => (s, true),
        Known::SignedOut(s) => (s, false),
        Known::Several(all) => {
            line(out, &format!("Signed in to: {}.", all.join(", ")));
            let one = |a: &str| {
                origin(a).and_then(|s| {
                    all.contains(&s)
                        .then_some(s)
                        .ok_or_else(|| "choose one of them".into())
                })
            };
            (
                ask_for(ask, out, Question::Server, "Which server? ", one)?,
                true,
            )
        }
        Known::None => (
            ask_for(
                ask,
                out,
                Question::Server,
                "The board server's address (like https://board.example.com): ",
                origin,
            )?,
            false,
        ),
    };
    if signed_in {
        let text = format!("already signed in to {server}");
        step(out, "skipped", "sign_in", &text);
    } else {
        let text = format!("signing in to {server} (as `cosmea login` does)");
        step(out, "now", "sign_in", &text);
        let name = crate::default_computer_name();
        login::login_with(&server, &name, &o.store, o.mode, browser, out, sleep).await?;
        step(out, "done", "sign_in", &format!("signed in to {server}"));
    }

    let mut repository_fine = true;
    if exists(&file)? {
        for id in &STEPS[1..REPOSITORY] {
            step(out, "skipped", id, "not asked: the settings file exists");
        }
        repository_fine = repository::offer(&given, &places, &file, ask, out)?;
        if let Some(text) = names_another(&file, &server) {
            line(out, &text);
        }
    } else {
        match questions(&o.store, &server, &given, ask, out).await? {
            Err(why) => step(out, "skipped", "settings", &why),
            Ok(mut first) => {
                first.repository = repository::choose(&given, &places, ask, out)?;
                let text = first.text()?;
                // Private, like the credentials.
                if write_new(&file, &text, 0o600)? {
                    let done = format!("wrote {}:", file.display());
                    step(out, "done", "settings", &done);
                    file_text(out, &text);
                    if first.repository.is_some() {
                        line(out, repository::BY_HAND);
                    }
                    line(out, "Start the runner with `cosmea runner run`.");
                } else {
                    step(out, "skipped", "settings", &kept(&file));
                    if let Some(text) = names_another(&file, &server) {
                        line(out, &text);
                    }
                }
            }
        }
    }

    let failed = products.register(ask, out).await?;

    let service_fine = service_step::offer(&o.service, &server, &given, &file, ask, out)?;

    step(out, "now", "doctor", "checking the setup");
    let look = doctor::Options {
        store: o.store,
        server: Some(server),
        config: None,
        path: o.path,
        home: o.home,
    };
    let report = match o.service {
        Ok(s) => doctor::run_for_init(look, s).await,
        Err(_) => doctor::run(look).await,
    };
    let _ = write!(out, "{}", report.text());
    let _ = out.flush();
    let mut wrong = Vec::new();
    if !repository_fine {
        wrong.push("the repository was not added to the settings".into());
    }
    if !failed.is_empty() {
        wrong.push(format!("not registered with: {}", failed.join(", ")));
    }
    if !service_fine {
        wrong.push("the service was not installed".into());
    }
    if report.failures() > 0 {
        let n = report.failures();
        wrong.push(format!("doctor: {n} required check(s) failed"));
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(wrong.join("; "))
    }
}

fn kept(file: &Path) -> String {
    format!(
        "{} exists and was not changed (init only ever adds a repository to it, after a yes: edit the rest by hand)",
        file.display()
    )
}

/// What to say when the settings in `file` can be used and name another server than `server`:
/// the runner goes by the file.
fn names_another(file: &Path, server: &str) -> Option<String> {
    let named = Settings::load(file).ok()?.server?;
    (named != server)
        .then(|| format!("runner.toml names {named}, not {server}; the runner will use {named}"))
}

/// `--dry-run`: every step as it would go, from the options and the files here. It gets nothing
/// it could ask, open a browser or wait with.
fn dry_run(
    store: &Store,
    mode: Mode,
    given: &Given,
    file: &Path,
    products: &Products<'_>,
    host: Result<&service::Host, &str>,
    out: &mut dyn Write,
) -> Result<(), String> {
    let mut would = |id: &str, text: &str| step(out, "would", id, text);
    let place = match mode {
        Mode::File => format!("in {}", store.path().display()),
        Mode::Keychain => format!("in the {}", store.store_name()),
        Mode::Auto => format!(
            "in the {} when it works, else in {}",
            store.store_name(),
            store.path().display()
        ),
    };
    let server = match known(store, given, file)? {
        Known::SignedIn(s) => {
            would("sign_in", &format!("skip this: already signed in to {s}"));
            Some(s)
        }
        Known::SignedOut(s) => {
            would(
                "sign_in",
                &format!("sign in to {s} in the browser and keep the token {place}"),
            );
            Some(s)
        }
        Known::Several(all) => {
            would(
                "sign_in",
                &format!("ask which of these servers is meant: {}", all.join(", ")),
            );
            None
        }
        Known::None => {
            would(
                "sign_in",
                &format!(
                    "ask for the board server, sign in in the browser and keep the token {place}"
                ),
            );
            None
        }
    };
    let places = repository::Places::new(&store.dir, products.home.as_deref());
    if exists(file)? {
        for id in &STEPS[1..REPOSITORY] {
            would(id, "skip this: the settings file exists");
        }
        repository::would(given, &places, file, out);
        if let Some(text) = server.as_deref().and_then(|s| names_another(file, s)) {
            step(out, "would", "settings", &format!("say: {text}"));
        }
    } else if given.workers == Some(false) {
        would("workers", "use: no");
        for id in &STEPS[2..SETTINGS] {
            would(id, "skip this: this computer offers no workers");
        }
        would("settings", "write no file: it is only for workers");
    } else {
        let list = |v: &Option<Vec<String>>, ask: &str| match v {
            Some(v) => format!("use: {}", v.join(", ")),
            None => ask.to_string(),
        };
        would(
            "workers",
            match given.workers {
                Some(_) => "use: yes",
                None => {
                    "ask whether this computer offers workers (no: skip the rest, write no file)"
                }
            },
        );
        would(
            "products",
            &list(
                &given.products,
                "ask which products (claude; codex and gemini are not available as a worker yet)",
            ),
        );
        would(
            "teams",
            &list(&given.teams, "list the server's teams and ask which ones"),
        );
        would("types", &list(&given.types, "ask which task types"));
        let pool = match given.pool {
            Some(n) => format!("use: {n}"),
            None => {
                let (n, why) = suggestion();
                format!("ask how many workers; suggested: {n} ({why})")
            }
        };
        would("pool", &pool);
        would("repository", &repository::would_choose(given, &places));
        let to = format!("write the new file {} (mode 0600)", file.display());
        match (
            server.clone(),
            given.workers,
            &given.products,
            &given.teams,
            &given.types,
            given.pool,
        ) {
            (
                Some(server),
                Some(true),
                Some(products),
                Some(teams),
                Some(types),
                Some(pool_max),
            ) => {
                let and = if given.repository.is_none() && !given.yes {
                    ", with the repository when one is named"
                } else {
                    ""
                };
                would("settings", &format!("{to}{and}:"));
                let first = FirstFile {
                    server,
                    teams: teams.clone(),
                    products: products.clone(),
                    types: types.clone(),
                    pool_max,
                    repository: given.repository.clone(),
                };
                file_text(out, &first.text()?);
            }
            _ => would("settings", &format!("{to} with the answers")),
        }
    }
    products.would(out);
    service_step::would(host, server.as_deref(), given, file, out)?;
    step(out, "would", "doctor", "run `cosmea doctor`");
    line(out, "Dry run: nothing was asked, sent or written.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn this_repositorys_plugin_list_offers_cosmea() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let sources = offers_cosmea(&root.join(MARKETPLACE_FILE));
        assert_eq!(sources, Some(vec![Value::from("./plugins/claude")]));
        assert!(root
            .join("plugins/claude/.claude-plugin/plugin.json")
            .is_file());
    }

    #[test]
    fn this_repositorys_extension_for_gemini_is_the_one_init_accepts() {
        // Its content only: a checkout's modes depend on who made it.
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join(EXTENSION);
        let version = shipped_extension(&source).expect("init would refuse plugins/gemini");
        // A `.DS_Store` Finder left in this checkout fails here too.
        assert_eq!(shipped_tree(&source), Ok(true));
        let v = manifest_in(&source.join(EXTENSION_FILE)).unwrap();
        assert_eq!(v["version"], version.as_str());
    }

    #[test]
    fn a_folder_that_is_too_big_or_too_deep_is_not_closed() {
        use std::os::unix::fs::PermissionsExt;
        let me = doctor::current_uid().unwrap();
        let top = std::env::temp_dir().join(format!("cosmea-tree-{}", std::process::id()));
        let folder = |p: &Path| {
            std::fs::create_dir(p).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        folder(&top);
        let mut deep = top.join("d");
        for _ in 0..TREE_DEPTH {
            folder(&deep);
            deep.push("d");
        }
        assert!(closed_tree(&top, me));
        folder(&deep);
        assert!(!closed_tree(&top, me), "one level more");
        std::fs::remove_dir(&deep).unwrap();
        // The folder itself and the levels count too.
        for n in 1 + TREE_DEPTH..TREE_ENTRIES {
            folder(&top.join(n.to_string()));
        }
        assert!(closed_tree(&top, me));
        folder(&top.join("more"));
        assert!(!closed_tree(&top, me), "one entry more");
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn answers_are_checked_and_never_quoted() {
        for (raw, want) in [
            ("", false),
            ("n", false),
            (" No ", false),
            ("Y", true),
            ("yes", true),
        ] {
            assert_eq!(yes_no(raw), Ok(want), "{raw:?}");
        }
        assert_eq!(words(" a, b  c,,"), v(&["a", "b", "c"]));
        assert_eq!(teams_of(&v(&["a", "b", "a"])), Ok(v(&["a", "b"])));
        assert_eq!(types_of(&v(&["Test", "test"])), Ok(v(&["test"])));
        assert_eq!(products_of(&v(&["codex"])), Err(NOT_A_WORKER_YET.into()));
        assert_eq!((pool_of(1), pool_of(POOL_MAX)), (Ok(1), Ok(POOL_MAX)));
        let odd = "MARKER\u{1b}[2J";
        let many: Vec<String> = (0..=MAX_TEAMS).map(|n| format!("t{n}")).collect();
        for e in [
            yes_no(odd).map(|_| ()),
            teams_of(&v(&[odd])).map(|_| ()),
            teams_of(&many).map(|_| ()),
            types_of(&v(&[odd])).map(|_| ()),
            products_of(&v(&[odd])).map(|_| ()),
            origin("https://u:MARKER@h.example").map(|_| ()),
            pool_of(0).map(|_| ()),
            pool_of(POOL_MAX + 1).map(|_| ()),
        ] {
            let e = e.unwrap_err();
            assert!(!e.contains("MARKER") && clean(&e) == e, "{e:?}");
        }
    }

    #[test]
    fn an_answer_is_one_whole_line() {
        let read = |s: &str| read_answer(&mut s.as_bytes());
        assert_eq!(read("\n"), Ok(Some(String::new())));
        assert_eq!(read("a b\nc\n"), Ok(Some("a b".into())));
        assert_eq!(
            read("yes\r\n"),
            Ok(Some("yes".into())),
            "a carriage return too"
        );
        assert_eq!(read("y\res\n"), Ok(Some("y\res".into())), "only at the end");
        assert_eq!(read(""), Err(INPUT_ENDED.into()));
        assert_eq!(read("yes"), Err(INPUT_ENDED.into()), "not sent with Enter");
        assert_eq!(read("yes\r"), Err(INPUT_ENDED.into()));
        let long = "x".repeat(ANSWER_MAX as usize) + "\nyes\n";
        assert!(read(&long).unwrap_err().contains("too long"));
        let longest = "x".repeat(ANSWER_MAX as usize - 1) + "\n";
        assert_eq!(
            read(&longest).unwrap().map(|a| a.len()),
            Some(longest.len() - 1)
        );
        assert_eq!(read_answer(&mut &b"\xed\x95\n"[..]), Ok(None), "not text");
        // On the terminal too: no question again after these.
        let (answer, shown) = on_terminal(&mut &b"ye"[..]);
        assert_eq!(
            (answer, shown),
            (Err(INPUT_ENDED.into()), "Which? \n".into())
        );
        let (answer, _) = on_terminal(&mut long.as_bytes());
        assert!(answer.unwrap_err().contains("too long"));
    }

    /// The terminal's question with `input` typed: the answer and what was shown.
    fn on_terminal(input: &mut dyn BufRead) -> (Result<String, String>, String) {
        let mut out = Vec::new();
        let answer = ask_line(input, &mut out, "Which? ").map_err(String::from);
        (answer, String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_line_editor_reads_only_when_both_ends_are_terminals() {
        assert!(editor_wanted(true, true, Some("xterm-256color")));
        assert!(editor_wanted(true, true, None), "TERM unset");
        assert!(!editor_wanted(false, true, Some("xterm")), "piped input");
        assert!(
            !editor_wanted(true, false, Some("xterm")),
            "output to a file"
        );
        assert!(!editor_wanted(false, false, None));
        for term in ["dumb", "DUMB", "cons25", "emacs"] {
            assert!(!editor_wanted(true, true, Some(term)), "{term}");
        }
    }

    #[test]
    fn the_editors_results_are_inits() {
        use rustyline::error::{ReadlineError, Signal};
        let line = |s: &str| Edited::Line(Ok(Some(s.into())));
        assert_eq!(edited(Ok("가나 b".into())), line("가나 b"));
        let longest = "x".repeat(ANSWER_MAX as usize - 1);
        assert_eq!(edited(Ok(longest.clone())), line(&longest));
        let long = "x".repeat(ANSWER_MAX as usize);
        assert_eq!(edited(Ok(long)), Edited::Line(Err(ANSWER_TOO_LONG.into())));
        let stopped = Edited::Line(Err(STOPPED.into()));
        assert_eq!(edited(Err(ReadlineError::Interrupted)), stopped);
        assert_eq!(
            edited(Err(ReadlineError::Signal(Signal::Interrupt))),
            stopped
        );
        assert_eq!(
            edited(Err(ReadlineError::Eof)),
            Edited::Line(Err(INPUT_ENDED.into()))
        );
        let io = std::io::Error::other("no tty");
        assert_eq!(edited(Err(ReadlineError::Io(io))), Edited::Unavailable);
        assert_eq!(
            edited(Err(ReadlineError::Signal(Signal::Resize))),
            Edited::Unavailable
        );
    }

    /// The prompt the editor was shown, and what it then answers, in turn.
    fn editor(
        answers: Vec<Edited>,
    ) -> (
        impl FnMut(&str) -> Edited,
        std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    ) {
        let shown = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (seen, mut answers) = (shown.clone(), answers.into_iter());
        let edit = move |p: &str| {
            seen.borrow_mut().push(p.to_string());
            answers.next().expect("asked once too often")
        };
        (edit, shown)
    }

    #[test]
    fn the_editor_shows_the_last_line_of_the_prompt_and_asks_again() {
        let (mut edit, shown) = editor(vec![
            Edited::Line(Ok(Some("a\u{1b}[Db".into()))),
            Edited::Line(Ok(Some("aXb".into()))),
        ]);
        let (mut out, mut editing) = (Vec::new(), true);
        let mut plain = || -> Result<Option<String>, String> { panic!("the plain reader read") };
        let prompt = "Teams:\n  1. one\nWhich? ";
        let answer =
            ask_edited(&mut out, prompt, &mut editing, &mut edit, &mut plain).map_err(String::from);
        assert_eq!(answer, Ok("aXb".into()));
        assert!(editing);
        assert_eq!(*shown.borrow(), ["Which? ", "Which? "]);
        let out = String::from_utf8(out).unwrap();
        assert_eq!(
            out,
            format!("Teams:\n  1. one\n{EDITED_CONTROL_CHAR}\nTeams:\n  1. one\n")
        );
    }

    /// The line editor takes arrow keys: its re-ask hint does not say they do not work, and
    /// the last word after every try held such a character says the same.
    #[test]
    fn the_editors_hint_does_not_blame_arrow_keys() {
        assert!(!EDITED_CONTROL_CHAR.contains("arrow") && !NO_EDITED_ANSWER.contains("arrow"));
        let (mut edit, shown) = editor(
            (0..TRIES)
                .map(|_| Edited::Line(Ok(Some("a\u{7}b".into()))))
                .collect(),
        );
        let (mut out, mut editing) = (Vec::new(), true);
        let mut plain = || -> Result<Option<String>, String> { panic!("the plain reader read") };
        let answer = ask_edited(&mut out, "Which? ", &mut editing, &mut edit, &mut plain)
            .map_err(String::from);
        assert_eq!(answer, Err(NO_EDITED_ANSWER.into()));
        assert_eq!(shown.borrow().len(), TRIES);
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.matches(EDITED_CONTROL_CHAR).count(), TRIES - 1, "{out}");
        assert!(!out.contains(CONTROL_CHARS), "{out}");
    }

    /// When the editor gives way to the plain reader mid-question, the plain reader's lines get
    /// the plain reader's hint.
    #[test]
    fn after_the_editor_gives_way_the_plain_hint_returns() {
        let (mut edit, _) = editor(vec![
            Edited::Line(Ok(Some("a\u{7}b".into()))),
            Edited::Unavailable,
        ]);
        let (mut out, mut editing) = (Vec::new(), true);
        let mut input: &[u8] = b"a\x1b[Db\nok\n";
        let mut plain = || read_answer(&mut input);
        let answer = ask_edited(&mut out, "Which? ", &mut editing, &mut edit, &mut plain)
            .map_err(String::from);
        assert_eq!(answer, Ok("ok".into()));
        let out = String::from_utf8(out).unwrap();
        assert_eq!(
            out,
            format!("{EDITED_CONTROL_CHAR}\nWhich? {CONTROL_CHARS}\nWhich? ")
        );
    }

    #[test]
    fn the_editors_stop_and_end_reach_init() {
        for (result, want) in [
            (STOPPED, STOPPED),
            (INPUT_ENDED, INPUT_ENDED),
            (ANSWER_TOO_LONG, ANSWER_TOO_LONG),
        ] {
            let (mut edit, _) = editor(vec![Edited::Line(Err(result.into()))]);
            let (mut out, mut editing) = (Vec::new(), true);
            let mut plain =
                || -> Result<Option<String>, String> { panic!("the plain reader read") };
            let answer = ask_edited(&mut out, "Which? ", &mut editing, &mut edit, &mut plain)
                .map_err(String::from);
            assert_eq!(answer, Err(want.into()));
            assert_eq!(
                String::from_utf8(out).unwrap(),
                "\n",
                "the message on a line of its own"
            );
        }
    }

    #[test]
    fn without_the_editor_the_plain_reader_answers_with_the_same_prompt() {
        let (mut edit, shown) = editor(vec![Edited::Unavailable]);
        let (mut out, mut editing) = (Vec::new(), true);
        let mut input: &[u8] = b"\xed\x95\nyes\n";
        let mut plain = || read_answer(&mut input);
        let answer = ask_edited(&mut out, "A\nWhich? ", &mut editing, &mut edit, &mut plain)
            .map_err(String::from);
        assert_eq!(answer, Ok("yes".into()));
        assert!(!editing, "the plain reader takes over for later questions");
        assert_eq!(shown.borrow().len(), 1, "the editor was tried once");
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out, format!("A\nWhich? {NOT_TEXT}\nA\nWhich? "));
    }

    #[test]
    fn an_answer_that_is_not_text_is_asked_again() {
        // The first half of a Korean letter, as a terminal leaves it when the other half is
        // erased.
        let (answer, shown) = on_terminal(&mut &b"\xed\x95\nclaude\n"[..]);
        assert_eq!(answer, Ok("claude".into()));
        assert_eq!(shown, format!("Which? {NOT_TEXT}\nWhich? "));
        assert_eq!(shown.matches(NOT_TEXT).count(), 1);

        let (answer, shown) = on_terminal(&mut &b"\xff\n\xed\x95\r\nclau\xc3de\nclaude\n"[..]);
        assert_eq!(answer, Err(NO_TEXT_ANSWER.into()));
        assert!(NO_TEXT_ANSWER.contains("not UTF-8 text"));
        assert_eq!(shown.matches("Which? ").count(), TRIES, "{shown}");
        assert_eq!(shown.matches(NOT_TEXT).count(), TRIES - 1, "{shown}");
    }

    #[test]
    fn an_answer_with_control_characters_is_asked_again() {
        // The left arrow pressed to fix a letter: the line is read as typed.
        let (answer, shown) = on_terminal(&mut &b"tea\x1b[Dm-a\nteam-a\n"[..]);
        assert_eq!(answer, Ok("team-a".into()));
        assert_eq!(shown, format!("Which? {CONTROL_CHARS}\nWhich? "));
        assert_eq!(shown.matches(CONTROL_CHARS).count(), 1);
        assert!(CONTROL_CHARS.contains("arrow keys") && CONTROL_CHARS.contains("Ctrl-U"));

        // Up arrow, a bare ESC, a carriage return inside, a DEL from another Backspace setting.
        let (answer, shown) = on_terminal(&mut &b"\x1b[A\n3\x1b\r\nye\rs\n2\x7f\n3\n"[..]);
        assert_eq!(answer, Err(NO_CONTROL_FREE_ANSWER.into()));
        assert_eq!(shown.matches("Which? ").count(), TRIES, "{shown}");
        assert_eq!(shown.matches(CONTROL_CHARS).count(), TRIES - 1, "{shown}");
        assert!(!shown.contains(NOT_TEXT), "{shown}");

        // Both kinds share the tries; each is named when it happens.
        let (answer, shown) = on_terminal(&mut &b"\xed\x95\nclau\x1b[Dde\nclaude\n"[..]);
        assert_eq!(answer, Ok("claude".into()));
        assert_eq!(
            shown,
            format!("Which? {NOT_TEXT}\nWhich? {CONTROL_CHARS}\nWhich? ")
        );
        let (answer, _) = on_terminal(&mut &b"\x1b[D\n\xff\n\x1b[C\nclaude\n"[..]);
        assert_eq!(answer, Err(NO_PLAIN_ANSWER.into()));
        let (answer, _) = on_terminal(&mut &b"\x1b[D\n\x1b[C\n\xff\nclaude\n"[..]);
        assert_eq!(
            answer,
            Err(NO_PLAIN_ANSWER.into()),
            "the last one decides nothing"
        );

        // Plain Enter (the default) and a tab stay answers: every answer is trimmed or split.
        assert_eq!(
            on_terminal(&mut &b"\n"[..]),
            (Ok(String::new()), "Which? ".into())
        );
        assert_eq!(
            on_terminal(&mut &b"implement\ttest\r\n"[..]),
            (Ok("implement\ttest".into()), "Which? ".into())
        );
        assert_eq!(
            types_of(&words("implement\ttest")),
            Ok(v(&["implement", "test"]))
        );
        assert_eq!(yes_no("\ty\t"), Ok(true));
    }

    /// A reader that fails once with the error, then reads the bytes.
    struct Fails(Option<std::io::Error>, &'static [u8]);

    impl Read for Fails {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.0.take() {
                Some(e) => Err(e),
                None => self.1.read(buf),
            }
        }
    }

    #[test]
    fn a_failed_read_is_named() {
        use std::io::{BufReader, Error, ErrorKind};
        let fails = |e: Error| on_terminal(&mut BufReader::new(Fails(Some(e), b"yes\n")));

        let (answer, shown) = fails(ErrorKind::WouldBlock.into());
        assert_eq!(
            answer,
            Err("the answer could not be read: operation would block".into())
        );
        assert_eq!(
            shown, "Which? \n",
            "asked once, the error on a line of its own"
        );
        let (answer, _) = fails(Error::from_raw_os_error(libc::EAGAIN));
        let e = answer.unwrap_err();
        assert!(
            e.starts_with("the answer could not be read: operation would block: ")
                && e.contains("os error"),
            "{e}"
        );
        // An interrupted read is read again.
        assert_eq!(fails(ErrorKind::Interrupted.into()).0, Ok("yes".into()));
    }

    #[test]
    fn a_file_that_is_there_is_never_opened_for_writing() {
        let dir = std::env::temp_dir().join(format!("cosmea-init-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let (f, link) = (dir.join("runner.toml"), dir.join("link"));
        assert_eq!(write_new(&f, "one", 0o600), Ok(true));
        assert_eq!(write_new(&f, "two", 0o600), Ok(false));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "one");
        // A link that leads nowhere: its target is not made.
        std::os::unix::fs::symlink(dir.join("target"), &link).unwrap();
        assert_eq!(exists(&link), Ok(true));
        assert_eq!(write_new(&link, "two", 0o600), Ok(false));
        assert!(!dir.join("target").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
