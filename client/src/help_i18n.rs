//! Korean and Japanese text for `--help`.
//!
//! The derive doc comments stay the English source. When the user's language asks for Korean
//! or Japanese, [`localize`] builds the command tree and replaces every command's `about` /
//! `long_about`, every argument's `help` / `long_help`, clap's own `help` / `version` entries
//! and the section headings with the text from [`TABLE`] and [`GENERATED`]. Only help text
//! changes here; the reports of `doctor` and `status` are in [`crate::msg_i18n`], and errors,
//! logs and every other output stay English. English (the default) leaves the command untouched.
//!
//! Keys in [`TABLE`] are the command path without the program name (`""` for the program,
//! `"runner service install"`), and for an argument the command path, `/` and the argument as
//! typed (`"runner run/--config"`, `"login/-v"`, or a positional's id). A `long_about` or
//! `long_help` that differs from the short text takes the key with `@long` appended.
//! [`untranslated`] lists what lacks a translation and the entries that match nothing.

use clap::builder::StyledStr;
use clap::{Arg, Command};

/// The language help text is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    En,
    Ko,
    Ja,
}

/// Picks the language from `COSMEA_LANG`, then the locale variables `LC_ALL`, `LC_MESSAGES`
/// and `LANG`. `COSMEA_LANG` set and non-empty decides alone: `en`, `ko` or `ja`, anything else
/// English. Otherwise the first of the locale variables that is set and non-empty decides, as
/// the C library reads them: its language part (before `_`, `-`, `.` or `@`) `ko` or `ja`
/// picks that language; anything else (`C`, `POSIX`, `en_US.UTF-8`) and none set pick English.
pub fn pick_lang(
    cosmea_lang: Option<&str>,
    lc_all: Option<&str>,
    lc_messages: Option<&str>,
    lang: Option<&str>,
) -> Lang {
    if let Some(v) = cosmea_lang.filter(|v| !v.is_empty()) {
        return match v {
            "ko" => Lang::Ko,
            "ja" => Lang::Ja,
            _ => Lang::En,
        };
    }
    let Some(locale) = [lc_all, lc_messages, lang]
        .into_iter()
        .flatten()
        .find(|v| !v.is_empty())
    else {
        return Lang::En;
    };
    match locale.split(['_', '-', '.', '@']).next() {
        Some("ko") => Lang::Ko,
        Some("ja") => Lang::Ja,
        _ => Lang::En,
    }
}

/// [`pick_lang`] with this process's environment.
pub fn lang_from_env() -> Lang {
    let var = |k: &str| std::env::var(k).ok();
    pick_lang(
        var("COSMEA_LANG").as_deref(),
        var("LC_ALL").as_deref(),
        var("LC_MESSAGES").as_deref(),
        var("LANG").as_deref(),
    )
}

/// `cmd` with its help text in `lang`. English returns `cmd` as it is; otherwise the command
/// is built first, so that clap's own `help` subcommand and `--help` / `--version` flags are
/// there to translate. Text without a translation stays English.
pub fn localize(mut cmd: Command, lang: Lang) -> Command {
    if lang == Lang::En {
        return cmd;
    }
    cmd.build();
    let mut walk = Walk {
        lang: Some(lang),
        seen: Vec::new(),
        missing: Vec::new(),
    };
    walk.command(&mut cmd, "", "");
    cmd
}

/// What [`localize`] cannot translate in `cmd`: every command or argument with English help
/// and no Korean and Japanese entry, and every [`TABLE`] key that names nothing in `cmd`.
/// Empty when the table and the command tree match.
pub fn untranslated(mut cmd: Command) -> Vec<String> {
    cmd.build();
    let mut walk = Walk {
        lang: None,
        seen: Vec::new(),
        missing: Vec::new(),
    };
    walk.command(&mut cmd, "", "");
    let mut problems = walk.missing;
    for (i, (key, _, _)) in TABLE.iter().enumerate() {
        if !walk.seen.iter().any(|s| s == key) {
            problems.push(format!("table entry for nothing: {key:?}"));
        }
        if TABLE[..i].iter().any(|(k, _, _)| k == key) {
            problems.push(format!("table entry twice: {key:?}"));
        }
    }
    problems
}

