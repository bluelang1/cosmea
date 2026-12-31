//! `cosmea runner status --task <team>#<n>`: where a task's work is on this computer.
//!
//! A lead that reviews a task a runner on the same computer worked on needs the local checkout
//! to read the change. The board names the repository and the result names the branch and the
//! commit; only this computer's runner settings (`[[repositories]]`) say where that repository
//! is. This reads the settings file and the task from the board (with this computer's sign-in,
//! as every other command does) and prints the repository, its path, the branch and the commit.
//! It needs no running runner, sends nothing new to the server, and prints nothing else of the
//! settings (no other repository, no policy) and nothing of the sign-in.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::matching::normalize_repository;
use super::remote::check_git_remote;
use super::settings::Repo;
use crate::login::clean;

/// `<team>#<n>` as the board writes it: a team name without `/`, `?`, `#`, `%`, spaces or
/// control characters, then a positive number.
pub fn parse_task(s: &str) -> Result<(String, i64), String> {
    let bad = || {
        format!(
            "{:?} is not a task: write it as <team>#<n>, like core#12",
            clean(s)
        )
    };
    let (team, seq) = s.trim().rsplit_once('#').ok_or_else(bad)?;
    let team_ok = !team.is_empty()
        && team.len() <= 100
        && !matches!(team, "." | "..")
        && !team.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '%')
        });
    match seq.parse::<i64>() {
        Ok(n) if team_ok && n > 0 && seq.chars().all(|c| c.is_ascii_digit()) => {
            Ok((team.to_string(), n))
        }
        _ => Err(bad()),
    }
}

/// Where a task's work is here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPath {
    /// `team#n`.
    pub task: String,
    /// The repository as the task names it.
    pub repository: String,
    /// Its checkout on this computer, from the settings.
    pub path: PathBuf,
    /// Whether `path` holds `.git` now.
    pub available: bool,
    /// From the task's result, when it has one and it is plain ([`plain_branch`],
    /// [`plain_commit`]).
    pub branch: Option<String>,
    pub commit: Option<String>,
    /// Whether the task's workspace is `fork`: its branch is then never in `path`, but on
    /// `remote` ([`FORK_NOTE`]).
    pub fork: bool,
    /// Of a `fork` task only: the remote its result names, when it is one the runner could use
    /// ([`check_git_remote`]).
    pub remote: Option<String>,
    /// `"branch"`, `"commit"` and/or `"remote"`, in that order: named by the result but not
    /// plain, so not handed on (someone may put them on a git command line).
    pub withheld: Vec<&'static str>,
}

/// Said with every answer about a `fork` task whose repository has a checkout here.
pub const FORK_NOTE: &str =
    "the branch of a fork task is on the remote its result names, not in this checkout";

/// A branch name that is safe to hand to git as one argument: 1 to 200 bytes of ASCII letters,
/// digits, `.`, `_`, `/`, `-`; not starting with `-`, `/` or `.`; not ending with `/` or `.`;
/// no `..` and no `//`.
pub fn plain_branch(s: &str) -> bool {
    (1..=200).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
        && !s.starts_with(['-', '/', '.'])
        && !s.ends_with(['/', '.'])
        && !s.contains("..")
        && !s.contains("//")
}

