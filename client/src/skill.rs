//! Stage M5j2: the Cosmea skill inside the program, and its copy for Codex.
//!
//! `cosmea init` writes the copy into `~/.agents/skills/cosmea/`, the one folder of another
//! product it writes itself (Codex has no command for it; the plugin that would bring the skill
//! has not been seen to load, stage M5h design notes, not in this repository). The rules:
//!
//! - Only the folder `cosmea` is written, and only the names of [`FILES`] and [`MARKER`] in it.
//! - A folder without the marker, with anything cosmea did not write, or reached through a link
//!   is left alone. So is everything when `.agents`, `.agents/skills` or the folder itself
//!   belongs to somebody else or can be written by group or others.
//! - No file is written through a link: every file is a new one, made after the old name was
//!   taken away.

use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use crate::doctor;
use crate::init::write_new;

/// The skill's files: the path below the skill's folder, and the text.
pub const FILES: [(&str, &str); 4] = [
    ("SKILL.md", include_str!("../../skill/cosmea/SKILL.md")),
    (
        "references/posting-tasks.md",
        include_str!("../../skill/cosmea/references/posting-tasks.md"),
    ),
    (
        "references/questions-and-approvals.md",
        include_str!("../../skill/cosmea/references/questions-and-approvals.md"),
    ),
    (
        "references/reviewing-results.md",
        include_str!("../../skill/cosmea/references/reviewing-results.md"),
    ),
];

/// The one folder below the skill's.
const REFERENCES: &str = "references";

/// The file that says that cosmea made the folder. It holds the program's version.
pub const MARKER: &str = ".cosmea-skill";

const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\n");

/// Where the copy goes.
pub fn folder(home: &Path) -> PathBuf {
    home.join(".agents").join("skills").join("cosmea")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Copied {
    /// Every file is there as it should be.
    Same,
    Written,
    /// Nothing was changed; why.
    LeftAlone(String),
}

/// What is at a path, a link not followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum At {
    Nothing,
    Folder,
    File,
    /// A link, a pipe, …
    Other,
}

fn at(p: &Path) -> Result<At, String> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => Ok(At::Folder),
        Ok(m) if m.is_file() => Ok(At::File),
        Ok(_) => Ok(At::Other),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(At::Nothing),
        Err(e) => Err(format!("cannot inspect {}: {e}", p.display())),
    }
}

fn make_folder(p: &Path) -> Result<(), String> {
    std::fs::DirBuilder::new()
        .mode(0o755)
        .create(p)
        .map_err(|e| format!("cannot make {}: {e}", p.display()))
}

/// The names in the folder `p`.
fn names(p: &Path) -> Result<Vec<String>, String> {
    let failed = |e: std::io::Error| format!("cannot read {}: {e}", p.display());
    std::fs::read_dir(p)
        .map_err(failed)?
        .map(|e| {
            Ok(e.map_err(failed)?
                .file_name()
                .to_string_lossy()
                .into_owned())
        })
        .collect()
}

/// Whether the file `p` holds exactly `text`.
fn holds(p: &Path, text: &str) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && m.len() == text.len() as u64)
        && std::fs::read(p).is_ok_and(|b| b == text.as_bytes())
}

/// Why somebody else could change what is in the folder `p`; None: it is this user's, and
/// neither group nor others can write it.
fn open_to_others(p: &Path) -> Result<Option<String>, String> {
    let m =
        std::fs::symlink_metadata(p).map_err(|e| format!("cannot inspect {}: {e}", p.display()))?;
    Ok(if Some(m.uid()) != doctor::current_uid() {
        Some(format!("{} does not belong to you", p.display()))
    } else if m.mode() & 0o022 != 0 {
        Some(format!(
            "{} can be written by other users (mode {:o}; `chmod go-w` closes it)",
            p.display(),
            m.mode() & 0o7777
        ))
    } else {
        None
    })
}