struct Walk {
    lang: Option<Lang>,
    seen: Vec<String>,
    missing: Vec<String>,
}

impl Walk {
    /// The translation of `english`, found under `key` (or, for clap's own entries, by the
    /// English text). Records the key as used and a missing translation as missing.
    fn text(&mut self, key: &str, english: &str, generated: bool) -> Option<&'static str> {
        let pick = |ko: &'static str, ja: &'static str| match self.lang {
            Some(Lang::Ko) => Some(ko),
            Some(Lang::Ja) => Some(ja),
            _ => None,
        };
        if generated {
            if let Some((_, ko, ja)) = GENERATED.iter().find(|(en, _, _)| *en == english) {
                return pick(ko, ja);
            }
        }
        self.seen.push(key.to_string());
        match TABLE.iter().find(|(k, _, _)| *k == key) {
            Some((_, ko, ja)) => pick(ko, ja),
            None => {
                self.missing
                    .push(format!("no translation for {key:?}: {english:?}"));
                None
            }
        }
    }

    /// `cmd` at `path`; `parent` is the path of the command above it. clap's own `help`
    /// subcommand holds copies of its siblings: their keys are the originals' paths.
    fn command(&mut self, cmd: &mut Command, path: &str, parent: &str) {
        let about = cmd.get_about().map(StyledStr::to_string);
        let long_about = cmd.get_long_about().map(StyledStr::to_string);
        let generated = cmd.get_name() == "help" && about.as_deref() == Some(GENERATED[0].0);
        let mut c = std::mem::take(cmd);
        if let Some(en) = &about {
            if let Some(t) = self.text(path, en, generated) {
                c = c.about(t);
            }
        }
        if let Some(en) = long_about.filter(|l| Some(l) != about.as_ref()) {
            if let Some(t) = self.text(&format!("{path}@long"), &en, generated) {
                c = c.long_about(t);
            }
        }
        let headings = self.lang.map(headings);
        c = c.mut_args(|a| self.arg(a, path, headings));
        if let Some(h) = headings {
            let usage = c.get_styles().get_usage();
            let template = format!(
                "{{before-help}}{{about-with-newline}}\n{}{}:{} {{usage}}\n\n{{all-args}}{{after-help}}",
                usage.render(),
                h.usage,
                usage.render_reset()
            );
            c = c
                .help_template(template)
                .subcommand_help_heading(h.commands);
        }
        *cmd = c;
        let base = if generated { parent } else { path };
        for sc in cmd.get_subcommands_mut() {
            let child = join(base, sc.get_name());
            self.command(sc, &child, base);
        }
    }

    fn arg(&mut self, mut a: Arg, path: &str, headings: Option<Headings>) -> Arg {
        let name = match (a.get_long(), a.get_short()) {
            (Some(l), _) => format!("--{l}"),
            (None, Some(s)) => format!("-{s}"),
            (None, None) => a.get_id().to_string(),
        };
        let key = format!("{path}/{name}");
        let generated = matches!(a.get_id().as_str(), "help" | "version");
        let help = a.get_help().map(StyledStr::to_string);
        let long_help = a.get_long_help().map(StyledStr::to_string);
        if let Some(en) = &help {
            if let Some(t) = self.text(&key, en, generated) {
                a = a.help(t);
            }
        }
        if let Some(en) = long_help.filter(|l| Some(l) != help.as_ref()) {
            if let Some(t) = self.text(&format!("{key}@long"), &en, generated) {
                a = a.long_help(t);
            }
        }
        if let Some(h) = headings {
            if a.get_help_heading().is_none() {
                let heading = if a.is_positional() {
                    h.arguments
                } else {
                    h.options
                };
                a = a.help_heading(heading);
            }
        }
        a
    }
}

fn join(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_string()
    } else {
        format!("{path} {name}")
    }
}

/// The section headings of the help text.
#[derive(Clone, Copy)]
struct Headings {
    usage: &'static str,
    commands: &'static str,
    options: &'static str,
    arguments: &'static str,
}

