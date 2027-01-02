//! The step `repository`: a folder the workers may work in (Enter: none). It goes into the
//! first settings file, or, after a yes of its own, at the end of the one that is there.
//!
//! Every answer is checked by the settings loader's own functions, and a refusal is shown in
//! their words. Nothing else of an existing file changes: [`add`] writes the old bytes and the
//! entry into a new file beside it and puts that in its place, and only when the file is still
//! the one that was read.

use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use super::{
    ask_for, clean, doctor, file_text, kept, line, step, write_new, yes_no, Ask, Flags, Given,
    NoAnswer, Question, NO_USER, TRIES,
};
use crate::runner::brief;
use crate::runner::matching::normalize_repository;
use crate::runner::profile::{check_command, MAX_COMMANDS};
use crate::runner::settings::{self, Repo, RepoEntry, Settings};

const ID: &str = "repository";
const FOLDER: &str =
    "A repository folder the workers may work in (its absolute path; Enter: none)? ";
const COMMANDS: &str = "Commands a worker may run in it, like `cargo test`, one per line. Without one it can change files and run nothing.";
pub const NO_CHECKOUT: &str = "that is not a git checkout (a folder that holds .git)";
const NOT_SHOWN: &str = "it holds characters that cannot be shown";
const GOES_UP: &str = "the path must not contain `..`";
const OWN_FOLDER: &str = "that is in cosmea's own settings folder, which is not for workers";
const HOME: &str = "that is your home folder or a folder above it";
const HOME_NOT_TAKEN: &str = "the home folder was not confirmed";
const REPEATED: &str = "that command is in the list already";
const WORKERS_OFF: &str = "its settings have workers turned off, so a repository would have no effect (set `workers = true` in it first)";
const NAME_TAKEN: &str = "the settings already have a repository with that name";
const NO_WORKERS: &str = "this computer offers no workers";
const NONE_NAMED: &str = "none was named";
const NOT_GIVEN: &str = "--repository was not given";
/// The runner loads its settings once, when it starts; installing the service again restarts it.
pub const RESTART: &str = "A running runner reads the settings again only when it is restarted: stop it and run `cosmea runner run` again, or, for the service, run `cosmea runner service install` again with the options it was installed with.";
/// What `init` does not ask about an entry it wrote.
pub const BY_HAND: &str = "init does not ask for `read` and `network`: a command whose tools are in your home folder (like `~/.cargo`) needs `read` in that entry, and one that downloads something needs `network`. Add them by hand (client/README.md, \"The runner\").";

// ---- Folders that are not for workers ------------------------------------------------------

/// Cosmea's settings folder, which no repository may be in, and the user's home folder, which is
/// one only after a yes of its own.
pub(super) struct Places {
    settings: PathBuf,
    home: Option<PathBuf>,
}