/// Why the folder `dir` is not one that only cosmea wrote; None: it is.
fn foreign(dir: &Path) -> Result<Option<String>, String> {
    if at(&dir.join(MARKER))? != At::File {
        return Ok(Some(format!(
            "{} exists and cosmea did not make it",
            dir.display()
        )));
    }
    let odd = || {
        Ok(Some(format!(
            "{} holds something cosmea did not write",
            dir.display()
        )))
    };
    for name in names(dir)? {
        let known = match at(&dir.join(&name))? {
            At::Folder => name == REFERENCES,
            At::File => name == MARKER || FILES.iter().any(|(f, _)| *f == name),
            _ => false,
        };
        if !known {
            return odd();
        }
    }
    let below = dir.join(REFERENCES);
    if at(&below)? == At::Folder {
        for name in names(&below)? {
            let inside = format!("{REFERENCES}/{name}");
            if at(&below.join(&name))? != At::File || !FILES.iter().any(|(f, _)| *f == inside) {
                return odd();
            }
        }
    }
    Ok(None)
}

/// `text` as the file `p`: the old one is taken away and a new one made, so that nothing is
/// written through a link (also not a hard one).
fn replace(p: &Path, text: &str) -> Result<(), String> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            return Err(format!("cannot replace {}: {e}", p.display()))
        }
        _ => {}
    }
    if write_new(p, text, 0o644)? {
        Ok(())
    } else {
        Err(format!(
            "{} was made by something else meanwhile",
            p.display()
        ))
    }
}

