//! `install.sh` at the top of the repository, run with `sh` against a release laid out in a
//! temporary folder. Stand-in `curl`, `uname` and `id` programs come first on `PATH`: the stand-in
//! `curl` serves files from that folder and logs its arguments, so nothing goes to the network
//! and the script needs no setting that only tests use.

#![cfg(unix)]

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

const TAG: &str = "v0.1.1";
const DOWNLOAD: &str = "github.com/bluelang1/cosmea/releases/download";
const API: &str = "api.github.com/repos/bluelang1/cosmea/releases?per_page=1";
const FILES: [&str; 4] = [
    "cosmea-darwin-arm64",
    "cosmea-darwin-x64",
    "cosmea-linux-arm64",
    "cosmea-linux-x64",
];

const CURL: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$STANDIN_LOG"
out=""
url=""
while [ $# -gt 0 ]; do
    case "$1" in
        -o) out="$2"; shift 2 ;;
        --proto) shift 2 ;;
        -*) shift ;;
        *) url="$1"; shift ;;
    esac
done
case "$url" in
    https://*) ;;
    *) echo "stand-in curl: not https: $url" >&2; exit 2 ;;
esac
file="$STANDIN_RELEASE/${url#https://}"
if [ ! -f "$file" ]; then
    echo "curl: (22) The requested URL returned error: 404" >&2
    exit 22
fi
if [ -n "$out" ]; then cat "$file" > "$out"; else cat "$file"; fi
"#;

const UNAME: &str = r#"#!/bin/sh
case "$1" in
    -s) printf '%s\n' "$STANDIN_OS" ;;
    -m) printf '%s\n' "$STANDIN_CPU" ;;
    *) exit 2 ;;
esac
"#;

const ID: &str = r#"#!/bin/sh
[ "$1" = "-u" ] || exit 2
printf '%s\n' "$STANDIN_UID"
"#;

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn script() -> PathBuf {
    repository().join("install.sh")
}