fn headings(lang: Lang) -> Headings {
    match lang {
        Lang::Ko => Headings {
            usage: "사용법",
            commands: "명령",
            options: "옵션",
            arguments: "인수",
        },
        Lang::Ja => Headings {
            usage: "使い方",
            commands: "コマンド",
            options: "オプション",
            arguments: "引数",
        },
        Lang::En => Headings {
            usage: "Usage",
            commands: "Commands",
            options: "Options",
            arguments: "Arguments",
        },
    }
}

/// clap's own help text, by its English text: (English, Korean, Japanese). The first entry is
/// the `about` of clap's `help` subcommand.
const GENERATED: &[(&str, &str, &str)] = &[
    (
        "Print this message or the help of the given subcommand(s)",
        "이 메시지 또는 지정한 하위 명령의 도움말을 출력합니다",
        "このメッセージ、または指定したサブコマンドのヘルプを表示する",
    ),
    (
        "Print help for the subcommand(s)",
        "하위 명령의 도움말을 출력합니다",
        "サブコマンドのヘルプを表示する",
    ),
    ("Print help", "도움말을 출력합니다", "ヘルプを表示する"),
    (
        "Print help (see more with '--help')",
        "도움말을 출력합니다 (자세히 보려면 '--help')",
        "ヘルプを表示する（詳しくは '--help'）",
    ),
    (
        "Print help (see a summary with '-h')",
        "도움말을 출력합니다 (요약은 '-h')",
        "ヘルプを表示する（要約は '-h'）",
    ),
    ("Print version", "버전을 출력합니다", "バージョンを表示する"),
];

const SERVER_SEVERAL_KO: &str = "대상 서버 (여러 서버에 로그인되어 있으면 필요)";
const SERVER_SEVERAL_JA: &str = "対象のサーバー（複数のサーバーにサインインしている場合に必要）";
const SERVER_SETTINGS_KO: &str = "대상 서버 (기본값: 설정의 `server`, 없으면 로그인된 유일한 서버)";
const SERVER_SETTINGS_JA: &str =
    "対象のサーバー（既定: 設定の `server`、なければ、サインイン済みのサーバーが 1 つだけのときはそのサーバー）";
const CONFIG_KO: &str = "설정 파일 (기본값: 자격 증명 옆의 runner.toml)";
const CONFIG_JA: &str = "設定ファイル（既定: 認証情報と同じ場所の runner.toml）";