/// A commit id: 7 to 64 ASCII hex digits.
pub fn plain_commit(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A remote the runner itself could use ([`check_git_remote`]): no option, no local path, no
/// credential.
fn plain_remote(s: &str) -> bool {
    check_git_remote(s).is_ok()
}

/// The `[[repositories]]` entry of this computer that `task` (a board answer, `{ task: … }` or
/// the task itself) names, compared as the runner does when it takes a task. `settings` is the
/// settings file, for the messages only.
pub fn find(
    task_ref: &str,
    task: &Value,
    repos: &[Repo],
    settings: &Path,
) -> Result<TaskPath, String> {
    let t = if task["task"].is_object() {
        &task["task"]
    } else {
        task
    };
    let text = |k: &str| t[k].as_str().map(clean).filter(|v| !v.trim().is_empty());
    let workspace = text("workspace");
    let Some(repository) = text("repository") else {
        return Err(match workspace.as_deref() {
            Some("none") => format!(
                "task {task_ref} names no repository (workspace none): its result is all there is to read"
            ),
            _ => format!(
                "task {task_ref} names no repository: no local checkout belongs to it"
            ),
        });
    };
    let result = &t["result"];
    let fork = workspace.as_deref() == Some("fork");
    let key = normalize_repository(&repository);
    let Some(repo) = repos
        .iter()
        .find(|r| r.names.iter().any(|n| normalize_repository(n) == key))
    else {
        let why = match workspace.as_deref() {
            Some("fork") => {
                let remote = match result["remote"].as_str() {
                    Some(r) if plain_remote(r) => {
                        format!(", under the result's branch: {r}")
                    }
                    Some(_) => {
                        ", and that is not a plain remote address: it is not shown.".into()
                    }
                    None => ", and it has no result with a remote.".into(),
                };
                format!("no local checkout belongs to it. A fork task's work is on the remote its result names{remote}")
            }
            Some("git") => "no local checkout belongs to it. A git task's work is on its remote, under the result's branch.".into(),
            _ => "the work was not done on this computer, or the settings no longer name it.".to_string(),
        };
        return Err(format!(
            "task {task_ref} names the repository {repository:?}, which has no [[repositories]] entry in this computer's runner settings ({}): {why}",
            clean(&settings.to_string_lossy())
        ));
    };
    let field = |k: &str| {
        result[k]
            .as_str()
            .map(clean)
            .filter(|v| !v.trim().is_empty())
    };
    // The raw value is judged: one that needed cleaning is not plain.
    let mut withheld = Vec::new();
    let mut plain = |k: &'static str, ok: fn(&str) -> bool| {
        let v = field(k)?;
        if result[k].as_str().is_some_and(ok) {
            Some(v)
        } else {
            withheld.push(k);
            None
        }
    };
    let branch = plain("branch", plain_branch);
    let commit = plain("commit", plain_commit);
    // Only a fork task's result says where its branch is.
    let remote = if fork {
        plain("remote", plain_remote)
    } else {
        None
    };
    Ok(TaskPath {
        task: task_ref.to_string(),
        repository,
        path: repo.path.clone(),
        available: repo.available,
        branch,
        commit,
        fork,
        remote,
        withheld,
    })
}

impl TaskPath {
    /// The text of `cosmea runner status --task`: the labels are English in every language.
    pub fn lines(&self, lang: crate::help_i18n::Lang) -> Vec<String> {
        use crate::msg_i18n as msg;
        let path = clean(&self.path.to_string_lossy());
        let path = if self.available {
            path
        } else {
            msg::task_not_a_checkout(lang, path)
        };
        let mut out = vec![
            format!("task: {}", self.task),
            format!("repository: {}", self.repository),
            format!("path: {path}"),
        ];
        let held = |k: &str| self.withheld.contains(&k);
        match (&self.branch, &self.commit) {
            (None, None) if !held("branch") && !held("commit") => {
                out.push(format!("branch: {}", msg::task_no_branch(lang)))
            }
            (b, c) => {
                if let Some(b) = b {
                    out.push(format!("branch: {b}"));
                } else if held("branch") {
                    out.push(format!("branch: {}", msg::task_branch_withheld(lang)));
                }
                if let Some(c) = c {
                    out.push(format!("commit: {c}"));
                } else if held("commit") {
                    out.push(format!("commit: {}", msg::task_commit_withheld(lang)));
                }
            }
        }
        if self.fork {
            let remote = match &self.remote {
                Some(r) => r.clone(),
                None if held("remote") => msg::task_remote_withheld(lang),
                None => msg::task_no_remote(lang),
            };
            out.push(format!("remote: {remote}"));
            out.push(format!("note: {}", msg::task_fork_note(lang)));
        }
        out
    }

    /// The `--json` object: camelCase keys, null when unknown; `remote` and `note` only for a
    /// `fork` task; `withheld` only when the result names a value that is not plain.
    pub fn json(&self) -> Value {
        let mut v = json!({
            "task": self.task,
            "repository": self.repository,
            "path": clean(&self.path.to_string_lossy()),
            "available": self.available,
            "branch": self.branch,
            "commit": self.commit,
        });
        if self.fork {
            v["remote"] = json!(self.remote);
            v["note"] = json!(FORK_NOTE);
        }
        if !self.withheld.is_empty() {
            v["withheld"] = json!(self.withheld);
        }
        v
    }
}

/// `GET /v1/teams/{team}/tasks/{n}` with `token`, then [`find`] in `repos`.
pub async fn lookup(
    server: &str,
    token: &crate::Token,
    task_ref: &str,
    repos: &[Repo],
    settings: &Path,
) -> Result<TaskPath, String> {
    parse_task(task_ref)?;
    let api = crate::api::Api::new(server)?;
    lookup_with(&api, token, task_ref, repos, settings).await
}

