//! English, Korean and Japanese text of the reports for people: `cosmea doctor`,
//! `cosmea status`, `cosmea runner status` and its `--task`.
//!
//! Each message is a function of the language and its values that gives the whole sentence, so
//! every language orders the values its own way; `messages!` takes no message without all
//! three. The language is picked as for the help ([`crate::help_i18n::lang_from_env`]).
//!
//! English in every language, and so not here or passed in as a value: `--json`, errors,
//! check ids and state words, the labels that lines start with, and what the runner says or
//! logs. [`Said`] carries one text in all three languages to where the language is known.

use std::fmt::Display;

use crate::help_i18n::Lang;

/// One text in every language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said(Box<Texts>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Texts {
    en: String,
    ko: String,
    ja: String,
}

impl Said {
    /// Text that is the same in every language: a value, or words of another module that stay
    /// English (an error, what the runner says).
    pub fn same(s: impl Into<String>) -> Said {
        let s = s.into();
        Said::from(|_| s.clone())
    }

    pub fn get(&self, lang: Lang) -> &str {
        match lang {
            Lang::En => &self.0.en,
            Lang::Ko => &self.0.ko,
            Lang::Ja => &self.0.ja,
        }
    }

    /// `f` on the text of every language.
    pub fn map(&self, f: impl Fn(&str) -> String) -> Said {
        Said::from(|l| f(self.get(l)))
    }
}

/// JSON is English in every language.
impl serde::Serialize for Said {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.get(Lang::En))
    }
}

/// A message of this module (`not_found`), or a closure that gives one its values
/// (`|l| signed_in_to(l, server)`). There is no conversion from a string: text that stays
/// English says so with [`Said::same`].
impl<F: Fn(Lang) -> String> From<F> for Said {
    fn from(say: F) -> Said {
        Said(Box::new(Texts {
            en: say(Lang::En),
            ko: say(Lang::Ko),
            ja: say(Lang::Ja),
        }))
    }
}

#[cfg(test)]
impl From<&str> for Said {
    fn from(s: &str) -> Said {
        Said::same(s)
    }
}

#[cfg(test)]
impl From<&String> for Said {
    fn from(s: &String) -> Said {
        Said::same(s)
    }
}

/// A message as the tests see it.
#[cfg(test)]
pub(crate) struct Entry {
    pub(crate) name: &'static str,
    pub(crate) args: &'static [&'static str],
    pub(crate) say: fn(Lang, &[&str]) -> String,
}