/// The translations: (key, Korean, Japanese). See the module documentation for the keys.
pub const TABLE: &[(&str, &str, &str)] = &[
    (
        "",
        "cosmea: Cosmea 클라이언트 (로그인, 설정, 에이전트 워커용 러너, 보드의 MCP 브리지)",
        "cosmea: Cosmea クライアント（サインイン、セットアップ、エージェントワーカー用のランナー、ボードの MCP ブリッジ）",
    ),
    (
        "login",
        "이 컴퓨터를 보드 서버에 로그인시킵니다: 브라우저에서 승인할 코드를 보여 준 뒤, 이 컴퓨터의 토큰을 시스템 보안 저장소나 자격 증명 파일에 보관합니다",
        "このコンピューターをボードサーバーにサインインする: ブラウザーで承認するコードを表示し、このコンピューターのトークンをシステムのセキュアストアか認証情報ファイルに保管する",
    ),
    (
        "login/--server",
        "보드 서버 (예: https://board.example.com, http는 이 컴퓨터(localhost)에 접속할 때만 가능)",
        "ボードサーバー（例: https://board.example.com。http はこのコンピューター宛てのみ）",
    ),
    (
        "login/--name",
        "서버에서 이 컴퓨터가 쓸 이름 (기본값: 호스트 이름)",
        "サーバー上でのこのコンピューターの名前（既定: ホスト名）",
    ),
    (
        "login/--no-browser",
        "브라우저를 열려고 하지 않고 주소와 코드만 출력합니다",
        "ブラウザーを開こうとせず、アドレスとコードだけを表示する",
    ),
    (
        "login/--token-store",
        "토큰을 둘 곳: `file`, `keychain` (시스템 보안 저장소에만, 안 되면 저장하지 않음) 또는 `auto` (보안 저장소가 동작하면 그곳, 아니면 파일). 기본값: COSMEA_TOKEN_STORE, 없으면 file",
        "トークンの保存先: `file`、`keychain`（システムのセキュアストアのみ。使えなければ保存しない）、または `auto`（セキュアストアが使えればそこ、使えなければファイル）。既定: COSMEA_TOKEN_STORE、なければ file",
    ),
    (
        "whoami",
        "이 컴퓨터가 어떤 이름으로 로그인되어 있는지 보여 줍니다",
        "このコンピューターがどの名前でサインインしているかを表示する",
    ),
    ("whoami/--server", SERVER_SEVERAL_KO, SERVER_SEVERAL_JA),
    (
        "logout",
        "서버에서 이 컴퓨터를 제거하고 (토큰이 더 이상 동작하지 않음) 토큰을 삭제합니다",
        "サーバーからこのコンピューターを削除し（トークンは使えなくなる）、トークンを破棄する",
    ),
    ("logout/--server", SERVER_SEVERAL_KO, SERVER_SEVERAL_JA),
    (
        "logout/--local",
        "이 컴퓨터의 토큰만 삭제하고 서버는 그대로 둡니다",
        "このコンピューター上のトークンだけを破棄し、サーバーはそのままにする",
    ),
    (
        "runner",
        "러너: 이 컴퓨터를 위해 보드를 지켜보고, 설정에 `workers = true`가 있으면 조건에 맞는 작업에 에이전트 워커 풀을 실행합니다. macOS와 Linux 전용",
        "ランナー: このコンピューター向けにボードを監視し、設定に `workers = true` があれば、条件に合うタスクに対してエージェントワーカーのプールを動かす。macOS と Linux のみ",
    ),
    (
        "runner run",
        "Ctrl-C, SIGTERM 또는 `cosmea runner stop`까지 포그라운드에서 실행합니다",
        "Ctrl-C、SIGTERM、または `cosmea runner stop` までフォアグラウンドで実行する",
    ),
    ("runner run/--server", SERVER_SETTINGS_KO, SERVER_SETTINGS_JA),
    ("runner run/--config", CONFIG_KO, CONFIG_JA),
    (
        "runner run/--verbose",
        "각 작업을 가져가지 않은 이유도 로그에 남깁니다",
        "各タスクを引き受けない理由もログに出す",
    ),
    (
        "runner run/--log-file",
        "stderr 대신 이 파일에 로그를 씁니다 (0600, 최대 10 MiB와 이전 파일 하나)",
        "stderr の代わりにこのファイルにログを書く（0600。最大 10 MiB で、古いファイルを 1 つだけ残す）",
    ),
    (
        "runner service",
        "러너를 이 사용자의 서비스로 실행합니다: launchd 에이전트 (macOS) 또는 systemd 사용자 유닛 (Linux). 시스템 전체 서비스로는 절대 실행하지 않습니다",
        "ランナーをこのユーザーのサービスとして実行する: launchd エージェント（macOS）または systemd ユーザーユニット（Linux）。システム全体のサービスとしては決して実行しない",
    ),
    (
        "runner service install",
        "이 프로그램용 유닛을 쓰고, 지금 바로, 그리고 이 사용자가 OS에 로그인할 때마다 시작합니다",
        "このプログラム用のユニットを書き、今すぐ、そしてログインのたびに起動する",
    ),
    (
        "runner service install/--config",
        "설정 파일, 절대 경로 (기본값: 자격 증명 옆의 runner.toml)",
        "設定ファイル、絶対パス（既定: 認証情報と同じ場所の runner.toml）",
    ),
    (
        "runner service install/--path-dir",
        "서비스의 PATH에 더할 폴더 하나, 절대 경로 (반복 가능). claude, git, docker, ssh의 폴더는 자동으로 찾습니다",
        "サービスの PATH に加えるフォルダー 1 つ、絶対パス（繰り返し指定可）。claude、git、docker、ssh のフォルダーは自動で見つかる",
    ),
    (
        "runner service uninstall",
        "서비스를 멈추고 유닛과 로그를 지웁니다",
        "サービスを停止し、ユニットとログを削除する",
    ),
    (
        "runner service status",
        "서비스가 설치되었는지, 무엇을 시작하는지, 실행 중인지 보여 줍니다",
        "サービスがインストールされているか、何を起動するか、実行中かを表示する",
    ),
    (
        "runner service status/--json",
        "JSON 객체 하나를 출력합니다 (camelCase 키)",
        "1 つの JSON オブジェクトを出力する（キーは camelCase）",
    ),
    (
        "runner status",
        "실행 중인 러너가 하고 있는 일을 보여 줍니다. `--task`를 주면 대신 그 작업의 결과물이 이 컴퓨터의 어디에 있는지 보여 줍니다",
        "実行中のランナーが何をしているかを表示する。`--task` を付けると、代わりにそのタスクの作業結果がこのコンピューターのどこにあるかを表示する",
    ),
    (
        "runner status/--json",
        "러너의 상태 응답을 JSON 객체 하나로 출력합니다 (camelCase 키, README 참고)",
        "ランナーの状態の応答を 1 つの JSON オブジェクトとして出力する（キーは camelCase。README を参照）",
    ),
    (
        "runner status/--task",
        "`<team>#<n>` 형식의 작업: 그 작업의 저장소, 설정의 `[[repositories]]`에 적힌 그 저장소의 로컬 경로, 결과의 브랜치와 커밋만 출력합니다. 설정 파일과 보드의 작업을 읽으며, 실행 중인 러너는 필요 없습니다",
        "`<team>#<n>` 形式のタスク: そのリポジトリ、設定の `[[repositories]]` にあるそのリポジトリのローカルパス、結果のブランチとコミットだけを表示する。設定ファイルとボード上のタスクを読む。実行中のランナーは不要",
    ),
    (
        "runner stop",
        "실행 중인 러너에 멈추라고 요청합니다",
        "実行中のランナーに停止を依頼する",
    ),
    (
        "status",
        "이 프로그램의 버전과 실행 중인 러너가 하고 있는 일을 보여 줍니다 (`runner status`와 같음). macOS와 Linux 전용",
        "このプログラムのバージョンと、実行中のランナーが何をしているかを表示する（`runner status` と同じ）。macOS と Linux のみ",
    ),
    (
        "status/--json",
        "러너의 상태 응답을 JSON 객체 하나로 출력합니다 (`runner status`와 같음)",
        "ランナーの状態の応答を 1 つの JSON オブジェクトとして出力する（`runner status` と同じ）",
    ),
    (
        "doctor",
        "이 컴퓨터의 설정을 점검하고 잘못된 것을 고치는 방법을 알려 줍니다. 아무것도 바꾸지 않습니다. macOS와 Linux 전용",
        "このコンピューターのセットアップを点検し、問題の直し方を示す。何も変更しない。macOS と Linux のみ",
    ),
    ("doctor/--server", SERVER_SETTINGS_KO, SERVER_SETTINGS_JA),
    ("doctor/--config", CONFIG_KO, CONFIG_JA),
    (
        "doctor/--json",
        "보고서를 JSON 객체 하나로 출력합니다 (camelCase 키)",
        "レポートを 1 つの JSON オブジェクトとして出力する（キーは camelCase）",
    ),
    (
        "init",
        "이 컴퓨터를 설정합니다: 필요하면 로그인하고, 에이전트 워커를 제공할지와 어느 저장소에서 일할지 묻고, runner.toml이 없으면 첫 runner.toml을 만들고, 승낙한 에이전트 제품에 cosmea를 등록하고, 러너를 서비스로 설치할지 제안한 뒤 `doctor`를 실행합니다. 모든 단계를 출력합니다. 이미 있는 runner.toml에는 승낙한 경우에만 맨 끝에 저장소를 추가하고, 그 밖에는 바꾸지 않습니다. macOS와 Linux 전용",
        "このコンピューターをセットアップする: 必要ならサインインし、エージェントワーカーを提供するか、どのリポジトリで作業するかを尋ね、runner.toml がなければ最初の runner.toml を書き、承諾したエージェント製品に cosmea を登録し、ランナーをサービスとしてインストールするかを提案してから `doctor` を実行する。すべての手順を表示する。既存の runner.toml には、承諾した場合にだけ末尾へリポジトリを追加し、ほかは変更しない。macOS と Linux のみ",
    ),
    (
        "init/--repository",
        "워커가 일해도 되는 git 체크아웃 (절대 경로). 새 runner.toml에 쓰거나, 이미 있는 파일의 맨 끝에 추가합니다. --yes와 함께 쓰면 추가를 승낙한 것입니다",
        "ワーカーが作業してよい git のチェックアウト（絶対パス）。新しい runner.toml に書くか、既存のファイルの末尾に追加する。--yes と一緒に使うと、追加を承諾したことになる",
    ),
    (
        "init/--repository-name",
        "작업에서 그 저장소를 부르는 이름 (기본값: 폴더 이름)",
        "タスクでそのリポジトリを呼ぶ名前（既定: フォルダーの名前）",
    ),
    (
        "init/--command",
        "그 저장소에서 워커가 실행해도 되는 명령, 예: `cargo test` (반복 가능). 없으면 워커는 파일을 바꿀 수만 있고 아무 명령도 실행하지 못합니다",
        "そのリポジトリでワーカーが実行してよいコマンド、例: `cargo test`（繰り返し指定可）。なければワーカーはファイルを変更できるだけで、コマンドは何も実行できない",
    ),
    (
        "init/--server",
        "보드 서버 (기본값: 이 컴퓨터가 로그인된 서버, 없으면 물어봄)",
        "ボードサーバー（既定: このコンピューターがサインインしているサーバー、なければ尋ねる）",
    ),
    (
        "init/--workers",
        "이 컴퓨터가 에이전트 워커를 제공할지 여부. `no`이면 runner.toml을 쓰지 않습니다",
        "このコンピューターがエージェントワーカーを提供するかどうか。`no` なら runner.toml は書かない",
    ),
    (
        "init/--product",
        "워커가 쓰는 제품 (반복 가능, 워커로는 아직 `claude`만 가능)",
        "ワーカーが使う製品（繰り返し指定可。ワーカーとして使えるのは今のところ `claude` のみ）",
    ),
    (
        "init/--team",
        "이 컴퓨터가 작업을 가져갈 팀 (반복 가능)",
        "このコンピューターがタスクを引き受けるチーム（繰り返し指定可）",
    ),
    (
        "init/--type",
        "가져갈 작업 유형, 예: `implement` (반복 가능)",
        "引き受けるタスクの種類、例: `implement`（繰り返し指定可）",
    ),
    (
        "init/--pool",
        "제품마다 동시에 실행할 수 있는 워커 수 (1-64)",
        "製品ごとに同時に実行できるワーカーの数（1-64）",
    ),
    (
        "init/--register",
        "cosmea를 등록할 에이전트 제품 (그 제품 자체의 명령으로 등록): `claude`, `codex`, `gemini` (반복 가능) 또는 `none`",
        "cosmea を登録するエージェント製品（その製品自身のコマンドで登録する）: `claude`、`codex`、`gemini`（繰り返し指定可）、または `none`",
    ),
    (
        "init/--wrappers",
        "Cosmea 저장소의 로컬 체크아웃 (절대 경로). Claude Code는 여기서 플러그인을, Gemini CLI는 확장을 가져옵니다. 둘 중 하나에 등록하려면 필요합니다",
        "Cosmea リポジトリのローカルチェックアウト（絶対パス）。Claude Code はここからプラグインを、Gemini CLI は拡張機能を取得する。どちらかに登録するには必要",
    ),
    (
        "init/--service",
        "러너를 이 사용자의 서비스로 설치할지 여부. 설치하면 지금 바로, 그리고 이 사용자가 OS에 로그인할 때마다 시작됩니다 (`cosmea runner service install`과 같음). runner.toml이 없으면 건너뜁니다",
        "ランナーをこのユーザーのサービスとしてインストールするかどうか。インストールすると今すぐ、そしてログインのたびに起動する（`cosmea runner service install` と同じ）。runner.toml がなければスキップする",
    ),
    (
        "init/--yes",
        "아무것도 묻지 않습니다. 이때 모든 선택은 옵션으로 주어야 합니다: --server, --workers, --register, --service, `--workers yes`이면 --product, --team, --type, --pool도, `--register claude`나 `--register gemini`이면 --wrappers도 필요합니다",
        "何も尋ねない。その場合、すべての選択をオプションで指定する必要がある: --server、--workers、--register、--service。`--workers yes` なら --product、--team、--type、--pool も、`--register claude` か `--register gemini` なら --wrappers も必要",
    ),
    (
        "init/--dry-run",
        "모든 단계를 출력만 하고 아무것도 하지 않습니다: 묻지도, 보내지도, 쓰지도 않습니다",
        "すべての手順を表示するだけで何もしない: 何も尋ねず、送らず、書かない",
    ),
    (
        "init/--no-browser",
        "로그인할 때 브라우저를 열려고 하지 않고 주소와 코드만 출력합니다",
        "サインイン時にブラウザーを開こうとせず、アドレスとコードだけを表示する",
    ),
    (
        "mcp",
        "에이전트 제품을 위한, stdin과 stdout을 쓰는 MCP 서버 형태의 보드 (제품의 플러그인이 시작합니다). 이 컴퓨터의 로그인을 쓰고 리드의 도구만 제공합니다. 작업을 가져가 수행하는 일은 러너가 합니다",
        "エージェント製品向けに、stdin と stdout で動く MCP サーバーとしてのボード（製品のプラグインが起動する）。このコンピューターのサインインを使い、リードのツールだけを提供する。タスクの引き受けと作業はランナーが行う",
    ),
    (
        "mcp/--server",
        "대상 서버 (여러 서버에 로그인되어 있으면 필요, 기본값: COSMEA_SERVER)",
        "対象のサーバー（複数のサーバーにサインインしている場合に必要。既定: COSMEA_SERVER）",
    ),
    (
        "mcp/--wrapper-version",
        "이 프로그램을 시작하는 플러그인의 버전: 그 메이저나 마이너 버전이 이 프로그램과 다르면 도구 호출은 실행되지 않고 그렇다고 알립니다",
        "このプログラムを起動するプラグインのバージョン: そのメジャーまたはマイナーバージョンがこのプログラムと異なると、ツール呼び出しは実行されず、その旨を伝える",
    ),
    (
        "worker-mcp",
        "워커별 MCP 서버 (stdio). 러너의 에이전트 프로그램만 일회용 워커 키와 함께 시작합니다. 토큰은 갖지 않습니다",
        "ワーカーごとの MCP サーバー（stdio）。ランナーのエージェントプログラムだけが使い捨てのワーカーキーを付けて起動する。トークンは持たない",
    ),
    (
        "worker-mcp/--key-file",
        "워커 키가 든 파일 (러너가 워크트리 옆에 0600으로 씀, 키는 어떤 환경 변수에도 없음)",
        "ワーカーキーを保持するファイル（ランナーがワークツリーの隣に 0600 で書く。キーはどの環境変数にもない）",
    ),
    (
        "worker-mcp/--closed",
        "쓰기 전용 작업의 도구 설명 (커밋 없음, 푸시 없음)",
        "書き込み専用ジョブのツール説明（コミットなし、push なし）",
    ),
    (
        "review-mcp",
        "보안 리뷰 워커의 MCP 서버 (stdio): 도구는 `review_verdict` 하나이며, 모든 호출은 `--out`에 덧붙여집니다 (발행자의 러너만 시작함, 토큰은 갖지 않으며 그 밖의 어디에도 접근하지 않음)",
        "セキュリティレビュー用ワーカーの MCP サーバー（stdio）: ツールは `review_verdict` の 1 つで、呼び出しのたびに `--out` に追記する（発行者のランナーだけが起動する。トークンは持たず、ほかのどこにも接続しない）",
    ),
    (
        "worker-hook",
        "에이전트 프로그램의 도구 실행 전 훅. 러너의 에이전트 프로그램만 시작합니다: 워커 소켓으로 러너에 묻고, 물을 수 없으면 거부합니다",
        "エージェントプログラムのツール実行前フック。ランナーのエージェントプログラムだけが起動する: ワーカーソケット経由でランナーに問い合わせ、問い合わせられなければ拒否する",
    ),
    (
        "worker-hook/--key-file",
        "워커 키가 든 파일 (러너가 워크트리 옆에 씀, 키는 에이전트의 환경 변수에 없음)",
        "ワーカーキーを保持するファイル（ランナーがワークツリーの隣に書く。キーはエージェントの環境変数にはない）",
    ),
    ("version", "버전을 출력합니다", "バージョンを表示する"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosmea_lang_decides_alone() {
        assert_eq!(pick_lang(Some("ko"), None, None, None), Lang::Ko);
        assert_eq!(pick_lang(Some("ja"), None, None, None), Lang::Ja);
        assert_eq!(
            pick_lang(Some("en"), None, None, Some("ja_JP.UTF-8")),
            Lang::En
        );
        assert_eq!(
            pick_lang(Some("fr"), Some("ko_KR.UTF-8"), None, None),
            Lang::En
        );
        assert_eq!(pick_lang(Some("KO"), None, None, None), Lang::En);
        // Empty is as unset: the locale decides.
        assert_eq!(
            pick_lang(Some(""), None, None, Some("ja_JP.UTF-8")),
            Lang::Ja
        );
    }

    #[test]
    fn the_first_set_locale_variable_decides() {
        assert_eq!(pick_lang(None, None, None, Some("ko_KR.UTF-8")), Lang::Ko);
        assert_eq!(pick_lang(None, None, None, Some("ja_JP.UTF-8")), Lang::Ja);
        assert_eq!(pick_lang(None, None, None, Some("ja")), Lang::Ja);
        assert_eq!(
            pick_lang(None, None, Some("ko_KR"), Some("ja_JP")),
            Lang::Ko
        );
        assert_eq!(
            pick_lang(None, Some("ja_JP.UTF-8"), Some("ko_KR"), None),
            Lang::Ja
        );
        assert_eq!(
            pick_lang(None, Some(""), None, Some("ko_KR.UTF-8")),
            Lang::Ko
        );
        // C and POSIX in a variable that comes first still mean English.
        assert_eq!(
            pick_lang(None, Some("C"), None, Some("ko_KR.UTF-8")),
            Lang::En
        );
        assert_eq!(pick_lang(None, None, None, Some("POSIX")), Lang::En);
        assert_eq!(pick_lang(None, None, None, Some("C.UTF-8")), Lang::En);
        assert_eq!(pick_lang(None, None, None, Some("en_US.UTF-8")), Lang::En);
        // Another language whose code starts with the same letters is not Korean.
        assert_eq!(pick_lang(None, None, None, Some("kok_IN")), Lang::En);
        assert_eq!(pick_lang(None, None, None, None), Lang::En);
    }

    fn sample() -> Command {
        Command::new("prog")
            .about("Top")
            .arg(Arg::new("flag").long("flag").help("A flag"))
            .subcommand(
                Command::new("sub")
                    .about("Sub")
                    .arg(Arg::new("x").long("x").help("X")),
            )
    }

    #[test]
    fn untranslated_lists_missing_text_and_stale_entries() {
        let problems = untranslated(sample());
        assert!(
            problems.iter().any(|p| p.contains("\"sub/--x\"")),
            "{problems:?}"
        );
        assert!(
            problems.iter().any(|p| p.contains("\"/--flag\"")),
            "{problems:?}"
        );
        // clap's own entries are found by their English text.
        assert!(!problems.iter().any(|p| p.contains("help")), "{problems:?}");
        // Every key of the table names nothing in this sample.
        assert!(problems
            .iter()
            .any(|p| p == "table entry for nothing: \"runner run/--config\""));
    }

    #[test]
    fn english_leaves_the_command_as_it_is() {
        let mut plain = sample();
        let mut same = localize(sample(), Lang::En);
        assert_eq!(
            plain.render_long_help().to_string(),
            same.render_long_help().to_string()
        );
    }

    #[test]
    fn headings_and_clap_entries_are_translated() {
        let mut cmd = localize(sample(), Lang::Ja);
        let help = cmd.render_help().to_string();
        assert!(help.contains("使い方: prog"), "{help}");
        assert!(help.contains("コマンド:"), "{help}");
        assert!(help.contains("オプション:"), "{help}");
        assert!(help.contains("ヘルプを表示する"), "{help}");
        assert!(help.contains("このメッセージ、または指定したサブコマンドのヘルプを表示する"));
        // Untranslated text stays English.
        assert!(help.contains("A flag"), "{help}");
        assert!(
            !help.contains("Options:") && !help.contains("Usage:"),
            "{help}"
        );
    }
}