/// Bring `<home>/.agents/skills/cosmea/` to this program's skill. `home` is absolute.
/// Blocking, a few small files.
pub fn install(home: &Path) -> Result<Copied, String> {
    let dir = folder(home);
    let skills = home.join(".agents").join("skills");
    // Look at everything first: what is left alone gets no new parent folder either.
    let mut missing = Vec::new();
    for p in [home.join(".agents"), skills] {
        match at(&p)? {
            At::Folder => {
                if let Some(why) = open_to_others(&p)? {
                    return Ok(Copied::LeftAlone(why));
                }
            }
            At::Nothing => missing.push(p),
            _ => {
                return Ok(Copied::LeftAlone(format!(
                    "{} is a link or not a folder",
                    p.display()
                )))
            }
        }
    }
    let there = at(&dir)?;
    match there {
        At::Nothing => {}
        At::Folder => {
            if let Some(why) = open_to_others(&dir)?.or(foreign(&dir)?) {
                return Ok(Copied::LeftAlone(why));
            }
            let same = |(f, text): &(&str, &str)| holds(&dir.join(f), text);
            if FILES.iter().all(same) && holds(&dir.join(MARKER), VERSION) {
                // The right text is not enough: somebody else must not be able to change it.
                let inside = std::iter::once(REFERENCES)
                    .chain(FILES.iter().map(|(f, _)| *f))
                    .chain([MARKER]);
                for name in inside {
                    if let Some(why) = open_to_others(&dir.join(name))? {
                        return Ok(Copied::LeftAlone(why));
                    }
                }
                return Ok(Copied::Same);
            }
        }
        _ => {
            return Ok(Copied::LeftAlone(format!(
                "{} is a link or not a folder",
                dir.display()
            )))
        }
    }
    for p in &missing {
        make_folder(p)?;
    }
    if there == At::Nothing {
        make_folder(&dir)?;
    }
    // The marker first: a copy that stops half way is still known as cosmea's.
    if !holds(&dir.join(MARKER), VERSION) {
        if let Err(e) = replace(&dir.join(MARKER), VERSION) {
            if there == At::Nothing {
                // Made just above, and empty: without the marker it would be left alone for ever.
                let _ = std::fs::remove_dir(&dir);
            }
            return Err(e);
        }
    }
    if at(&dir.join(REFERENCES))? == At::Nothing {
        make_folder(&dir.join(REFERENCES))?;
    }
    for (f, text) in FILES {
        if !holds(&dir.join(f), text) {
            replace(&dir.join(f), text)?;
        }
    }
    Ok(Copied::Written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    struct Home(PathBuf);

    impl Home {
        fn new() -> Home {
            let hex = crate::runner::worker::random_hex(6).unwrap();
            let d = fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("cosmea-skill-{hex}"));
            fs::create_dir(&d).unwrap();
            Home(d)
        }

        fn at(&self, name: &str) -> PathBuf {
            folder(&self.0).join(name)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Every file below `dir`, by its path there.
    fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in fs::read_dir(d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    todo.push(p);
                } else {
                    let name = p.strip_prefix(dir).unwrap().to_str().unwrap().to_string();
                    out.insert(name, fs::read(&p).unwrap());
                }
            }
        }
        out
    }

    fn table() -> BTreeMap<String, Vec<u8>> {
        FILES
            .iter()
            .map(|(f, t)| (f.to_string(), t.as_bytes().to_vec()))
            .collect()
    }

    #[test]
    fn the_table_is_the_skill_in_the_repository() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../skill/cosmea");
        assert_eq!(table(), files(&source));
    }

    #[test]
    fn a_copy_is_the_table_and_the_marker() {
        let h = Home::new();
        assert_eq!(install(&h.0), Ok(Copied::Written));
        let mut want = table();
        want.insert(MARKER.into(), VERSION.into());
        assert_eq!(files(&folder(&h.0)), want);
        for name in want.keys() {
            let mode = fs::metadata(h.at(name)).unwrap().permissions().mode();
            assert_eq!(mode & 0o133, 0, "{name}: {mode:o}");
        }
        assert_eq!(install(&h.0), Ok(Copied::Same));
    }

    #[test]
    fn a_copy_of_another_version_or_half_a_copy_is_brought_up_to_date() {
        let h = Home::new();
        install(&h.0).unwrap();
        let want = files(&folder(&h.0));
        // A hard link: the other name keeps its text.
        let other = h.0.join("other");
        fs::write(&other, "old").unwrap();
        fs::remove_file(h.at("SKILL.md")).unwrap();
        fs::hard_link(&other, h.at("SKILL.md")).unwrap();
        fs::write(h.at(MARKER), "0.0.1\n").unwrap();
        fs::remove_dir_all(h.at(REFERENCES)).unwrap();
        assert_eq!(install(&h.0), Ok(Copied::Written));
        assert_eq!(files(&folder(&h.0)), want);
        assert_eq!(fs::read(&other).unwrap(), b"old");
    }

    #[test]
    fn what_cosmea_did_not_make_is_left_alone() {
        type Change = fn(&Home);
        let cases: [(Change, &str); 9] = [
            (
                |h| {
                    fs::rename(h.0.join(".agents/skills"), h.0.join("elsewhere")).unwrap();
                    symlink(h.0.join("elsewhere"), h.0.join(".agents/skills")).unwrap();
                },
                "/.agents/skills is a link",
            ),
            (
                |h| fs::remove_file(h.at(MARKER)).unwrap(),
                "did not make it",
            ),
            (
                |h| {
                    fs::remove_file(h.at(MARKER)).unwrap();
                    symlink("SKILL.md", h.at(MARKER)).unwrap();
                },
                "did not make it",
            ),
            (
                |h| fs::write(h.at("notes.md"), "mine").unwrap(),
                "did not write",
            ),
            (
                |h| fs::write(h.at("references/mine.md"), "mine").unwrap(),
                "did not write",
            ),
            (
                |h| {
                    fs::write(h.0.join("mine"), "mine").unwrap();
                    fs::remove_file(h.at("SKILL.md")).unwrap();
                    symlink(h.0.join("mine"), h.at("SKILL.md")).unwrap();
                },
                "did not write",
            ),
            (
                |h| {
                    fs::rename(h.at(REFERENCES), h.0.join("elsewhere")).unwrap();
                    symlink(h.0.join("elsewhere"), h.at(REFERENCES)).unwrap();
                },
                "did not write",
            ),
            (
                |h| {
                    fs::rename(folder(&h.0), h.0.join("elsewhere")).unwrap();
                    symlink(h.0.join("elsewhere"), folder(&h.0)).unwrap();
                },
                "is a link",
            ),
            (
                |h| {
                    fs::rename(h.0.join(".agents"), h.0.join("elsewhere")).unwrap();
                    symlink(h.0.join("elsewhere"), h.0.join(".agents")).unwrap();
                },
                "is a link",
            ),
        ];
        for (n, (change, why)) in cases.into_iter().enumerate() {
            let h = Home::new();
            install(&h.0).unwrap();
            // Something to write, were it cosmea's.
            fs::write(h.at("references/posting-tasks.md"), "old").unwrap();
            change(&h);
            let before = files(&h.0);
            let Ok(Copied::LeftAlone(said)) = install(&h.0) else {
                panic!("case {n} was not left alone");
            };
            assert!(said.contains(why), "case {n}: {said}");
            assert_eq!(before, files(&h.0), "case {n}");
        }
        // A link that leads nowhere: its target is not made.
        let h = Home::new();
        fs::create_dir_all(h.0.join(".agents/skills")).unwrap();
        symlink(h.0.join("nothing"), folder(&h.0)).unwrap();
        assert!(matches!(install(&h.0), Ok(Copied::LeftAlone(_))));
        assert!(!h.0.join("nothing").exists());
        // The same one level up, with no copy yet.
        let h = Home::new();
        fs::create_dir(h.0.join(".agents")).unwrap();
        fs::create_dir(h.0.join("elsewhere")).unwrap();
        symlink(h.0.join("elsewhere"), h.0.join(".agents/skills")).unwrap();
        assert!(matches!(install(&h.0), Ok(Copied::LeftAlone(_))));
        assert_eq!(fs::read_dir(h.0.join("elsewhere")).unwrap().count(), 0);
    }

    #[test]
    fn a_folder_others_can_write_gets_no_copy() {
        let chmod = |p: &Path, mode| {
            fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
        };
        let levels = [".agents", ".agents/skills", ".agents/skills/cosmea"];
        for (n, open) in levels.into_iter().enumerate() {
            for mode in [0o777, 0o775, 0o757] {
                // Only the folders down to the open one, then also a copy to bring up to date.
                for whole in [false, true] {
                    let h = Home::new();
                    if whole {
                        install(&h.0).unwrap();
                        for l in levels {
                            let m = fs::metadata(h.0.join(l)).unwrap().permissions().mode();
                            assert_eq!(m & 0o7777 & !0o755, 0, "{l}: {m:o}");
                        }
                        fs::write(h.at("SKILL.md"), "old").unwrap();
                    } else {
                        for l in &levels[..=n] {
                            fs::create_dir(h.0.join(l)).unwrap();
                            chmod(&h.0.join(l), 0o755);
                        }
                    }
                    let p = h.0.join(open);
                    chmod(&p, mode);
                    let before = files(&h.0);
                    let Ok(Copied::LeftAlone(why)) = install(&h.0) else {
                        panic!("{open} {mode:o} was not left alone");
                    };
                    let want = format!("{} can be written by other users", p.display());
                    assert!(why.starts_with(&want), "{why}");
                    assert_eq!(before, files(&h.0));
                    if let Some(next) = levels.get(n + 1).filter(|_| !whole) {
                        assert!(!h.0.join(next).exists(), "{next}");
                    }
                    // Closed again it is written.
                    chmod(&p, 0o755);
                    if whole {
                        assert_eq!(install(&h.0), Ok(Copied::Written));
                    }
                }
            }
        }
    }

    #[test]
    fn a_whole_copy_others_can_change_is_not_called_the_same() {
        let inside = std::iter::once(REFERENCES)
            .chain(FILES.iter().map(|(f, _)| *f))
            .chain([MARKER]);
        for name in inside {
            let h = Home::new();
            assert_eq!(install(&h.0), Ok(Copied::Written));
            let p = h.at(name);
            let closed = fs::metadata(&p).unwrap().permissions().mode() & 0o7777;
            for open in [closed | 0o020, closed | 0o002] {
                fs::set_permissions(&p, fs::Permissions::from_mode(open)).unwrap();
                let before = files(&h.0);
                let Ok(Copied::LeftAlone(why)) = install(&h.0) else {
                    panic!("{name} {open:o} was called the same");
                };
                let want = format!("{} can be written by other users", p.display());
                assert!(why.starts_with(&want), "{why}");
                // Nothing rewritten and nothing closed.
                assert_eq!(before, files(&h.0));
                let now = fs::metadata(&p).unwrap().permissions().mode() & 0o7777;
                assert_eq!(now, open, "{name}");
            }
            fs::set_permissions(&p, fs::Permissions::from_mode(closed)).unwrap();
            assert_eq!(install(&h.0), Ok(Copied::Same), "{name}");
        }
    }
}