/// `name(value, …) { "English", "Korean", "Japanese" }` becomes
/// `pub fn name(lang: Lang, value: impl Display, …) -> String`.
macro_rules! messages {
    ($(
        $(#[$doc:meta])*
        $name:ident($($arg:ident),*) { $en:literal, $ko:literal, $ja:literal $(,)? }
    )*) => {
        $(
            $(#[$doc])*
            pub fn $name(lang: Lang, $($arg: impl Display),*) -> String {
                match lang {
                    Lang::En => format!($en),
                    Lang::Ko => format!($ko),
                    Lang::Ja => format!($ja),
                }
            }
        )*

        /// Every message.
        #[cfg(test)]
        pub(crate) const ALL: &[Entry] = &[$(
            Entry {
                name: stringify!($name),
                args: &[$(stringify!($arg)),*],
                say: |lang, args| {
                    let [$($arg),*] = args else {
                        panic!("{} takes other values", stringify!($name));
                    };
                    $name(lang, $($arg),*)
                },
            }
        ),*];
    };
}

/// [`crate::api::too_old_text`] in `lang`: `minimum` is shown only when it is a version.
pub fn too_old(lang: Lang, version: &str, minimum: Option<&str>) -> String {
    match minimum.and_then(crate::api::valid_minimum) {
        Some(m) => too_old_minimum(lang, version, m),
        None => too_old_unknown(lang, version),
    }
}

messages! {
    // ---- Shared ----

    too_old_minimum(version, minimum) {
        "this server needs cosmea {minimum} or newer (this is cosmea {version}): update cosmea, then run the command again",
        "이 서버에는 cosmea {minimum} 이상이 필요합니다(지금은 cosmea {version}). cosmea를 업데이트한 뒤 명령을 다시 실행하세요",
        "このサーバーには cosmea {minimum} 以降が必要です(現在は cosmea {version})。cosmea を更新してから、コマンドをもう一度実行してください",
    }
    too_old_unknown(version) {
        "this server needs a newer cosmea (this is cosmea {version}): update cosmea, then run the command again",
        "이 서버에는 더 새로운 cosmea가 필요합니다(지금은 cosmea {version}). cosmea를 업데이트한 뒤 명령을 다시 실행하세요",
        "このサーバーにはより新しい cosmea が必要です(現在は cosmea {version})。cosmea を更新してから、コマンドをもう一度実行してください",
    }

    // ---- doctor: the report ----

    report_server_unknown() { "not known", "알 수 없음", "不明" }
    report_none_failed() {
        "no required check failed",
        "실패한 필수 점검이 없습니다",
        "失敗した必須の点検はありません",
    }
    report_failed(n) {
        "{n} required check(s) failed",
        "필수 점검 {n}개가 실패했습니다",
        "必須の点検が {n} 件失敗しました",
    }
    timed_out() {
        "not read (it timed out)",
        "읽지 못했습니다(시간이 초과되었습니다)",
        "読み取れませんでした(時間切れです)",
    }
    no_server() {
        "no server is known",
        "알고 있는 서버가 없습니다",
        "サーバーがわかりません",
    }
    run_quoted(command, path) {
        "run `{command} '{path}'`",
        "`{command} '{path}'` 명령을 실행하세요",
        "`{command} '{path}'` を実行してください",
    }
    run_with_path(command, path) {
        "run `{command}` with the path {path}",
        "경로 {path}에 `{command}` 명령을 실행하세요",
        "パス {path} に対して `{command}` を実行してください",
    }
    run_login(server) {
        "run `cosmea login --server {server}`",
        "`cosmea login --server {server}` 명령을 실행하세요",
        "`cosmea login --server {server}` を実行してください",
    }

    // ---- doctor: config_folder ----

    no_config_folder() {
        "there is no config folder: HOME, XDG_CONFIG_HOME and COSMEA_CONFIG_DIR are not set",
        "설정 폴더가 없습니다. HOME, XDG_CONFIG_HOME, COSMEA_CONFIG_DIR이 모두 지정되지 않았습니다",
        "設定フォルダーがありません。HOME、XDG_CONFIG_HOME、COSMEA_CONFIG_DIR のどれも設定されていません",
    }
    no_config_folder_fix() {
        "set HOME, or set COSMEA_CONFIG_DIR to a folder of yours",
        "HOME을 지정하거나, COSMEA_CONFIG_DIR을 내 폴더로 지정하세요",
        "HOME を設定するか、COSMEA_CONFIG_DIR に自分のフォルダーを設定してください",
    }
    no_config_folder_skipped() {
        "not looked at (there is no config folder)",
        "점검하지 않았습니다(설정 폴더가 없습니다)",
        "点検していません(設定フォルダーがありません)",
    }
    cannot_inspect(path, error) {
        "cannot inspect {path}: {error}",
        "{path} 경로를 확인할 수 없습니다: {error}",
        "{path} を確認できません: {error}",
    }
    make_readable(path) {
        "make {path} readable by you",
        "{path} 경로를 내가 읽을 수 있게 하세요",
        "{path} を自分が読めるようにしてください",
    }
    not_a_folder(path) {
        "{path} is not a plain folder (a symbolic link is refused)",
        "{path} 경로가 일반 폴더가 아닙니다(심볼릭 링크는 거부합니다)",
        "{path} は通常のフォルダーではありません(シンボリックリンクは拒否します)",
    }
    not_a_file(path) {
        "{path} is not a plain file (a symbolic link is refused)",
        "{path} 경로가 일반 파일이 아닙니다(심볼릭 링크는 거부합니다)",
        "{path} は通常のファイルではありません(シンボリックリンクは拒否します)",
    }
    replace_with_folder(path) {
        "replace {path} with a plain folder",
        "{path} 경로를 일반 폴더로 바꾸세요",
        "{path} を通常のフォルダーに置き換えてください",
    }
    replace_with_file(path) {
        "replace {path} with a plain file",
        "{path} 경로를 일반 파일로 바꾸세요",
        "{path} を通常のファイルに置き換えてください",
    }
    another_users(path) {
        "{path} belongs to another user",
        "{path} 경로가 다른 사용자의 것입니다",
        "{path} は別のユーザーのものです",
    }
    make_it_yours(path) {
        "make {path} yours, or set COSMEA_CONFIG_DIR to a folder of yours",
        "{path} 경로의 소유자를 나로 바꾸거나, COSMEA_CONFIG_DIR을 내 폴더로 지정하세요",
        "{path} の所有者を自分にするか、COSMEA_CONFIG_DIR に自分のフォルダーを設定してください",
    }
    open_to_others(path, mode) {
        "{path} can be used by other users (mode {mode})",
        "{path} 경로를 다른 사용자가 쓸 수 있습니다(모드 {mode})",
        "{path} をほかのユーザーが使えます(モード {mode})",
    }
    written_by_others(path) {
        "{path} can be written by other users",
        "{path} 파일을 다른 사용자가 고칠 수 있습니다",
        "{path} をほかのユーザーが書き換えられます",
    }
    not_signed_in_yet(folder) {
        "not signed in yet (there is no {folder})",
        "아직 로그인하지 않았습니다({folder} 폴더가 없습니다)",
        "まだサインインしていません({folder} がありません)",
    }
    folder_closed(folder) {
        "{folder} is closed to other users",
        "{folder} 폴더는 다른 사용자에게 닫혀 있습니다",
        "{folder} はほかのユーザーには閉じられています",
    }

    // ---- doctor: signed_in and token_place ----

    server_option_bad() {
        "--server is not a server's address (https, plain http only to this computer; no user name, password or path)",
        "--server 값이 서버 주소가 아닙니다(https만 되고, http는 이 컴퓨터에 접속할 때만 됩니다. 사용자 이름, 비밀번호, 경로는 넣을 수 없습니다)",
        "--server の値がサーバーのアドレスではありません(https のみ。http はこのコンピューター宛てだけです。ユーザー名、パスワード、パスは付けられません)",
    }
    server_option_fix() {
        "give the server's address, like --server https://board.example.com",
        "--server https://board.example.com 처럼 서버 주소를 지정하세요",
        "--server https://board.example.com のように、サーバーのアドレスを指定してください",
    }
    signed_in_to(server) {
        "signed in to {server}",
        "{server} 서버에 로그인되어 있습니다",
        "{server} にサインインしています",
    }
    token_in_file(path) {
        "the token is in the credentials file {path}",
        "토큰은 자격 증명 파일 {path}에 있습니다",
        "トークンは認証情報ファイル {path} にあります",
    }
    token_in_store(store) {
        "the token is in the {store}",
        "토큰은 시스템 보안 저장소({store})에 있습니다",
        "トークンはシステムのセキュアストア({store})にあります",
    }
    not_signed_in() {
        "not signed in",
        "로그인하지 않았습니다",
        "サインインしていません",
    }
    not_signed_in_to(server) {
        "not signed in to {server}",
        "{server} 서버에 로그인하지 않았습니다",
        "{server} にサインインしていません",
    }
    not_signed_in_anywhere() {
        "not signed in to any server",
        "어느 서버에도 로그인하지 않았습니다",
        "どのサーバーにもサインインしていません",
    }
    several_servers(servers) {
        "signed in to several servers ({servers}): choose one with --server",
        "여러 서버에 로그인되어 있습니다({servers}). --server로 하나를 고르세요",
        "複数のサーバーにサインインしています({servers})。--server で 1 つ選んでください",
    }
    several_servers_fix() {
        "run `cosmea doctor --server <address>` with one of them",
        "그중 하나로 `cosmea doctor --server <address>` 명령을 실행하세요",
        "そのうちの 1 つで `cosmea doctor --server <address>` を実行してください",
    }
    /// `login`: [`run_login`].
    credentials_fix(login) {
        "correct or remove the file, then {login} if the sign-in is gone",
        "파일을 고치거나 지우세요. 로그인 정보가 없어졌다면 {login}",
        "ファイルを直すか削除してください。サインインの情報がなくなった場合は、{login}",
    }

    // ---- doctor: settings ----

    is_a_link() {
        "it is a symbolic link",
        "심볼릭 링크입니다",
        "シンボリックリンクです",
    }
    is_not_a_file() {
        "it is not a plain file",
        "일반 파일이 아닙니다",
        "通常のファイルではありません",
    }
    is_written_by_others() {
        "it can be written by other users",
        "다른 사용자가 고칠 수 있습니다",
        "ほかのユーザーが書き換えられます",
    }
    folder_written_by_others() {
        "its folder can be written by other users",
        "파일이 있는 폴더를 다른 사용자가 고칠 수 있습니다",
        "ファイルのあるフォルダーをほかのユーザーが書き換えられます",
    }
    close_the_folder(path) {
        "close the folder of {path} to other users",
        "{path} 파일이 있는 폴더를 다른 사용자가 쓰지 못하게 닫으세요",
        "{path} のあるフォルダーを、ほかのユーザーが使えないように閉じてください",
    }
    not_valid_at(line, column) {
        "it is not valid (line {line}, column {column})",
        "내용이 올바르지 않습니다({line}번째 줄, {column}번째 칸)",
        "内容が正しくありません({line} 行目、{column} 文字目)",
    }
    not_valid_or_readable() {
        "it is not valid, or it cannot be read",
        "내용이 올바르지 않거나 읽을 수 없습니다",
        "内容が正しくないか、読み取れません",
    }
    /// `run`: [`run_quoted`] or [`run_with_path`].
    see_the_message(run) {
        "{run} to see the full message (it can quote the file), then correct the file",
        "{run}. 전체 메시지가 나옵니다(파일의 내용이 그대로 보일 수 있습니다). 그다음 파일을 고치세요",
        "{run}。メッセージの全文が出ます(ファイルの内容がそのまま表示されることがあります)。そのあとファイルを直してください",
    }
    settings_valid(path) {
        "{path} is valid",
        "{path} 파일이 올바릅니다",
        "{path} は正しい内容です",
    }
    settings_missing(path) {
        "there is no settings file {path}",
        "설정 파일 {path}이(가) 없습니다",
        "設定ファイル {path} がありません",
    }
    settings_missing_fix(path) {
        "give --config a file that exists, or make {path}",
        "--config에 있는 파일을 지정하거나, {path} 파일을 만드세요",
        "--config に実在するファイルを指定するか、{path} を作ってください",
    }
    settings_default(path) {
        "no settings file (defaults); looked for {path}",
        "설정 파일이 없어 기본값을 씁니다. 찾아본 파일: {path}",
        "設定ファイルがないので既定値を使います。探したファイル: {path}",
    }
    settings_unusable(path, why) {
        "the settings file {path} cannot be used: {why}",
        "설정 파일 {path}을(를) 쓸 수 없습니다: {why}",
        "設定ファイル {path} を使えません: {why}",
    }

    // ---- doctor: server, version and account ----

    no_https() {
        "HTTPS cannot be set up",
        "HTTPS를 준비할 수 없습니다",
        "HTTPS を準備できません",
    }
    no_answer_in_time() {
        "it did not answer in time",
        "제시간에 응답하지 않았습니다",
        "時間内に応答しませんでした",
    }
    cannot_connect() {
        "cannot connect",
        "연결할 수 없습니다",
        "接続できません",
    }
    request_failed() {
        "the request failed",
        "요청이 실패했습니다",
        "リクエストが失敗しました",
    }
    version_status(status) {
        "it answered {status} to /version",
        "/version 요청에 다음 상태로 응답했습니다: {status}",
        "/version に次のステータスで応答しました: {status}",
    }
    version_not_a_boards() {
        "its /version is not that of a board server",
        "/version 응답이 보드 서버의 것이 아닙니다",
        "/version の応答がボードサーバーのものではありません",
    }
    /// `version`: [`version_is`] or [`version_not_read`].
    server_answers(server, version) {
        "{server} answers ({version})",
        "{server} 서버가 응답합니다({version})",
        "{server} は応答しています({version})",
    }
    version_is(version) { "version {version}", "버전 {version}", "バージョン {version}" }
    version_not_read() {
        "version not read",
        "버전을 읽지 못함",
        "バージョンは読み取れず",
    }
    server_fix() {
        "check the server's address and your network, then run `cosmea doctor` again",
        "서버 주소와 네트워크를 확인한 뒤 `cosmea doctor` 명령을 다시 실행하세요",
        "サーバーのアドレスとネットワークを確認してから、`cosmea doctor` をもう一度実行してください",
    }
    minimum_unknown() {
        "the server's minimum is not known",
        "서버가 요구하는 최소 버전을 알 수 없습니다",
        "サーバーが求める最低バージョンがわかりません",
    }
    server_silent() {
        "the server did not answer",
        "서버가 응답하지 않았습니다",
        "サーバーが応答しませんでした",
    }
    refused_as_old(version) {
        "the server refuses cosmea {version} as too old",
        "서버가 cosmea {version}을(를) 너무 오래된 버전이라며 거부합니다",
        "サーバーが cosmea {version} を古すぎるとして拒否しています",
    }
    refused_version() {
        "the server refuses this version of cosmea",
        "서버가 이 버전의 cosmea를 거부합니다",
        "サーバーがこのバージョンの cosmea を拒否しています",
    }
    token_refused(server, status) {
        "{server}: it no longer accepts this computer's token (HTTP {status})",
        "{server}: 이 컴퓨터의 토큰을 더 이상 받지 않습니다(HTTP {status})",
        "{server}: このコンピューターのトークンをもう受け付けません(HTTP {status})",
    }
    no_account(server, status) {
        "{server}: it gave no account (HTTP {status})",
        "{server}: 계정을 알려 주지 않았습니다(HTTP {status})",
        "{server}: アカウントを返しませんでした(HTTP {status})",
    }
    no_answer_to_me(server) {
        "{server} gave no answer to /v1/me",
        "{server} 서버가 /v1/me 요청에 응답하지 않았습니다",
        "{server} が /v1/me に応答しませんでした",
    }
    not_an_account(server) {
        "{server} did not answer with an account",
        "{server} 서버의 응답에 계정이 없습니다",
        "{server} の応答にアカウントがありません",
    }
    account_on(name, role, computer) {
        "{name} ({role}), this computer is \"{computer}\"",
        "{name} ({role}), 이 컴퓨터의 이름은 \"{computer}\"입니다",
        "{name} ({role})、このコンピューターの名前は \"{computer}\" です",
    }
    version_no_minimum(version) {
        "cosmea {version} (the server sets no minimum)",
        "cosmea {version} (서버가 최소 버전을 정하지 않았습니다)",
        "cosmea {version} (サーバーは最低バージョンを定めていません)",
    }
    version_odd_minimum(version) {
        "cosmea {version}; the server's minimum is not a version",
        "cosmea {version}. 서버가 알려 준 최소 버전이 버전 형식이 아닙니다",
        "cosmea {version}。サーバーが示した最低バージョンがバージョンの形式ではありません",
    }
    version_too_old(version, minimum) {
        "cosmea {version} is older than the server's minimum {minimum}",
        "cosmea {version}은(는) 서버의 최소 버전 {minimum}보다 오래되었습니다",
        "cosmea {version} はサーバーの最低バージョン {minimum} より古いものです",
    }
    version_new_enough(version, minimum) {
        "cosmea {version} (the server needs {minimum} or newer)",
        "cosmea {version} (서버에는 {minimum} 이상이 필요합니다)",
        "cosmea {version} (サーバーには {minimum} 以降が必要です)",
    }

    // ---- doctor: runner ----

    runner_silent() {
        "the runner did not answer",
        "러너가 응답하지 않았습니다",
        "ランナーが応答しませんでした",
    }
    runner_none() {
        "no runner is running on this computer",
        "이 컴퓨터에서 실행 중인 러너가 없습니다",
        "このコンピューターで動いているランナーはありません",
    }
    /// `said`: one of the three below.
    runner_running(version, said) {
        "a runner is running (cosmea {version}, {said})",
        "러너가 실행 중입니다(cosmea {version}, {said})",
        "ランナーが動いています(cosmea {version}、{said})",
    }
    runner_accepted() {
        "accepted by the server",
        "서버가 받아들임",
        "サーバーは受け入れています",
    }
    runner_too_old() {
        "refused by the server as too old: update cosmea and restart the runner",
        "너무 오래된 버전이라 서버가 거부함: cosmea를 업데이트하고 러너를 다시 시작하세요",
        "古すぎるためサーバーが拒否しています: cosmea を更新してランナーを再起動してください",
    }
    runner_unsaid() {
        "it does not say if the server accepts it",
        "서버가 받아들이는지 러너가 알려 주지 않음",
        "サーバーが受け入れているかをランナーが伝えていません",
    }

    // ---- doctor: programs ----

    an_empty_entry() {
        "an empty entry (the current folder)",
        "빈 항목(현재 폴더)",
        "空の項目(現在のフォルダー)",
    }
    a_relative_entry(entry) {
        "the relative entry \"{entry}\"",
        "상대 경로 항목 \"{entry}\"",
        "相対パスの項目 \"{entry}\"",
    }
    /// `what`: one of the two above.
    found_through(name, what) {
        "{name} is found through {what} of PATH; it was not started",
        "{name} 프로그램이 PATH의 {what}에서 발견되어 실행하지 않았습니다",
        "{name} は PATH の{what}で見つかったので、起動しませんでした",
    }
    remove_from_path(what) {
        "remove {what} from PATH",
        "PATH에서 {what}을(를) 빼세요",
        "PATH から{what}を外してください",
    }
    remove_or_move(entry) {
        "remove {entry} from PATH (or move the program to a folder only you can write)",
        "PATH에서 {entry} 항목을 빼세요(또는 나만 바꿀 수 있는 폴더로 프로그램을 옮기세요)",
        "PATH から {entry} を外してください(または、自分だけが変更できるフォルダーにプログラムを移してください)",
    }
    not_inspected(path) {
        "{path} cannot be inspected; it was not started",
        "{path} 경로를 확인할 수 없어 실행하지 않았습니다",
        "{path} を確認できないので、起動しませんでした",
    }
    /// `avoid` here and below: [`remove_or_move`] or [`docker_elsewhere`].
    make_readable_or(path, avoid) {
        "make {path} readable, or {avoid}",
        "{path} 경로를 읽을 수 있게 하세요. 아니면 {avoid}",
        "{path} を読めるようにしてください。または、{avoid}",
    }
    another_user_can_change(program, path) {
        "{program} was not started: {path} belongs to another user, who can change it",
        "{program} 프로그램을 실행하지 않았습니다: {path} 경로가 다른 사용자의 것이라 그 사용자가 바꿀 수 있습니다",
        "{program} を起動しませんでした: {path} は別のユーザーのもので、そのユーザーが変更できます",
    }
    install_as_yourself(name, avoid) {
        "install {name} as your own user, or {avoid}",
        "{name} 프로그램을 내 사용자로 설치하세요. 아니면 {avoid}",
        "{name} を自分のユーザーでインストールしてください。または、{avoid}",
    }
    everybody_can_change(program, path) {
        "{program} was not started: every user of this computer can change {path}",
        "{program} 프로그램을 실행하지 않았습니다: 이 컴퓨터의 모든 사용자가 {path} 경로를 바꿀 수 있습니다",
        "{program} を起動しませんでした: このコンピューターのすべてのユーザーが {path} を変更できます",
    }
    not_found() { "not found", "찾지 못했습니다", "見つかりません" }
    output_too_long() {
        "its output was over 16 KiB",
        "출력이 16 KiB를 넘었습니다",
        "出力が 16 KiB を超えました",
    }
    ended_with_an_error() {
        "it exited with an error",
        "오류로 끝났습니다",
        "エラーで終了しました",
    }
    it_timed_out() {
        "it timed out",
        "시간이 초과되었습니다",
        "時間切れです",
    }
    could_not_be_run() {
        "it could not be run",
        "실행할 수 없었습니다",
        "実行できませんでした",
    }
    answer_unclear() {
        "its answer does not say it",
        "응답에 그 내용이 없습니다",
        "応答にその内容がありません",
    }
    no_version_in_line() {
        "its first line holds none",
        "첫 줄에 버전이 없습니다",
        "最初の行にバージョンがありません",
    }
    version_not_read_why(why) {
        "version not read ({why})",
        "버전을 읽지 못함({why})",
        "バージョンは読み取れず({why})",
    }
    product_signed_in() { "signed in", "로그인됨", "サインイン済み" }
    product_signed_out() { "not signed in", "로그인되지 않음", "サインインしていません" }
    product_sign_in_unknown(why) {
        "sign-in state not read ({why})",
        "로그인 상태를 읽지 못함({why})",
        "サインインの状態は読み取れず({why})",
    }
    product_maybe_signed_out() {
        "not signed in (or not readable)",
        "로그인되지 않음(또는 읽을 수 없음)",
        "サインインしていません(または読み取れません)",
    }
    gemini_sign_in_unknown() {
        "sign-in state not read (Gemini CLI has no command for it)",
        "로그인 상태를 읽지 못함(Gemini CLI에 그런 명령이 없습니다)",
        "サインインの状態は読み取れず(Gemini CLI にそのためのコマンドがありません)",
    }
    /// `program`: the path; `version` and `sign_in`: one of the messages above.
    product_line(program, version, sign_in) {
        "{program}, {version}, {sign_in}",
        "{program}: {version}, {sign_in}",
        "{program}: {version}、{sign_in}",
    }
    group_can_change(line, path) {
        "{line}; the group of {path} can change it",
        "{line}. {path}의 그룹이 바꿀 수 있습니다",
        "{line}。{path} のグループが変更できます",
    }

    // ---- doctor: accept ----

    accept_not_read() {
        "not read: the runner would not start with this settings file (see settings)",
        "읽지 않았습니다: 이 설정 파일로는 러너가 시작하지 않습니다(settings 줄을 보세요)",
        "読み取っていません: この設定ファイルではランナーは起動しません(settings の行を見てください)",
    }
    accept_no_settings() {
        "no other account's tasks, only this account's own (no settings file: the default, [accept] scope = \"own\")",
        "다른 계정의 작업은 가져가지 않고 이 계정의 작업만 가져갑니다(설정 파일이 없어 기본값인 [accept] scope = \"own\")",
        "ほかのアカウントのタスクは引き受けず、このアカウントのタスクだけを引き受けます(設定ファイルがないので、既定の [accept] scope = \"own\")",
    }
    accept_own() {
        "no other account's tasks, only this account's own (the default, [accept] scope = \"own\")",
        "다른 계정의 작업은 가져가지 않고 이 계정의 작업만 가져갑니다(기본값, [accept] scope = \"own\")",
        "ほかのアカウントのタスクは引き受けず、このアカウントのタスクだけを引き受けます(既定、[accept] scope = \"own\")",
    }
    /// What `[accept] scope = "any"` needs.
    accept_needs() {
        "[accept] scope = \"any\" takes other accounts' tasks only with a model sign-in kind that is read and is not a personal subscription (an API key, cloud credentials or a Team/Enterprise plan), and never on Windows",
        "[accept] scope = \"any\"는 모델 로그인 종류를 읽을 수 있고 그것이 개인 구독이 아닐 때만(API 키, 클라우드 자격 증명, Team/Enterprise 요금제) 다른 계정의 작업을 가져가며, Windows에서는 가져가지 않습니다",
        "[accept] scope = \"any\" は、モデルのサインインの種類が読み取れて、それが個人のサブスクリプションでない場合(API キー、クラウドの認証情報、Team/Enterprise プラン)にだけ、ほかのアカウントのタスクを引き受けます。Windows では引き受けません",
    }
    accept_kind(kind, how) {
        "model sign-in kind here: {kind} ({how})",
        "이 컴퓨터의 모델 로그인 종류: {kind} ({how})",
        "このコンピューターのモデルのサインインの種類: {kind} ({how})",
    }
    accept_kind_not_read() {
        "model sign-in kind here: not read (claude was not started)",
        "이 컴퓨터의 모델 로그인 종류: 읽지 못함(claude를 실행하지 않았습니다)",
        "このコンピューターのモデルのサインインの種類: 読み取れず(claude を起動していません)",
    }
    /// `takes`: the runner's words.
    accept_meets(needs, kind, takes) {
        "{needs}; {kind}; this computer meets it: takes {takes}",
        "{needs}. {kind}. 이 컴퓨터는 조건에 맞습니다. 가져가는 작업: {takes}",
        "{needs}。{kind}。このコンピューターは条件を満たしています。引き受けるタスク: {takes}",
    }
    accept_does_not_meet(needs, kind, takes) {
        "{needs}; {kind}; this computer does not meet it: takes {takes}",
        "{needs}. {kind}. 이 컴퓨터는 조건에 맞지 않습니다. 가져가는 작업: {takes}",
        "{needs}。{kind}。このコンピューターは条件を満たしていません。引き受けるタスク: {takes}",
    }
    /// `reasons`: the runner's words.
    accept_not_taken(line, reasons) {
        "{line}; not taken: {reasons}",
        "{line}. 가져가지 않는 작업: {reasons}",
        "{line}。引き受けないタスク: {reasons}",
    }

    // ---- doctor: memory ----

    memory_unknown() {
        "the free memory could not be read",
        "남은 메모리를 읽을 수 없습니다",
        "空きメモリを読み取れませんでした",
    }
    /// `why`: [`pool_why`].
    memory_pool(n, why) {
        "suggested pool_max: {n} ({why})",
        "권장 pool_max: {n} ({why})",
        "推奨の pool_max: {n} ({why})",
    }
    pool_why(cores, free, per_worker, reserved, cap) {
        "{cores} cores, {free} free, {per_worker} per worker after {reserved} for the system, at most {cap}; the provider's usage limit, not memory, is usually the real ceiling",
        "코어 {cores}개, 남은 메모리 {free}, 시스템용 {reserved}를 뺀 뒤 워커마다 {per_worker}, 최대 {cap}. 실제 한계는 보통 메모리가 아니라 모델 제공자의 사용량 한도입니다",
        "コア数 {cores}、空きメモリ {free}、システム用の {reserved} を除いてワーカーごとに {per_worker}、最大 {cap}。実際の上限は、たいていメモリではなくモデル提供元の利用上限です",
    }
    pool_unknown() { "unknown", "알 수 없음", "不明" }

    // ---- doctor: container ----

    container_timed_out() {
        "the container runtime timed out",
        "컨테이너 런타임이 제시간에 응답하지 않았습니다",
        "コンテナランタイムが時間内に応答しませんでした",
    }
    container_host_mode() {
        "not asked for ([isolation] mode is \"host\")",
        "쓰지 않습니다([isolation] mode가 \"host\"입니다)",
        "使いません([isolation] mode が \"host\" です)",
    }
    container_no_settings() {
        "not asked for (no settings read)",
        "쓰지 않습니다(읽은 설정이 없습니다)",
        "使いません(読み取った設定がありません)",
    }
    container_fix() {
        "start the Docker-compatible runtime (or install one), or set [isolation] mode = \"host\"",
        "Docker 호환 런타임을 시작하거나 설치하세요. 아니면 [isolation] mode = \"host\"로 설정하세요",
        "Docker 互換のランタイムを起動(またはインストール)するか、[isolation] mode = \"host\" に設定してください",
    }
    docker_missing() {
        "the docker program of the settings ([isolation] docker) is not found",
        "설정의 docker 프로그램([isolation] docker)을 찾지 못했습니다",
        "設定の docker プログラム([isolation] docker)が見つかりません",
    }
    docker_elsewhere() {
        "set [isolation] docker to a program in a folder only you can write",
        "[isolation] docker를 나만 바꿀 수 있는 폴더의 프로그램으로 설정하세요",
        "[isolation] docker を、自分だけが変更できるフォルダーのプログラムに設定してください",
    }
    docker_too_long() {
        "the docker program printed more than 16 KiB",
        "docker 프로그램이 16 KiB 넘게 출력했습니다",
        "docker プログラムの出力が 16 KiB を超えました",
    }
    docker_timed_out() {
        "the docker program did not answer in time",
        "docker 프로그램이 제시간에 응답하지 않았습니다",
        "docker プログラムが時間内に応答しませんでした",
    }
    docker_not_run() {
        "the docker program could not be run",
        "docker 프로그램을 실행할 수 없었습니다",
        "docker プログラムを実行できませんでした",
    }
    docker_context_failed() {
        "docker context inspect failed",
        "docker context inspect 명령이 실패했습니다",
        "docker context inspect が失敗しました",
    }
    docker_not_local() {
        "the docker daemon is not local (DOCKER_HOST or the docker context names a remote one)",
        "docker 데몬이 이 컴퓨터에 있지 않습니다(DOCKER_HOST나 docker context가 원격 데몬을 가리킵니다)",
        "docker デーモンがこのコンピューターのものではありません(DOCKER_HOST または docker context がリモートのデーモンを指しています)",
    }
    docker_silent() {
        "the docker daemon did not answer (is it running?)",
        "docker 데몬이 응답하지 않았습니다(실행 중인가요?)",
        "docker デーモンが応答しませんでした(動いていますか)",
    }
    /// `version`: one of the two below.
    container_answers(program, version) {
        "{program} answers ({version})",
        "{program} 프로그램이 응답합니다({version})",
        "{program} は応答しています({version})",
    }
    container_version(version) {
        "server version {version}",
        "서버 버전 {version}",
        "サーバーのバージョン {version}",
    }
    container_version_not_read() {
        "server version not read",
        "서버 버전을 읽지 못함",
        "サーバーのバージョンは読み取れず",
    }

    // ---- doctor: service ----

    service_not_installed() {
        "not installed (optional: `cosmea runner service install` starts the runner at sign-in)",
        "설치되지 않았습니다(선택 사항: `cosmea runner service install`은 컴퓨터에 로그인할 때 러너를 시작하게 합니다)",
        "インストールされていません(任意: `cosmea runner service install` で、ログイン時にランナーが起動するようになります)",
    }
    service_none() {
        "no user service on this system",
        "이 시스템에는 사용자 서비스가 없습니다",
        "このシステムにはユーザーサービスがありません",
    }
    service_unknown_user() {
        "not looked at (this program or its user is not known)",
        "점검하지 않았습니다(이 프로그램이나 그 사용자를 알 수 없습니다)",
        "点検していません(このプログラムまたはそのユーザーがわかりません)",
    }
    service_root() {
        "not looked at (root has no user service)",
        "점검하지 않았습니다(root에는 사용자 서비스가 없습니다)",
        "点検していません(root にはユーザーサービスがありません)",
    }
    service_not_looked_at(error) {
        "not looked at: {error}",
        "점검하지 않았습니다: {error}",
        "点検していません: {error}",
    }
    /// `kind` and `state`: the service manager's words.
    service_installed(kind, state, unit) {
        "installed ({kind}, {state}): {unit}",
        "설치되어 있습니다({kind}, {state}): {unit}",
        "インストールされています({kind}、{state}): {unit}",
    }
    /// `line`: [`service_installed`]; `problem`: one of the four below.
    service_problem(line, problem) {
        "{line}; {problem}",
        "{line}. {problem}",
        "{line}。{problem}",
    }
    unit_not_ours() {
        "the unit is not one cosmea wrote: run install again",
        "cosmea가 쓴 유닛이 아닙니다. install을 다시 실행하세요",
        "cosmea が書いたユニットではありません。install をもう一度実行してください",
    }
    unit_program_missing() {
        "the program the unit starts is missing: run install again",
        "유닛이 시작하는 프로그램이 없습니다. install을 다시 실행하세요",
        "ユニットが起動するプログラムがありません。install をもう一度実行してください",
    }
    unit_differs() {
        "the unit differs from what install would write now: run install again",
        "유닛이 지금 install이 쓸 내용과 다릅니다. install을 다시 실행하세요",
        "ユニットが、install が今書く内容と違います。install をもう一度実行してください",
    }
    unit_refused(error) {
        "install would refuse now: {error}",
        "지금은 install이 거부합니다: {error}",
        "現在は install が拒否します: {error}",
    }
    service_fix(server) {
        "run `cosmea runner service install --server {server}` again (or `cosmea runner service uninstall --server {server}`)",
        "`cosmea runner service install --server {server}` 명령을 다시 실행하세요(또는 `cosmea runner service uninstall --server {server}`)",
        "`cosmea runner service install --server {server}` をもう一度実行してください(または `cosmea runner service uninstall --server {server}`)",
    }

    // ---- status: this program and the server ----

    status_no_runner(server) {
        "no runner is running for {server} on this computer",
        "이 컴퓨터에서 {server} 서버용으로 실행 중인 러너가 없습니다",
        "このコンピューターで {server} 用に動いているランナーはありません",
    }
    status_accepted() { "accepted", "서버가 받아들임", "サーバーは受け入れています" }
    /// `why` here and below: [`too_old`].
    status_refused(why) { "refused: {why}", "서버가 거부함: {why}", "サーバーが拒否しています: {why}" }
    status_unsaid() {
        "the running runner does not say if it is accepted",
        "서버가 받아들이는지 실행 중인 러너가 알려 주지 않습니다",
        "サーバーが受け入れているかを、動いているランナーが伝えていません",
    }
    /// `said`: [`status_accepted`] or [`status_refused`].
    status_other_version(version, said) {
        "the running runner is still cosmea {version}, {said}",
        "실행 중인 러너는 아직 cosmea {version}, {said}",
        "動いているランナーはまだ cosmea {version}、{said}",
    }
    status_refused_since(since, why) {
        "since {since}: {why}; no work is taken",
        "{since}부터: {why}. 작업을 가져가지 않습니다",
        "{since} から: {why}。タスクは引き受けません",
    }
    status_runner(runner, pid, account) {
        "{runner} (pid {pid}, account {account})",
        "{runner} (pid {pid}, 계정 {account})",
        "{runner} (pid {pid}、アカウント {account})",
    }
    status_and_more(n) { "and {n} more", "외 {n}개", "ほか {n} 件" }

    // ---- status: why an open task is not taken ----
    // The English of a reason is that of the runner's log (`matching::Skip`) where the log has
    // no words that only it knows.

    /// `code`: of a runner newer than this program.
    skip_unknown(code) {
        "{code} (this cosmea does not know this reason: update cosmea)",
        "{code} (지금의 cosmea가 모르는 이유입니다. cosmea를 업데이트하세요)",
        "{code} (この cosmea が知らない理由です。cosmea を更新してください)",
    }
    skip_not_open(state) {
        "it is {state}, not open",
        "작업 상태가 open이 아니라 {state}입니다",
        "タスクの状態が open ではなく {state} です",
    }
    skip_waiting() {
        "it waits on other tasks",
        "다른 작업을 기다리고 있습니다",
        "ほかのタスクを待っています",
    }
    skip_waiting_on(tasks) {
        "it waits on {tasks}",
        "{tasks} 작업을 기다리고 있습니다",
        "{tasks} を待っています",
    }
    skip_not_own_task() {
        "own-tasks-only: another account issued it and this runner takes no other account's tasks ([accept] scope = \"own\")",
        "own-tasks-only: 다른 계정이 올린 작업이며, 이 러너는 다른 계정의 작업을 가져가지 않습니다([accept] scope = \"own\")",
        "own-tasks-only: ほかのアカウントが投稿したタスクです。このランナーはほかのアカウントのタスクを引き受けません([accept] scope = \"own\")",
    }
    skip_type_not_served(kind) {
        "type {kind} is not served here",
        "이 러너는 유형이 {kind}인 작업을 받지 않습니다",
        "このランナーは種類が {kind} のタスクを扱いません",
    }
    skip_product_not_served(product) {
        "product {product} is not offered here",
        "이 러너에는 제품 {product}이(가) 없습니다",
        "このランナーは製品 {product} を提供していません",
    }
    skip_product_limited(product) {
        "product {product} is at its usage limit",
        "제품 {product}이(가) 사용량 한도에 걸려 있습니다",
        "製品 {product} が利用上限に達しています",
    }
    skip_no_product_available() {
        "no product is available here",
        "지금 이 러너에서 쓸 수 있는 제품이 없습니다",
        "このランナーで今使える製品がありません",
    }
    skip_no_repository_named() {
        "its workspace is local but it names no repository; post it with a repository this runner lists under [[repositories]] in its settings, or with workspace none if it needs no files",
        "작업 공간이 local인데 저장소가 적혀 있지 않습니다. 이 러너 설정의 [[repositories]]에 있는 저장소를 적어서 올리거나, 파일이 필요 없으면 작업 공간 none으로 올리세요",
        "ワークスペースが local なのに、リポジトリが指定されていません。このランナーの設定の [[repositories]] にあるリポジトリを指定して投稿するか、ファイルが不要ならワークスペース none で投稿してください",
    }
    skip_repository_not_here(repository) {
        "repository {repository} is not on this computer",
        "저장소 {repository}이(가) 이 컴퓨터에 없습니다",
        "リポジトリ {repository} はこのコンピューターにありません",
    }
    skip_remote_refused() {
        "a git or fork workspace whose remote is refused here; `cosmea runner run -v` logs why",
        "작업 공간이 git이나 fork인데, 이 러너가 그 원격을 거부합니다. 이유는 `cosmea runner run -v` 로그에 나옵니다",
        "ワークスペースが git か fork ですが、このランナーはそのリモートを拒否します。理由は `cosmea runner run -v` のログに出ます",
    }
    skip_remote_not_allowed(repository) {
        "a git workspace for {repository}, which is not a [[remote]] of this runner's settings (exact URL)",
        "작업 공간이 git인데, {repository}이(가) 이 러너 설정의 [[remote]]에 없습니다(URL이 정확히 같아야 합니다)",
        "ワークスペースが git ですが、{repository} はこのランナーの設定の [[remote]] にありません(URL は完全に一致する必要があります)",
    }
    skip_fork_not_allowed(repository) {
        "a fork workspace for {repository}, which is not the url of a [[remote]] of this runner's settings (exact URL)",
        "작업 공간이 fork인데, {repository}이(가) 이 러너 설정에 있는 어느 [[remote]]의 url도 아닙니다(URL이 정확히 같아야 합니다)",
        "ワークスペースが fork ですが、{repository} はこのランナーの設定にあるどの [[remote]] の url でもありません(URL は完全に一致する必要があります)",
    }
    skip_remote_is_fork(repository) {
        "a git workspace for {repository}, whose [[remote]] entry has a push_url: it serves fork workspaces only",
        "작업 공간이 git인데, {repository}의 [[remote]] 항목에 push_url이 있습니다. 이 항목은 작업 공간 fork에만 쓰입니다",
        "ワークスペースが git ですが、{repository} の [[remote]] エントリに push_url があります。このエントリはワークスペース fork 専用です",
    }
    skip_remote_not_fork(repository) {
        "a fork workspace for {repository}, whose [[remote]] entry has no push_url: it serves git workspaces only",
        "작업 공간이 fork인데, {repository}의 [[remote]] 항목에 push_url이 없습니다. 이 항목은 작업 공간 git에만 쓰입니다",
        "ワークスペースが fork ですが、{repository} の [[remote]] エントリに push_url がありません。このエントリはワークスペース git 専用です",
    }
    skip_product_not_for_remote(repository) {
        "no product the [[remote]] entry {repository} allows is available",
        "[[remote]] 항목 {repository}에서 허용한 제품 중에 지금 쓸 수 있는 것이 없습니다",
        "[[remote]] エントリ {repository} が許可する製品のうち、今使えるものがありません",
    }
    skip_bad_base_ref() {
        "its base ref is refused: give a branch name, or a tag in full (`refs/tags/<name>`)",
        "작업의 base ref를 거부합니다. 브랜치 이름을 쓰거나, 태그는 전체 이름(`refs/tags/<name>`)으로 쓰세요",
        "タスクの base ref を拒否します。ブランチ名を指定するか、タグは完全な名前(`refs/tags/<name>`)で指定してください",
    }
    skip_git_too_old(minimum) {
        "git on this computer is older than {minimum} (needed for git and fork workspaces)",
        "이 컴퓨터의 git이 {minimum}보다 오래되었습니다(작업 공간 git과 fork에 필요합니다)",
        "このコンピューターの git は {minimum} より古いものです(ワークスペース git と fork に必要です)",
    }
    skip_workspace_not_served(workspace) {
        "workspace {workspace} is not served here",
        "이 러너는 작업 공간 {workspace}을(를) 받지 않습니다",
        "このランナーはワークスペース {workspace} を扱いません",
    }
    skip_none_turned_off() {
        "workspace none (turned off: none_workspace = false) is not served here",
        "이 러너는 작업 공간 none을 받지 않습니다(꺼져 있음: none_workspace = false)",
        "このランナーはワークスペース none を扱いません(無効: none_workspace = false)",
    }
    skip_none_with_repository() {
        "a none workspace that names a repository is refused",
        "작업 공간이 none인데 저장소가 적혀 있어 거부합니다",
        "ワークスペースが none なのにリポジトリが指定されているため、拒否します",
    }
    skip_foreign_refused() {
        "own-tasks-only: another account issued it, and this runner takes no other account's tasks now (`accepts:` in this report says why)",
        "own-tasks-only: 다른 계정이 올린 작업이며, 이 러너는 지금 다른 계정의 작업을 가져가지 않습니다(이유는 이 보고서의 `accepts:`에 나옵니다)",
        "own-tasks-only: ほかのアカウントが投稿したタスクです。このランナーは今、ほかのアカウントのタスクを引き受けません(理由はこのレポートの `accepts:` にあります)",
    }
    skip_foreign_scope(scope) {
        "another account issued it: its scope is {scope} (only its issuer's runners take it)",
        "다른 계정이 올린 작업입니다. 범위가 {scope}입니다(올린 계정의 러너만 가져갑니다)",
        "ほかのアカウントが投稿したタスクです。スコープが {scope} です(投稿したアカウントのランナーだけが引き受けます)",
    }
    skip_foreign_other_company() {
        "another account issued it: not the same company (this runner takes same-company tasks only)",
        "다른 계정이 올린 작업입니다. 같은 회사가 아닙니다(이 러너는 같은 회사의 작업만 가져갑니다)",
        "ほかのアカウントが投稿したタスクです。同じ会社ではありません(このランナーは同じ会社のタスクだけを引き受けます)",
    }
    skip_foreign_company_not_said() {
        "another account issued it: the board did not mark it as the same company (this runner takes same-company tasks only)",
        "다른 계정이 올린 작업입니다. 보드가 같은 회사의 작업으로 표시하지 않았습니다(이 러너는 같은 회사의 작업만 가져갑니다)",
        "ほかのアカウントが投稿したタスクです。ボードが同じ会社のタスクと示していません(このランナーは同じ会社のタスクだけを引き受けます)",
    }
    skip_foreign_secrets() {
        "another account issued it: class secrets is never taken for another account",
        "다른 계정이 올린 작업입니다. capability가 secrets인 작업은 다른 계정의 것이면 절대 가져가지 않습니다",
        "ほかのアカウントが投稿したタスクです。capability が secrets のタスクは、ほかのアカウントのものなら決して引き受けません",
    }
    skip_foreign_read_not_accepted() {
        "another account issued it: class read is not accepted here ([accept] classes)",
        "다른 계정이 올린 작업입니다. 이 러너는 capability가 read인 작업을 받지 않습니다([accept] classes)",
        "ほかのアカウントが投稿したタスクです。このランナーは capability が read のタスクを受け付けません([accept] classes)",
    }
    skip_foreign_read_workspace(workspace) {
        "another account issued it: its class is read: taken only with workspace none, not {workspace}",
        "다른 계정이 올린 작업입니다. capability가 read이면 작업 공간이 none일 때만 가져가는데, {workspace}입니다",
        "ほかのアカウントが投稿したタスクです。capability が read なら、ワークスペースが none のときだけ引き受けますが、{workspace} です",
    }
    skip_foreign_code_not_built() {
        "another account issued it: write-only jobs are not built yet",
        "다른 계정이 올린 작업입니다. 쓰기 전용 작업은 아직 지원하지 않습니다",
        "ほかのアカウントが投稿したタスクです。書き込み専用のジョブにはまだ対応していません",
    }
    skip_foreign_code_not_accepted() {
        "another account issued it: class code is not accepted here ([accept] classes)",
        "다른 계정이 올린 작업입니다. 이 러너는 capability가 code인 작업을 받지 않습니다([accept] classes)",
        "ほかのアカウントが投稿したタスクです。このランナーは capability が code のタスクを受け付けません([accept] classes)",
    }
    skip_foreign_code_workspace(workspace) {
        "another account issued it: its class is code: taken only in write-only mode (workspace bundle), not {workspace}",
        "다른 계정이 올린 작업입니다. capability가 code이면 쓰기 전용(작업 공간 bundle)일 때만 가져가는데, {workspace}입니다",
        "ほかのアカウントが投稿したタスクです。capability が code なら、書き込み専用(ワークスペース bundle)のときだけ引き受けますが、{workspace} です",
    }
    skip_foreign_base_not_ready() {
        "another account issued it: its base is not stored on the board yet (baseReady false)",
        "다른 계정이 올린 작업입니다. 시작할 파일이 아직 보드에 저장되지 않았습니다(baseReady false)",
        "ほかのアカウントが投稿したタスクです。元になるファイルがまだボードに保存されていません(baseReady false)",
    }
    skip_foreign_no_review() {
        "another account issued it: a bundle task without review (the server refuses other accounts' claims until its issuer sets review)",
        "다른 계정이 올린 작업입니다. 리뷰가 없는 bundle 작업입니다(올린 계정이 리뷰를 지정할 때까지 서버가 다른 계정을 거부합니다)",
        "ほかのアカウントが投稿したタスクです。レビューのない bundle タスクです(投稿したアカウントがレビューを設定するまで、サーバーはほかのアカウントを拒否します)",
    }
    skip_foreign_class_unknown(class) {
        "another account issued it: class {class} is not known here",
        "다른 계정이 올린 작업입니다. 이 러너가 모르는 capability입니다: {class}",
        "ほかのアカウントが投稿したタスクです。このランナーが知らない capability です: {class}",
    }

    status_not_read() { "not read", "읽지 못함", "読み取れず" }
    /// `takes`: the runner's words; `kind`: its word or [`status_kind_not_read`].
    status_accepts(takes, kind) {
        "{takes} (model sign-in kind: {kind})",
        "{takes} (모델 로그인 종류: {kind})",
        "{takes} (モデルのサインインの種類: {kind})",
    }
    /// The runner reads the kind only to take other accounts' tasks (`[accept]` asks for some
    /// and workers are on), and only after it starts.
    status_kind_not_read() {
        "not read by this runner (it reads it only to take other accounts' tasks; `cosmea doctor` shows the sign-in)",
        "이 러너는 읽지 않았습니다. 다른 계정의 작업을 가져갈 때만 읽습니다. 로그인은 `cosmea doctor`가 보여 줍니다",
        "このランナーは読み取っていません。ほかのアカウントのタスクを引き受けるときだけ読み取ります。サインインは `cosmea doctor` で確認できます",
    }

    // ---- status: the pool and its workers ----

    status_workers_off() { "off", "꺼짐", "無効" }
    status_pool(busy, idle, min, max, suggested) {
        "{busy} busy, {idle} idle (pool_min {min}, pool_max {max}; suggested pool_max {suggested})",
        "작업 중 {busy}, 유휴 {idle} (pool_min {min}, pool_max {max}, 권장 pool_max {suggested})",
        "作業中 {busy}、アイドル {idle} (pool_min {min}、pool_max {max}、推奨の pool_max {suggested})",
    }
    status_limited(product, until) {
        "{product} is at its usage limit until {until}",
        "{product}: {until}까지 사용량 한도에 걸려 있습니다",
        "{product}: {until} まで利用上限に達しています",
    }
    status_no_worker() {
        "none open (no task waiting)",
        "열린 워커가 없습니다(기다리는 작업이 없습니다)",
        "開いているワーカーはありません(待っているタスクがありません)",
    }
    status_worker_idle(product, since) {
        "{product} idle since {since}",
        "{product} 유휴, {since}부터",
        "{product} アイドル、{since} から",
    }
    /// `state`: the runner's word.
    status_worker_busy(product, state, task, since) {
        "{product} {state} on {task} since {since}",
        "{product} {state}, 작업 {task}, {since}부터",
        "{product} {state}、タスク {task}、{since} から",
    }
    status_no_workspace(folder) {
        "empty private directory {folder} (no repository, no shell)",
        "비어 있는 전용 폴더 {folder} (저장소와 셸 없음)",
        "空の専用フォルダー {folder} (リポジトリとシェルなし)",
    }
    status_bundle() {
        "bundle (write-only)",
        "bundle (쓰기 전용)",
        "bundle (書き込み専用)",
    }
    status_branch(branch, worktree) {
        "branch {branch}, worktree {worktree}",
        "브랜치 {branch}, 워크트리 {worktree}",
        "ブランチ {branch}、ワークツリー {worktree}",
    }
    status_branch_removed(branch, worktree) {
        "branch {branch}, worktree {worktree} (removed when the run ends)",
        "브랜치 {branch}, 워크트리 {worktree} (실행이 끝나면 삭제됩니다)",
        "ブランチ {branch}、ワークツリー {worktree} (実行が終わると削除されます)",
    }
    status_permissions_unset() {
        "not set yet",
        "아직 정해지지 않았습니다",
        "まだ決まっていません",
    }
    /// `shell`: one of the two below.
    status_permissions(shell, commands, domains) {
        "shell {shell}, {commands} allowed command(s), {domains} network domain(s)",
        "셸 {shell}, 허용된 명령 {commands}개, 네트워크 도메인 {domains}개",
        "シェル {shell}、許可されたコマンド {commands} 個、ネットワークドメイン {domains} 個",
    }
    status_shell_on() { "on (sandboxed)", "켜짐(샌드박스 안)", "有効(サンドボックス内)" }
    status_shell_off() { "off", "꺼짐", "無効" }
    status_refused_calls(refused, allowed) {
        "{refused} (let through by the hook: {allowed})",
        "{refused} (훅이 통과시킨 수: {allowed})",
        "{refused} (フックが通した数: {allowed})",
    }
    status_continued(attempt) {
        "continued from attempt {attempt}'s checkpoint",
        "시도 {attempt}의 체크포인트에서 이어서 합니다",
        "試行 {attempt} のチェックポイントから続けています",
    }
    /// `place`: one of the two below.
    status_checkpoints(count, last, place) {
        "{count}, last {last} ({place})",
        "{count}, 마지막 {last} ({place})",
        "{count}、最後 {last} ({place})",
    }
    status_pushed() { "pushed", "push됨", "push 済み" }
    status_only_here() {
        "on this computer only",
        "이 컴퓨터에만 있음",
        "このコンピューターのみ",
    }
    status_waiting_approval(id, risk, rule, since, secs) {
        "waiting for approval request {id} ({risk} risk, {rule}) since {since} (at most {secs} s; the worker stays started)",
        "승인 요청 {id}을(를) {since}부터 기다리고 있습니다(위험도 {risk}, {rule}). 최대 {secs}초 기다리며, 워커는 켜진 채로 있습니다",
        "承認リクエスト {id} を {since} から待っています(リスク {risk}、{rule})。最大 {secs} 秒待ち、ワーカーは起動したままです",
    }
    status_waiting_answer(id, since, secs) {
        "waiting for the answer to question {id} since {since} (at most {secs} s; the worker stays started)",
        "질문 {id}의 답변을 {since}부터 기다리고 있습니다. 최대 {secs}초 기다리며, 워커는 켜진 채로 있습니다",
        "質問 {id} への回答を {since} から待っています。最大 {secs} 秒待ち、ワーカーは起動したままです",
    }

    // ---- status: tokens and cost ----

    status_tokens(total, input, output, cache_read, cache_write) {
        "{total} tokens ({input} input, {output} output, {cache_read} cache read, {cache_write} cache write)",
        "토큰 {total}개(입력 {input}, 출력 {output}, 캐시 읽기 {cache_read}, 캐시 쓰기 {cache_write})",
        "{total} トークン(入力 {input}、出力 {output}、キャッシュ読み取り {cache_read}、キャッシュ書き込み {cache_write})",
    }
    /// `tokens` here and below: [`status_tokens`].
    status_totals(tokens, cost, done, released, other) {
        "{tokens}, {cost}; {done} done, {released} released, {other} other",
        "{tokens}, {cost}. 완료 {done}, 반환 {released}, 기타 {other}",
        "{tokens}、{cost}。完了 {done}、解放 {released}、その他 {other}",
    }
    status_cost_and_unknown(cost, tasks) {
        "{cost} (+{tasks} task(s) of unknown cost)",
        "{cost} (+비용을 알 수 없는 작업 {tasks}개)",
        "{cost} (+費用が不明なタスク {tasks} 件)",
    }
    status_cost_unknown() {
        "unknown (a model has no price; add [prices.\"<model>\"] to the runner settings)",
        "알 수 없음(가격이 없는 모델이 있습니다. 러너 설정에 [prices.\"<model>\"]을 추가하세요)",
        "不明(価格のないモデルがあります。ランナーの設定に [prices.\"<model>\"] を追加してください)",
    }
    /// `limit`: one or two of the three below.
    status_usage(tokens, cost, calls, secs, models, limit) {
        "{tokens}, cost {cost}, {calls} model call(s), {secs} s, model(s) {models}; {limit}",
        "{tokens}, 비용 {cost}, 모델 호출 {calls}회, {secs}초, 모델 {models}. {limit}",
        "{tokens}、費用 {cost}、モデル呼び出し {calls} 回、{secs} 秒、モデル {models}。{limit}",
    }
    status_no_limit() { "no limit", "한도 없음", "上限なし" }
    status_token_limit(tokens) {
        "at most {tokens} tokens",
        "최대 토큰 {tokens}개",
        "最大 {tokens} トークン",
    }
    status_cost_limit(cost) { "at most {cost}", "최대 {cost}", "最大 {cost}" }

    // ---- status: finished work ----

    status_cleanup(worktrees, branches, kept, tampered) {
        "{worktrees} worktree(s) removed, {branches} branch(es) deleted, {kept} kept (not merged or pushed), {tampered} tampered removed",
        "워크트리 {worktrees}개 제거, 브랜치 {branches}개 삭제, {kept}개 보관(머지나 push가 안 됨), 변조된 워크트리 {tampered}개 제거",
        "ワークツリー {worktrees} 個を削除、ブランチ {branches} 個を削除、{kept} 個を保持(マージも push もされていません)、改ざんされたワークツリー {tampered} 個を削除",
    }
    status_kept(branch, task, hours) {
        "branch {branch} of {task} ({hours} h since its task ended; the only copy of its work: delete it with git when no longer wanted)",
        "{task}의 브랜치 {branch} (작업이 끝난 지 {hours}시간. 이 작업물의 유일한 사본입니다. 필요 없어지면 git으로 삭제하세요)",
        "{task} のブランチ {branch} (タスクが終わってから {hours} 時間。この作業の唯一のコピーです。不要になったら git で削除してください)",
    }
    status_tampered(task, hours) {
        "{task} kept for inspection ({hours} h old; do not open it with git)",
        "{task}: 조사할 수 있게 보관 중입니다({hours}시간 지남. git으로 열지 마세요)",
        "{task}: 調査用に残しています({hours} 時間経過。git で開かないでください)",
    }

    // ---- status: the relay ----

    /// Only English has a plural: in Korean and Japanese this and [`relay_held`] are the same
    /// on purpose.
    relay_held_one(n) {
        "{n} result held for a person of this account (confirm or reject on the task page)",
        "이 계정의 사람이 확인해야 할 결과 {n}개를 보류 중입니다(작업 페이지에서 확인하거나 반려하세요)",
        "このアカウントの人の確認を待っている結果が {n} 件あります(タスクのページで確認または却下してください)",
    }
    relay_held(n) {
        "{n} results held for a person of this account (confirm or reject on the task page)",
        "이 계정의 사람이 확인해야 할 결과 {n}개를 보류 중입니다(작업 페이지에서 확인하거나 반려하세요)",
        "このアカウントの人の確認を待っている結果が {n} 件あります(タスクのページで確認または却下してください)",
    }
    relay_tokens(n) { "{n} tokens", "토큰 {n}개", "{n} トークン" }
    relay_tokens_unknown() {
        "tokens not reported",
        "토큰 수가 보고되지 않음",
        "トークン数の報告なし",
    }
    /// `result`: the runner's word; `tokens`: one of the two above.
    relay_review(task, result, at, tokens) {
        "last {task} {result} at {at} ({tokens}; the issuer's own use, not charged to the task budget)",
        "마지막 {task} {result}, {at} ({tokens}. 작업을 올린 계정이 쓴 것이며 작업 예산에는 들어가지 않습니다)",
        "最後 {task} {result}、{at} ({tokens}。タスクを投稿したアカウント自身の利用で、タスクの予算には含まれません)",
    }
    /// `what`: the runner's words.
    relay_gave_up(task, what, at) {
        "{task} {what} at {at} (gave up for this run; a restart tries again)",
        "{task}: {what} ({at}. 이번 실행에서는 포기했습니다. 다시 시작하면 또 시도합니다)",
        "{task}: {what} ({at}。今回の実行ではあきらめました。再起動するともう一度試します)",
    }

    // ---- status --task ----

    task_not_a_checkout(path) {
        "{path} (not a git checkout now)",
        "{path} (지금은 git 체크아웃이 아닙니다)",
        "{path} (現在は git のチェックアウトではありません)",
    }
    task_no_branch() {
        "none yet (the task has no result with a branch)",
        "아직 없습니다(작업에 브랜치가 있는 결과가 없습니다)",
        "まだありません(タスクにブランチのある結果がありません)",
    }
    task_branch_withheld() {
        "not shown (the result names one that is not a plain branch name)",
        "표시하지 않습니다(결과에 적힌 값이 일반적인 브랜치 이름이 아닙니다)",
        "表示しません(結果にある値が通常のブランチ名ではありません)",
    }
    task_commit_withheld() {
        "not shown (the result names one that is not a commit id)",
        "표시하지 않습니다(결과에 적힌 값이 커밋 ID가 아닙니다)",
        "表示しません(結果にある値がコミット ID ではありません)",
    }
    task_remote_withheld() {
        "not shown (the result names one that is not a plain remote address)",
        "표시하지 않습니다(결과에 적힌 값이 일반적인 원격 주소가 아닙니다)",
        "表示しません(結果にある値が通常のリモートのアドレスではありません)",
    }
    task_no_remote() {
        "none (the task has no result with a remote)",
        "없습니다(작업에 원격이 있는 결과가 없습니다)",
        "ありません(タスクにリモートのある結果がありません)",
    }
    /// Said with every answer about a `fork` task whose repository has a checkout here; in
    /// English the `note` of the JSON.
    task_fork_note() {
        "the branch of a fork task is on the remote its result names, not in this checkout",
        "fork 작업의 브랜치는 이 체크아웃이 아니라 결과에 적힌 원격에 있습니다",
        "fork タスクのブランチは、このチェックアウトではなく、結果にあるリモートにあります",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A message in every language, with a value of its own for each argument.
    fn said(e: &Entry) -> (Vec<String>, Texts) {
        let values: Vec<String> = (0..e.args.len()).map(|i| format!("<v{i}>")).collect();
        let args: Vec<&str> = values.iter().map(String::as_str).collect();
        let text = Said::from(|l| (e.say)(l, &args));
        (values, *text.0)
    }

    #[test]
    fn every_message_is_translated_and_drops_no_value() {
        for e in ALL {
            let (values, text) = said(e);
            for t in [&text.en, &text.ko, &text.ja] {
                assert!(!t.trim().is_empty() && t.trim() == t, "{}: {t:?}", e.name);
                assert!(!t.chars().any(char::is_control), "{}: {t:?}", e.name);
                for (v, arg) in values.iter().zip(e.args) {
                    assert!(t.contains(v.as_str()), "{}: no {arg} in {t:?}", e.name);
                }
            }
            assert!(text.en.is_ascii(), "{}", e.name);
            // Only values and punctuation: there is nothing to translate.
            let words = values
                .iter()
                .fold(text.en.clone(), |t, v| t.replace(v.as_str(), ""));
            if !words.contains(char::is_alphabetic) {
                continue;
            }
            // The languages differ from English and from each other: no entry is a copy.
            assert_ne!(text.ko, text.en, "{}", e.name);
            assert_ne!(text.ja, text.en, "{}", e.name);
            assert_ne!(text.ko, text.ja, "{}", e.name);
            assert!(
                text.ko.chars().any(|c| ('가'..='힣').contains(&c)),
                "{}: {}",
                e.name,
                text.ko
            );
            assert!(!text.ja.is_ascii(), "{}: {}", e.name, text.ja);
            assert!(
                !text.ja.chars().any(|c| ('가'..='힣').contains(&c))
                    && !text.ko.chars().any(|c| ('ぁ'..='ヿ').contains(&c)),
                "{}: the languages are mixed up",
                e.name
            );
        }
    }

    /// Commands, settings and other names between backticks are the same in every language.
    #[test]
    fn what_is_quoted_as_code_is_not_translated() {
        for e in ALL {
            let (_, text) = said(e);
            let code = |t: &str| -> Vec<String> {
                let parts = t.split('`').skip(1).step_by(2);
                let mut c: Vec<String> = parts.map(str::to_string).collect();
                c.sort();
                c
            };
            assert_eq!(code(&text.ko), code(&text.en), "{}", e.name);
            assert_eq!(code(&text.ja), code(&text.en), "{}", e.name);
        }
    }

    /// `main` knows the refusal of a too old client by these words of the error.
    #[test]
    fn the_refusal_of_an_old_version_holds_its_fixed_words() {
        for m in [None, Some("9.1"), Some("https://evil.invalid/x")] {
            let text = too_old(Lang::En, "0.0.9", m);
            assert!(text.ends_with(crate::api::TOO_OLD_TEXT), "{text}");
            assert!(!text.contains("evil"), "{text}");
        }
    }

    /// Every message as `tests/output_i18n/messages.*.txt` has it, with `<name>` for the value
    /// `name`: a changed word, or a value in another's place, shows in the review of these
    /// files. After a change that is meant, run this test with COSMEA_WRITE_GOLDEN=1.
    #[test]
    fn the_wording_is_the_reviewed_one() {
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/output_i18n");
        for (lang, file) in [
            (Lang::En, "messages.en.txt"),
            (Lang::Ko, "messages.ko.txt"),
            (Lang::Ja, "messages.ja.txt"),
        ] {
            let mut text = String::new();
            for e in ALL {
                let values: Vec<String> = e.args.iter().map(|a| format!("<{a}>")).collect();
                let args: Vec<&str> = values.iter().map(String::as_str).collect();
                text += &format!("{}: {}\n", e.name, (e.say)(lang, &args));
            }
            let path = folder.join(file);
            if std::env::var_os("COSMEA_WRITE_GOLDEN").is_some() {
                std::fs::write(&path, &text).unwrap();
            }
            let want = std::fs::read_to_string(&path).unwrap();
            for (line, want) in text.lines().zip(want.lines()) {
                assert_eq!(line, want, "{file}");
            }
            assert_eq!(text.lines().count(), want.lines().count(), "{file}");
        }
    }
}