/// The stand-in release file: a shell script that names itself on `--version`.
fn program(file: &str) -> String {
    format!("#!/bin/sh\necho \"cosmea 0.1.1 ({file})\"\n")
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn executable(path: &Path, text: &str) {
    write(path, text);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

/// A temporary folder, removed on drop: `bin/` (stand-ins), `release/` (what the stand-in `curl`
/// serves), `home/`, `tmp/` (the script's `TMPDIR`) and `curl.log`.
struct Bench {
    root: PathBuf,
    os: String,
    cpu: String,
    uid: String,
    env: Vec<(String, String)>,
    on_path: bool,
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .arg("-R")
            .arg("u+w")
            .arg(&self.root)
            .status();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Bench {
    fn new(os: &str, cpu: &str) -> Bench {
        let id = uuid::Uuid::new_v4().simple();
        let root = std::env::temp_dir().join(format!("cosmea-install-{id}"));
        executable(&root.join("bin/curl"), CURL);
        executable(&root.join("bin/uname"), UNAME);
        executable(&root.join("bin/id"), ID);
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        let mut sums = String::new();
        for file in FILES {
            let text = program(file);
            write(
                &root.join("release").join(DOWNLOAD).join(TAG).join(file),
                &text,
            );
            sums.push_str(&format!("{}  {file}\n", sha256(text.as_bytes())));
        }
        sums.push_str(&format!("{}  LICENSE.md\n", sha256(b"license")));
        let bench = Bench {
            root,
            os: os.into(),
            cpu: cpu.into(),
            uid: "1000".into(),
            env: Vec::new(),
            on_path: false,
        };
        bench.set_sums(&sums);
        bench.set_api(&format!(
            "[\n  {{\n    \"url\": \"https://api.github.com/x\",\n    \"tag_name\": \"{TAG}\",\n    \"draft\": false,\n    \"prerelease\": true,\n    \"body\": \"Not \\\"tag_name\\\": \\\"v9.9.9\\\"\"\n  }}\n]\n"
        ));
        bench
    }

    fn release(&self) -> PathBuf {
        self.root.join("release")
    }

    fn dir(&self) -> PathBuf {
        self.root.join("home/.local/bin")
    }

    fn target(&self) -> PathBuf {
        self.dir().join("cosmea")
    }

    fn set_sums(&self, text: &str) {
        write(
            &self.release().join(DOWNLOAD).join(TAG).join("SHA256SUMS"),
            text,
        );
    }

    fn sums(&self) -> String {
        std::fs::read_to_string(self.release().join(DOWNLOAD).join(TAG).join("SHA256SUMS")).unwrap()
    }

    fn set_api(&self, text: &str) {
        write(&self.release().join(API), text);
    }

    fn remove_api(&self) {
        std::fs::remove_file(self.release().join(API)).unwrap();
    }

    fn set(&mut self, key: &str, value: &str) {
        self.env.push((key.into(), value.into()));
    }

    /// An old `cosmea` in the default folder; returns its inode.
    fn old(&self) -> u64 {
        write(&self.target(), "old program");
        std::fs::metadata(self.target()).unwrap().ino()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root.join("curl.log")).unwrap_or_default()
    }

    fn run_file(&self, file: &Path) -> Run {
        let mut path = format!("{}:/usr/bin:/bin", self.root.join("bin").display());
        if self.on_path {
            path = format!("{}:{path}", self.dir().display());
        }
        let output = Command::new("/bin/sh")
            .arg(file)
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("STANDIN_LOG", self.root.join("curl.log"))
            .env("STANDIN_RELEASE", self.release())
            .env("STANDIN_OS", &self.os)
            .env("STANDIN_CPU", &self.cpu)
            .env("STANDIN_UID", &self.uid)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&self.root)
            .output()
            .unwrap();
        Run {
            code: output.status.code().unwrap(),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    fn run(&self) -> Run {
        self.run_file(&script())
    }

    /// The script must succeed and leave no temporary or half-written file.
    fn assert_installed(&self, file: &str) -> Run {
        let run = self.run();
        assert_eq!(run.code, 0, "{}\n{}", run.stdout, run.stderr);
        assert_eq!(run.stderr, "");
        assert_eq!(
            std::fs::read_to_string(self.target()).unwrap(),
            program(file)
        );
        let mode = std::fs::metadata(self.target())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        assert!(
            run.stdout.contains(&format!("cosmea 0.1.1 ({file})\n")),
            "{}",
            run.stdout
        );
        assert!(
            run.stdout
                .contains("Next, on this computer: cosmea init --server <board address>"),
            "{}",
            run.stdout
        );
        self.assert_clean();
        run
    }

    /// Refused with exit 1, `what` on stderr, and nothing installed or left behind.
    fn assert_refused(&self, what: &str) -> Run {
        let run = self.run();
        assert_eq!(run.code, 1, "{}\n{}", run.stdout, run.stderr);
        assert!(
            run.stderr.contains(what),
            "should say {what:?}: {}",
            run.stderr
        );
        assert!(!run.stdout.contains("Installed"), "{}", run.stdout);
        self.assert_clean();
        run
    }

    fn assert_clean(&self) {
        let left: Vec<_> = std::fs::read_dir(self.root.join("tmp")).unwrap().collect();
        assert!(left.is_empty(), "the temporary folder was left: {left:?}");
        if let Ok(entries) = std::fs::read_dir(self.dir()) {
            for entry in entries {
                let name = entry.unwrap().file_name().into_string().unwrap();
                assert_eq!(name, "cosmea", "left in the install folder");
            }
        }
    }
}

#[test]
fn installs_the_newest_release_on_macos_arm64_over_an_old_file() {
    let bench = Bench::new("Darwin", "arm64");
    let old = bench.old();
    let run = bench.assert_installed("cosmea-darwin-arm64");

    let inode = std::fs::metadata(bench.target()).unwrap().ino();
    assert_ne!(
        inode, old,
        "the old file was overwritten in place, not replaced"
    );
    assert!(
        run.stdout.contains("Version: v0.1.1 (the newest release)"),
        "{}",
        run.stdout
    );
    let dir = bench.dir();
    assert!(
        run.stdout
            .contains(&format!("{} is not on your PATH", dir.display())),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains(&format!("    export PATH=\"{}:$PATH\"\n", dir.display())),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("keeps the old program until it is restarted"),
        "{}",
        run.stdout
    );

    let log = bench.log();
    assert_eq!(log.lines().count(), 3, "{log}");
    assert!(
        log.lines()
            .next()
            .unwrap()
            .ends_with(&format!("https://{API}")),
        "{log}"
    );
    for line in log.lines() {
        assert!(
            line.starts_with("--proto =https --tlsv1.2 -fsSL "),
            "{line}"
        );
    }
}

#[test]
fn installs_a_named_version_on_linux_x64_into_a_folder_on_path() {
    let mut bench = Bench::new("Linux", "x86_64");
    bench.set("COSMEA_VERSION", "0.1.1");
    bench.on_path = true;
    let run = bench.assert_installed("cosmea-linux-x64");
    assert!(
        run.stdout.contains("Version: v0.1.1 (from COSMEA_VERSION)"),
        "{}",
        run.stdout
    );
    assert!(!run.stdout.contains("not on your PATH"), "{}", run.stdout);
    assert!(!run.stdout.contains("old program"), "{}", run.stdout);
    assert!(
        !bench.log().contains("api.github.com"),
        "looked up although a version was set"
    );
}

#[test]
fn picks_the_file_for_each_system_and_cpu_name() {
    for (os, cpu, file) in [
        ("Darwin", "x86_64", "cosmea-darwin-x64"),
        ("Linux", "aarch64", "cosmea-linux-arm64"),
        ("Linux", "arm64", "cosmea-linux-arm64"),
        ("Linux", "amd64", "cosmea-linux-x64"),
    ] {
        let mut bench = Bench::new(os, cpu);
        bench.set("COSMEA_VERSION", "v0.1.1");
        bench.assert_installed(file);
    }
}

#[test]
fn reads_the_release_list_sent_on_one_line() {
    let bench = Bench::new("Darwin", "arm64");
    bench.set_api(&format!(
        "[{{\"body\":\"a, \\\"tag_name\\\":\\\"v9.9.9\\\"\",\"tag_name\":\"{TAG}\",\"prerelease\":true}},{{\"tag_name\":\"v0.0.9\"}}]"
    ));
    let run = bench.assert_installed("cosmea-darwin-arm64");
    assert!(
        run.stdout.contains("Version: v0.1.1 (the newest release)"),
        "{}",
        run.stdout
    );
}

#[test]
fn a_wrong_checksum_is_refused_and_the_old_file_stays() {
    let bench = Bench::new("Darwin", "arm64");
    let old = bench.old();
    let right = sha256(program("cosmea-darwin-arm64").as_bytes());
    bench.set_sums(&bench.sums().replace(&right, &sha256(b"something else")));
    bench.assert_refused("but SHA256SUMS says");
    assert_eq!(
        std::fs::read_to_string(bench.target()).unwrap(),
        "old program"
    );
    assert_eq!(std::fs::metadata(bench.target()).unwrap().ino(), old);
}

#[test]
fn a_missing_or_doubled_line_in_sha256sums_is_refused() {
    let right = sha256(program("cosmea-darwin-arm64").as_bytes());
    let cases = [
        // Only names that contain the file's name, never the name itself.
        (
            format!("{right}  cosmea-darwin-arm64.tar.gz\n{right}  xcosmea-darwin-arm64\n"),
            "has no line for cosmea-darwin-arm64",
        ),
        (String::new(), "has no line for cosmea-darwin-arm64"),
        (
            format!("{right}  cosmea-darwin-arm64\n{right}  cosmea-darwin-arm64\n"),
            "more than one line",
        ),
        (
            format!("{right}x  cosmea-darwin-arm64\n"),
            "is not a SHA-256",
        ),
        (
            format!("{}  cosmea-darwin-arm64\n", right.to_uppercase()),
            "is not a SHA-256",
        ),
    ];
    for (sums, what) in cases {
        let mut bench = Bench::new("Darwin", "arm64");
        bench.set("COSMEA_VERSION", "0.1.1");
        bench.set_sums(&sums);
        bench.assert_refused(what);
        assert!(!bench.target().exists(), "{sums:?}");
    }
}

#[test]
fn an_unsupported_system_or_cpu_is_refused() {
    for (os, cpu, what) in [
        ("FreeBSD", "amd64", "this system (FreeBSD) is not supported"),
        ("MINGW64_NT-10.0", "x86_64", "is not supported"),
        ("Linux", "riscv64", "this CPU (riscv64) is not supported"),
        ("Darwin", "i386", "this CPU (i386) is not supported"),
    ] {
        let bench = Bench::new(os, cpu);
        bench.assert_refused(what);
        assert_eq!(bench.log(), "", "{os} {cpu}: downloaded something");
    }
}

#[test]
fn a_bad_version_is_refused_before_any_download() {
    for version in [
        "1.2",
        "0.1.1-rc1",
        "V0.1.1",
        "vv0.1.1",
        "latest",
        "0.1.1; true",
        "0.1.1\n0.1.2",
        "../0.1.1",
        " 0.1.1",
    ] {
        let mut bench = Bench::new("Darwin", "arm64");
        bench.set("COSMEA_VERSION", version);
        bench.assert_refused("COSMEA_VERSION must look like 0.1.1 or v0.1.1");
        assert_eq!(bench.log(), "", "{version:?}: downloaded something");
    }
}

#[test]
fn a_failed_lookup_asks_for_cosmea_version() {
    let answers = [
        None,
        Some("[]\n".to_string()),
        Some("{\"message\": \"API rate limit exceeded\"}\n".to_string()),
        Some("[{\"tag_name\": \"nightly\"}]\n".to_string()),
        Some("[{\"tag_name\": \"v0.1.1/../x\"}]\n".to_string()),
    ];
    for answer in answers {
        let bench = Bench::new("Darwin", "arm64");
        match &answer {
            None => bench.remove_api(),
            Some(text) => bench.set_api(text),
        }
        let run = bench.assert_refused("could not find the newest release");
        assert!(
            run.stderr.contains("set COSMEA_VERSION"),
            "{answer:?}: {}",
            run.stderr
        );
        assert_eq!(bench.log().lines().count(), 1, "{answer:?}");
    }
}

#[test]
fn root_needs_an_explicit_folder() {
    let mut bench = Bench::new("Linux", "x86_64");
    bench.uid = "0".into();
    bench.assert_refused("refusing to install as root");
    assert_eq!(bench.log(), "");

    let dir = bench.root.join("chosen");
    bench.set("COSMEA_INSTALL_DIR", dir.to_str().unwrap());
    let run = bench.run();
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(
        std::fs::read_to_string(dir.join("cosmea")).unwrap(),
        program("cosmea-linux-x64")
    );
}

#[test]
fn the_install_folder_must_be_absolute_and_writable() {
    let mut bench = Bench::new("Linux", "x86_64");
    bench.set("COSMEA_INSTALL_DIR", "relative/bin");
    bench.assert_refused("COSMEA_INSTALL_DIR must be an absolute path");

    let mut bench = Bench::new("Linux", "x86_64");
    let locked = bench.root.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    bench.set("COSMEA_INSTALL_DIR", locked.to_str().unwrap());
    bench.set("COSMEA_VERSION", "0.1.1");
    bench.assert_refused("is not writable by you");
    assert!(!locked.join("cosmea").exists());
}

/// The whole script is one function called on the last line: any cut of it runs nothing.
#[test]
fn a_cut_download_runs_nothing() {
    let text = std::fs::read_to_string(script()).unwrap();
    assert!(text.starts_with("#!/bin/sh\n"));
    assert!(text.contains("\nset -eu\n"));
    assert_eq!(
        text.trim_end().lines().last(),
        Some("cosmea_install \"$@\"")
    );
    let bench = Bench::new("Darwin", "arm64");
    let cut = bench.root.join("cut.sh");
    for at in [
        text.len() / 4,
        text.len() / 2,
        text.len() * 3 / 4,
        text.len() - 2,
    ] {
        std::fs::write(&cut, &text.as_bytes()[..at]).unwrap();
        let run = bench.run_file(&cut);
        assert_eq!(run.stdout, "", "cut at {at}");
        assert_eq!(bench.log(), "", "cut at {at}");
        assert!(!bench.dir().exists(), "cut at {at}");
    }
}