/// A folder, however its path is written.
fn folder_id(p: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

/// Whether `inner` is `outer` or below it, links followed.
fn inside(inner: &Path, outer: &Path) -> bool {
    let Some(outer) = folder_id(outer) else {
        return false;
    };
    std::fs::canonicalize(inner)
        .is_ok_and(|p| p.ancestors().any(|above| folder_id(above) == Some(outer)))
}

impl Places {
    /// `home` None: this process's.
    pub(super) fn new(settings: &Path, home: Option<&Path>) -> Places {
        Places {
            settings: settings.to_path_buf(),
            home: home
                .map(Path::to_path_buf)
                .or_else(|| std::env::var_os("HOME").map(PathBuf::from)),
        }
    }

    fn allow(&self, path: &Path) -> Result<(), String> {
        if inside(path, &self.settings) {
            return Err(OWN_FOLDER.into());
        }
        Ok(())
    }

    /// Whether `path` is the home folder or holds it.
    fn is_home(&self, path: &Path) -> bool {
        self.home.as_deref().is_some_and(|home| inside(home, path))
    }

    /// The folder the options name. Nothing was asked, sent or written yet.
    pub(super) fn check(&self, given: &Given) -> Result<(), String> {
        let Some(e) = &given.repository else {
            return Ok(());
        };
        self.allow(&e.path)
            .map_err(|e| format!("--repository: {e}"))?;
        if given.yes && self.is_home(&e.path) {
            return Err(format!(
                "--repository: {HOME}; that needs a yes at a terminal, without --yes"
            ));
        }
        Ok(())
    }

    /// Whether `path` may be used: the home folder only after a yes of its own.
    fn confirm(&self, path: &Path, ask: &mut dyn Ask, out: &mut dyn Write) -> Result<bool, String> {
        if !self.is_home(path) {
            return Ok(true);
        }
        line(
            out,
            &format!("Warning: {HOME}. A worker gets a copy of every file committed there."),
        );
        let prompt = "Let workers work in it anyway? [y/N] ";
        Ok(ask_for(ask, out, Question::RepositoryHome, prompt, yes_no)?)
    }
}

// ---- One answer each -----------------------------------------------------------------------

/// `s` has no control, invisible or reordering character: what is shown before a yes is all
/// there is.
fn shown_whole(s: &str) -> Result<(), String> {
    if brief::strip_format(&doctor::visible(s)) != s || s.chars().any(brief::invisible) {
        return Err(NOT_SHOWN.into());
    }
    Ok(())
}

fn path_of(raw: &str) -> Result<PathBuf, String> {
    let p = Path::new(raw);
    settings::repository_path_ok(p).map_err(|e| format!("the path {e}"))?;
    shown_whole(raw)?;
    // Not taken away: behind a link it leads somewhere else than it seems to.
    if p.components().any(|c| c == Component::ParentDir) {
        return Err(GOES_UP.into());
    }
    if !settings::is_available(p) {
        return Err(NO_CHECKOUT.into());
    }
    // Without a slash at the end.
    Ok(p.components().collect())
}

fn name_of(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    settings::repository_ok(name)?;
    shown_whole(name)?;
    Ok(name.to_string())
}

fn command_of(raw: &str) -> Result<String, String> {
    Ok(check_command(raw)?.join(" "))
}

/// The folder's name, when a repository may be called so.
fn folder_name(path: &Path) -> Option<String> {
    name_of(path.file_name()?.to_str()?).ok()
}

fn name_taken(name: &str, there: &[Repo]) -> bool {
    // As tasks are matched with the settings.
    let key = normalize_repository(name);
    there
        .iter()
        .any(|r| r.names.iter().any(|n| normalize_repository(n) == key))
}

/// The entry for the same folder, however its path is written.
fn same_folder<'a>(path: &Path, there: &'a [Repo]) -> Option<&'a Repo> {
    let wanted = folder_id(path);
    there
        .iter()
        .find(|r| r.path == path || (wanted.is_some() && folder_id(&r.path) == wanted))
}

fn folder_taken(r: &Repo) -> String {
    format!(
        "the settings already have that folder, as {}",
        r.names.join(", ")
    )
}

/// The entry the options name. Looks at the folder, asks and writes nothing.
pub(super) fn from_flags(f: &Flags) -> Result<Option<RepoEntry>, String> {
    let Some(path) = &f.repository else {
        let alone = match (&f.repository_name, f.commands.is_empty()) {
            (Some(_), _) => "--repository-name",
            (None, false) => "--command",
            (None, true) => return Ok(None),
        };
        return Err(format!("{alone}: only with --repository"));
    };
    if f.workers == Some(false) {
        return Err("--repository: only with `--workers yes`".into());
    }
    let path = path
        .to_str()
        .ok_or_else(|| NOT_SHOWN.to_string())
        .and_then(path_of)
        .map_err(|e| format!("--repository: {e}"))?;
    let name = match &f.repository_name {
        Some(n) => name_of(n).map_err(|e| format!("--repository-name: {e}"))?,
        None => folder_name(&path).ok_or(
            "--repository: the folder's name cannot be the repository's name; add --repository-name",
        )?,
    };
    let mut commands = Vec::new();
    for c in &f.commands {
        let c = command_of(c).map_err(|e| format!("--command: {e}"))?;
        if !commands.contains(&c) {
            commands.push(c);
        }
    }
    let entry = RepoEntry {
        name,
        path,
        commands,
    };
    // How many commands there may be.
    entry.check()?;
    Ok(Some(entry))
}

