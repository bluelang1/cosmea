//! The reports of `cosmea status`, `cosmea runner status` and `cosmea doctor` in English,
//! Korean and Japanese, from the built program: the English text is fixed here, the other
//! languages keep its lines, labels and values, and `--json` and errors are English in all.
//!
//! No server, runner or product is needed: the runner is a socket that gives a fixed answer,
//! and `PATH` is an empty folder.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use cosmea::api::VERSION;
use cosmea::credentials::{Entry, Store};
use cosmea::runner::control;
use cosmea::Token;
use serde_json::{json, Value};

/// Nothing listens there: every request to it fails at once.
const SERVER: &str = "http://127.0.0.1:1";
const LANGS: [&str; 3] = ["en", "ko", "ja"];

/// A home of its own, removed on drop.
struct Computer(PathBuf);

impl Computer {
    fn new() -> Computer {
        static N: AtomicUsize = AtomicUsize::new(0);
        // Short: a socket path has a length limit (104 bytes on macOS).
        let root = PathBuf::from("/tmp").join(format!(
            "co-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        for d in [root.clone(), root.join("cfg"), root.join("bin")] {
            fs::create_dir(&d).unwrap();
            fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Computer(root)
    }

    fn cfg(&self) -> PathBuf {
        self.0.join("cfg")
    }

    /// Signed in to [`SERVER`], with a token that is none.
    fn signed_in() -> Computer {
        let c = Computer::new();
        let entry = Entry {
            token: Token::new("cosmea_fakefake_NOTREAL"),
            runner: "desk".into(),
            runner_uid: String::new(),
            account: "ada".into(),
        };
        Store::new(c.cfg()).put(SERVER, entry).unwrap();
        c
    }

    /// A runner that gives `answer` to everyone who asks, until the test ends.
    fn runner(&self, answer: &Value) {
        let (_, sock) = control::paths(&self.cfg(), SERVER);
        let listener = UnixListener::bind(sock).unwrap();
        let answer = format!("{answer}\n");
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let mut line = String::new();
                let _ = BufReader::new(&conn).read_line(&mut line);
                let _ = conn.write_all(answer.as_bytes());
            }
        });
    }

    fn cosmea(&self, lang: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cosmea"))
            .args(args)
            .current_dir(&self.0)
            .env_clear()
            .env("HOME", &self.0)
            .env("COSMEA_CONFIG_DIR", self.cfg())
            .env("PATH", self.0.join("bin"))
            .env("COSMEA_LANG", lang)
            .output()
            .unwrap()
    }

    /// Stdout of a run that succeeds and says nothing on stderr.
    fn out(&self, lang: &str, args: &[&str]) -> String {
        let o = self.cosmea(lang, args);
        assert!(o.status.success(), "{args:?}: {}", err(&o));
        assert_eq!(err(&o), "", "{args:?}");
        out(&o)
    }
}

