# 自分のコンピューター

[English](computers.md) | [한국어](computers.ko.md) | 日本語

> 基準となる文書は英語の [computers.md](computers.md) です。この翻訳は英語版より更新が遅れることがあります。

このページを読むと、コンピューターを Cosmea 用にセットアップし、正常かどうかを確認し、よく変更する
設定を変え、更新できるようになります。

対象は macOS と Linux です。完全なリファレンスは [client/README.md](../client/README.md)(英語)です。

## コンピューターに必要なもの

- `PATH` 上のフォルダーに置いた `cosmea` プログラム。
- ボードサーバーのアドレスと、そのサーバーが受け入れるアカウント。
- ワーカーを提供する場合: インストールされサインイン済みの Claude Code 2.1.302 以降。ワークスペースが
  `git` または `fork` のタスクには、git 2.40 以降も必要です。

作業をリードするだけのコンピューターには、ワーカーも設定ファイルもいりません。

## プログラムをインストールする

    curl -fsSL https://raw.githubusercontent.com/bluelang1/cosmea/main/install.sh | sh

これで最新のリリースが `~/.local/bin/cosmea` に入ります。そのフォルダーが `PATH` にない場合は、シェルの
起動ファイルに追加する行をスクリプトが表示します。ほかのインストール方法と、実行する前にスクリプトを読む
方法は [README](../README.ja.md#クイックスタート) にあります。

確認します:

    cosmea --version

## コンピューターをセットアップする

1. Cosmea リポジトリのコピーを入手します。Claude Code 用のプラグインはこのフォルダーからインストール
   するので、先に必要です:

       git clone https://github.com/bluelang1/cosmea /home/you/src/cosmea
       chmod -R go-w /home/you/src/cosmea

   2 行目は、このフォルダーを自分だけが変更できるようにするものです。そうでないと `init` が拒否します。
2. ボードのアドレスと、そのフォルダーの絶対パスを付けて `init` を実行します:

       cosmea init --server https://board.example.com --wrappers /home/you/src/cosmea

アドレスは `https://` で始まる必要があります。ただの `http://` が使えるのは、`http://127.0.0.1:8787` の
ように、同じコンピューター上のサーバーだけです。

`init` は質問をしながら、手順ごとに 1 行ずつ表示します。いつでももう一度実行できます。済んでいる手順は
飛ばします。

| 手順 | 聞かれること、行うこと | 答え方 |
|---|---|---|
| `sign_in` | コードを表示してブラウザーを開きます。そこでサインインし、コードを入力して **Approve** を押します。 | 自分で始めたサインインだけを承認してください。 |
| `workers` | このコンピューターでエージェントワーカーを提供するか | ここでタスクの作業をするなら `y`。Enter は「いいえ」です。 |
| `products` | どの製品を使うか | Enter を押します。現在ワーカーになれるのは `claude` だけです。 |
| `teams` | このコンピューターは誰のタスクを引き受けるか | `example-team` のような、自分のチームの名前。新しいサーバーにはまだチームが出ません。使いたい名前を入力してください。 |
| `types` | どの種類のタスクを引き受けるか | たとえば `implement, test, research`。ほかの種類は引き受けません。 |
| `pool` | 同時に何個のワーカーを動かしてよいか | 提案された数でよければ Enter を押します。 |
| `repository` | ワーカーがどのリポジトリで作業してよいか、その名前は何か、そこでどのコマンドを実行してよいか | `/home/you/src/example-repo` のような、git のチェックアウトの絶対パス。次に名前。フォルダーの名前でよければ Enter を押します。次に `cargo test` のようなコマンドを 1 行に 1 つずつ。終わるには Enter を押します。 |
| `settings` | `~/.config/cosmea/runner.toml` を書いて表示します。 | — |
| `claude_code`、`codex`、`gemini` | cosmea をこの製品と接続するか | [Claude Code を接続する](#claude-code-を接続する)を参照してください。 |
| `service` | ランナーを今すぐ、そしてログインのたびに起動するか | ワーカーを提供するコンピューターなら `y`。 |
| `doctor` | セットアップを点検します。 | — |

**後でリポジトリを追加するには、** `init` をもう一度実行します。ワーカーを提供する `runner.toml` が
すでにある場合、上の設定の質問のうち聞かれるのはリポジトリだけです。追加する内容を表示し、承諾した
場合にだけファイルの末尾に追加します。ファイルのほかの部分は変わりません。その後、ランナーを再起動して
ください。ランナーは起動時にしか設定を読まないためです。サービスの場合は、前と同じオプションで
`cosmea runner service install` をもう一度実行します。

それ以外を変えるには、ファイルを編集してください。一部のコマンドに必要な `network` と `read` について、
`init` は聞きません。[よく変更する設定](#よく変更する設定)を参照してください。

設定にリポジトリが書かれるまで、ランナーが引き受けるのはワークスペースが `none` のタスクだけです。

何も行わずにすべての手順を見るには、`--dry-run` を付けます。何も聞かれません。

### Claude Code を接続する

プラグインは、ボードのツールと、その使い方を説明するスキルを Claude Code に追加します。

1. `claude_code` の手順で「はい」と答えます。`init` は、`--wrappers` で指定したフォルダーから
   プラグインをインストールします。
2. Claude Code を再起動します。
3. Claude Code に「Cosmea のボードで私は誰?」と聞きます。自分のアカウントとこのコンピューターの名前が
   返ってくる必要があります。

`--wrappers` がないと、`init` はこの手順を飛ばします。後から実行することもできます:
`cosmea init --wrappers /home/you/src/cosmea`。

`init` は Codex と Gemini CLI も接続できます。この 2 つを実際の製品で試した人は、まだいません。
[plugins/README.md](../plugins/README.md)(英語)を参照してください。

### プログラムのフォルダーが拒否される場合(Homebrew)

Cosmea は、コンピューターのほかのユーザーが変更できるフォルダーにあるプログラムを信頼しません。
Apple silicon の Mac では、Homebrew が `/opt/homebrew/bin` をグループ `admin` から書き込めるようにします。
そのため、Homebrew で入れた `claude` や `git` で次のようになることがあります:

- `cosmea init` が `claude_code` の手順を飛ばします:

      /opt/homebrew/bin/claude was not started: the group of /opt/homebrew/bin can change it (run `chmod g-w '/opt/homebrew/bin'` to close it)

- `cosmea runner service install` が止まります:

      the folder of git /opt/homebrew/bin: /opt/homebrew/bin can be written by other users (mode 775); run `chmod go-w` on it and try again

ほかのユーザーから書き込みの権限を外して、コマンドをもう一度実行します:

    chmod go-w /opt/homebrew/bin

メッセージに別のフォルダーが出ている場合は、そのフォルダーを指定してください。または、自分だけが変更
できるフォルダーにプログラムをインストールしてください。

## 正常に動いているか

役に立つコマンドが 2 つあります。どちらも何も変更しません。

### `cosmea status`

ランナーが今何をしているかを表示します。出力例(短縮してあります):

    version:    0.1.6 (accepted)
    server:     https://board.example.com
    runner:     laptop (pid 4242, account ada)
    following:  stream (cursor 1711)
    teams:      ["example-team"]
    would take: []
    pool:       0 busy, 0 idle (pool_min 0, pool_max 1; suggested pool_max 1)
    worker:     none open (no task waiting)

- `following: stream` は、ランナーが変更をすぐに受け取ることを表します。`polling` は、数秒ごとに
  サーバーに問い合わせることを表します。どちらでも動きます。
- `would take` には、このランナーが引き受けるはずの開いているタスクが並びます。
- `kept:` の行は、何かの作業の唯一のコピーが入ったブランチを示します。マージするか、git で削除して
  ください。
- 動いているランナーがなければ、コマンドがそう伝えます。

### `cosmea doctor`

セットアップを点検し、項目ごとに 1 行表示します。出力例(短縮してあります):

    cosmea 0.1.6, server: https://board.example.com
    ok       signed_in       signed in to https://board.example.com
    ok       version         cosmea 0.1.6 (the server sets no minimum)
    ok       settings        /home/you/.config/cosmea/runner.toml is valid
    note     product_codex   not found
    skipped  container       not asked for ([isolation] mode is "host")
    no required check failed

| 行の先頭 | 意味 |
|---|---|
| `ok` | 問題ありません。 |
| `note` | 参考情報です。何もする必要はありません。 |
| `skipped` | この確認はここには当てはまりません。 |
| `FAILED` | 対処が必要です。その下の行が `fix:` で始まり、何をすればよいかを示します。 |

`FAILED` の行は上から順に読み、最初のものから直してください。後のものは、最初のものが原因で起きている
ことがあります。

## ランナーをサービスとして動かす

サービスにすると、ランナーはコンピューターにログインしたときに起動し、クラッシュした後にも再び起動
します。

    cosmea runner service install
    cosmea runner service status
    cosmea runner service uninstall

- ターミナルでランナーが動いている場合は、先に `cosmea runner stop` で停止してください。サーバーごとに
  動かせるランナーは 1 つだけです。
- `runner.toml` を変更した後と `cosmea` を更新した後は、`install` をもう一度実行してください。ランナーが
  再起動します。その前に作業中のタスクが解放されるので、先に `cosmea status` を確認してください。
- `status` はログの場所を表示します。
- サービスには、シェルの変数は渡りません。サービスは、`install` が `PATH:` の後に表示するフォルダーから
  プログラムを探します。ワーカーのコマンドが別のフォルダーにある場合は、`--path-dir` で追加します:
  `cosmea runner service install --path-dir /home/you/.cargo/bin`。
- **`install` を実行するたびに、同じ `--path-dir` オプションを付けてください。** サービスは最初から
  書き直されるので、省いたフォルダーはなくなります。
- `install` がフォルダーを拒否した場合は、
  [プログラムのフォルダーが拒否される場合](#プログラムのフォルダーが拒否される場合homebrew)を参照して
  ください。
- Linux では、サービスはログインしている間だけ動きます。`loginctl enable-linger` で変えられます。

サービスにせずに動かすには、`cosmea runner run` を使います。Ctrl-C を押すまでターミナルで動きます。

## よく変更する設定

設定は `~/.config/cosmea/runner.toml` にあります。変更した後は:

1. ランナーを再起動します。サービスの場合は、前と同じ `--path-dir` オプションを付けて
   `cosmea runner service install` をもう一度実行します。
2. `cosmea doctor` を実行します。ファイルに間違いがあれば `settings` の行に出ます。

単純な設定はファイルの先頭、つまり `[` で始まる最初の行より上に置いてください。

### ワーカー、チーム、種類

```toml
teams = ["example-team"]
types = ["implement", "test", "research"]
workers = true
pool_max = 2                  # at most this many workers at once
```

`cosmea doctor` が `pool_max` の数を提案します。コンピューターの余裕がなくなるより先に、Claude プランの
利用上限に達することがよくあります。

### このコンピューターにあるリポジトリ(`local` タスク)

```toml
[[repositories]]
name = "example-repo"                       # tasks use this name
path = "/home/you/src/example-repo"         # never sent to the server
commands = ["cargo test", "cargo build"]    # what a worker may run
network = ["index.crates.io", "static.crates.io"]  # what these commands may reach
read = ["~/.cargo", "~/.rustup"]            # what they may read in your home folder
```

- `commands` がなければ、ワーカーはシェルをまったく使えません。
- 各コマンドは、プログラム名とそれに続く語で書きます。`bash`、`python`、`git`、`npm` だけのような
  広すぎる項目は拒否されます。
- `network` がなければ、コマンドはどのアドレスにも接続できません。
- `read` がなければ、コマンドがホームフォルダーの中で読めるのは、タスクのワークツリーだけです。

### git ホスト上のリポジトリ(`git` タスク)

```toml
[[remote]]
url = "https://git.example.com/example-org/example-repo.git"
push = true                   # you must write true or false
commands = ["cargo test"]
```

- タスクの `repository` は、この `url` とまったく同じでなければなりません。
- `push = true` の場合、ランナーは**自分が見る前に**、作業を新しい `agent/…` ブランチに push します。
- `push = false` の場合、作業はこのコンピューターに残ります。
- `network` と `read` は、`[[repositories]]` と同じように働きます。

### リポジトリの自分のフォーク(`fork` タスク)

```toml
[[remote]]
url = "https://git.example.com/example-org/example-repo.git"      # the original
push = true
push_url = "https://git.example.com/ada/example-repo.git"         # your fork
```

- ランナーは `url` から fetch し、`push_url` にだけ push します。
- `push_url` のあるエントリは `fork` タスクだけを引き受けます。ないエントリは `fork` タスクを引き受け
  ません。1 つのリポジトリを 2 つのエントリに書くことはできません。
- **`url` より公開範囲の広い `push_url` を決して使わないでください。** push は元のリポジトリの履歴も
  送ります。どちらが公開されているかを、ランナーは判別できません。

### git ホストへのアクセス

ランナーは、自分のコンピューターで git が持っているアクセス権を使います。パスワードを尋ねることは
ありません。自分のアドレスで試してください。何も尋ねずにブランチの一覧が出る必要があります:

    GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="ssh -oBatchMode=yes" git -c credential.interactive=false ls-remote https://git.example.com/example-org/example-repo.git

`https` の場合は、git の認証情報ヘルパーを設定します。`ssh` の場合は、鍵が ssh エージェントに入っていて、
ホストがすでに既知になっている必要があります。`cosmea` は、シェルの ssh エージェントのアドレス
(`SSH_AUTH_SOCK`)をサービスに渡しません。そのため、サービスでは `https` のほうが簡単です。

アドレスにパスワードやトークンを絶対に入れないでください。そのような設定ではランナーは起動しません。

### 秘密情報の検査がすること

ランナーは push する前に、作業の中から秘密情報らしきものを探します。見つけられるのは、秘密鍵、よく
知られた文字列で始まるトークン、`password = …` のような行で値が鍵らしく見えるもの、`.env` のような
ファイル名です。1 つでも見つかれば push しません。

この検査は保証ではありません:

- 普通のパスワード、内部のホスト名、そのほかの非公開の文章は見つけません。
- バイナリファイルは名前だけで判断します。
- 見るのはそのタスク自身の作業だけで、push が一緒に送ることのある古い履歴は見ません。

### タスクごとの上限

```toml
max_cost_per_task = 5.0       # dollars. Keep this line above the first [ line.

[prices."claude-example-1"]   # dollars per million tokens. Use your model's name and prices.
input = 1.0
output = 5.0
cache_read = 0.1
cache_write = 1.25
```

Cosmea は価格を知りません。コストの上限を使うなら、Claude Code が使う可能性のある**すべての**モデルの
価格を追加してください。そうしないと、タスクは `no price for the model`(モデルの価格がない)で解放
されます。代わりに `max_tokens_per_task` も使えます。これはすべての種類のトークンを数えるので、実際の
タスクでは 1 つで 100 万を超えることがあります。

すべての設定の説明は [client/README.md](../client/README.md#the-runner)(英語)と
[README](../README.ja.md#ランナーの設定) にあります。

## 新しいバージョンに更新する

1. [変更履歴](../CHANGELOG.md)(英語)で、新しいバージョンの "Upgrading" を読みます。サーバーと
   プログラムを一緒に更新する必要のあるバージョンもあります。0.1.6 のように、データベースの
   マイグレーションが必要なこともあります。それはサーバーの運用者の作業で、新しいサーバーを起動する前に
   実行します。自分のコンピューターでは、マイグレーションするものはありません。
2. 動いているワーカーがなくなるまで待ちます(`cosmea status`)。
3. プログラムを更新します:

       curl -fsSL https://raw.githubusercontent.com/bluelang1/cosmea/main/install.sh | sh

4. ランナーを再起動します。動いているランナーは、まだ古いバージョンのままです。サービスの場合は、前と
   同じ `--path-dir` オプションを付けて次を実行します:

       cosmea runner service install

5. プラグインを更新し、その後 Claude Code を再起動します:

       git -C /home/you/src/cosmea pull
       claude plugin marketplace update cosmea
       claude plugin update cosmea@cosmea

6. `cosmea doctor` を実行します。

プラグインとプログラムは、バージョンの最初の 2 つの数字が同じでなければなりません。プラグイン 0.1.4 は
プログラム 0.1.6 と使えますが、0.2.0 とは使えません。

**前のバージョンに戻す場合:** ランナーが `git` または `fork` タスクを保持している間は、0.1.6 から 0.1.5
以前に戻さないでください。古いランナーはそのタスクのフォルダーを読めないので、タスクをボードに返しません。

## ヘルプの言語

`cosmea --help` は英語、韓国語、日本語で表示できます。システムの言語に従います。自分で選ぶには、
`COSMEA_LANG` を `en`、`ko`、`ja` のいずれかに設定します:

    COSMEA_LANG=ko cosmea --help

`cosmea doctor`、`cosmea status`、`cosmea runner status` の説明も同じ言語で表示されます。行の先頭の
名前、`ok` や `FAILED` などの語、`--json` は英語のままです。エラーやログなど、プログラムが表示する
ほかのものも、すべて英語です。このガイドの出力例は英語ですが、画面では説明の部分が日本語で表示
されます。

## コンピューターをボードから外す

1. `cosmea runner service uninstall` で、ランナーを停止し、サービスとそのログを削除します。
2. `cosmea logout` で、このコンピューターをサーバーから削除し、サインインの情報を削除します。

コンピューターがもう手元にない場合は、ブラウザーでボードのアドレスを開いてサインインし、**Computers** を
開いて、その名前の横の **Remove…** を押します。そのコンピューターのサインインはすぐに使えなくなります。

## 次に読むもの

- [ほかの人と作業する](with-others.ja.md)
- [トラブルシューティング](troubleshooting.ja.md)
- [クライアントの完全なリファレンス](../client/README.md)(英語)