fn no_more_commands(kept: &[String]) -> String {
    let kept = match kept {
        [] => "none".to_string(),
        some => some.join(", "),
    };
    format!("{TRIES} refused commands in a row: no more are asked for. Commands kept: {kept}. Add more later by editing the settings file.")
}

/// The questions. `there`: the repositories the settings have already. None: no folder.
pub(super) fn questions(
    there: &[Repo],
    places: &Places,
    ask: &mut dyn Ask,
    out: &mut dyn Write,
) -> Result<Option<RepoEntry>, String> {
    let folder = ask_for(ask, out, Question::Repository, FOLDER, |a| match a.trim() {
        "" => Ok(None),
        a => {
            let p = path_of(a)?;
            places.allow(&p)?;
            match same_folder(&p, there) {
                Some(r) => Err(folder_taken(r)),
                None => Ok(Some(p)),
            }
        }
    })?;
    let Some(path) = folder else {
        return Ok(None);
    };
    if !places.confirm(&path, ask, out)? {
        return Ok(None);
    }
    let default = folder_name(&path).filter(|n| !name_taken(n, there));
    let prompt = match &default {
        Some(d) => format!("Its name, as tasks call it? [{d}] "),
        None => "Its name, as tasks call it? ".to_string(),
    };
    let name = ask_for(ask, out, Question::RepositoryName, &prompt, |a| {
        let name = match (a.trim(), &default) {
            ("", Some(d)) => d.clone(),
            (a, _) => name_of(a)?,
        };
        if name_taken(&name, there) {
            return Err(NAME_TAKEN.into());
        }
        Ok(name)
    })?;
    line(out, COMMANDS);
    let mut commands = Vec::new();
    while commands.len() < MAX_COMMANDS {
        let command = ask_for(
            ask,
            out,
            Question::RepositoryCommand,
            "A command (Enter: no more)? ",
            |a| match a.trim() {
                "" => Ok(None),
                a => command_of(a).map(Some),
            },
        );
        match command {
            Ok(Some(c)) if commands.contains(&c) => line(out, REPEATED),
            Ok(Some(c)) => commands.push(c),
            Ok(None) => break,
            // The answers before this one are not lost over a command, which can be added later.
            Err(NoAnswer::Refused(_)) => {
                line(out, &no_more_commands(&commands));
                break;
            }
            Err(NoAnswer::Stopped(why)) => return Err(why),
        }
    }
    Ok(Some(RepoEntry {
        name,
        path,
        commands,
    }))
}

// ---- The first file ------------------------------------------------------------------------

/// The step while the first file's choices are made.
pub(super) fn choose(
    given: &Given,
    places: &Places,
    ask: &mut dyn Ask,
    out: &mut dyn Write,
) -> Result<Option<RepoEntry>, String> {
    let entry = match &given.repository {
        Some(e) if places.confirm(&e.path, ask, out)? => Some(e.clone()),
        Some(_) => {
            step(out, "skipped", ID, HOME_NOT_TAKEN);
            return Ok(None);
        }
        None if given.yes => None,
        None => questions(&[], places, ask, out)?,
    };
    match &entry {
        Some(e) => step(out, "chosen", ID, &described(e)),
        None if given.yes => step(out, "skipped", ID, NOT_GIVEN),
        None => step(out, "skipped", ID, NONE_NAMED),
    }
    Ok(entry)
}