/// [`lookup`] with a client already made: `cosmea mcp`'s `task_checkout` reads the task with
/// the bridge's own client, so the command and the tool give the same answers and errors.
pub async fn lookup_with(
    api: &crate::api::Api,
    token: &crate::Token,
    task_ref: &str,
    repos: &[Repo],
    settings: &Path,
) -> Result<TaskPath, String> {
    let (team, seq) = parse_task(task_ref)?;
    let shown = format!("{team}#{seq}");
    let server = api.server.as_str();
    let r = api
        .get_authed(&format!("/v1/teams/{team}/tasks/{seq}"), token)
        .await?;
    match r.status.as_u16() {
        200..=299 => find(&shown, &r.body, repos, settings),
        401 => Err(format!(
            "{server} no longer accepts this computer's token (revoked or replaced): run `cosmea login --server {server}`"
        )),
        404 => Err(format!(
            "task {shown} is not on {server}, or this account cannot see it"
        )),
        _ => Err(format!("{server}: {}", crate::api::explain(&r))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(names: &[&str], path: &str, available: bool) -> Repo {
        Repo {
            names: names.iter().map(|n| n.to_string()).collect(),
            path: PathBuf::from(path),
            available,
            policy: Default::default(),
        }
    }

    fn repos() -> Vec<Repo> {
        vec![
            repo(&["web"], "/src/web", true),
            repo(
                &["app", "git@git.example.com:org/app.git"],
                "/src/app",
                true,
            ),
        ]
    }

    const SETTINGS: &str = "/cfg/runner.toml";

    fn of(task: Value) -> Result<TaskPath, String> {
        find("core#12", &task, &repos(), Path::new(SETTINGS))
    }

    #[test]
    fn a_task_ref_is_a_team_and_a_positive_number() {
        assert_eq!(parse_task("core#12").unwrap(), ("core".into(), 12));
        assert_eq!(
            parse_task(" my-team.x#3 ").unwrap(),
            ("my-team.x".into(), 3)
        );
        for bad in [
            "core",
            "#3",
            "core#",
            "core#0",
            "core#-1",
            "core#+2",
            "core#1x",
            "a/b#1",
            "a b#1",
            "a?b#1",
            "a%2f#1",
            "a\u{1b}#1",
            "a\\b#1",
            "\\#1",
            ".#1",
            "..#1",
            " ..#1",
        ] {
            let e = parse_task(bad).unwrap_err();
            assert!(e.contains("<team>#<n>"), "{bad}: {e}");
            assert!(!e.contains('\u{1b}'), "{e}");
        }
    }

    #[test]
    fn the_named_repository_gives_its_path_branch_and_commit() {
        let p = of(json!({ "task": {
            "repository": "app", "workspace": "local",
            "result": { "branch": "agent/core-12-0a1b2c3d", "commit": "0123abcd", "summary": "x" },
        }}))
        .unwrap();
        assert_eq!(
            p.lines(crate::help_i18n::Lang::En),
            [
                "task: core#12",
                "repository: app",
                "path: /src/app",
                "branch: agent/core-12-0a1b2c3d",
                "commit: 0123abcd",
            ]
        );
        assert_eq!(
            p.json(),
            json!({ "task": "core#12", "repository": "app", "path": "/src/app", "available": true,
                    "branch": "agent/core-12-0a1b2c3d", "commit": "0123abcd" })
        );
    }

    #[test]
    fn a_remote_matches_as_the_runner_matches_it() {
        let p = of(json!({ "task": { "repository": "https://Git.Example.com/Org/App" } })).unwrap();
        assert_eq!(p.path, PathBuf::from("/src/app"));
        // No result yet: said, and null in the JSON.
        assert_eq!(
            p.lines(crate::help_i18n::Lang::En).last().unwrap(),
            "branch: none yet (the task has no result with a branch)"
        );
        assert_eq!(p.json()["branch"], Value::Null);
        assert_eq!(p.json()["commit"], Value::Null);
    }

    #[test]
    fn a_checkout_that_is_gone_is_said() {
        let rs = [repo(&["app"], "/src/app", false)];
        let p = find(
            "core#1",
            &json!({ "repository": "app" }),
            &rs,
            Path::new(SETTINGS),
        )
        .unwrap();
        assert_eq!(
            p.lines(crate::help_i18n::Lang::En)[2],
            "path: /src/app (not a git checkout now)"
        );
        assert_eq!(p.json()["available"], false);
    }

    #[test]
    fn a_task_without_a_repository_says_so() {
        let e = of(json!({ "task": { "workspace": "none", "result": {} } })).unwrap_err();
        assert!(e.contains("names no repository (workspace none)"), "{e}");
        let e = of(json!({ "task": { "repository": "  " } })).unwrap_err();
        assert_eq!(
            e,
            "task core#12 names no repository: no local checkout belongs to it"
        );
    }

    #[test]
    fn a_repository_not_in_the_settings_names_only_itself_and_the_file() {
        let e = of(json!({ "task": { "repository": "other\u{7}" } })).unwrap_err();
        assert!(e.contains("\"other\""), "{e}");
        assert!(
            e.contains(
                "no [[repositories]] entry in this computer's runner settings (/cfg/runner.toml)"
            ),
            "{e}"
        );
        // No other repository of the settings is shown.
        assert!(!e.contains("/src/") && !e.contains("web"), "{e}");
        let e = of(
            json!({ "task": { "repository": "https://x.example.com/o/r", "workspace": "git" } }),
        )
        .unwrap_err();
        assert!(
            e.ends_with(": no local checkout belongs to it. A git task's work is on its remote, under the result's branch."),
            "{e}"
        );
    }

    const UPSTREAM: &str = "https://git.example.com/org/app.git";
    const FORK: &str = "https://git.example.com/me/app.git";

    #[test]
    fn a_fork_task_without_a_checkout_names_the_results_remote() {
        let e = |result: Value| {
            of(
                json!({ "task": { "repository": "https://x.example.com/o/r", "workspace": "fork",
                "result": result } }),
            )
            .unwrap_err()
        };
        let head = "task core#12 names the repository \"https://x.example.com/o/r\", which has no [[repositories]] entry in this computer's runner settings (/cfg/runner.toml): ";
        assert_eq!(
            e(json!({ "branch": "agent/core-12-0a1b2c3d", "commit": "0123abcd", "remote": FORK })),
            format!("{head}no local checkout belongs to it. A fork task's work is on the remote its result names, under the result's branch: {FORK}")
        );
        // Not submitted yet, or nothing was committed.
        for none in [Value::Null, json!({ "summary": "x" })] {
            assert_eq!(
                e(none),
                format!("{head}no local checkout belongs to it. A fork task's work is on the remote its result names, and it has no result with a remote.")
            );
        }
        // Not a remote: said, never shown.
        for bad in ["--upload-pack=x", "/srv/x.git", "https://h/r\u{1b}[2J"] {
            assert_eq!(
                e(json!({ "branch": "agent/x", "remote": bad })),
                format!("{head}no local checkout belongs to it. A fork task's work is on the remote its result names, and that is not a plain remote address: it is not shown.")
            );
        }
    }

    #[test]
    fn a_fork_task_with_a_checkout_says_the_branch_is_on_the_remote() {
        let p = of(json!({ "task": { "repository": UPSTREAM, "workspace": "fork",
            "result": { "branch": "agent/core-12-0a1b2c3d", "commit": "0123abcd", "remote": FORK } } }))
        .unwrap();
        assert_eq!(
            p.lines(crate::help_i18n::Lang::En),
            [
                "task: core#12",
                "repository: https://git.example.com/org/app.git",
                "path: /src/app",
                "branch: agent/core-12-0a1b2c3d",
                "commit: 0123abcd",
                "remote: https://git.example.com/me/app.git",
                "note: the branch of a fork task is on the remote its result names, not in this checkout",
            ]
        );
        assert_eq!(
            p.json(),
            json!({ "task": "core#12", "repository": UPSTREAM, "path": "/src/app", "available": true,
                    "branch": "agent/core-12-0a1b2c3d", "commit": "0123abcd", "remote": FORK,
                    "note": "the branch of a fork task is on the remote its result names, not in this checkout" })
        );
    }

    #[test]
    fn a_fork_task_without_a_plain_remote_still_says_the_branch_is_not_here() {
        let with = |result: Value| {
            of(json!({ "repository": UPSTREAM, "workspace": "fork", "result": result })).unwrap()
        };
        let p = with(json!({ "branch": "agent/x", "remote": "--upload-pack=x" }));
        assert_eq!(
            p.lines(crate::help_i18n::Lang::En)[3..],
            [
                "branch: agent/x",
                "remote: not shown (the result names one that is not a plain remote address)",
                "note: the branch of a fork task is on the remote its result names, not in this checkout",
            ]
        );
        assert_eq!(p.json()["remote"], Value::Null);
        assert_eq!(p.json()["withheld"], json!(["remote"]));
        // No result yet: nothing to look for anywhere.
        let p = with(Value::Null);
        assert_eq!(
            p.lines(crate::help_i18n::Lang::En)[3..],
            [
                "branch: none yet (the task has no result with a branch)",
                "remote: none (the task has no result with a remote)",
                "note: the branch of a fork task is on the remote its result names, not in this checkout",
            ]
        );
        assert_eq!(p.json()["remote"], Value::Null);
    }

    #[test]
    fn a_remote_in_the_result_of_another_kind_is_not_shown() {
        for kind in ["local", "git"] {
            let p = of(json!({ "repository": UPSTREAM, "workspace": kind,
                "result": { "branch": "main", "commit": "0123abcd", "remote": FORK } }))
            .unwrap();
            assert_eq!(p.lines(crate::help_i18n::Lang::En).len(), 5, "{kind}");
            assert_eq!(
                p.json(),
                json!({ "task": "core#12", "repository": UPSTREAM, "path": "/src/app",
                        "available": true, "branch": "main", "commit": "0123abcd" }),
                "{kind}"
            );
        }
    }

    #[test]
    fn board_text_is_cleaned_before_it_is_printed() {
        // A branch or commit that needed cleaning is not plain: withheld, not printed cleaned.
        let p = of(json!({ "task": { "repository": "app",
            "result": { "branch": "agent/x\u{1b}[2J", "commit": "ab\ncd" } } }))
        .unwrap();
        let text = p.lines(crate::help_i18n::Lang::En).join("\n");
        // Nothing of the values reaches the text, cleaned or not.
        assert!(
            !text.contains('\u{1b}') && !text.contains("[2J") && !text.contains("abcd"),
            "{text}"
        );
        assert_eq!(
            p.lines(crate::help_i18n::Lang::En)[3..],
            [
                "branch: not shown (the result names one that is not a plain branch name)",
                "commit: not shown (the result names one that is not a commit id)",
            ]
        );
        assert_eq!((&p.branch, &p.commit), (&None, &None));
        assert_eq!(p.json()["withheld"], json!(["branch", "commit"]));
        assert_eq!(p.json()["branch"], Value::Null);
        assert!(!p.json().to_string().contains("2J"));
    }

    #[test]
    fn one_withheld_value_leaves_the_other_and_the_usual_answer_has_no_withheld_key() {
        let p = of(json!({ "task": { "repository": "app",
            "result": { "branch": "--output=/tmp/x", "commit": "0123abcd" } } }))
        .unwrap();
        assert_eq!(
            p.lines(crate::help_i18n::Lang::En)[3..],
            [
                "branch: not shown (the result names one that is not a plain branch name)",
                "commit: 0123abcd",
            ]
        );
        assert_eq!(
            p.json(),
            json!({ "task": "core#12", "repository": "app", "path": "/src/app", "available": true,
                    "branch": null, "commit": "0123abcd", "withheld": ["branch"] })
        );
        let p = of(json!({ "task": { "repository": "app",
            "result": { "branch": "main", "commit": "--all" } } }))
        .unwrap();
        assert_eq!(
            p.lines(crate::help_i18n::Lang::En)[3..],
            [
                "branch: main",
                "commit: not shown (the result names one that is not a commit id)",
            ]
        );
        assert_eq!(p.json()["withheld"], json!(["commit"]));
        // Plain values: no `withheld` key at all.
        let p = of(json!({ "task": { "repository": "app",
            "result": { "branch": "main", "commit": "0123abcd" } } }))
        .unwrap();
        assert!(p.withheld.is_empty());
        assert!(p.json().get("withheld").is_none(), "{}", p.json());
    }

    #[test]
    fn a_plain_branch_is_a_safe_git_argument() {
        for ok in ["agent/core-12-0a1b2c3d", "main", "feature/x_1.2"] {
            assert!(plain_branch(ok), "{ok}");
        }
        let long = "a".repeat(201);
        assert!(plain_branch(&long[..200]));
        for bad in [
            "",
            "--output=/tmp/x",
            "-x",
            "agent/../main",
            "a//b",
            "/abs",
            ".hidden",
            "x/",
            "x.",
            "a b",
            "a\u{7}b",
            "caf\u{e9}",
            long.as_str(),
        ] {
            assert!(!plain_branch(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_plain_commit_is_7_to_64_hex_digits() {
        let hex = "0123456789abcdef".repeat(4);
        for ok in [&hex[..7], &hex[..64], "ABCDEF0"] {
            assert!(plain_commit(ok), "{ok}");
        }
        let long = format!("{hex}0");
        for bad in [&hex[..6], long.as_str(), "0123abcg", "--all", ""] {
            assert!(!plain_commit(bad), "{bad:?}");
        }
    }
}
