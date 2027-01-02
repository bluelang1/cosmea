# トラブルシューティング

[English](troubleshooting.md) | [한국어](troubleshooting.ko.md) | 日本語

> 基準となる文書は英語の [troubleshooting.md](troubleshooting.md) です。この翻訳は英語版より更新が遅れることがあります。

このページを読むと、見えている症状から原因をたどり、何をすればよいかが分かります。

まず次の 2 つのコマンドを実行してください。何も変更しません。

    cosmea doctor
    cosmea status

`cosmea doctor` が `FAILED` で始まる行を表示したら、その `fix:` の行のとおりにしてください。それから
もう一度確認します。

## 誰もタスクを引き受けない

タスクが `open` のままです。次の順に確認してください:

1. **ランナーは動いていますか。** `cosmea status` に `runner:` の行が出る必要があります。出なければ、
   `cosmea runner run` または `cosmea runner service install` で起動します。
2. **ワーカーは有効ですか。** 状態に `workers: off` とあれば、ランナーは監視しているだけです。
   `runner.toml` に `workers = true` を設定し、ランナーを再起動します。
3. **空いているスロットはありますか。** `pool:` の行に、作業中のワーカーの数が出ます。空きが出るまで
   タスクは待ちます。
4. **Claude が利用上限に達していませんか。** その場合、状態に
   `claude is at its usage limit until …`(… まで利用上限)と出ます。その時刻を過ぎると、ランナーは自動で
   再開します。
5. **少し前に失敗していませんか。** 解放の後、同じランナーは約 10 分待ってから、そのタスクを
   もう一度試します。
6. **ランナーはそのタスクを引き受けるつもりがありますか。** 状態の `would take:` に、引き受けるはずの
   タスクが並びます。自分のタスクがなければ、`not taking:` に理由が出ます。

### ランナーに理由を聞く

`cosmea status` は、ランナーが引き受けない開いているタスクを、理由と一緒に表示します:

    not taking: example-team#12: このランナーは種類が other のタスクを扱いません

表示するのは最大 20 件で、それより多ければ残りの件数を示します。`cosmea status --json` にも 500 件まで
出ます。下の表は英語の文言です。`COSMEA_LANG=en cosmea status` と実行すると、英語で表示されます。

リモートを拒否する理由など、さらに詳しい内容は、`-v` を付けてランナーのログで確認します。これを行うときは、
動いているワーカーがない状態にしてください。

1. ランナーを停止します: `cosmea runner stop`
2. ターミナルで起動します: `cosmea runner run -v`
3. `not taking example-team#12: …` の行を探します。
4. Ctrl-C を押し、サービスをもう一度起動します: `cosmea runner service install`。前と同じ `--path-dir`
   オプションを付けてください。省いたフォルダーはなくなります。