fn described(e: &RepoEntry) -> String {
    format!("{} ({})", e.name, e.path.display())
}

fn would_use(e: &RepoEntry, places: &Places) -> String {
    let first = if places.is_home(&e.path) {
        format!("ask first ({HOME}), then ")
    } else {
        String::new()
    };
    format!("{first}use: {}", described(e))
}

/// `--dry-run` without a settings file.
pub(super) fn would_choose(given: &Given, places: &Places) -> String {
    match &given.repository {
        Some(e) => would_use(e, places),
        None if given.yes => format!("skip this: {NOT_GIVEN}"),
        None => "ask for a repository folder, its name and the commands a worker may run".into(),
    }
}

// ---- The file that is there ----------------------------------------------------------------

/// What tells one state of a file from another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    file: (u64, u64),
    mode: u32,
    owner: (u32, u32),
    size: u64,
    times: (i64, i64, i64, i64),
}

fn stamp(file: &Path) -> Result<Stamp, String> {
    let m = std::fs::symlink_metadata(file)
        .map_err(|e| format!("cannot inspect {}: {e}", file.display()))?;
    if !m.file_type().is_file() {
        return Err(format!(
            "{} is a symbolic link or not a plain file",
            file.display()
        ));
    }
    // A new file takes this name only: the other one would keep the old settings.
    if m.nlink() > 1 {
        return Err(format!(
            "{} has another name too (a hard link)",
            file.display()
        ));
    }
    Ok(Stamp {
        file: (m.dev(), m.ino()),
        mode: m.mode() & 0o7777,
        owner: (m.uid(), m.gid()),
        size: m.size(),
        times: (m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()),
    })
}

/// A settings file an entry may be added to, as it was read.
struct Found {
    stamp: Stamp,
    text: String,
    settings: Settings,
}

fn read(file: &Path) -> Result<Found, String> {
    let p = file.display();
    let stamp = stamp(file)?;
    if stamp.owner.0 != doctor::current_uid().ok_or(NO_USER)? {
        return Err(format!("{p} belongs to another user"));
    }
    // Its message can quote the file; doctor's does not.
    let unusable = |_| format!("{p} cannot be used as it is (`cosmea doctor` says why)");
    Settings::load(file).map_err(unusable)?;
    if stamp.mode & 0o200 == 0 {
        return Err(format!("{p} is read-only"));
    }
    let text = std::fs::read_to_string(file).map_err(|e| format!("cannot read {p}: {e}"))?;
    let settings = Settings::parse(&text).map_err(unusable)?;
    Ok(Found {
        stamp,
        text,
        settings,
    })
}

/// What to put at the end of the file. None: this folder is there under this name.
fn addition(e: &RepoEntry, found: &Found) -> Result<Option<String>, String> {
    if !found.settings.workers.enabled {
        return Err(WORKERS_OFF.into());
    }
    let there = &found.settings.repositories;
    if let Some(r) = same_folder(&e.path, there) {
        return if name_taken(&e.name, std::slice::from_ref(r)) {
            Ok(None)
        } else {
            Err(folder_taken(r))
        };
    }
    if name_taken(&e.name, there) {
        return Err(NAME_TAKEN.into());
    }
    e.added_to(&found.text).map(Some)
}

