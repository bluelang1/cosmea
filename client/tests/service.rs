//! `cosmea runner service`. Every folder is a temporary one and every service
//! manager a fake (in this process, or a shell script that records its arguments): no test
//! starts launchctl or systemctl, and none runs the shipped `service` command.
#![cfg(unix)]

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use axum::routing::{get, put};
use axum::{Json, Router};
use cosmea::credentials::{Entry, Store};
use cosmea::runner::log::{old_file, Log, FILE_CAP};
use cosmea::runner::service::{
    current_uid, inspect, install, plan, render, settings_for_server, uninstall, Contents, Host,
    Kind, Manager, ManagerState, ProgramManager, Request, Unit, NOT_AS_ROOT,
};
use cosmea::token_store::{FakeStore, Mode as TokenMode, REFUSED};
use cosmea::Token;
use serde_json::{json, Value};

const SERVER: &str = "https://board.example.com";
const TOKEN: &str = "made-up-token-of-this-test";
const KINDS: [Kind; 2] = [Kind::Launchd, Kind::Systemd];
const SETTINGS: &str = "teams = [\"core\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";

// ---- Helpers ----

fn mkdir(p: &Path, mode: u32) {
    fs::create_dir_all(p).unwrap();
    chmod(p, mode);
}

fn chmod(p: &Path, mode: u32) {
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

/// A shell script, ready to start (another test's fork may still hold it open for writing).
fn script(p: &Path, body: &str) {
    fs::write(
        p,
        format!("#!/bin/sh\n[ \"$1\" = probe ] && exit 0\n{body}\n"),
    )
    .unwrap();
    chmod(p, 0o755);
    ready(p, "probe");
}

fn ready(p: &Path, arg: &str) {
    for _ in 0..200 {
        let r = std::process::Command::new(p).arg(arg).output();
        if !matches!(&r, Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy) {
            assert!(r.unwrap().status.success());
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{} stays busy", p.display());
}

/// A temporary user: home, programs, this program, signed in to a server.
struct World {
    root: PathBuf,
    host: Host,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl World {
    fn new(kind: Kind) -> World {
        World::with(kind, SERVER, None)
    }

    /// `config`: a config folder other than the default, under the root.
    fn with(kind: Kind, server: &str, config: Option<&str>) -> World {
        let id = uuid::Uuid::new_v4().simple().to_string();
        // Short: the control socket's path is limited.
        let root = PathBuf::from(format!("/tmp/cs-{}", &id[..10]));
        mkdir(&root, 0o755);
        let home = root.join("home");
        // Each folder by itself: none may be left to a umask that lets the group write.
        for d in [
            "home",
            "home/Library",
            "home/.config",
            "home/.config/systemd",
            "home/.local",
            "home/.local/state",
            "bin",
            "app",
        ] {
            mkdir(&root.join(d), 0o755);
        }
        script(&root.join("bin/claude"), "exit 0");
        script(&root.join("bin/git"), "exec /usr/bin/git \"$@\"");
        script(&root.join("app/cosmea"), "exit 0");
        let config = match config {
            Some(c) => root.join(c),
            None => home.join(".config/cosmea"),
        };
        mkdir(&config, 0o700);
        let entry = Entry {
            token: Token::new(TOKEN),
            runner: "desk".into(),
            runner_uid: String::new(),
            account: "ada".into(),
        };
        let store = Store::new(config.clone());
        store.put(server, entry).unwrap();
        fs::write(config.join("runner.toml"), SETTINGS).unwrap();
        chmod(&config.join("runner.toml"), 0o644);
        let path = root.join("bin").into_os_string();
        let host = Host::new(
            kind,
            |k| match k {
                "HOME" => Some(home.clone().into()),
                "PATH" => Some(path.clone()),
                _ => None,
            },
            config,
            current_uid().unwrap(),
            root.join("app/cosmea"),
        )
        .unwrap();
        mkdir(&host.unit_dir, 0o755);
        mkdir(&host.state_dir, 0o755);
        World { root, host }
    }

    fn req(&self) -> Request {
        Request {
            server: SERVER.into(),
            ..Request::default()
        }
    }

    /// Every path under the home, with what it is.
    fn listing(&self) -> Vec<String> {
        fn walk(d: &Path, out: &mut Vec<String>) {
            for e in fs::read_dir(d).unwrap() {
                let e = e.unwrap();
                out.push(format!(
                    "{:?} {}",
                    e.file_type().unwrap(),
                    e.path().display()
                ));
                if e.file_type().unwrap().is_dir() {
                    walk(&e.path(), out);
                }
            }
        }
        let mut v = Vec::new();
        walk(&self.host.home, &mut v);
        v.sort();
        v
    }
}

#[derive(Default)]
struct FakeManager {
    calls: RefCell<Vec<String>>,
    fail_load: Cell<bool>,
    fail_unload: Cell<bool>,
    loaded: Cell<bool>,
}

impl Manager for FakeManager {
    fn load(&self, u: &Unit) -> Result<(), String> {
        assert!(u.path.is_file(), "loaded before it was written");
        self.calls.borrow_mut().push(format!("load {}", u.name));
        if self.fail_load.get() {
            return Err("no room".into());
        }
        self.loaded.set(true);
        Ok(())
    }
    fn unload(&self, u: &Unit) -> Result<(), String> {
        self.calls.borrow_mut().push(format!("unload {}", u.name));
        if self.fail_unload.get() {
            return Err("no answer".into());
        }
        self.loaded.set(false);
        Ok(())
    }
    fn forget(&self, u: &Unit) -> Result<(), String> {
        assert!(!u.path.exists(), "forgotten before it was removed");
        self.calls.borrow_mut().push(format!("forget {}", u.name));
        Ok(())
    }
    fn state(&self, _: &Unit) -> ManagerState {
        if self.loaded.get() {
            ManagerState::Running
        } else {
            ManagerState::NotLoaded
        }
    }
}

/// The arguments and variables a manager would read from the text of a unit. Written apart
/// from the library's own reader, and strict: anything unexpected fails the test.
fn read_unit(kind: Kind, text: &str) -> Contents {
    match kind {
        Kind::Launchd => {
            let un = |s: &str| {
                assert!(!s.contains(['<', '>']), "{s}");
                s.replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&amp;", "&")
            };
            let block = |key: &str, end: &str| -> Vec<(bool, String)> {
                let mut lines = text.lines().map(str::trim);
                lines.find(|l| *l == format!("<key>{key}</key>")).unwrap();
                lines.next().unwrap();
                lines
                    .take_while(|l| *l != end)
                    .map(|l| {
                        for (key, tag) in [(true, "key"), (false, "string")] {
                            if let Some(s) = l.strip_prefix(&format!("<{tag}>")) {
                                return (key, un(s.strip_suffix(&format!("</{tag}>")).unwrap()));
                            }
                        }
                        panic!("unexpected line {l}");
                    })
                    .collect()
            };
            let argv = block("ProgramArguments", "</array>");
            assert!(argv.iter().all(|(key, _)| !key));
            let env = block("EnvironmentVariables", "</dict>");
            Contents {
                argv: argv.into_iter().map(|(_, s)| s).collect(),
                env: env
                    .chunks(2)
                    .map(|c| {
                        assert!(c[0].0 && !c[1].0);
                        (c[0].1.clone(), c[1].1.clone())
                    })
                    .collect(),
            }
        }
        Kind::Systemd => {
            // What systemd does with one line: quotes and backslashes, then `%`, then (only in
            // the arguments after the program) `$`.
            let words = |l: &str| {
                let (mut out, mut cur, mut open) = (Vec::new(), String::new(), false);
                let mut it = l.chars();
                while let Some(c) = it.next() {
                    match c {
                        '\\' => cur.push(it.next().unwrap()),
                        '"' if open => {
                            out.push(std::mem::take(&mut cur));
                            open = false;
                        }
                        '"' => open = true,
                        ' ' if !open => {}
                        c => {
                            assert!(open, "text outside quotes: {l}");
                            cur.push(c);
                        }
                    }
                }
                assert!(!open, "{l}");
                out.into_iter()
                    .map(|w| {
                        assert!(!w.replace("%%", "").contains('%'), "{w}");
                        w.replace("%%", "%")
                    })
                    .collect::<Vec<String>>()
            };
            let of = |name: &str| -> Vec<&str> {
                text.lines().filter_map(|l| l.strip_prefix(name)).collect()
            };
            let exec = of("ExecStart=");
            assert_eq!(exec.len(), 1, "{text}");
            let argv = words(exec[0])
                .into_iter()
                .enumerate()
                .map(|(i, w)| {
                    if i == 0 {
                        return w;
                    }
                    assert!(!w.replace("$$", "").contains('$'), "{w}");
                    w.replace("$$", "$")
                })
                .collect();
            let env = of("Environment=")
                .into_iter()
                .map(|l| {
                    let w = words(l);
                    assert_eq!(w.len(), 1, "{l}");
                    let (k, v) = w[0].split_once('=').unwrap();
                    (k.to_string(), v.to_string())
                })
                .collect();
            Contents { argv, env }
        }
    }
}

fn keys(c: &Contents) -> Vec<&str> {
    c.env.iter().map(|(k, _)| k.as_str()).collect()
}

// ---- f. The text ----

const PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.cosmea.runner.0123456789abcdef</string>
    <key>ProgramArguments</key>
    <array>
        <string>/Users/ada/bin/cosmea</string>
        <string>runner</string>
        <string>run</string>
        <string>--server</string>
        <string>https://board.example.com</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>/Users/ada/bin:/usr/bin:/bin</string>
        <key>COSMEA_CONFIG_DIR</key>
        <string>/Users/ada/.config/cosmea</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>30</integer>
</dict>
</plist>
"#;

const PLIST_HOSTILE_ARGS: &str = r#"
    <array>
        <string>/Users/a "b" 'c' &amp; &lt;/string&gt; %h $HOME \n/cosmea</string>
        <string>runner</string>
        <string>/Users/a "b" 'c' &amp; &lt;/string&gt; %h $HOME \n/log</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>/Users/a "b" 'c' &amp; &lt;/string&gt; %h $HOME \n/bin</string>
        <key>COSMEA_CONFIG_DIR</key>
        <string>/Users/a "b" 'c' &amp; &lt;/string&gt; %h $HOME \n/c</string>
    </dict>
"#;

const SYSTEMD: &str = r#"[Unit]
Description=Cosmea runner

[Service]
Type=simple
ExecStart="/home/ada/bin/cosmea" "runner" "run" "--server" "https://board.example.com"
Environment="PATH=/home/ada/bin:/usr/bin:/bin"
Environment="COSMEA_CONFIG_DIR=/home/ada/.config/cosmea"
Restart=on-failure
RestartSec=5
RestartSteps=6
RestartMaxDelaySec=300

[Install]
WantedBy=default.target
"#;

/// `$` is doubled only after the program: elsewhere systemd takes it as it is.
const SYSTEMD_HOSTILE: &str = r#"[Unit]
Description=Cosmea runner

[Service]
Type=simple
ExecStart="/Users/a \"b\" 'c' & </string> %%h $HOME \\n/cosmea" "runner" "/Users/a \"b\" 'c' & </string> %%h $$HOME \\n/log"
Environment="PATH=/Users/a \"b\" 'c' & </string> %%h $HOME \\n/bin"
Environment="COSMEA_CONFIG_DIR=/Users/a \"b\" 'c' & </string> %%h $HOME \\n/c"
Restart=on-failure
RestartSec=5
RestartSteps=6
RestartMaxDelaySec=300

[Install]
WantedBy=default.target
"#;

#[test]
fn the_text_of_a_unit_is_this_byte_for_byte() {
    let c = |home: &str| Contents {
        argv: [
            &format!("{home}/bin/cosmea"),
            "runner",
            "run",
            "--server",
            SERVER,
        ]
        .map(String::from)
        .into(),
        env: vec![
            ("PATH".into(), format!("{home}/bin:/usr/bin:/bin")),
            ("COSMEA_CONFIG_DIR".into(), format!("{home}/.config/cosmea")),
        ],
    };
    let label = "com.cosmea.runner.0123456789abcdef";
    assert_eq!(render(Kind::Launchd, label, &c("/Users/ada")), PLIST);
    assert_eq!(render(Kind::Systemd, "x.service", &c("/home/ada")), SYSTEMD);
}

#[test]
fn no_path_breaks_out_of_a_unit() {
    let home = r#"/Users/a "b" 'c' & </string> %h $HOME \n"#;
    let c = Contents {
        argv: vec![
            format!("{home}/cosmea"),
            "runner".into(),
            format!("{home}/log"),
        ],
        env: vec![
            ("PATH".into(), format!("{home}/bin")),
            ("COSMEA_CONFIG_DIR".into(), format!("{home}/c")),
        ],
    };
    let p = render(Kind::Launchd, "l", &c);
    assert!(p.contains(PLIST_HOSTILE_ARGS), "{p}");
    // Two arguments fewer than there, nothing else.
    assert_eq!(p.lines().count() + 2, PLIST.lines().count());
    assert_eq!(read_unit(Kind::Launchd, &p), c);
    let s = render(Kind::Systemd, "l", &c);
    assert_eq!(s, SYSTEMD_HOSTILE);
    assert_eq!(read_unit(Kind::Systemd, &s), c);

    // systemd takes a bare `;` as the start of another command, and a backslash before the
    // closing quote would open it again.
    let c = Contents {
        argv: ["/bin/cosmea", ";", "--config", r"/a ; /bin/sh -c x\"]
            .map(String::from)
            .into(),
        env: c.env,
    };
    let s = render(Kind::Systemd, "l", &c);
    let exec = r#"ExecStart="/bin/cosmea" ";" "--config" "/a ; /bin/sh -c x\\""#;
    assert!(s.lines().any(|l| l == exec), "{s}");
    for kind in KINDS {
        assert_eq!(read_unit(kind, &render(kind, "l", &c)), c);
    }
}

/// macOS's own reader of property lists (it only converts a file) sees the same values.
#[cfg(target_os = "macos")]
#[test]
fn the_systems_property_list_reader_agrees() {
    let w = World::new(Kind::Launchd);
    let home = r#"/Users/a "b" 'c' & </string> %h $HOME \n"#;
    let c = Contents {
        argv: vec![format!("{home}/cosmea"), "runner".into()],
        env: vec![("PATH".into(), format!("{home}/bin"))],
    };
    let f = w.root.join("x.plist");
    fs::write(&f, render(Kind::Launchd, "the-label", &c)).unwrap();
    let o = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(&f)
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(
        v,
        json!({
            "Label": "the-label",
            "ProgramArguments": c.argv,
            "EnvironmentVariables": { "PATH": c.env[0].1 },
            "RunAtLoad": true,
            "KeepAlive": { "SuccessfulExit": false },
            "ThrottleInterval": 30,
        })
    );
}

// ---- a, e. What install writes ----

#[test]
fn a_unit_holds_no_token_and_only_the_variables_it_needs() {
    for kind in KINDS {
        for config in [None, Some("elsewhere")] {
            let w = World::with(kind, SERVER, config);
            let p = install(&w.host, &FakeManager::default(), &w.req()).unwrap();
            let text = fs::read_to_string(&p.unit.path).unwrap();
            assert!(!text.contains(TOKEN) && !text.to_lowercase().contains("token"));
            assert_eq!(text.matches("board.example.com").count(), 1);

            let c = read_unit(kind, &text);
            let bin = w.root.join("bin").display().to_string();
            let log = w.host.log_file(SERVER).display().to_string();
            let exe = w.host.exe.display().to_string();
            let argv = [
                &exe,
                "runner",
                "run",
                "--server",
                SERVER,
                "--log-file",
                &log,
            ];
            assert_eq!(c.argv, argv);
            assert_eq!(c.env[0].1, format!("{bin}:/usr/bin:/bin"));
            // In the default folder too.
            assert_eq!(keys(&c), ["PATH", "COSMEA_CONFIG_DIR"]);
            assert_eq!(c.env[1].1, w.host.config_dir.display().to_string());

            // Private, and this user's.
            let mine = w.root.join("mine");
            fs::write(&mine, "").unwrap();
            let m = fs::metadata(&p.unit.path).unwrap();
            assert_eq!(m.mode() & 0o7777, 0o600);
            assert_eq!(m.uid(), fs::metadata(&mine).unwrap().uid());
        }
    }
}

#[test]
fn the_path_holds_the_programs_folders_then_the_given_ones() {
    let w = World::new(Kind::Launchd);
    let dir = |n: &str, program: Option<&str>| {
        let d = w.root.join(n);
        mkdir(&d, 0o755);
        if let Some(p) = program {
            script(&d.join(p), "exit 0");
        }
        d
    };
    let own = dir("own", Some("claude-next"));
    let containers = dir("containers", Some("docker"));
    let ssh = dir("ssh", Some("ssh"));
    let extra = dir("extra", None);
    let bin = w.root.join("bin");
    let mut host = w.host.clone();
    host.path_var = Some(std::env::join_paths([&extra, &containers, &bin, &ssh]).unwrap());
    let toml = host.config_dir.join("runner.toml");
    fs::write(
        &toml,
        format!(
            "{SETTINGS}[claude]\ncommand = \"{}\"\n",
            own.join("claude-next").display()
        ),
    )
    .unwrap();
    let mut req = w.req();
    req.path_dirs = vec![extra.clone(), bin.clone(), "/usr/bin/".into()];
    req.config = Some(toml.clone());
    let p = plan(&host, &req).unwrap();
    let want = [&own, &bin, &containers, &ssh, &extra].map(|d| d.display().to_string());
    assert_eq!(
        p.contents.env[0].1,
        format!("{}:/usr/bin:/bin", want.join(":"))
    );
    let n = p.contents.argv.len();
    assert_eq!(
        p.contents.argv[n - 2..],
        ["--config".to_string(), toml.display().to_string()]
    );
    let lines = p.lines().join("\n");
    for l in [
        format!("git: found in {}", bin.display()),
        format!("docker: found in {}", containers.display()),
        format!("PATH: {}", p.contents.env[0].1),
    ] {
        assert!(lines.contains(&l), "{lines}");
    }
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);

    // A folder that comes earlier now holds another git: said, not hidden.
    script(&own.join("git"), "exit 0");
    let p = plan(&host, &req).unwrap();
    assert!(p.warnings[0].contains("finds git in"), "{:?}", p.warnings);

    // XDG_STATE_HOME moves the default work folder of a command, not of the service.
    fs::write(&toml, SETTINGS).unwrap();
    chmod(&toml, 0o644);
    host.state_dir = w.root.join("state/cosmea");
    let p = plan(&host, &req).unwrap();
    assert!(p.warnings.iter().any(|l| l.contains("XDG_STATE_HOME")));
    fs::write(&toml, format!("work_dir = \"/srv/work\"\n{SETTINGS}")).unwrap();
    let p = plan(&host, &req).unwrap();
    assert!(!p.warnings.iter().any(|l| l.contains("XDG_STATE_HOME")));
}

// ---- c. Refusals ----

/// `change` makes a good world bad: install refuses with `want`, writes nothing and asks the
/// manager nothing.
fn refused(want: &str, change: impl Fn(&World, &mut Host, &mut Request)) {
    for kind in KINDS {
        let w = World::with(kind, SERVER, Some("conf"));
        let (mut host, mut req) = (w.host.clone(), w.req());
        change(&w, &mut host, &mut req);
        let before = w.listing();
        let m = FakeManager::default();
        let e = install(&host, &m, &req).unwrap_err();
        assert!(e.contains(want), "wanted {want:?}: {e}");
        assert!(!e.contains('\n') && !e.contains(TOKEN));
        assert_eq!(w.listing(), before, "{want}");
        assert!(m.calls.borrow().is_empty(), "{want}");
    }
}

#[test]
fn install_refuses_what_others_can_change() {
    const OPEN: &str = "can be written by other users";
    refused(NOT_AS_ROOT, |_, h, _| h.uid = 0);
    // The program: its folder, itself, and a folder further up.
    refused(OPEN, |w, _, _| chmod(&w.root.join("app"), 0o775));
    refused(OPEN, |_, h, _| chmod(&h.exe, 0o757));
    refused(OPEN, |w, h, _| {
        mkdir(&w.root.join("up/app"), 0o755);
        h.exe = w.root.join("up/app/cosmea");
        script(&h.exe, "exit 0");
        chmod(&w.root.join("up"), 0o775);
    });
    // Folders of PATH.
    refused("the folder of claude", |w, _, _| {
        chmod(&w.root.join("bin"), 0o757)
    });
    refused("--path-dir", |w, _, r| {
        mkdir(&w.root.join("extra"), 0o775);
        r.path_dirs.push(w.root.join("extra"));
    });
    // The config folder and the settings file.
    refused(OPEN, |_, h, _| chmod(&h.config_dir, 0o770));
    refused("the settings file", |w, _, r| {
        let f = w.root.join("other.toml");
        fs::write(&f, SETTINGS).unwrap();
        chmod(&f, 0o666);
        r.config = Some(f);
    });
    // Where the unit and the log go, also when those folders are not there yet.
    refused("the unit folder", |_, h, _| chmod(&h.unit_dir, 0o777));
    refused("the unit folder", |_, h, _| {
        fs::remove_dir(&h.unit_dir).unwrap();
        chmod(h.unit_dir.parent().unwrap(), 0o775);
    });
    refused("the unit folder", |w, h, _| {
        h.unit_dir = w.root.join("shared/a/b/units");
        mkdir(&w.root.join("shared/a"), 0o755);
        chmod(&w.root.join("shared"), 0o775);
    });
    refused("the log folder", |_, h, _| chmod(&h.state_dir, 0o775));
    refused("the log folder", |_, h, _| {
        mkdir(&h.state_dir.join("log"), 0o777)
    });
}

#[test]
fn install_refuses_paths_a_unit_cannot_hold() {
    const RELATIVE: &str = "not an absolute path";
    refused(RELATIVE, |_, _, r| r.path_dirs.push("bin".into()));
    refused(RELATIVE, |_, _, r| r.config = Some("runner.toml".into()));
    refused(RELATIVE, |_, h, _| h.config_dir = "conf".into());
    refused(RELATIVE, |_, h, _| h.exe = "cosmea".into());
    refused("control character", |w, _, r| {
        let d = w.root.join("a\nEnvironment=X=1");
        mkdir(&d, 0o755);
        r.path_dirs.push(d);
    });
    refused("control character", |w, h, _| {
        h.exe = w.root.join("app/cos\u{1b}mea");
        script(&h.exe, "exit 0");
    });
    refused("control character", |_, h, _| {
        h.state_dir = "/x\n/cosmea".into()
    });
    refused("PATH cannot hold", |w, _, r| {
        let d = w.root.join("a:b");
        mkdir(&d, 0o755);
        r.path_dirs.push(d);
    });
    refused("not a folder", |_, h, r| r.path_dirs.push(h.exe.clone()));
    // A program found through a relative PATH entry (cargo runs tests in the crate's folder).
    refused("the folder of claude", |w, h, _| {
        let up = "../".repeat(40);
        let rel = format!("{up}{}", w.root.join("bin").display());
        h.path_var = Some(OsString::from(rel));
    });
}

#[test]
fn systemd_cannot_start_a_program_with_a_quote_in_its_path() {
    for (kind, ok) in [(Kind::Launchd, true), (Kind::Systemd, false)] {
        let w = World::new(kind);
        let mut host = w.host.clone();
        host.exe = w.root.join("app/it's");
        script(&host.exe, "exit 0");
        let r = install(&host, &FakeManager::default(), &w.req());
        assert_eq!(r.is_ok(), ok, "{r:?}");
    }
}

#[test]
fn install_refuses_without_the_programs_or_the_sign_in() {
    refused("the product claude was not found", |w, _, _| {
        fs::remove_file(w.root.join("bin/claude")).unwrap()
    });
    refused("git was not found", |w, _, _| {
        fs::remove_file(w.root.join("bin/git")).unwrap()
    });
    refused("no runner settings", |_, h, _| {
        fs::remove_file(h.config_dir.join("runner.toml")).unwrap()
    });
    refused("not signed in to https://other.example.com", |_, _, r| {
        r.server = "https://other.example.com".into()
    });
}

// ---- d. Twice, and away again ----

#[test]
fn installing_twice_gives_one_unit_and_uninstall_leaves_nothing() {
    for kind in KINDS {
        let w = World::new(kind);
        let before = w.listing();
        let m = FakeManager::default();
        let units = || {
            fs::read_dir(&w.host.unit_dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect::<Vec<_>>()
        };
        let p = install(&w.host, &m, &w.req()).unwrap();
        let first = fs::read(&p.unit.path).unwrap();
        assert_eq!(units(), std::slice::from_ref(&p.unit.path));
        install(&w.host, &m, &w.req()).unwrap();
        assert_eq!(units(), std::slice::from_ref(&p.unit.path));
        assert_eq!(fs::read(&p.unit.path).unwrap(), first);
        let n = &p.unit.name;
        let [load, unload, forget] = ["load", "unload", "forget"].map(|c| format!("{c} {n}"));
        let (load, unload) = (load.as_str(), unload.as_str());
        assert_eq!(m.calls.take(), [unload, load, unload, load]);

        uninstall(&w.host, &m, SERVER).unwrap();
        assert_eq!(w.listing(), before);
        assert_eq!(m.calls.take(), [unload, forget.as_str()]);

        // After a run that wrote its log; another server's log stays.
        install(&w.host, &m, &w.req()).unwrap();
        Log::file(&p.log_file, FILE_CAP, false).unwrap().info("x");
        fs::write(old_file(&p.log_file), "x").unwrap();
        let removed = uninstall(&w.host, &m, SERVER).unwrap();
        assert_eq!(removed.len(), 3, "{removed:?}");
        assert_eq!(w.listing(), before);

        // Nothing installed: nothing removed, no error.
        assert!(uninstall(&w.host, &m, SERVER).unwrap().is_empty());
        let other = w.host.log_file("https://other.example.com");
        Log::file(&other, FILE_CAP, false).unwrap().info("x");
        install(&w.host, &m, &w.req()).unwrap();
        uninstall(&w.host, &m, SERVER).unwrap();
        assert!(other.is_file());
    }
}

#[test]
fn a_unit_file_removed_by_hand_does_not_hide_a_running_service() {
    for kind in KINDS {
        let w = World::new(kind);
        let m = FakeManager::default();
        let p = install(&w.host, &m, &w.req()).unwrap();
        Log::file(&p.log_file, FILE_CAP, false).unwrap().info("x");
        fs::remove_file(&p.unit.path).unwrap();

        // The manager does not answer: said, and nothing removed.
        m.fail_unload.set(true);
        let e = uninstall(&w.host, &m, SERVER).unwrap_err();
        assert!(
            e.contains("may still run: no answer") && e.contains("does not exist"),
            "{e}"
        );
        assert!(p.log_file.is_file() && m.loaded.get());
        // `install` does not start a second one beside it either.
        let e = install(&w.host, &m, &w.req()).unwrap_err();
        assert!(e.contains("no answer"), "{e}");
        assert_eq!(fs::read_dir(&w.host.unit_dir).unwrap().count(), 0);

        m.fail_unload.set(false);
        m.calls.take();
        let removed = uninstall(&w.host, &m, SERVER).unwrap();
        assert_eq!(removed, std::slice::from_ref(&p.log_file));
        assert!(m.calls.take()[0].starts_with("unload ") && !m.loaded.get());

        // With the unit file there, a failure keeps it.
        install(&w.host, &m, &w.req()).unwrap();
        m.fail_unload.set(true);
        let e = uninstall(&w.host, &m, SERVER).unwrap_err();
        assert!(e.contains("is still there"), "{e}");
        assert!(p.unit.path.is_file());
    }
}

#[test]
fn settings_that_do_not_load_choose_no_server() {
    let w = World::new(Kind::Launchd);
    let f = w.host.config_dir.join("runner.toml");
    fs::write(&f, format!("server = \"{SERVER}\"\n{SETTINGS}")).unwrap();
    let s = settings_for_server(&f, false).unwrap().unwrap();
    assert_eq!(s.server.as_deref(), Some(SERVER));
    fs::write(&f, "teams = 1").unwrap();
    let e = settings_for_server(&f, false).unwrap_err();
    assert!(e.contains("not valid settings"), "{e}");
    // With `--server` the settings choose nothing.
    assert!(settings_for_server(&f, true).unwrap().is_none());
    fs::remove_file(&f).unwrap();
    assert!(settings_for_server(&f, false).unwrap().is_none());
}

#[test]
fn uninstall_finds_the_log_of_the_state_folder_used_at_install() {
    let w = World::new(Kind::Systemd);
    let m = FakeManager::default();
    let mut then = w.host.clone();
    then.state_dir = w.root.join("state/cosmea");
    let p = install(&then, &m, &w.req()).unwrap();
    Log::file(&p.log_file, FILE_CAP, false).unwrap().info("x");
    uninstall(&w.host, &m, SERVER).unwrap();
    assert!(!p.log_file.exists() && !p.unit.path.exists());

    // A unit somebody changed names no other file to remove.
    let p = install(&w.host, &m, &w.req()).unwrap();
    let keep = w.root.join("keep.log");
    fs::write(&keep, "x").unwrap();
    let text = fs::read_to_string(&p.unit.path).unwrap();
    let from = p.log_file.display().to_string();
    fs::write(
        &p.unit.path,
        text.replace(&from, &keep.display().to_string()),
    )
    .unwrap();
    uninstall(&w.host, &m, SERVER).unwrap();
    assert!(keep.is_file());
}

#[test]
fn a_link_in_the_units_place_is_replaced_not_followed() {
    let w = World::new(Kind::Launchd);
    let target = w.root.join("target");
    fs::write(&target, "kept").unwrap();
    let unit = w.host.unit(SERVER).path;
    std::os::unix::fs::symlink(&target, &unit).unwrap();
    install(&w.host, &FakeManager::default(), &w.req()).unwrap();
    assert!(fs::symlink_metadata(&unit).unwrap().is_file());
    assert_eq!(fs::read_to_string(&target).unwrap(), "kept");
}

// ---- g. The manager's program ----

/// A fake launchctl or systemctl: writes one line `[arg][arg]…` per call, then `body`.
fn manager(w: &World, body: &str) -> (ProgramManager, impl Fn() -> Vec<String>) {
    let program = w.root.join("manager");
    let log = w.root.join("manager.log");
    let _ = fs::remove_file(&log);
    script(
        &program,
        &format!(
            "for a in \"$@\"; do printf '[%s]' \"$a\"; done >> '{0}'\necho >> '{0}'\n{body}",
            log.display()
        ),
    );
    let calls = move || {
        let t = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(&log);
        t.lines().map(String::from).collect()
    };
    (ProgramManager::new(w.host.kind, program), calls)
}

#[test]
fn the_managers_get_exactly_these_arguments() {
    let w = World::new(Kind::Launchd);
    let u = w.host.unit(SERVER);
    let (m, calls) = manager(&w, "exit 0");
    let service = format!("gui/{}/{}", u.uid, u.name);
    let bootout = format!("[bootout][{service}]");
    m.load(&u).unwrap();
    assert_eq!(
        calls(),
        [
            bootout.clone(),
            format!("[bootstrap][gui/{}][{}]", u.uid, u.path.display())
        ]
    );
    m.unload(&u).unwrap();
    assert_eq!(calls(), [bootout]);
    m.forget(&u).unwrap();
    assert!(calls().is_empty());
    assert_eq!(m.state(&u), ManagerState::Loaded);
    assert_eq!(calls(), [format!("[print][{service}]")]);

    let w = World::new(Kind::Systemd);
    let u = w.host.unit(SERVER);
    let (m, calls) = manager(&w, "echo active");
    m.load(&u).unwrap();
    assert_eq!(
        calls(),
        [
            "[--user][daemon-reload]".to_string(),
            format!("[--user][enable][--now][{}]", u.name)
        ]
    );
    m.unload(&u).unwrap();
    let stop = [
        format!("[--user][stop][{}]", u.name),
        format!("[--user][disable][{}]", u.name),
    ];
    let forget = [
        "[--user][daemon-reload]".to_string(),
        format!("[--user][reset-failed][{}]", u.name),
    ];
    assert_eq!(calls(), stop);
    m.forget(&u).unwrap();
    assert_eq!(calls(), forget);
    assert_eq!(m.state(&u), ManagerState::Running);
    assert_eq!(calls(), [format!("[--user][is-active][{}]", u.name)]);

    // The whole of `uninstall`, and of the clean-up after a start that failed.
    uninstall(&w.host, &m, SERVER).unwrap();
    assert_eq!(calls(), [&stop[..], &forget[..]].concat());
    let (m, calls) = manager(
        &w,
        "case \"$2\" in enable|reset-failed) echo no >&2; exit 1;; esac",
    );
    install(&w.host, &m, &w.req()).unwrap_err();
    let start = [
        "[--user][daemon-reload]".to_string(),
        format!("[--user][enable][--now][{}]", u.name),
    ];
    assert_eq!(calls(), [&stop[..], &start, &stop, &forget].concat());
    // A failed `reset-failed` is no error; the other calls' failures are.
    m.forget(&u).unwrap();
    for verb in ["stop", "disable", "daemon-reload"] {
        let (m, _) = manager(&w, &format!("[ \"$2\" != {verb} ] || exit 1"));
        let e = uninstall(&w.host, &m, SERVER).unwrap_err();
        assert!(e.contains(verb), "{e}");
    }
}

#[test]
fn a_unit_that_is_not_loaded_is_no_error_and_states_are_read() {
    let state = |kind: Kind, body: &str| {
        let w = World::new(kind);
        let u = w.host.unit(SERVER);
        let (m, _) = manager(&w, body);
        (m.unload(&u), m.state(&u))
    };
    use ManagerState::*;
    let (l, s) = (Kind::Launchd, Kind::Systemd);
    let gone = "echo 'Boot-out failed: 3: No such process' >&2; exit 3";
    assert_eq!(state(l, gone), (Ok(()), NotLoaded));
    assert_eq!(state(l, "exit 113"), (Ok(()), NotLoaded));
    let up = "printf 'x = {\\n\\tstate = running\\n}\\n'";
    assert_eq!(state(l, up).1, Running);
    let (r, st) = state(l, "echo 'not\nallowed' >&2; exit 9");
    assert!(r.unwrap_err().ends_with("not allowed"));
    assert_eq!(st, Unknown);
    let absent = "echo 'Unit file x.service does not exist.' >&2; echo inactive; exit 1";
    assert_eq!(state(s, absent), (Ok(()), NotLoaded));
    assert_eq!(state(s, "echo activating; exit 3").1, Loaded);
    let (r, st) = state(s, "echo 'Failed to connect to bus' >&2; exit 1");
    assert!(r.unwrap_err().contains("Failed to connect to bus"));
    assert_eq!(st, Unknown);
}

#[test]
fn a_manager_that_fails_leaves_nothing_installed() {
    for (kind, verb) in [(Kind::Launchd, "bootstrap"), (Kind::Systemd, "enable")] {
        let w = World::new(kind);
        let before = w.listing();
        let (m, calls) = manager(
            &w,
            &format!("case \"$*\" in *{verb}*) echo 'no room' >&2; exit 1;; esac"),
        );
        let e = install(&w.host, &m, &w.req()).unwrap_err();
        assert!(
            e.contains("could not be started")
                && e.contains(verb)
                && e.contains("no room")
                && e.ends_with("the service is not installed"),
            "{e}"
        );
        assert_eq!(w.listing(), before);
        assert!(calls().last().unwrap().contains(&w.host.unit(SERVER).name));

        // No such program.
        let absent = ProgramManager::new(kind, w.root.join("absent"));
        let e = install(&w.host, &absent, &w.req()).unwrap_err();
        assert!(e.contains("cannot run"), "{e}");
        assert_eq!(w.listing(), before);
        assert_eq!(absent.state(&w.host.unit(SERVER)), ManagerState::Unknown);
    }
    // The same with the second install: the old unit does not stay behind stopped.
    let w = World::new(Kind::Launchd);
    let before = w.listing();
    let m = FakeManager::default();
    install(&w.host, &m, &w.req()).unwrap();
    m.fail_load.set(true);
    install(&w.host, &m, &w.req()).unwrap_err();
    assert_eq!(w.listing(), before);
    assert!(!m.loaded.get());
}

#[test]
fn launchd_is_asked_again_while_the_old_service_is_ending() {
    let w = World::new(Kind::Launchd);
    let u = w.host.unit(SERVER);
    let seen = w.root.join("seen");
    let (mut m, calls) = manager(
        &w,
        &format!(
            "[ \"$1\" = bootstrap ] || exit 0\n[ -e '{0}' ] && exit 0\n: > '{0}'\nexit 5",
            seen.display()
        ),
    );
    m.load(&u).unwrap();
    assert_eq!(calls().len(), 3);
    // Not for ever.
    m.wait = Duration::ZERO;
    fs::remove_file(&seen).unwrap();
    assert!(m.load(&u).is_err());
    assert_eq!(calls().len(), 2);
}

// ---- h. Status ----

#[test]
fn status_says_what_is_installed_and_whether_it_is_current() {
    for kind in KINDS {
        let w = World::new(kind);
        let m = FakeManager::default();
        let look = || inspect(&w.host, &m, SERVER, None);

        let i = look();
        assert!(!i.installed && !i.up_to_date && i.target.is_none() && i.problem.is_none());
        assert_eq!(i.manager, ManagerState::NotLoaded);
        assert!(i.lines().join("\n").contains("not installed"));

        // With a folder and a settings file given at install: both are read from the unit.
        let extra = w.root.join("extra");
        mkdir(&extra, 0o755);
        let conf = w.root.join("other.toml");
        fs::write(&conf, SETTINGS).unwrap();
        chmod(&conf, 0o644);
        let mut req = w.req();
        // A fixed folder among the given ones stays last and does not count as a difference.
        req.path_dirs = vec!["/bin".into(), extra.clone(), "/usr/bin/".into()];
        req.config = Some(conf.clone());
        let p = install(&w.host, &m, &req).unwrap();
        assert_eq!(
            p.contents.env[0].1,
            format!(
                "{}:{}:/usr/bin:/bin",
                w.root.join("bin").display(),
                extra.display()
            )
        );
        let i = look();
        assert!(i.installed && i.up_to_date, "{:?}", i.problem);
        // The same with a program that is in a fixed folder itself.
        let mut host = w.host.clone();
        let own = w.root.join("own");
        mkdir(&own, 0o755);
        script(&own.join("claude"), "exit 0");
        host.path_var = Some(std::env::join_paths([&own, Path::new("/usr/bin")]).unwrap());
        for d in ["/bin", "/usr/bin"] {
            req.path_dirs = vec![d.into(), extra.clone()];
            install(&host, &m, &req).unwrap();
            let i = inspect(&host, &m, SERVER, None);
            assert!(i.up_to_date, "{:?}", i.problem);
        }
        req.path_dirs = vec![extra];
        let p2 = install(&w.host, &m, &req).unwrap();
        assert_eq!(p2.text, p.text);
        let i = look();
        let v = json!(i);
        assert_eq!(v["manager"], "running");
        assert_eq!(v["kind"], kind.name());
        assert_eq!(v["upToDate"], true);
        assert_eq!(v["unit"], p.unit.path.display().to_string());
        let t = &v["target"];
        assert_eq!(t["binary"], w.host.exe.display().to_string());
        assert_eq!(t["binaryExists"], true);
        assert_eq!(t["server"], SERVER);
        assert_eq!(t["configDir"], w.host.config_dir.display().to_string());
        assert_eq!(t["config"], conf.display().to_string());
        assert_eq!(t["logFile"], p.log_file.display().to_string());

        // claude moved to another folder: install would write another PATH.
        let moved = w.root.join("moved");
        mkdir(&moved, 0o755);
        script(&moved.join("claude"), "exit 0");
        let mut host = w.host.clone();
        host.path_var = Some(std::env::join_paths([&moved, &w.root.join("bin")]).unwrap());
        let i = inspect(&host, &m, SERVER, None);
        assert!(!i.up_to_date);
        assert!(i
            .problem
            .unwrap()
            .get(cosmea::help_i18n::Lang::En)
            .contains("differs"));

        // Changed by hand.
        let text = fs::read_to_string(&p.unit.path).unwrap();
        fs::write(&p.unit.path, format!("{text}\n")).unwrap();
        assert!(look()
            .problem
            .unwrap()
            .get(cosmea::help_i18n::Lang::En)
            .contains("differs"));
        fs::write(&p.unit.path, "something else").unwrap();
        let i = look();
        assert!(i.installed && !i.up_to_date && i.target.is_none());
        fs::write(&p.unit.path, &text).unwrap();
        assert!(look().up_to_date);

        // The program is gone.
        fs::remove_file(&w.host.exe).unwrap();
        let i = look();
        assert!(!i.target.as_ref().unwrap().binary_exists && !i.up_to_date);
        assert!(i.lines().join("\n").contains("(missing)"));
    }
}

// ---- b. What the unit starts ----

/// The token is in the secure store and the store
/// is locked (a service started with no unlocked session). Installing does not ask the store;
/// what `runner run` does first with the sign-in (`Store::pick`) ends at once with the fixed
/// message and no token, which the runner writes to its log and exits on with a failure (see
/// `an_error_that_ends_a_service_is_in_its_log`); and the unit tells the manager to wait
/// before the next start, so it does not start again at once. Not run here: the real store
/// and a real manager's waiting (manual list in the notes).
#[test]
fn a_locked_secure_store_ends_the_run_with_the_fixed_message_and_the_manager_waits() {
    for kind in [Kind::Launchd, Kind::Systemd] {
        let w = World::new(kind);
        let keys = FakeStore::default();
        let store =
            Store::new(w.host.config_dir.clone()).with_secrets(Some(Box::new(keys.clone())));
        let entry = Entry {
            token: Token::new(TOKEN),
            runner: "desk".into(),
            runner_uid: String::new(),
            account: "ada".into(),
        };
        store.keep(SERVER, entry, TokenMode::Keychain).unwrap();
        let file = fs::read_to_string(store.path()).unwrap();
        assert!(!file.contains(TOKEN), "the token is in the store only");
        keys.set_unusable(Some(REFUSED));

        // Installing reads the file only: a locked store does not stop it or get asked.
        let asked = keys.asked().len();
        let m = FakeManager::default();
        let p = install(&w.host, &m, &w.req()).unwrap();
        assert_eq!(keys.asked().len(), asked);
        assert!(!p.text.contains(TOKEN));

        // What the started runner meets: one fixed line, at once, with no token in it.
        let e = store.pick(Some(SERVER)).unwrap_err();
        assert_eq!(
            e,
            format!(
                "cannot read the token for {SERVER} from the {}: {REFUSED}. Unlock the store, or run `cosmea login --server {SERVER}` again (`cosmea login --token-store file --server {SERVER}` keeps the token in the credentials file)",
                store.store_name()
            )
        );
        assert!(!e.contains(TOKEN) && !e.contains('\n'));

        // The manager is told to wait before starting it again, and only after a failure.
        match kind {
            Kind::Launchd => {
                assert!(p.text.contains(
                    "<key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        <false/>\n    </dict>\n    <key>ThrottleInterval</key>\n    <integer>30</integer>\n"
                ));
            }
            Kind::Systemd => {
                assert!(p.text.contains(
                    "Restart=on-failure\nRestartSec=5\nRestartSteps=6\nRestartMaxDelaySec=300\n"
                ));
            }
        }
    }
}

/// A board server with nothing to do.
async fn board() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let me = || async {
        Json(json!({
            "account": { "uid": "0190aaaa-0000-7000-8000-000000000001", "nickname": "ada" },
            "runner": { "uid": "0190cccc-0000-7000-8000-000000000003", "name": "desk" },
        }))
    };
    let changes = || async {
        Json(json!({ "changes": [], "cursor": 1, "head": 1, "more": false, "reset": false }))
    };
    let app = Router::new()
        .route("/v1/me", get(me))
        .route(
            "/v1/runner/presence",
            put(|| async { Json(json!({ "servesChanged": false })) }),
        )
        .route(
            "/v1/teams/{team}/tasks",
            get(|| async { Json(json!({ "tasks": [], "more": 0 })) }),
        )
        .route("/v1/changes", get(changes));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

/// `argv` with exactly `env` and the `HOME` a manager provides.
fn started(argv: &[String], env: &[(String, String)], home: &Path) -> tokio::process::Command {
    let mut c = tokio::process::Command::new(&argv[0]);
    c.args(&argv[1..])
        .env_clear()
        .envs(env.iter().cloned())
        .env("HOME", home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    c
}

#[tokio::test(flavor = "multi_thread")]
async fn a_started_service_finds_the_same_settings_and_products() {
    for (kind, config) in [
        (Kind::Launchd, Some("conf")),
        (Kind::Systemd, Some("conf")),
        (Kind::Systemd, None),
    ] {
        let server = board().await;
        let mut w = World::with(kind, &server, config);
        // The program itself, in a folder nobody else can write.
        w.host.exe = w.root.join("app/real");
        fs::copy(env!("CARGO_BIN_EXE_cosmea"), &w.host.exe).unwrap();
        chmod(&w.host.exe, 0o755);
        ready(&w.host.exe, "version");
        // `claude` is found by name only, and leaves a mark when it runs.
        let mark = w.root.join("claude-ran");
        script(
            &w.root.join("bin/claude"),
            &format!(
                "echo \"$1\" >> '{}'\necho '2.9.0 (Claude Code)'",
                mark.display()
            ),
        );
        // The work folder may not be a temporary one.
        let work = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("svc-{}", w.root.file_name().unwrap().display()));
        fs::write(
            w.host.config_dir.join("runner.toml"),
            format!(
                "workers = true\nwork_dir = \"{}\"\n{SETTINGS}",
                work.display()
            ),
        )
        .unwrap();

        let req = Request {
            server: server.clone(),
            ..Request::default()
        };
        let p = install(&w.host, &FakeManager::default(), &req).unwrap();
        let c = read_unit(kind, &fs::read_to_string(&p.unit.path).unwrap());
        let mut run = started(&c.argv, &c.env, &w.host.home).spawn().unwrap();

        let ask = |what: &[&str]| {
            let mut c = std::process::Command::new(&w.host.exe);
            c.args(["runner"])
                .args(what)
                .env_clear()
                .env("HOME", &w.host.home)
                .env("COSMEA_CONFIG_DIR", &w.host.config_dir);
            c.output().unwrap()
        };
        let log = || fs::read_to_string(&p.log_file).unwrap_or_default();
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(s) = run.try_wait().unwrap() {
                panic!("the service ended ({s}); log:\n{}", log());
            }
            let o = ask(&["status", "--json"]);
            let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_default();
            if v["running"] == true && v["pool"].is_object() && mark.exists() {
                assert_eq!(v["server"], server.as_str());
                assert_eq!(v["teams"], json!(["core"]));
                break;
            }
            assert!(Instant::now() < end, "status {v}; log:\n{}", log());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(ask(&["stop"]).status.success());
        let s = tokio::time::timeout(Duration::from_secs(60), run.wait())
            .await
            .expect("the service stops")
            .unwrap();
        assert_eq!(s.code(), Some(0), "{}", log());
        assert!(log().contains("INFO"), "{}", log());
        assert!(!log().contains(TOKEN));
        let _ = fs::remove_dir_all(&work);
    }
}

#[tokio::test]
async fn an_error_that_ends_a_service_is_in_its_log() {
    let w = World::new(Kind::Launchd);
    let log = w.host.log_file(SERVER);
    let argv = |server: &str| {
        [
            env!("CARGO_BIN_EXE_cosmea"),
            "runner",
            "run",
            "--server",
            server,
            "--log-file",
            log.to_str().unwrap(),
        ]
        .map(String::from)
    };
    let status = started(&argv("https://other.example.com"), &[], &w.host.home)
        .status()
        .await
        .unwrap();
    assert_eq!(status.code(), Some(1));
    let t = fs::read_to_string(&log).unwrap();
    assert!(
        t.contains("ERROR not signed in to https://other.example.com"),
        "{t}"
    );
    // Settings that do not parse.
    fs::write(w.host.config_dir.join("runner.toml"), "teams = 1").unwrap();
    let status = started(&argv(SERVER), &[], &w.host.home)
        .status()
        .await
        .unwrap();
    assert_eq!(status.code(), Some(1));
    let t = fs::read_to_string(&log).unwrap();
    assert!(
        t.lines().last().unwrap().contains("not valid settings"),
        "{t}"
    );
}