| ランナーの表示 | すること |
|---|---|
| `type other is not served here` | `runner.toml` の `types` にある種類をタスクに指定するか、この種類をそこに追加します |
| `its workspace is local but it names no repository; …` | タスクにリポジトリを指定するか、ワークスペース `none` を使います |
| `repository … is not on this computer` | `[[repositories]]` エントリを追加するか、タスクの名前を直します。`path` は git のチェックアウトでなければなりません。 |
| `a git workspace for …, which is not a [[remote]] of this runner's settings (exact URL)` | タスクの `repository` と設定の `url` をまったく同じにします |
| `a git workspace for …, whose [[remote]] entry has a push_url: it serves fork workspaces only` | ワークスペース `fork` を使います |
| `a fork workspace for …, whose [[remote]] entry has no push_url: it serves git workspaces only` | 自分のフォークを `push_url` に追加するか、ワークスペース `git` を使います |
| `a fork workspace for …, which is not the url of a [[remote]] of this runner's settings (exact URL)` | タスクの `repository` は、エントリの `url` とまったく同じでなければなりません。それは元のリポジトリのアドレスで、自分のフォークのアドレスではありません。 |
| `a none workspace that names a repository is refused` | `repository` なしで、またはリポジトリを使うワークスペースで、タスクを投稿し直します |
| `it waits on #4` | 先にタスク 4 が完了するかキャンセルされる必要があります |
| `it is claimed, not open` | 別のランナーが保持しています |
| `own-tasks-only: another account issued it …` | このコンピューターは、ほかのアカウントのタスクを引き受けません。[ほかの人と作業する](with-others.ja.md#ほかのアカウントのタスクを引き受ける)を参照してください。 |
| `another account issued it: its base is not stored on the board yet (baseReady false)` | タスクを投稿したアカウントのランナーが、まだファイルを送っていません |
| `git on this computer is older than 2.40 (needed for git and fork workspaces)` | git を更新します |

自分のタスクについての行がなければ、そのチームが `runner.toml` の `teams` にあるか確認してください。
ランナーが見るのはこれらのチームだけです。`discarded` のタスクも出されません。
[結果をレビューする](reviewing.ja.md#試行がうまくいかなかった場合)を参照してください。

## タスクが解放された

ランナーがタスクを返し、タスクは再び `open` になりました。ランナーはボードにメモを投稿します:

    The runner released this task: work could not be pushed.

エージェントに「example-team#12 はなぜ解放された?」と聞いてください。詳細は、作業をしたコンピューターの
ログにだけあります。[ログの場所](#ログの場所)を参照してください。

「数える」とは、ボードがタスクの失敗として数えるという意味です。タスクに別の指定がなければ、3 回になると
タスクは `discarded` になります。

### 作業の始まり

| メモの理由 | よくある原因 | すること | 数える |
|---|---|---|---|
| `workspace could not be prepared` | リモートから fetch できなかったか、`Read first` の行またはそのファイルが受け付けられませんでした。`Read first` の場合、どのルールに反したかがメモに書かれています。 | [git ホストへのアクセス](computers.ja.md#git-ホストへのアクセス)のとおりにアクセスを試します。ファイルをコミットするか、行を直します。 | いいえ |
| `base ref not found on the remote` | `baseRef` のブランチがリモートにないか、`baseRef` にタグを短い名前で書いています | ブランチを push するか、`baseRef` を変更します。タグは `refs/tags/v1.2` のように完全な名前で書きます。 | はい |
| `base tree refused (too large, submodules or links leaving it)` | リポジトリが 1024 MiB を超えているか、サブモジュールがあるか、外を指すリンクがあります | 問題がサイズだけなら `checkout_max_mb` を上げます | はい |
| `repository uses git filters (not supported yet)` | リポジトリが Git LFS などの git フィルターを使っています | そのようなリポジトリは今は使えません | いいえ |
| `git configuration rewrites the remote` | git の設定が、このアドレスを別の場所に向けています(`insteadOf` など) | ログを読みます。設定とファイルの名前が書かれています。 | いいえ |
| `mirror busy for too long` | 別のタスクが、同じリモートのランナー用コピーを 10 分より長く使っていました | 何もしません。タスクはもう一度試されます。 | いいえ |
| `worker could not start` | Claude Code が起動しませんでした | `cosmea doctor` を実行して `product_claude` の行を読み、ログも読みます | いいえ |

### 作業の途中

| メモの理由 | よくある原因 | すること | 数える |
|---|---|---|---|
| `worker crashed`、`worker turn failed`、`worker output unreadable` | Claude Code がエラーで終わりました | ログを読みます。また起きるなら、タスクを小さくします。 | はい |
| `worker timed out` | 1 回のターンが `turn_timeout_secs`(30 分)より長くかかったか、ワーカーが `worker_idle_secs`(15 分)の間何も出力しませんでした | タスクを小さくするか、設定を上げます | はい |
| `budget exceeded` | 試行がトークンまたはコストの上限を超えました。どの上限かが、数値と一緒にメモに書かれています。 | 上限を上げるか、タスクを小さくします | タスク自身の `budget` の場合だけ。`runner.toml` の上限の場合は数えません |
| `no price for the model` | コストの上限があるのに、Claude Code が使ったモデルの価格がありません | メモに書かれた `[prices."…"]` エントリを追加します | いいえ |
| `product usage limit reached` | Claude プランの上限です | 待ちます。ランナーは自動で再開します。 | いいえ |
| `runner stopping`、`runner restarted` | ランナーを停止または再起動したか、コンピューターが再起動しました | 何もしません。タスクは再び引き受けられます。 | いいえ |
| `lease could not be renewed` | スリープしていたなどの理由で、コンピューターがしばらくサーバーに接続できませんでした | ネットワークを確認し、コンピューターをスリープさせないようにします | いいえ |

### 作業の終わり

| メモの理由 | よくある原因 | すること | 数える |
|---|---|---|---|
| `work could not be pushed` | push する権限がない、`push_url` が間違っている、または接続がありません | ブランチはコンピューターに残っています。アクセスを直します。[作業がまだコンピューターに残っている](#作業がまだコンピューターに残っている)を参照してください。 | いいえ |
| `push withheld: possible secret in the work` | 検査で秘密情報らしきものが見つかったか、変更が大きすぎて検査できませんでした | ログにファイルと秘密情報の種類が書かれています。ブランチはコンピューターに残っています。自分で確認してください。 | いいえ |
| `work could not be committed`、`commit timed out` | git がコミットを作れませんでした | ログを読みます | はい |
| `work too large to commit` | 変更されたファイルが `commit_max_mb`(2048 MiB)を超えています | 作業がそれほど大きい理由を調べます。たとえば、git が無視していないビルドの出力です | はい |
| `workspace was tampered with` | 作業中に何かが git の設定を変えました。自分が原因のこともあります。git の設定が取り込んでいるファイルを編集したか、そのようなファイルのあるチェックアウトのブランチを切り替えた場合です。 | そのフォルダーを git で開かないでください。ログを読みます。 | はい |
| `submit was refused` | サーバーが結果を受け付けませんでした | ログを読みます | いいえ |

### サーバーが決める終わり方

サーバーは、ランナーのメモなしで試行を終わらせることがあります。

| 理由 | 意味 | 数える |
|---|---|---|
| `runner_gone`、`lease_ran_out` | コンピューターがいなくなりました。電源が切れていたか、スリープしていたか、ネットワークがありませんでした | はい |
| `question_timed_out` | ワーカーの質問に、時間内に誰も回答しませんでした。[ワーカーの質問に答える](reviewing.ja.md#ワーカーの質問に答える)を参照してください。 | いいえ |
| `force_released` | リードがタスクを取り上げました | いいえ |
| `hold_limit` | ほかのアカウントのコンピューターがタスクを長く保持しすぎました(2 時間) | いいえ |

## 作業がまだコンピューターに残っている

`cosmea status` に次の行が出ることがあります:

    kept:       branch agent/example-team-12-1a2b3c4d of example-team#12 (26 h since its task ended; the only copy of its work: delete it with git when no longer wanted)

ランナーが終わったタスクのブランチを削除するのは、その作業がほかの場所にもある場合だけです。ここでは
ほかの場所にありません。次のどちらかをしてください:

- 作業を残すには、自分でブランチをマージするか push します。ランナーは、その後の起動時にブランチを
  削除します。
- 作業を捨てるには、リポジトリでブランチを削除します:
  `git branch -D agent/example-team-12-1a2b3c4d`

`local` タスクの場合、ブランチは自分のチェックアウトにあります。`git` と `fork` のタスクの場合は、
ランナーが持つコピーの中にあります。その場所は
[作業を自分のコンピューターに取り込む](reviewing.ja.md#作業を自分のコンピューターに取り込む)にあります。
秘密情報の可能性があるために push が差し止められた場合は、push する前に変更を読んでください。

## エージェントがボードを使えない

| エージェントの報告 | すること |
|---|---|
| `This computer is not signed in to the board server. …` | ターミナルで `cosmea login --server <address>` を実行してから、もう一度試します |
| `the board server no longer accepts this computer's sign-in: …` | 誰かがこのコンピューターを削除したか、そのトークンを置き換えました。`cosmea login` をもう一度実行します。 |
| `This computer's sign-in is in the system's secure store, which cannot be read now. …` | キーチェーンのロックを解除するか、`cosmea login` をもう一度実行します。何が問題かは `cosmea whoami` で分かります。 |
| `This plugin is for cosmea X, but the installed cosmea program is version Y. …` | 古いほうを更新します。[新しいバージョンに更新する](computers.ja.md#新しいバージョンに更新する)を参照してください。その後 Claude Code を再起動します。 |
| Cosmea のツールがまったくない | Claude Code を再起動します。それでも直らなければ、ターミナルで `cosmea whoami` を実行します。サインインしていないと、ツールの一覧は空になります。その後、もう一度 [Claude Code を接続](computers.ja.md#claude-code-を接続する)します。 |
| ワーカーの質問が見えない | ワーカーはおそらく、エージェントと同じコンピューターで動いています。[ワーカーの質問に答える](reviewing.ja.md#ワーカーの質問に答える)を参照してください。 |

複数のサーバーにサインインしている場合は、どれを使うかをプラグインに教える必要があります。プラグインの
オプション `board_address` を設定してください。

## プログラムのフォルダーが拒否される

`cosmea runner service install` が次のようなメッセージで止まります:

    the folder of git /opt/homebrew/bin: /opt/homebrew/bin can be written by other users (mode 775); run `chmod go-w` on it and try again

または、`cosmea init` が `… was not started: the group of … can change it` と表示して Claude Code を
飛ばします。

コンピューターのほかのユーザーが、そのフォルダーを変更できる状態です。Apple silicon の Homebrew は
`/opt/homebrew/bin` をこのように設定します。`chmod go-w /opt/homebrew/bin` を実行するか、メッセージに
出ているフォルダーで同じことをしてください。それから最初のコマンドをもう一度実行します。
[プログラムのフォルダーが拒否される場合](computers.ja.md#プログラムのフォルダーが拒否される場合homebrew)を
参照してください。

## サーバーが新しい cosmea を求める

コマンドが次の内容を表示して止まります:

    this server needs cosmea 0.5.0 or newer (this is cosmea 0.4.9): update cosmea, then run the command again

このバージョンは例です。[cosmea を更新](computers.ja.md#新しいバージョンに更新する)し、その後ランナーを
再起動してください。それまでランナーはタスクを引き受けず、作業中だったタスクはボードに戻ります。
`cosmea status` に `refused:` の行が出ます。

## サインインできない

| ブラウザーの表示 | 意味 |
|---|---|
| `Your email address is not admitted on this server. …` | 運用者に招待してもらうか、自分のメールのドメインを許可してもらう必要があります。 |
| `Your email address is not verified at the sign-in provider. …` | GitHub など、プロバイダー側でメールアドレスを確認済みにします。それからもう一度サインインします。 |
| `This account is suspended.` | [アカウントが停止された場合](with-others.ja.md#アカウントが停止された場合)を参照してください。 |

## ログの場所

- **サービスとして動くランナー:** `cosmea runner service status` が `log:` の行にパスを表示します。既定の
  フォルダーは `~/.local/state/cosmea/log/` です。
- **ターミナルで動くランナー:** ログをそのターミナルに表示します。`cosmea runner run --log-file <file>` で
  ファイルに書き込みます。

ログには、git のエラーの文章など、ボードには送られない詳細があります。タスクの文章はありません。自分の
コンピューターのファイルやフォルダーの名前が出るので、誰かに送る前に読んでください。

## それでも解決しないとき

[issue を作成](https://github.com/bluelang1/cosmea/issues)してください。自分のバージョン
(`cosmea --version`)、`cosmea doctor` の関係する行、何をしたかを書いてください。非公開の名前、アドレス、
パスは先に取り除いてください。セキュリティの問題の場合は、代わりに [SECURITY.md](../SECURITY.md)(英語)の
手順に従ってください。

## 次に読むもの

- [自分のコンピューター](computers.ja.md)
- [結果をレビューする](reviewing.ja.md)
- [ガイドの概要](README.ja.md)