/// Put `added` at the end of `file`, which must still be the one that was read.
fn add(file: &Path, found: &Found, added: &str) -> Result<(), String> {
    let p = file.display();
    let id = crate::runner::worker::random_hex(8)?;
    let tmp = file.with_file_name(format!(".{}.{id}.tmp", settings::FILE));
    if !write_new(&tmp, &format!("{}{added}", found.text), 0o600)? {
        return Err(format!("{} is there already", tmp.display()));
    }
    let placed = (|| {
        let failed = |e: std::io::Error| format!("cannot write {p}: {e}");
        let mut mode = found.stamp.mode & 0o777;
        // The group's rights are for the group the file had.
        if std::os::unix::fs::chown(&tmp, None, Some(found.stamp.owner.1)).is_err() {
            mode &= 0o707;
        }
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode)).map_err(failed)?;
        let same = std::fs::read(file).is_ok_and(|b| b == found.text.as_bytes())
            && stamp(file).is_ok_and(|s| s == found.stamp);
        if !same {
            return Err(format!(
                "{p} was changed meanwhile; run `cosmea init` again"
            ));
        }
        std::fs::rename(&tmp, file).map_err(failed)
    })();
    if placed.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return placed;
    }
    // The rename itself reaches the disk with the folder.
    if let Some(Ok(d)) = file.parent().map(std::fs::File::open) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// The steps `repository` and `settings` when there is a settings file. False: a repository was
/// wanted and could not be added.
pub(super) fn offer(
    given: &Given,
    places: &Places,
    file: &Path,
    ask: &mut dyn Ask,
    out: &mut dyn Write,
) -> Result<bool, String> {
    let skip = |out: &mut dyn Write, why: &str| {
        step(out, "skipped", ID, why);
        step(out, "skipped", "settings", &kept(file));
        Ok(true)
    };
    let failed = |out: &mut dyn Write, why: &str| {
        let text = format!("nothing was added to {}: {why}", file.display());
        step(out, "failed", "settings", &text);
        Ok(false)
    };
    if given.workers == Some(false) {
        return skip(out, NO_WORKERS);
    }
    if let (None, true) = (&given.repository, given.yes) {
        return skip(out, NOT_GIVEN);
    }
    let found = match (read(file), &given.repository) {
        (Ok(f), _) => f,
        (Err(why), None) => return skip(out, &why),
        (Err(why), Some(e)) => {
            step(out, "chosen", ID, &described(e));
            return failed(out, &why);
        }
    };
    let entry = match &given.repository {
        Some(e) => e.clone(),
        None if !found.settings.workers.enabled => {
            return skip(out, "the settings offer no workers")
        }
        None => match questions(&found.settings.repositories, places, ask, out)? {
            Some(e) => e,
            None => return skip(out, NONE_NAMED),
        },
    };
    step(out, "chosen", ID, &described(&entry));
    let added = match addition(&entry, &found) {
        Ok(Some(a)) => a,
        Ok(None) => {
            step(out, "skipped", "settings", &already(file));
            return Ok(true);
        }
        Err(why) => return failed(out, &why),
    };
    // A folder that was typed is confirmed already.
    if given.repository.is_some() && !places.confirm(&entry.path, ask, out)? {
        return skip(out, HOME_NOT_TAKEN);
    }
    let p = file.display();
    line(
        out,
        &format!("To be added at the end of {p} (nothing else in it changes):"),
    );
    file_text(out, added.trim_start());
    if !given.yes {
        let prompt = clean(&format!("Add this to {p}? [y/N] "));
        if !ask_for(ask, out, Question::RepositoryAdd, &prompt, yes_no)? {
            step(out, "skipped", "settings", &kept(file));
            return Ok(true);
        }
    }
    if let Err(why) = add(file, &found, &added) {
        return failed(out, &why);
    }
    let text = format!("added the repository {} to {p}", entry.name);
    step(out, "done", "settings", &text);
    line(out, BY_HAND);
    line(out, RESTART);
    Ok(true)
}

fn already(file: &Path) -> String {
    format!(
        "{} has that folder under that name already and was not changed (edit its entry by hand)",
        file.display()
    )
}