impl Drop for Computer {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn out(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn err(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

/// Whether `s` has a letter of `lang`'s script.
fn is_in(lang: &str, s: &str) -> bool {
    s.chars().any(|c| match lang {
        "ko" => ('가'..='힣').contains(&c),
        "ja" => ('ぁ'..='ヿ').contains(&c) || ('一'..='鿿').contains(&c),
        _ => false,
    })
}

// ---- `cosmea status` and `cosmea runner status` --------------------------------------------

/// The answer of a runner with something to say on every line of the report.
fn busy_runner() -> Value {
    let tokens =
        json!({ "total": 100, "input": 11, "output": 12, "cacheRead": 13, "cacheWrite": 14 });
    let totals = json!({ "tokens": tokens, "costUsd": 1.5, "costUnknownTasks": 3,
        "tasksDone": 21, "tasksReleased": 22, "tasksOther": 23 });
    json!({
        "server": SERVER, "runner": "laptop", "pid": 4242, "account": "ada",
        "startedAt": "T-START", "mode": "stream", "cursor": 1711,
        "clientVersion": { "state": "too_old", "version": "0.0.9", "minimum": "9.1", "since": "T-OLD" },
        "teams": ["core"], "wouldTake": ["core#5"],
        "notTaking": [
            { "task": "core#12", "reason": "type_not_served", "value": "review" },
            { "task": "core#13", "reason": "waiting_on", "waitingOn": [5, 12] },
            { "task": "core#14", "reason": "not_own_task" },
        ],
        "notTakingCount": 17,
        "accepts": { "takes": "own account's tasks only", "planKind": null,
            "notTaken": ["not taken on Windows"] },
        "lastChangeAt": "T-CHANGE", "presenceAt": "T-PRESENCE",
        "pool": { "busy": 5, "idle": 6, "min": 7, "max": 8, "suggestedMax": 9,
            "limited": [{ "product": "claude", "until": "T-LIMIT" }] },
        "workers": [
            { "id": 1, "product": "claude", "state": "idle", "since": "T-IDLE", "totals": totals },
            { "id": 2, "product": "claude", "state": "working", "task": "core#3", "since": "T-WORK",
              "branch": "agent/core-3", "worktree": "/w/3",
              "profile": { "shell": true, "commands": 31, "domains": 32 },
              "refused": 33, "allowed": 34,
              "usage": { "tokens": tokens, "costUsd": 0.25, "requests": 35, "durationSecs": 36,
                  "models": [{ "model": "model-a" }], "maxTokens": 37, "maxCostUsd": 2.0 },
              "continuedFrom": 38,
              "checkpoints": { "count": 39, "lastAt": "T-CP", "lastPushed": true },
              "approval": { "id": 40, "risk": "high", "rule": "push", "waitingSince": "T-ASK", "waitSecs": 41 },
              "question": { "id": 42, "waitingSince": "T-QUESTION", "waitSecs": 43 } },
            { "id": 3, "product": "claude", "state": "working", "task": "core#4", "since": "T-WORK",
              "workspace": "none", "worktree": "/w/4",
              "profile": { "shell": false, "commands": 0, "domains": 0 },
              "usage": { "tokens": tokens, "costUsd": null, "requests": 1, "durationSecs": 2, "models": [] },
              "checkpoints": { "count": 1, "lastAt": "T-CP", "lastPushed": false } },
            { "id": 4, "product": "claude", "state": "preparing", "task": "core#6", "since": "T-WORK",
              "workspace": "bundle", "branch": "agent/core-6", "worktree": "/w/6" },
        ],
        "totals": totals,
        "handedBack": ["core#1"], "droppedAtStart": [],
        "cleanup": { "worktreesRemoved": 51, "branchesDeleted": 52, "branchesKept": 53,
            "tamperedRemoved": 54,
            "keptBranches": [{ "branch": "agent/core-7", "task": "core#7", "ageSecs": 198000 }],
            "tampered": [{ "task": "core#8", "ageSecs": 201600 }] },
        "relayHeld": 2,
        "relay": [
            { "task": "core#9", "step": "review", "result": "pass", "at": "T-REVIEW", "tokens": 900 },
            { "task": "core#10", "step": "record", "result": "landing record not accepted", "at": "T-RECORD" },
            { "task": "core#11", "step": "landing", "result": "landing failed on this computer", "at": "T-LAND" },
        ],
    })
}

/// The answer of a runner that has done nothing yet; `off`: its workers are off.
fn quiet_runner(off: bool) -> Value {
    json!({
        "server": SERVER, "runner": "laptop", "pid": 4242, "account": "ada",
        "startedAt": "T-START", "mode": "polling", "cursor": 0,
        "clientVersion": { "state": "ok", "version": if off { "0.0.1" } else { VERSION } },
        "teams": ["core"], "wouldTake": [],
        "accepts": { "takes": null, "planKind": "api_key" },
        "pool": if off { Value::Null } else {
            json!({ "busy": 0, "idle": 0, "min": 0, "max": 1, "suggestedMax": 1 })
        },
        "relayHeld": 1,
        "relay": [{ "task": "core#9", "step": "review", "result": "fail", "at": "T-REVIEW" }],
    })
}

/// `cosmea status` in `lang` without a runner and beside every fixed one, a line `=====`
/// between two reports.
fn status_reports(lang: &str) -> String {
    let answers = [
        None,
        Some(busy_runner()),
        Some(quiet_runner(false)),
        Some(quiet_runner(true)),
    ];
    let mut reports = Vec::new();
    for answer in answers {
        let c = Computer::signed_in();
        if let Some(a) = &answer {
            c.runner(a);
        }
        let text = c.out(lang, &["status"]);
        // `runner status` is the same without the version line.
        let (_, rest) = text.split_once('\n').unwrap();
        assert_eq!(c.out(lang, &["runner", "status"]), rest);
        reports.push(text);
    }
    reports.join("=====\n")
}

/// The words of `line` that are values: those with a digit, and the fixed times.
fn values(line: &str) -> Vec<&str> {
    line.split(|c: char| !(c.is_ascii_alphanumeric() || "#/._$-".contains(c)))
        .map(|w| w.trim_end_matches('.'))
        .filter(|w| w.starts_with("T-") || w.contains(|c: char| c.is_ascii_digit()))
        .collect()
}

#[test]
fn the_status_is_fixed_in_every_language() {
    // After a change that is meant, run this test with COSMEA_WRITE_GOLDEN=1.
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/output_i18n");
    for lang in LANGS {
        let path = folder.join(format!("status.{lang}.txt"));
        let text = status_reports(lang).replace(VERSION, "<version>");
        if std::env::var_os("COSMEA_WRITE_GOLDEN").is_some() {
            fs::write(&path, &text).unwrap();
        }
        assert_eq!(text, fs::read_to_string(&path).unwrap(), "{lang}");
    }
}

#[test]
fn the_status_keeps_its_lines_labels_and_values_in_korean_and_japanese() {
    // Lines of labels and values only.
    const SAME: [&str; 8] = [
        "=====",
        "server:",
        "since:",
        "following:",
        "teams:",
        "would take:",
        "last change seen:",
        "handed back at start:",
    ];
    let english = status_reports("en");
    for lang in ["ko", "ja"] {
        let text = status_reports(lang);
        assert_eq!(text.lines().count(), english.lines().count(), "{text}");
        for (en, l) in english.lines().zip(text.lines()) {
            let same = SAME.iter().any(|s| en.starts_with(s))
                || en == format!("version:    {VERSION}")
                || en.trim_start().starts_with("not taken: ");
            if same {
                assert_eq!(l, en);
                continue;
            }
            assert!(is_in(lang, l), "not translated: {l}");
            for v in values(en) {
                assert!(l.contains(v), "{v} is not in: {l}");
            }
            // Every label ends before the 13th column; what follows starts there.
            if !en.starts_with("no runner is running") {
                assert_eq!(l.get(..12), en.get(..12), "{l}");
            }
            for label in [
                "so far: ",
                "since start: ",
                "workspace none: ",
                "workspace: ",
                "permissions: ",
                "refused so far: ",
                "used so far: ",
                "checkpoints: ",
            ] {
                let starts = |s: &str| s.trim_start().starts_with(label);
                assert_eq!(starts(l), starts(en), "{l}");
            }
        }
    }
}

#[test]
fn the_json_status_and_errors_are_english_in_every_language() {
    let c = Computer::signed_in();
    c.runner(&busy_runner());
    let json = LANGS.map(|l| c.out(l, &["status", "--json"]));
    assert!(json.iter().all(|j| *j == json[0]), "{json:?}");
    assert!(json[0].contains("\"running\":true"));
    for args in [
        ["status", "--server", "http://127.0.0.1:2"],
        ["doctor", "--bogus", "x"],
        ["runner", "status", "--task=core/1"],
    ] {
        let ran = LANGS.map(|l| c.cosmea(l, &args));
        assert!(!ran[0].status.success());
        assert!(!err(&ran[0]).is_empty());
        for r in &ran {
            assert_eq!((err(r), out(r)), (err(&ran[0]), out(&ran[0])), "{args:?}");
            assert_eq!(r.status.code(), ran[0].status.code());
        }
    }
}

// ---- `cosmea doctor` -----------------------------------------------------------------------

/// The report's lines, each cut after its state word, check id and `fix:`.
fn doctor_lines(text: &str) -> Vec<(&str, &str)> {
    const STATES: [&str; 5] = ["ok ", "FAILED ", "note ", "skipped ", "    "];
    text.lines()
        .map(|l| match l.get(25..) {
            Some(rest) if rest.starts_with("fix: ") => l.split_at(30),
            Some(_) if STATES.iter().any(|s| l.starts_with(s)) => l.split_at(25),
            _ => ("", l),
        })
        .collect()
}

#[test]
fn doctor_keeps_its_states_ids_and_fixes_in_korean_and_japanese() {
    let healthy = Computer::signed_in();
    healthy.runner(&quiet_runner(false));
    let broken = Computer::new();
    fs::write(broken.cfg().join("runner.toml"), "[a\n").unwrap();
    for (c, line) in [(&healthy, "the token is in"), (&broken, "is not valid")] {
        let run = |lang: &str| {
            let o = c.cosmea(lang, &["doctor"]);
            assert_eq!(o.status.code(), Some(1), "{}", err(&o));
            // The error after the report is English in every language.
            assert!(
                err(&o).ends_with(" required check(s) failed\n"),
                "{}",
                err(&o)
            );
            out(&o)
        };
        let english = run("en");
        assert!(english.contains(line), "{english}");
        for lang in ["ko", "ja"] {
            let text = run(lang);
            let (en, tr) = (doctor_lines(&english), doctor_lines(&text));
            assert_eq!(en.len(), tr.len(), "{text}");
            // The first line is the version and the server's address.
            for ((id, said), (id_en, said_en)) in tr.iter().zip(&en).skip(1) {
                assert_eq!(id, id_en, "{text}");
                assert!(is_in(lang, said), "not translated: {id}{said}");
                // The memory line's values differ from run to run.
                if !id.contains("memory") {
                    for v in values(said_en) {
                        assert!(said.contains(v), "{v} is not in: {said}");
                    }
                }
            }
        }
    }
}

#[test]
fn the_json_report_of_doctor_is_english_in_every_language() {
    let c = Computer::signed_in();
    c.runner(&busy_runner());
    let reports = LANGS.map(|l| {
        let o = c.cosmea(l, &["doctor", "--json"]);
        assert_eq!(o.status.code(), Some(1));
        let mut v: Value = serde_json::from_str(&out(&o)).unwrap();
        for check in v["checks"].as_array_mut().unwrap() {
            if check["id"] == "memory" {
                let text = check["text"].take();
                assert!(text.as_str().unwrap().is_ascii(), "{text}");
            }
        }
        assert!(v.to_string().is_ascii(), "{v}");
        v
    });
    assert_eq!(reports[1], reports[0]);
    assert_eq!(reports[2], reports[0]);
}

#[test]
fn the_locale_picks_the_language_of_a_report() {
    let c = Computer::signed_in();
    // The line of the first check: it is the same from run to run.
    let run = |env: &[(&str, &str)]| {
        let o = Command::new(env!("CARGO_BIN_EXE_cosmea"))
            .arg("doctor")
            .env_clear()
            .env("HOME", &c.0)
            .env("COSMEA_CONFIG_DIR", c.cfg())
            .env("PATH", c.0.join("bin"))
            .envs(env.iter().copied())
            .output()
            .unwrap();
        out(&o).lines().nth(1).unwrap().to_string()
    };
    let english = run(&[]);
    assert!(english.ends_with(" is closed to other users"), "{english}");
    let korean = run(&[("LANG", "ko_KR.UTF-8")]);
    assert!(is_in("ko", &korean), "{korean}");
    assert_eq!(korean, run(&[("COSMEA_LANG", "ko")]));
    assert_eq!(
        run(&[("LANG", "ko_KR.UTF-8"), ("COSMEA_LANG", "en")]),
        english
    );
}
