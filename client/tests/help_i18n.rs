//! `--help` in Korean and Japanese: `COSMEA_LANG` or the locale picks the language, English
//! stays the default and everything but help text stays English. Every run starts from an
//! empty environment, so the developer's own `LANG` does not matter.

use std::process::{Command, Output};

/// Every help page the program has, as the arguments that print it.
const PAGES: &[&[&str]] = &[
    &["--help"],
    &["-h"],
    &["help"],
    &["help", "runner", "service", "install"],
    &["login", "--help"],
    &["whoami", "--help"],
    &["logout", "--help"],
    &["runner", "--help"],
    &["runner", "run", "--help"],
    &["runner", "service", "--help"],
    &["runner", "service", "install", "--help"],
    &["runner", "service", "uninstall", "--help"],
    &["runner", "service", "status", "--help"],
    &["runner", "status", "--help"],
    &["runner", "stop", "--help"],
    &["status", "--help"],
    &["doctor", "--help"],
    &["init", "--help"],
    &["mcp", "--help"],
    &["worker-mcp", "--help"],
    &["review-mcp", "--help"],
    &["worker-hook", "--help"],
    &["version", "--help"],
];

/// Runs the program. Help reads and writes nothing: home, settings folder and PATH point
/// into a temporary folder that is never created.
fn cosmea(args: &[&str], env: &[(&str, &str)]) -> Output {
    let tmp = std::env::temp_dir();
    let absent = tmp.join(format!("cosmea-help-{}", uuid::Uuid::new_v4().simple()));
    Command::new(env!("CARGO_BIN_EXE_cosmea"))
        .args(args)
        .current_dir(&tmp)
        .env_clear()
        .env("HOME", &absent)
        .env("COSMEA_CONFIG_DIR", absent.join("cfg"))
        .env("PATH", absent.join("bin"))
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

/// The help page `args` prints (it must succeed and print nothing on stderr).
fn help(args: &[&str], env: &[(&str, &str)]) -> String {
    let out = cosmea(args, env);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?} {env:?}: {stderr}");
    assert!(stderr.is_empty(), "{args:?} {env:?}: {stderr}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn korean_help_keeps_command_names() {
    let text = help(&["--help"], &[("COSMEA_LANG", "ko")]);
    for phrase in [
        "cosmea: Cosmea 클라이언트",
        "사용법: cosmea <COMMAND>",
        "명령:",
        "옵션:",
        "이 컴퓨터를 보드 서버에 로그인시킵니다",
        "버전을 출력합니다",
        "도움말을 출력합니다",
        "macOS와 Linux 전용",
    ] {
        assert!(text.contains(phrase), "missing {phrase:?} in:\n{text}");
    }
    for name in [
        "  login ",
        "  whoami ",
        "  logout ",
        "  runner ",
        "  status ",
        "  doctor ",
        "  init ",
        "  mcp ",
        "  version ",
        "  help ",
        "--help",
        "--version",
    ] {
        assert!(text.contains(name), "missing {name:?} in:\n{text}");
    }
    assert!(
        !text.contains("Usage:") && !text.contains("Commands:"),
        "{text}"
    );
}

#[test]
fn japanese_help_of_a_subcommand() {
    let text = help(&["runner", "--help"], &[("COSMEA_LANG", "ja")]);
    for phrase in [
        "ランナー: このコンピューター向けにボードを監視し",
        "macOS と Linux のみ",
        "使い方: cosmea runner <COMMAND>",
        "コマンド:",
        "オプション:",
        "  run ",
        "  service ",
        "  status ",
        "  stop ",
        "ヘルプを表示する",
    ] {
        assert!(text.contains(phrase), "missing {phrase:?} in:\n{text}");
    }
    let text = help(
        &["help", "runner", "service", "install"],
        &[("COSMEA_LANG", "ja")],
    );
    assert!(text.contains("--path-dir <PATH_DIR>"), "{text}");
    assert!(
        text.contains("サービスの PATH に加えるフォルダー"),
        "{text}"
    );
}

#[test]
fn every_page_is_translated_in_both_languages() {
    for lang in ["ko", "ja"] {
        for args in PAGES {
            let text = help(args, &[("COSMEA_LANG", lang)]);
            for english in ["Usage:", "Options:", "Commands:", "Arguments:", "Print "] {
                assert!(
                    !text.contains(english),
                    "{lang} {args:?} has {english:?}:\n{text}"
                );
            }
        }
    }
}

#[test]
fn english_is_the_default_and_the_same_everywhere() {
    for args in PAGES {
        let unset = help(args, &[]);
        assert_eq!(unset, help(args, &[("LANG", "C")]), "{args:?}");
        assert_eq!(unset, help(args, &[("COSMEA_LANG", "en")]), "{args:?}");
        assert_eq!(unset, help(args, &[("LANG", "fr_FR.UTF-8")]), "{args:?}");
        // COSMEA_LANG decides before the locale; an unknown value is English.
        let ja_locale = [("LANG", "ja_JP.UTF-8"), ("LC_ALL", "ja_JP.UTF-8")];
        assert_eq!(
            unset,
            help(args, &[("COSMEA_LANG", "en"), ja_locale[0], ja_locale[1]]),
            "{args:?}"
        );
        assert_eq!(
            unset,
            help(args, &[("COSMEA_LANG", "de"), ja_locale[0]]),
            "{args:?}"
        );
    }
    let text = help(&["--help"], &[]);
    assert!(text.contains("\nUsage: cosmea <COMMAND>\n"), "{text}");
    assert!(
        text.contains("  help     Print this message or the help of the given subcommand(s)"),
        "{text}"
    );
    assert!(
        text.contains("  -h, --help     Print help\n  -V, --version  Print version\n"),
        "{text}"
    );
}

#[test]
fn the_locale_picks_the_language() {
    let korean = help(&["--help"], &[("COSMEA_LANG", "ko")]);
    let japanese = help(&["--help"], &[("COSMEA_LANG", "ja")]);
    let english = help(&["--help"], &[]);
    assert_eq!(korean, help(&["--help"], &[("LANG", "ko_KR.UTF-8")]));
    assert_eq!(japanese, help(&["--help"], &[("LANG", "ja_JP.UTF-8")]));
    assert_eq!(
        korean,
        help(
            &["--help"],
            &[("LC_MESSAGES", "ko_KR.UTF-8"), ("LANG", "C")]
        )
    );
    // LC_ALL comes first, also when it says C.
    assert_eq!(
        english,
        help(&["--help"], &[("LC_ALL", "C"), ("LANG", "ko_KR.UTF-8")])
    );
    assert_eq!(
        japanese,
        help(
            &["--help"],
            &[("LC_ALL", "ja_JP.UTF-8"), ("LANG", "ko_KR.UTF-8")]
        )
    );
}

#[test]
fn errors_stay_english() {
    let out = cosmea(&["login", "--bogus"], &[("COSMEA_LANG", "ko")]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error: unexpected argument '--bogus' found"),
        "{stderr}"
    );
    assert!(stderr.contains("Usage: cosmea login"), "{stderr}");
    // The version line is no help text.
    let out = cosmea(&["--version"], &[("COSMEA_LANG", "ja")]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("cosmea {}\n", env!("CARGO_PKG_VERSION"))
    );
}