/// `--dry-run` with a settings file: what [`offer`] would do.
pub(super) fn would(given: &Given, places: &Places, file: &Path, out: &mut dyn Write) {
    let p = file.display();
    let (what, then) = match (&given.repository, read(file)) {
        _ if given.workers == Some(false) => (format!("skip this: {NO_WORKERS}"), None),
        (None, _) if given.yes => (format!("skip this: {NOT_GIVEN}"), None),
        (None, Err(why)) => (format!("skip this: {why}"), None),
        (None, Ok(f)) if !f.settings.workers.enabled => {
            ("skip this: the settings offer no workers".into(), None)
        }
        (None, Ok(_)) => (
            "ask for a repository folder to add".into(),
            Some(Err(format!(
                "leave {p} as it is, or add that repository at its end after a yes"
            ))),
        ),
        (Some(e), found) => (
            would_use(e, places),
            Some(match found.and_then(|f| addition(e, &f)) {
                Ok(Some(a)) => Ok(a),
                Ok(None) => Err(format!("leave this: {}", already(file))),
                Err(why) => Err(format!("add nothing to {p}: {why}")),
            }),
        ),
    };
    step(out, "would", ID, &what);
    match then {
        None => step(out, "would", "settings", &format!("leave {p} as it is")),
        Some(Err(text)) => step(out, "would", "settings", &text),
        Some(Ok(added)) => {
            let after = if given.yes { "" } else { "after a yes, " };
            let text = format!("{after}add this at the end of {p}, which exists:");
            step(out, "would", "settings", &text);
            file_text(out, added.trim_start());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A private folder with a settings file in it, removed at the end.
    struct Place(PathBuf);

    const OLD: &str = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"test\"]";

    impl Place {
        fn new(mode: u32) -> Place {
            let id = uuid::Uuid::new_v4().simple();
            let p = Place(std::env::temp_dir().join(format!("cosmea-repo-{id}")));
            std::fs::create_dir(&p.0).unwrap();
            let only_me = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(&p.0, only_me).unwrap();
            std::fs::write(p.file(), OLD).unwrap();
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(p.file(), mode).unwrap();
            p
        }

        fn file(&self) -> PathBuf {
            self.0.join(settings::FILE)
        }

        fn names(&self) -> Vec<String> {
            let all = std::fs::read_dir(&self.0).unwrap();
            all.map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect()
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_old_bytes_and_the_permissions_stay() {
        for mode in [0o600, 0o640, 0o644] {
            let p = Place::new(mode);
            let found = read(&p.file()).unwrap();
            add(&p.file(), &found, "\n# more\n").unwrap();
            let now = std::fs::read_to_string(p.file()).unwrap();
            assert_eq!(now, format!("{OLD}\n# more\n"));
            assert_eq!(stamp(&p.file()).unwrap().mode, mode);
            assert_eq!(p.names(), [settings::FILE]);
        }
    }

    #[test]
    fn a_file_that_changed_since_it_was_read_is_left_alone() {
        type Change = fn(&Path);
        let changes: [Change; 3] = [
            |f| std::fs::write(f, "# other\n").unwrap(),
            // The same bytes in another file.
            |f| {
                let other = f.with_file_name("other");
                std::fs::copy(f, &other).unwrap();
                std::fs::rename(&other, f).unwrap();
            },
            |f| {
                let other = f.with_file_name("other");
                std::fs::rename(f, &other).unwrap();
                std::os::unix::fs::symlink(&other, f).unwrap();
            },
        ];
        for change in changes {
            let p = Place::new(0o600);
            let found = read(&p.file()).unwrap();
            change(&p.file());
            let before = (std::fs::read(p.file()).unwrap(), p.names());
            let why = add(&p.file(), &found, "\n# more\n").unwrap_err();
            assert!(why.contains("was changed meanwhile"), "{why}");
            assert_eq!(before, (std::fs::read(p.file()).unwrap(), p.names()));
        }
    }

    #[test]
    fn a_read_only_file_and_one_others_can_write_are_refused() {
        for (mode, want) in [(0o400, "read-only"), (0o620, "cannot be used")] {
            let p = Place::new(mode);
            let why = read(&p.file()).err().unwrap();
            assert!(why.contains(want), "{why}");
        }
    }
}
