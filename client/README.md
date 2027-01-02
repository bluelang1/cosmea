# client (`cosmea`)

The Cosmea client, one program for macOS and Linux:

- `cosmea login`, `whoami` and `logout` sign this computer in to a Barycenter board server the
  way other developer tools do (a code to approve in the browser, OAuth 2.0 Device Authorization
  Grant, RFC 8628) and keep the computer's access token.
- `cosmea init` sets a computer up; `cosmea status` and `cosmea doctor` show what runs and what
  to fix.
- `cosmea runner` watches the board for this computer and, when its settings allow it, runs a
  pool of agent workers on matching tasks (only Claude Code can be a worker today), alone or as a
  service of this user.
- `cosmea mcp` is the board as an MCP server for an agent product that leads: post tasks, read
  results, approve or reject them, answer questions.

## Commands

| Command | What it does |
|---|---|
| `cosmea login --server URL [--name NAME] [--no-browser] [--token-store auto\|file\|keychain]` | Asks the server for a code, prints it with the address to open, tries to open a browser there (best effort; `--no-browser` skips it), then waits while you approve in the browser. Polls every `interval` seconds as the server says (5 s; 5 s more on each `slow_down`). The token goes into the system's secure store or the credentials file (see "Where the token is" below) and is never printed. `NAME` is the computer's name on the server (default: the host name, reduced to letters, digits, `.`, `-`, `_`); a name you already use gets `-2`, `-3`, … |
| `cosmea whoami [--server URL]` | Calls `/v1/me` with the stored token: account, role, own email, computer name, token prefix, and where the token is kept |
| `cosmea logout [--server URL] [--local]` | Removes this computer on the server (`DELETE /v1/me/runners/{uid}`; its token stops working at once), then deletes the local entry and, when it is there, the token in the secure store. When the server no longer accepts the token, only these local parts go. `--local` deletes only them and leaves the computer listed on the server. If the secure store does not delete the token, the command says so and fails |
| `cosmea runner run [--server URL] [--config FILE] [-v]` | Watches the board for this computer and logs `would take <team>#<n>: <reason>` for every task it would take. With `workers = true` in the settings it also claims the first such task and has one Claude Code worker do it in a git worktree, then submits it for review; without it, it starts nothing. Foreground; stops on Ctrl-C, SIGTERM or `cosmea runner stop` (a running worker is stopped and its task released). `-v` also logs why other tasks are not taken. macOS and Linux only |
| `cosmea runner status [--server URL]` | What the running runner does: stream or polling, cursor, teams, tasks it would take, last presence report, and the worker (state, task, since when, branch, worktree) |
| `cosmea runner status --task TEAM#N [--server URL] [--config FILE] [--json]` | Where a task's work is on this computer, for reviewing it: the repository the task names, that repository's `path` from the settings' `[[repositories]]`, and the branch and commit of the task's result when it has them. For a `fork` task also the remote its result names, with a note that the branch is there and not in the checkout; when no checkout matches, the message names that remote. A branch, commit or remote that is not plain is not returned: the text says `not shown`. Reads the settings file and the task (`GET /v1/teams/{team}/tasks/{n}`); needs no running runner, sends nothing else and prints nothing else of the settings or the sign-in. Says so when the task names no repository or the settings do not name it. `--json`: one object with `task`, `repository`, `path`, `available` (the path holds `.git` now), `branch` and `commit` (null when unknown), `remote` (null when unknown) and `note` only for a `fork` task, and `withheld` (those of `"branch"`, `"commit"` and `"remote"` that were not returned) only when there is one |
| `cosmea runner stop [--server URL]` | Asks the running runner to stop (clean shutdown) |
| `cosmea status [--server URL] [--config FILE] [--json]` | This program's version, then what `cosmea runner status` prints. macOS and Linux only |
| `cosmea doctor [--server URL] [--config FILE] [--json]` | Looks at this computer's setup and says what to fix; changes nothing. macOS and Linux only; see "Checking the setup" below |
| `cosmea init [--server URL] [--workers yes\|no] [--product P]… [--team T]… [--type T]… [--pool N] [--repository FOLDER] [--repository-name NAME] [--command COMMAND]… [--register P]… [--wrappers FOLDER] [--service yes\|no] [--yes] [--dry-run] [--no-browser]` | Sets this computer up: signs in when needed, writes a first `runner.toml` when there is none (to one that exists it only adds a repository, after a yes), registers cosmea with Claude Code, Codex and Gemini CLI, offers the runner as a service, then runs `doctor`. macOS and Linux only; see "Setting a computer up" below |
| `cosmea mcp [--server URL] [--wrapper-version V]` | The board as an MCP server on stdin and stdout, started by an agent product's plugin: each JSON-RPC line becomes one `POST /mcp` to the stored server with the stored token. Lead side only; see "The MCP bridge" below |
| `cosmea worker-mcp` | Hidden: the per-worker MCP server the agent program starts (stdio). Needs the one-time worker key the runner gives the worker; holds no token |
| `cosmea version` | The version |

`--help` (and `cosmea help`) is shown in Korean or Japanese when `COSMEA_LANG` is `ko` or `ja`,
or, without `COSMEA_LANG`, when the locale says so: the first of `LC_ALL`, `LC_MESSAGES` and
`LANG` that is set, like `ko_KR.UTF-8` or `ja_JP.UTF-8`. `COSMEA_LANG=en` keeps it English.

The same choice applies to the explanations in the reports of `cosmea doctor`, `cosmea status`
and `cosmea runner status` (with `--task` too). In every language these stay English: the
labels at the start of a line, `doctor`'s check names and states (`ok`, `note`, `skipped`,
`FAILED`) and `fix:`, `--json`, and what the runner or an error says inside a report.
Everything else the program prints (errors, prompts, logs, the other commands) is English.

`--server` is the server's address only, like `https://board.example.com`. It must be https;
plain http is accepted only to this computer (`localhost`, `127.0.0.1`, `::1`). With one server
stored, `whoami` and `logout` need no `--server`.

Approving: open the printed address, sign in if asked, type the code and check what the page
shows (computer name, program and version, time, the address the request came from) before
pressing Approve. Only approve a login you started yourself.

## Setting a computer up (`cosmea init`)

`cosmea init` goes through these steps and prints a line for each, also for one it skips:

1. `sign_in`: `cosmea login` when this computer is not signed in (the token goes where
   `COSMEA_TOKEN_STORE` says, else into the credentials file).
2. `workers`, `products`, `teams`, `types`, `pool`: whether this computer offers agent workers
   (Enter: no), and if so with which product (only `claude` is available as a worker yet), for
   which teams (the server's list is shown), for which task types and how many at once per
   product (Enter: the suggestion, shown with its reasoning).
3. `repository`: a folder the workers may work in (a git checkout, its absolute path; Enter:
   none), its name (Enter: the folder's) and the commands a worker may run there, one per line.
   An answer the settings would refuse is asked again. After three refused commands in a row
   `init` keeps the accepted ones, says so and goes on; more can be added by editing the file.
4. `settings`: writes `runner.toml` (mode 0600) from these answers and shows it.
5. `claude_code`, `codex`, `gemini`: registers cosmea with each agent product you say yes to
   (Enter: no); see below.
6. `service`: offers to start the runner now and at every login, as a service of this user
   (Enter: no); see below.
7. `doctor`: runs `cosmea doctor`. The exit code is an error when a check it requires failed, or
   when a product you chose could not be registered with, a repository you chose could not be
   added, or the service you chose could not be installed.

A `runner.toml` that exists only ever gets a repository entry added at its end, and nothing of 2
is asked. `init` shows the entry and asks (Enter: no); `--yes` with `--repository` is a yes. The
rest of the file stays as it is: edit it by hand. Nothing is added when the file does not load,
is a link, has a second name (a hard link), is read-only or belongs to another user, when it
turns workers off, or when the folder or the name is in it already. A folder in cosmea's own
settings folder is refused; the home folder, or one above it, needs a yes of its own and is
refused with `--yes`. A running runner reads the added entry only after a restart.
No file is written without workers, or while a team or a task type is missing. Running `init`
again skips what is done. It never asks for a token or any other secret.

**The agent products.** `init` looks for `claude`, `codex` and `gemini` on `PATH`. The rule for
where one may be found is `doctor`'s: not through a relative entry, and not when the `PATH` entry,
the program file (links followed) or its folder belongs to another user (root is fine) or can be
written by others. One that only its group can write is not started for the registration either
(`doctor` still starts it for its own questions, with a printed note); `chmod g-w <folder>` lets
it be started. The folders above those are not looked at. `init` prints the program's absolute path and every command it may
run, asks, and then lets the product change its own files:

| Product | What is registered | Command |
|---|---|---|
| Claude Code | the plugin, for all your projects | `claude plugin marketplace add <folder>`, `claude plugin install cosmea@cosmea` |
| Codex | the MCP server and the skill | `codex mcp add cosmea -- <this program> mcp`; `init` itself writes the skill into `~/.agents/skills/cosmea/` |
| Gemini CLI | a copy of the extension, for your user | `gemini extensions install <folder>/plugins/gemini --consent --skip-settings` |

The plugin has no public home yet: Claude Code needs `--wrappers <folder>`, the absolute path of a
checkout of this repository that only you can change, whose `.claude-plugin/marketplace.json`
takes the plugin cosmea from a folder inside it (`./plugins/claude`) that only you can change too,
down to every file and folder in it, with no link inside (Claude Code runs hooks from there;
`chmod -R go-w` closes it); otherwise the option is refused. Without it that step is skipped. Gemini CLI needs the folder too,
for `plugins/gemini`; what that must be is below. The skill
folder is the only one of another product `init` writes itself; it brings its own copy (the one
with the file `.cosmea-skill`) up to date and leaves any other folder alone. A marketplace, an MCP
server or a skill called `cosmea` that is there with other content is reported and not changed, and
so is a plugin that is turned off. Codex gets this program's real path (links followed), and only
when nobody else can change the program or a folder above it (the service's rule, below). The skill
is not copied when others can write `~/.agents`, `~/.agents/skills` or the skill folder.
Each product runs with a time limit and without this shell's other variables, so Codex uses
`~/.codex` also when `CODEX_HOME` is set, and Gemini CLI `~/.gemini` also when `GEMINI_CLI_HOME`
is.

**Gemini CLI.** The extension starts `cosmea mcp` and carries one skill and one context file.
`init` checks that before it tells you so: `gemini-extension.json` may start only `cosmea mcp`, its
`description` and `settings` (the one setting is the board's address) must be the shipped ones, and
the folder must hold exactly the files Cosmea ships: beside the manifest only `GEMINI.md` and
`skills/cosmea` with the skill's files (no `hooks`, `commands` or any other file at any level, also
not a `.DS_Store`). An extra entry is named in the refusal: remove it and run `init` again (Finder
on macOS leaves `.DS_Store` files it does not show; `ls -a` lists them). Nobody but you or root may
be able to change the folder or **any file or folder in it**, and none of them may be a link
(`chmod -R go-w` closes it). Otherwise `--register gemini` is refused before anything is started,
and without `--register` only the Gemini CLI step is skipped.

Gemini CLI loads an `.env` file from the folder it runs in or one above it into its own environment
(by its source, not tried). The install runs in the extension's folder, so when a `.env` or
`.gemini/.env` is there or in any folder above it, up to `/`, `init` does not start Gemini CLI: the
step is skipped with the file's path and the command to run yourself. The file is not read.

`init` passes two options that it names before it asks:

- `--consent`: your yes (or `--register gemini`) also answers Gemini CLI's own question whether you
  acknowledge the security risks of installing an extension. It is not asked again.
- `--skip-settings`: the address of the board server is not asked. It is only needed when this
  computer is signed in to several servers; `gemini extensions config cosmea` sets it later.

`init` first reads `gemini extensions list -o json`. An extension cosmea that is a copy of this
folder in this version is left as it is. One from another folder, of another type (`link`) or in
another version is reported and not changed: to replace it, run `gemini extensions uninstall
cosmea` and then the install command. When the list cannot be read (an older Gemini CLI may not
know `-o json`), nothing is changed. After the install, also one that failed or was stopped, the
list is read again: the step is done when the extension is in it as expected, and fails otherwise.

`init` answers nothing else for you. Where Gemini CLI's folder trust is on and it does not trust
the extension's folder yet, it asks about that, gets no answer and fails (by its source, not
tried); `init` then prints the command. Run it yourself in a terminal, and when it says that the
extension is installed already, run `gemini extensions uninstall cosmea` first:

    gemini extensions install <folder>/plugins/gemini --consent --skip-settings

With folder trust on, `--consent` also makes Gemini CLI trust the folder you run it in, without
asking (by its source, not tried). `init` therefore runs it in the extension's folder; do the same, or leave `--consent` out
and answer the questions.

**The service.** A yes does what `cosmea runner service install` does, with the same rules (it
refuses a program folder that other users can write; see "Run as a service" below). The step is
skipped, also with `--service yes`, when there is no `runner.toml` the runner can use for this
server, for root, and when a service for this server is installed already: `init` never changes
that one, and says so when it is out of date.

`--dry-run` prints every step and asks, sends, starts and writes nothing.

When both the input and the output are terminals, answers are typed with line editing: the
arrow keys, Home/End and Ctrl-A/Ctrl-E move the cursor, Backspace and Delete erase a whole
character (also a Korean or other wide one), Ctrl-U, Ctrl-K and Ctrl-W erase parts of the line,
and pasting works. Nothing typed is kept or written anywhere (no history). Ctrl-C at a question
stops `init` with an error; the steps it shows as done stay done. Otherwise (a pipe or a file,
`TERM=dumb`, or a terminal the editor cannot use), answers are read as plain lines, without line
editing: arrow keys do not move the cursor (Backspace and Ctrl-U work), and an answer with
control characters or bytes that are not UTF-8 is asked again, three times in all.

An option answers its question. When the input is not a terminal, `init` refuses to start unless
`--yes` is given, and `--yes` needs **every** choice as an option: `--server`, `--workers`,
`--register` (`claude`, `codex`, `gemini` or `none`) and `--service`, with `--workers yes` also
`--product`, `--team`, `--type` and `--pool`, and with `--register claude` or `--register gemini`
also `--wrappers`, also when they are set up already. There is no way to accept the default answers. This stops accidents only: any program
with a shell can pass the options. A sign-in still needs a person in the browser.

A repository is the one choice `--yes` does not ask for: without `--repository` none is added. With
it, the entry is added also to a `runner.toml` that exists, without a question. `--repository-name`
and `--command` are refused without `--repository`, and `--repository` with `--workers no`. At a
terminal, `--repository` answers the questions about the name and the commands too: without
`--repository-name` the folder's name is used, and without `--command` no command is allowed.

    cosmea init --yes --server https://board.example.com --workers yes --product claude \
      --team example-team --type implement --type test --pool 2 \
      --repository /home/you/src/example-repo --command "cargo test" --register codex \
      --service no

## The MCP bridge (`cosmea mcp`)

For an agent that leads work on the board (posts tasks, reads, answers questions, approves).
Two limits come from the server, because the bridge and this computer's runner are one runner
there: a question or approval request asked by this computer's own workers cannot be answered
or decided through the bridge (the server refuses the runner that asked), and `task_cancel` on a
task this account created ends it even while this computer's own runner works on it (a lead's
right, as on any other computer's task).

- **Where requests go:** only to the server of the stored sign-in (`--server`, else
  `COSMEA_SERVER`, chooses among several; with one sign-in neither is needed). Nothing in a
  message changes the address, redirects are not followed, and the bridge never prints the token (it passes the server's
  answers on, so only the server that already holds the token could put it in one).
- **Tools offered (19):** `whoami`, `board_post`, `board_read`, `task_add`, `task_list`,
  `task_show`, `task_approve`, `task_reject`, `task_supervise`, `task_force_release`,
  `question_list`, `question_answer`, `approval_list`, `approval_decide`, `task_edit`,
  `task_cancel`, `task_reopen`, `task_retry`, `changes_since` (19 of the server), and
  `task_checkout` (20 in all).
- **`task_checkout`, answered by the bridge itself and never sent:** with `team` and `seq`, as
  `task_show` takes them, it gives what `cosmea runner status --task <team>#<n> --json` prints: the
  task's repository, its folder on this computer (from the runner settings), whether that folder
  is a git checkout now, and the result's branch and commit when known. For a `fork` task it adds
  the `remote` the result names and a `note` that the branch is there, not in that folder. A
  branch, commit or remote that is not plain is not returned. It reads the task with
  one GET and the runner settings file, needs no running runner, and returns nothing else of the
  settings (no other repository, no policy) and nothing of the sign-in. Its errors are the
  command's texts; settings that cannot be read are not quoted. It is listed after the server's
  tools, once; a server tool of the same name would be dropped.
- **Tools refused (10), before anything is sent:** `task_claim`, `task_claim_next`,
  `task_submit`, `task_done`, `task_fail`, `task_release`, `task_block`, `task_unblock`,
  `attempt_report`, `lease_tick`. The bridge and `cosmea runner run` are the same computer to the
  server, so these would take or release the runner's own tasks. A tool this version does not
  know is refused too. This is a rule of the bridge, not of the server: a program that reads the
  credentials file itself can still call the server directly.
- **Without a usable sign-in** (none stored, a credentials file other users can read, a secure
  store that is locked, an invalid address, several sign-ins and no choice) the program still starts: the handshake succeeds,
  the tool list is empty, and every tool call answers what the person should do.
- **`--wrapper-version`** is passed by the plugin: when its major or minor version differs from
  the program's, tool calls answer "update the plugin or the program" and nothing is sent.
- **Failures** (401, 403, 413, 426, 429, other 4xx, 5xx, a redirect, no connection, no answer in
  30 s, an answer over 32 MiB or not understood) each become one JSON-RPC error with a fixed
  text; the server's body is not passed on. The one exception: a 400 or 404 that holds a
  well-formed JSON-RPC error with the request's id (a protocol error such as an unsupported
  version) is passed on as it is. A line over 2 MiB is skipped with one error. Only
  `initialize`, `ping`, `tools/list`, `tools/call`, `server/discover` and `notifications/…` are
  sent; any other method is answered "method not found" here.
- Needs no `runner.toml` and no running runner. stdout carries JSON-RPC lines only; one-line
  diagnostics go to stderr.

## Credentials file

`$COSMEA_CONFIG_DIR/credentials.toml`, else `$XDG_CONFIG_HOME/cosmea/credentials.toml`, else
`~/.config/cosmea/credentials.toml`:

    [servers."https://board.example.com"]
    token = "cosmea_<prefix>_<secret>"
    runner = "laptop"
    runner_uid = "…"
    account = "your-nickname"

With the token in the secure store, `token_store = "keychain"` stands in place of `token`.

### Where the token is

`cosmea login --token-store MODE`, else `COSMEA_TOKEN_STORE`, else `file`. The secure store is
used only when you choose it (`auto` or `keychain`): the file is known to be out of reach of a
worker on this computer, and that has not yet been measured for the secure store.

| Mode | Where the token goes |
|---|---|
| `file` (default) | The file. A token an earlier login put in the secure store is deleted there |
| `auto` | The system's secure store when there is one and the token can be written and read back, else the file; the last line of `login` says which and why |
| `keychain` | The secure store. When that does not work, the login fails and the file stays as it was. If the token of an earlier login was in the secure store, it can be lost on the way: the error then says that the earlier sign-in is gone, and `cosmea login` must be run again |

- When the secure store fails and a copy of the token may be left there, `login` says so and
  how to delete it by hand. `logout` also looks for such a copy when the token is in the file;
  if the secure store does not answer then, `logout` says so and still succeeds.
- A login that fails after it was approved removes the new computer from the server again, or
  says where to remove it.

- The secure store is the login keychain on macOS (through `/usr/bin/security`) and the Secret
  Service on Linux (through `/usr/bin/secret-tool`, when it is installed). These paths are
  fixed. The item is called `cosmea`, its account is the server's address. The helper gets the
  token on stdin only, never as an argument or in its environment, and is killed after 15 s.
- A token in the file moves to the secure store only at the next `login`.
- When the secure store is locked or has no such item, commands fail and say so; they never
  look for the token elsewhere. Unlock it, or run `login` again.
- An older `cosmea` cannot read a credentials file that has an entry with its token in the
  secure store (it calls the whole file invalid). Before going back to one, run
  `cosmea login --token-store file --server URL` for each such server.
- With `COSMEA_WORKER` set (to anything), `login`, `whoami`, `logout` and `runner` refuse and
  `cosmea mcp` answers as without a sign-in, before the file or the store is read.

### The file

- The directory is made (or tightened to) mode 0700, the file 0600.
- Writes go to a new temporary file in the same directory, flushed, then renamed over the old
  file: a crash leaves the old or the new file, never half of one.
- A symbolic link as the directory or the file is refused, and a file that other users can read
  or write is refused until fixed (`chmod 600`).
- Changes (login, logout) read, change and write the file under an exclusive lock on
  `.credentials.lock` beside it, so two `cosmea` processes at once do not lose an update.
- Error messages never quote the file's content.
- **Windows:** the modes above do not exist there; the file gets the default permissions of its
  folder (your user profile is private to you by default). Keep `COSMEA_CONFIG_DIR` inside it.

## The runner

Settings: `runner.toml` beside `credentials.toml` (or `--config FILE`). It holds no secret, so
mode 0600 is not required, but a file or directory other users can write is refused, and so is
a symbolic link. Example (placeholders):

    server = "https://board.example.com"      # optional with one signed-in server
    teams = ["example-team"]                  # teams to watch
    products = ["claude"]                     # agent products offered here
    types = ["implement", "test"]             # task types taken
    pool_min = 0
    pool_max = 1
    poll_interval_secs = 7                    # 5-10: /v1/changes polling while the stream is down
    presence_interval_secs = 30               # 10-60

    [[repositories]]
    name = "example-repo"                                          # what tasks call it ...
    remote = "https://git.example.com/example-org/example-repo.git"   # ... and/or its remote
    path = "/home/you/src/example-repo"                            # never sent to the server
    # What a worker may do in it; all three optional:
    commands = ["cargo test", "cargo build"]  # shell command prefixes, run in the sandbox;
                                              # none listed: no shell at all
    network = ["index.crates.io"]             # domains those commands may reach; default none
    deny_read = ["~/private-notes"]           # more paths no worker may read
    read = ["~/.cargo", "~/.rustup"]          # what the shell may read in your home besides
                                              # the worktree (never a credential place or a
                                              # directory holding one, like ~/.config)

What it does: checks the token (`GET /v1/me`), reports presence (`PUT /v1/runner/presence`,
every `presence_interval_secs` and at once when a repository appears or goes away), reads the
change head, lists the open tasks of every watched team, then follows `GET /v1/stream` with
`Last-Event-ID`. A `reset` event lists again; no byte for 45 s (the server's heartbeat is 20 s)
reconnects; while the stream is down it polls `/v1/changes` every `poll_interval_secs` and tries
the stream again after a backoff (1 s doubling to 30 s, times 0.5-1.5 jitter).

A task is taken when, in this order: it is open; it waits on no dependency; **it was issued by
this runner's own account** (`own-tasks-only`), unless `[accept]` opts in (see "Other
accounts' tasks" below); its type is
served; its product (if it names one) is offered here and not at a usage limit; and its
workspace can be served here. For a `local` workspace (also when the task names none) that means
its repository is one of `repositories` and is a git checkout here; a `local` task without a
repository is not taken. `git` tasks (a remote repository), `fork` tasks (a remote repository,
pushed to your fork of it) and `none` tasks (no repository, an
empty private directory) have their own rules: `[[remote]]` and "Tasks without a repository" in
the [root README](../README.md#runner-settings). Remotes compare without scheme, user, `.git` and case
(`git@host:org/repo.git` equals `https://host/org/repo`).

One runner per credentials directory and server: a lock file `runner-<hash>.lock` and a control
socket `runner-<hash>.sock` (mode 0600 in the 0700 directory) that `status` and `stop` use. The
token stays in the `Authorization` header: never logged (the log also replaces it if a server
echoes it), printed, put in argv or the environment of anything, or written anywhere else.
Answers are capped (32 MiB JSON, 64 KiB per change event) and control characters are removed from
every log line. Board text such as task titles is not logged.

## Other accounts' tasks

By default a runner takes only its own account's tasks and its presence report carries no
`accepts`. The `[accept]` table opts in (see the settings notes in
`src/runner/settings.rs`):

```toml
[accept]
scope = "any"            # own (default) | any
classes = ["read"]       # read and/or code; secrets is refused
same_company = false     # same company only; no effect on a consumer plan (below)
# daily_max_tokens = 2000000
# daily_max_cost_usd = 5.0
```

- Another account's `read` task is taken only with workspace `none` (no repository; the
  generated settings and the hook deny every shell tool; the result is text). The top-level `none_workspace` switch is for own tasks only.
- Another account's `code` task is taken only in write-only mode (workspace `bundle`, its base
  stored on the board) and only when `classes` lists `code`; presence then declares the class
  `code` and `writeOnly`. A runner with `[isolation] mode = "container"` neither takes nor
  declares it (write-only jobs do not run in a container).
- Write-only jobs: a worker that changed nothing hands in its summary as a
  no-changes result (the task goes to review; nothing is uploaded). Another account's bundle
  task without review is skipped (the server would refuse the claim with `review_required`).
- The worker of a write-only job has one more tool, `run_checks`: the runner commits the current
  files as a checkpoint (same hardened commit and secret scan as the result; a hit uploads
  nothing), uploads it, asks the issuer's side to run the task's checks, and parks the worker
  until the result comes back (at most `check_wait_secs`, default 2100, under `answer_wait_secs`
  in the settings). No check wait runs past the claim + `foreign_hold_secs` (default 7200; must
  match the server's `foreign_hold_max_secs`) − `check_submit_margin_secs` (default 1200), so
  the worker can still submit; with less than 5 minutes left before that, `run_checks` is
  refused and the worker is told to submit now. The output reaches the
  worker only as quoted data. The issuer's runner runs a requested check in a throwaway
  container (limits from `[checks]`) only when the task's `[[remote]]` entry names `check` and
  `check_image`; otherwise it refuses the request ("no check is configured for this
  repository"). When checks are off on the issuer's runner, the request expires on the server
  and the worker is told so.
- `secrets` is never taken for another account. A foreign attempt never asks for approvals and
  its result is never pushed to a `[[remote]]`.
- Before it offers anything, the runner runs `claude auth status` (the `[claude] command`, with
  the workers' environment allow-list, 10 s, 16 KiB of output) and maps it to a plan kind:
  an API key → `api_key`; cloud credentials → `cloud`; a Team or Enterprise plan → `company`;
  anything else, or anything it cannot read → `consumer` (values compared whole). It reads it again every hour and just before claiming another account's task. Only the
  kind is logged, never the output (it can hold an email address or an organisation name).
- A `consumer` plan (or one the runner cannot read) takes no other account's task, whatever
  `same_company` says. Its own account's tasks are unaffected.
- `same_company = true` narrows an `api_key`, `cloud` or `company` runner to tasks of accounts
  of the same company (the server decides that from verified email domains). This setting is
  not available with a personal subscription: on a `consumer` plan it has no effect, and the
  status and the log say so.
- **Your provider's terms.** You are responsible for following your AI provider's terms for
  every task your workers take, including other accounts' tasks. Nothing in Cosmea grants
  permission to share an account or subscription; your provider's terms decide. The setting
  only changes which tasks the runner offers to take.
- `daily_max_tokens` / `daily_max_cost_usd` are sent with `accepts`; the server enforces them for
  other accounts' work. The runner does not count them itself.
- Windows: other accounts' tasks are refused ("not verified there").

`cosmea runner status` shows the plan kind, what is taken and why something is not.

## Relaying your own write-only tasks

When **your** account issues a `code` task with workspace `bundle` for another account's
runner, your own runner is the one that touches your repository. Opt in per remote:

```toml
[[remote]]
name = "demo"          # the task's `repository` names the remote by this
url = "https://git.example.com/org/demo.git"
push = false           # required on every entry: true or false
bundle = true          # relay bundle tasks for this remote (default false)
land = "local"         # the default and the only value built; "push" is refused
bundle_refs = ["main"] # the only branches whose files may be sent (see below)
```

`bundle = true` needs a `name`, and no two `bundle = true` entries may share one. The relay
runs only with workers on (it uses the work folder) and only for tasks your account issued.

**What `bundle = true` sends to another account:** the **files** of the tip commit of one
offered branch, as a single new commit (no parent, a neutral author, a fixed message naming
the task, and as its date the **task's creation time**, which says nothing about your
repository). **Not** sent: any history (earlier commits, their messages, authors and dates, a
file removed in an earlier commit), other branches, tags, your git configuration, the real
commit ids. `bundle_refs` lists the exact branch names that may be sent; a task naming any
other ref (another branch, a tag, any `refs/...`) is not exported, whoever edited the task.
Without `bundle_refs`, only tasks that name no base ref are exported, from the remote's
default branch (`HEAD`). Before anything is uploaded, every file of that commit goes through
the runner's secret scanner; a hit stops the export. The scanner only matches **known secret
patterns and secret-looking file names**: it does not find plain passwords, internal host
names or other high-entropy strings, so the files of an offered branch must be fit for the
other account as they are. A tree too large for the scanner is not exported either; its note
says `the base is too large to scan for secrets`.

**Who can use an offered branch.** Every bundle task your account issues may name any
`bundle = true` remote and any branch in that remote's `bundle_refs`, and a task's repository
and base ref can be edited by its deciders until the base is exported. So offer only branches
you are willing to hand to anyone who can claim your account's bundle tasks. (A server-side
lock on those fields for other accounts is planned, not built.)

What it does:

- **Export.** For an open bundle task with no base yet whose base ref is offered, it fetches
  the base into its mirror with your git credentials, exactly as own git jobs do, makes the
  single commit described above, scans it, checks the tree (size, no `.git` entry, no
  submodule, no link leaving it, no filter attribute) and uploads it as the task's `base`
  artifact. A refused base gets one note saying why (never which file).
- **Landing (local only).** When the executor **submits** for review, it downloads the result
  artifact that submit names (never an artifact merely uploaded, never after the task left
  review), checks it in a temporary repository (one `agent/…` ref, descends from the base, no
  merge, no secret in any commit, no `.git` path, no gitlink, ...), then writes the result's
  commits again on top of **your real base commit** (same files, the neutral identity, the
  result's dates; only `git commit-tree`, nothing is checked out or run) and
  puts that on a **new branch `agent/<team>-<n>-<12 hex>` in the runner's mirror**
  (`<work>/<scope>/cache/<mirror>`). An existing branch is never moved; a rework is a new
  branch. One note says where it landed, with the mechanical marks (CI, dependencies, paths
  outside `allowedPaths`) first, or why it was refused. Another runner of your account can
  land too: it finds the real base on the remote (the newest 500 commits of the base ref
  with the same files); if it cannot, the note says the exporting runner can land.
  If a landing keeps failing on your computer (disk or git error, a relay folder that is not
  private, git older than 2.46) it stops after 10 tries: the status says `landing failed on
  this computer` and one note gives the reason class (never a path); a restart tries again.
- **Commit messages of landed commits** are the executor's text with three changes: they are
  stored as UTF-8 (other bytes are read as Latin-1, as git does); every `<token>-by:` trailer
  line (`Signed-off-by:`, `Co-authored-by:`, ...) is kept but starts with `> `, so hosting
  sites no longer read it as a trailer; and a closing keyword before an issue reference
  (`fixes #12`, `Closes: org/repo#3`, `resolved https://…`, any case, anywhere in a line) has
  its keyword put in backticks (`` `fixes` #12 ``), so pushing the branch closes nothing. A
  last line `Written by another account through Cosmea (task <team>#<n>).` is added.

What it does not do: it **pushes nothing** to your remote, runs nothing from the result, and
does not approve the task. Look at the branch in the mirror (for example
`git -C <mirror> log agent/core-7-…`) and take it into your own checkout yourself. A mirror
holding landed branches is kept by the unused-mirror cleanup until you deal with the branches
and remove its `cosmea-landed` file. Landed objects count against `mirror_max_mb`.

## Reviewing results before they land

A result that passed the checks above is not landed straight away. Your runner first has it
read by **your own model** (the runner's product on this computer, headless), then decides:

- **Landed** only when it is clean: no marks, no path outside `allowedPaths`, and the review's
  verdict is `pass`. The branch is made as above and the server gets a `landed` record.
- **Held** in every other case: a `doubt` or `fail` verdict, any mark (even with `pass`), any
  path outside the allowed ones, and a review that is off, could not start, failed, timed out,
  gave no readable verdict, or was skipped because the diff is too large. A review never
  passes by default. A held result is kept at `refs/cosmea/held/<id>` in the mirror (never a
  branch), the task gets one note (`held result artifact <id>`, with the counts of marks and
  paths outside and the verdict; never a finding, a path or file contents), and the server
  gets a `held` record with the marks,
  paths and findings.
- **Refused** when a check above refused it: a `refused` record, no review.

A held result waits for **a person of your account** on the task's page on the server.
Confirming it makes your runner land it as above (a note, a `landed` record); rejecting it, or
the task's review ending (a rework supersedes it), removes the held ref and lands nothing.
Your runner looks at the record when the task changes and at every sweep (5 minutes).

The reviewer can only read: `Read`, `Glob`, `Grep` on a throwaway copy of the result's files
in the relay's private folder, and one tool to report its verdict. Its settings, the runner's
`PreToolUse` hook and the sandbox refuse anything else (credential places and the mirror
included), and it starts from an empty environment with only the names the runner allows. Everything the other account wrote (task text, file names, the
diff) goes in as quoted data and cannot close the quoted block. Reviews run only with the
product on the host (with container isolation, which is not usable yet, see "Security model and
limits", the result would be held).

```toml
[review]
enabled = true            # default true; false: every result is held for a person
max_diff_bytes = 409600   # default 400 KiB (1 to 67108864): a longer diff is held unreviewed
timeout_secs = 600        # default 600 (1 to 86400): a longer review is stopped and held
```

The brief lists at most 200 changed files (the diff has all of them); a verdict has at most 20
findings of at most 400 characters, or it is unreadable (`doubt`). A landing record the server
does not accept is tried again at most 10 times per run; then the status says `landing record
not accepted`, one note says so, and a restart tries again.

`cosmea runner status` shows, once the relay did anything: how many results are held for a
person, the last review (task, verdict, time and its tokens: your own model's use, shown here
and **not** charged to the task's budget), and every task whose landing or landing record this
run gave up on. `--json` has them as `relayHeld` and the `relay` list (step `review` with
`tokens`).

## Security model and limits

A worker is an agent program (Claude Code) that the runner starts on your computer for one
task. What it may do is limited by:

- Claude Code's own permission rules and sandbox, which the runner configures through a
  generated `settings.json` for each run (see "Permissions" below). Claude Code enforces them;
  the runner asks for the sandbox to fail rather than run without it (`failIfUnavailable`).
- The runner's pre-tool hook (`cosmea worker-hook`), which Claude Code calls before a tool runs
  and which refuses what the runner's rules do not allow, or anything when it cannot reach the
  runner.
- For your own write-only tasks, the relay and the review before a result lands, as the
  sections above describe them.

The worker runs on the host, as your user. Container isolation (`[isolation] mode =
"container"`, a container per worker) exists in the code but is **not usable yet**: a
container-mode runner takes work only with a released worker image, and the list of released
images (`RELEASED_WORKER_IMAGES` in `src/runner/isolation.rs`) is empty, so the runner logs that it
takes no work. The worker image (`worker-image/Dockerfile`) bundles a third-party agent CLI, so it
is not distributed; you would build it yourself. Only `allow_unreleased_image = true`, for tests
and development, lets container mode take work. The container settings described in this file
are reference for that mode.

These limits reduce risk; they are not a guarantee. They are only as strong as those features of
the agent CLI and its sandbox on your computer. Limits already stated in this file:

- On the host the worker runs as your user. The credential rules are tripwires, not a wall: code
  that an allowed command runs (a build script) can drop a variable or call a secure store
  itself.
- With `push = true` the work is pushed before any person has looked at it; the secret scan
  before a push is a safety net, not a guarantee.
- The checks of the wrapper files (`plugins/README.md`) catch mistakes in this repository's
  files; they do not show that a plugin someone installed is this project's.
- A task's issuer (when it is also the task's decider) may approve or reject its own account's
  work only from a browser session or through the MCP endpoint (`/mcp`); a runner program
  calling the plain `/v1/...` API is refused. This keeps runner programs out by default; it is
  not a boundary against someone who holds the account's token, since the MCP endpoint accepts
  that token too. Such a decision is recorded as `selfDecided` and earns no gravity for anyone
  (see `server/README.md`).
- On macOS with `token_store = "keychain"`, a program running as your user may be able to read
  the token from the secure store. The hook refuses the store's command-line tool (`security`)
  by name, but code that an allowed command runs (a build script) is not covered. A runner
  whose repository entries allow `commands` on code you do not trust is safer with the `file`
  token store: the credentials directory is in the sandbox's `denyRead`.

The software comes with no warranty; see [`LICENSE.md`](../LICENSE.md).

## Permissions

Each run gets a permission profile computed by the runner from the repository's entry above,
the worktree and fixed rules (nothing from a task or post goes in). It becomes a generated
`settings.json` (0600, beside the worktree, removed after the run) with: allow rules for the
worktree's files, the worker's MCP server and `Bash(<command>)`/`Bash(<command> *)` for each
listed command (never a bare `Bash`); deny rules for `WebFetch`, `WebSearch`, the worktree's
`.git`, every credential place (`~/.ssh`, `~/.aws`, `~/.config/gh`, `~/.gnupg`, `~/.netrc`,
`~/.docker`, `~/.kube`, `~/.npmrc`, `~/.claude`, the credentials directory, …), your checkout
and other tasks' directories; the sandbox on (`allowUnsandboxedCommands: false`,
`failIfUnavailable: true`, the same places in `denyRead`, `.git` in `denyWrite`, network
`allowedDomains` from `network` with `strictAllowlist`); and a `PreToolUse` hook running
`cosmea worker-hook`, which asks the runner over the worker socket and refuses when it cannot.

The runner switches off every git filter driver for its own commit, and does not serve a
repository whose committed `.gitattributes` use a configured filter (git-lfs): such a task
is released with `repository uses git filters (not supported yet)`.

A `commands` entry is refused when the settings are read if it is too broad: `*`, a shell or
interpreter (`sh`, `bash`, `python`, `node`, `env`, `xargs`, …), `git`, a tool without a
subcommand (`cargo`, `npm`), a subcommand that fetches code (`npm exec`, `cargo install`),
or anything with shell syntax. The hook refuses, without asking, everything on the
never-approvable list (pushes, recursive deletes outside the worktree, credentials, outside
services, `sudo`, payments, production tools), any `git`, shell syntax it cannot check
(`$`, backticks, `<`, background jobs, …), paths outside the worktree or into `.git`, and
commands not listed. Every refusal (tool, rule id, time, a short cleaned summary; never file
contents) is written to the task's attempt and shown in `GET …/tasks/{n}/attempts`, on the task
(`permissions`) and by the MCP `task_show`; allowed calls are counted. `cosmea runner status`
shows the profile and the refusals so far. A `work_dir` under `/tmp`, `/private/tmp`,
`/var/folders` or `$TMPDIR` is refused (the sandbox may write there, beside other worktrees).

The credentials rule also refuses the programs that reach a secure store (`security`, `pass`,
`op`, `secret-tool`, `keyring`, `kwallet-query`, `kwalletcli`, `gnome-keyring-daemon`, and the
D-Bus clients `dbus-send`, `gdbus`, `busctl`, `qdbus`) and `cosmea` itself, by bare name or by
path. Every worker gets `COSMEA_WORKER=1`, with which `cosmea` refuses this computer's sign-in,
and never the runner's D-Bus session, keyring, `COSMEA_TOKEN_STORE` or `COSMEA_CONFIG_DIR`
variables. On the host these are tripwires, not a wall: the worker runs as your user, so code
that an allowed command runs (a build script) can drop the variable or call the store itself. In
container mode (not usable yet, see "Security model and limits") there is no secure store and no
credentials folder inside the container.

## Workers

Off unless the settings say `workers = true` (and `pool_max >= 1`). Up to `pool_max` at once
per product.

    workers = true
    turn_timeout_secs = 1800                  # 60 s to 6 h; the worker is stopped after this
    work_dir = "/home/you/cosmea-work"        # optional; default $XDG_STATE_HOME/cosmea/work,
                                              # else ~/.local/state/cosmea/work; never inside
                                              # (or containing) the credentials directory
    commit_author_name = "Example Runner"     # optional, both or neither: who the runner's
    commit_author_email = "runner@example.com" # commits are by (default: the repository's user)
    commit_timeout_secs = 300                 # optional, 10-3600: the runner's commit step
    commit_max_mb = 2048                      # optional: most MiB of new and changed files
    max_tokens_per_task = 2000000             # optional: every kind of token
    max_cost_per_task = 5.0                   # optional: dollars, from [prices] below
    worker_idle_secs = 900                    # 30-86400: no output from the worker this long
    task_deadline_secs = 7200                 # optional, 60-604800, from the claim
    shutdown_timeout_secs = 30                # 1-600: how long a stop waits for releases
    [claude]
    command = "/usr/local/bin/claude"         # optional; default: `claude` from PATH
    model = "claude-example-1"                # optional; default: the program's own
    max_tokens_per_task = 1000000             # optional: limits for this product's tasks
    [prices."claude-example-1"]               # dollars per million tokens, per model
    input = 1.0
    output = 5.0
    cache_read = 0.1
    cache_write = 1.25

At start the runner runs `claude --version` and refuses a Claude Code older than 2.1.302. For a
task it would take it: claims it (keeps the lease epoch); creates a worktree of the local
repository on a new branch `agent/<team>-<n>-<short id>` under `work_dir` (your checkout and
branches are not touched); writes the worker's MCP configuration and rules beside it; starts

    claude -p --input-format stream-json --output-format stream-json --verbose
           --include-partial-messages --permission-mode dontAsk --setting-sources "" --strict-mcp-config
           --settings <generated settings.json> --mcp-config <file> --session-id <uuid>
           --append-system-prompt-file <rules> [--model …]

in the worktree with a short environment (PATH, HOME, USER, LANG, TMPDIR, … and the worker
socket; never the token; the worker key is in a 0600 file beside the worktree that the hook
and `cosmea worker-mcp --key-file` read); sends the brief (the task's title and body only as marked data); renews the
lease every 30 s from a separate task; and when the turn's `result` arrives reports the token
numbers on the attempt, **commits the agent's changes itself** (`git add -A`, hooks off,
`--no-verify`, the identity above, the agent's summary as the message; the agent never runs
git, and runs only the repository's listed commands, see Permissions), and submits (or marks done, for a task without
review) with the summary, the branch and the commit. For a `local` task the runner pushes
nothing; the worktree stays for the reviewer. For a `git` task (the `[[remote]]`
allowlist in the top-level README) the worktree comes from the runner's mirror of the remote
(`<runner folder>/cache/<hash>.git`, fetched at the task's base ref), and after the commit the
runner pushes exactly that `agent/…` branch to the allowlisted URL (no force, no tags, no
hooks) and reports `checkpoint` and `result` `{remote, branch, commit}` on the attempt. A
missing base ref releases with `base ref not found on the remote`, a refused or failed push with
`work could not be pushed` (the branch stays in the mirror). A `fork` task runs the same way, but
the runner pushes only to the `push_url` of its `[[remote]]` entry, never to the task's
repository; `checkpoint` and `result` name that address, and the task's own result carries it as
`remote` beside branch and commit (absent when nothing was committed).

A crash, a failed turn, the turn timeout (or the idle and deadline stops, and a crossed
budget: see Usage and budgets) or a runner shutdown kills the worker's process group
and releases the task, then posts a note on its thread with a fixed reason (`worker crashed`,
`worker timed out`, …; details only in the local log); that task is not taken again for 10
minutes. A repository with a branch named `agent` is reported once and not served until
restart. A lease the server says is lost (`lease_lost`) kills the worker at once and submits and
releases nothing; the worktree is kept and its path logged.

The worker talks to the board only through `cosmea worker-mcp` → the runner's worker socket
(`runner-<hash>.workers.sock`, 0600, in the 0700 credentials directory) with its one-time key.
Tools: `task_read` (its task through the server's `/mcp` envelopes, and its thread),
`post_note`, `ask_question` (posted; once the worker ends its turn the run waits, and the answer is written to the worker as its next message),
`checkpoint`, `submit`. No tool takes a team or task: the runner fixes them from the key. Per
run: at most 200 calls and 50 posts, about 1 call per second; the key ends with the run.
## Usage and budgets

Tokens are read from the worker's stream as it goes: every message's usage once (by message
id, the larger number of each kind), merged with the turn's `result` (the larger, never the
sum); the program's running totals are never added again and its own cost numbers are
ignored. A worker stopped before its result still has its numbers. Every attempt report
carries input, output, cache-read and cache-write tokens, the model with the most tokens and
`costUsdEstimate`, which **the runner computes from its price table**: `[prices."<model>"]`
entries in dollars per million tokens (a dated name, `<entry>-` and 8 digits like `-20260101`, takes its
entry's price; nothing else does). The built-in table is empty (no price is built in), so set the
prices you use; a model without a price makes the cost unknown (null), never a guess.

**`max_tokens_per_task` counts every kind of token, cache reads included**, so set it to the
real scale: a bare "say hi" turn of Claude Code 2.1.325 used about 39,500 tokens (almost all
cache write: the system prompt and tools), and a task with dozens of model calls reads over a
million tokens from cache. A limit of 100,000 stops almost any real task; prefer
`max_cost_per_task`, which weighs each kind by its price.

Limits per task: `max_tokens_per_task` and `max_cost_per_task` for the runner, the same under
`[claude]`, and the task's own budget when the board gives one (`budget.maxTokens`,
`budget.maxCostUsd`); the smallest wins. Crossing one mid-turn kills the worker's process
group, reports the usage, keeps the worktree and releases the task with `budget exceeded` and
a note saying which limit and the numbers. With a cost limit, **price every model the product can use**
(subagents may use others): with no price for the configured model its tasks are not started
(`no price for the model` in the log); an alias (`model = "opus"`) needs its own
`[prices.opus]` entry, which then also prices the full name the program reports for its main
loop; a model without a price that shows while a task runs stops it at once with
`no price for the model`. A worker that writes
nothing for `worker_idle_secs`, or a task past `task_deadline_secs` from its claim (one clock
with `turn_timeout_secs`), is stopped and released with `worker timed out` and a note.

`runner stop` (and SIGTERM, SIGINT) releases every running task, also one in its commit step,
waits at most `shutdown_timeout_secs`, and names in the log any task it could not release
then (its lease runs out on the server).

## Status

`cosmea runner status` prints the server, runner, following mode, the pool line, one block per
worker (state, task, branch, worktree, permissions, refusals, and `used so far`:
tokens by kind, cost, model calls, seconds, models and the limits) and `since start` (the
runner's totals). `--json` prints the status answer as one object with `running: true`; text
is cleaned of control characters. Keys (camelCase; new versions may add keys):

- `pid`, `server`, `runner`, `account`, `startedAt`, `mode`, `cursor`, `teams`,
  `wouldTake`, `lastChangeAt`, `presenceAt`;
- `notTaking` [{`task`, `reason`, `value`, `waitingOn`}]: the open tasks it does not take, by team
  and number (the first 500; `notTakingCount` is how many there are). `reason` is a fixed code
  (`type_not_served`, `waiting_on`, `not_own_task`, …; new versions may add codes). `value` is what
  it is about (the type, the product, the repository, …; cut at 80 characters) and `waitingOn` the
  numbers of the tasks it waits on (at most 20); each is absent when the reason has none. The text
  shows at most 20 tasks under `not taking:`;
- `pool` (null while workers are off): `min`, `max`, `idle`, `busy`, `suggestedMax`,
  `suggestion`, `limited` [{`product`, `until`, `untilUnix`}];
- `workers` [ ]: `id`, `state`, `task`, `since`, `product`, `branch`, `worktree`, `profile`,
  `refused`, `allowed`, and `usage` (null while idle: `tokens` {`input`, `output`,
  `cacheRead`, `cacheWrite`, `total`}, `models` [{`model`, `tokens`}], `costUsd` or null,
  `requests`, `durationSecs`, `maxTokens`, `maxCostUsd`) and `totals` (that slot since it
  opened, as below);
- `totals`: `tokens` (as above), `costUsd` (tasks of known cost), `costUnknownTasks`,
  `tasksDone`, `tasksReleased`, `tasksOther`;
- `clientVersion`: `state` (`ok` or `too_old`), `version` (the running runner's), and,
  null unless `too_old`, `minimum` (null also when the server named no readable version) and
  `since`.

## Run as a service

    cosmea runner service install [--server URL] [--config FILE] [--path-dir DIR]...
    cosmea runner service status [--server URL] [--config FILE] [--json]
    cosmea runner service uninstall [--server URL] [--config FILE]

`install` writes one unit for this user and this server and starts it: a launchd agent in
`~/Library/LaunchAgents` (macOS) or a systemd user unit in `~/.config/systemd/user` (Linux). It
then starts at every sign-in, and again after a failure (a clean `cosmea runner stop` is not
undone). Nothing is system-wide, root and `sudo` are refused, and only `cosmea init` also installs
it, after a yes.
Write the settings, sign in and try `cosmea runner run` first; stop that runner before
installing (one runner per server).

What the unit holds: the absolute path of this program, `runner run --server <origin>
--log-file <file>`, `--config <file>` when given, and exactly two variables:

- `PATH`: a service manager starts programs with a bare environment, so `install` looks up what
  the runner starts by name on your `PATH` now (`claude` or `[claude] command`, `git`, and
  `docker` and `ssh` when found) and writes their folders, then every `--path-dir`, then
  `/usr/bin` and `/bin`. It prints each folder and the result. Use `--path-dir` for programs your
  workers' commands need (like `~/.cargo/bin`, as an absolute path).
- `COSMEA_CONFIG_DIR`: the config folder in use at install, always written.

No token and no key is in it. Other variables of your shell (`XDG_STATE_HOME`,
`CLAUDE_CONFIG_DIR`, proxies, `SSH_AUTH_SOCK`, a model key named by a variable) are not passed
on: put `work_dir` and a key file in the settings instead.

`install` refuses a program, config folder, settings file, `PATH` folder, unit folder or log
folder that is relative or that another user could change: any folder on the way that belongs to somebody else or is
writable by its group or others. Homebrew on Apple silicon makes `/opt/homebrew/bin` writable by
the `admin` group: run `chmod go-w /opt/homebrew/bin` or install the program elsewhere.

The log is `~/.local/state/cosmea/log/runner-<hash>.log` (`$XDG_STATE_HOME/cosmea/log/…` when set at
install), mode 0600: at 10 MiB it becomes `….log.1` and a new one starts, so at most 20 MiB. An
error that ends the runner is its last line. `cosmea runner run --log-file FILE` does the same
without a service.

Run `install` again after moving or updating `cosmea`, `claude` or the settings file to another
path: it replaces the unit and restarts the runner. `status` says when that is needed.
`uninstall` stops the runner and removes the unit and its logs; it works after `cosmea logout`
with `--server`. It asks the service manager even when the unit file is gone, and removes nothing
when the service cannot be stopped. Without `--server`, `uninstall` and `status` fail when the
settings file does not load. `--json` keys: `installed`, `kind`, `server`, `unit`, `target` (null when not
installed: `binary`, `binaryExists`, `server`, `configDir`, `config`, `logFile`, `path`),
`upToDate`, `problem`, `manager` (`running`, `loaded`, `notLoaded`, `unknown`).

On Linux a user service runs while you are signed in; `loginctl enable-linger` keeps it running
after that (your choice, never done by cosmea).

## Checking the setup (`cosmea status` and `cosmea doctor`)

`cosmea status` prints this program's version, whether the running runner's server accepts it
(`accepted` or `refused: …`), and then the same text as `cosmea runner status`; `--json` is the
same as `cosmea runner status --json`. Without a runner it says so and exits with 0.

`cosmea doctor` looks at the setup and prints one line per check, with a `fix:` line under each
one that failed. It creates, changes and deletes nothing, and it prints no token, token prefix,
key, e-mail address or what a product says about its sign-in. It sends at most two requests, to
the configured server only: `GET /version` (without the token) and the `GET /v1/me` that
`cosmea whoami` sends. The server writes down that the token was used, as for any signed-in read.

| Check id | What it reads |
|---|---|
| `config_folder` | Owner and mode of the config folder, `credentials.toml` and `runner.toml` |
| `signed_in`, `token_place` | The sign-in chosen by `--server`, else by the settings, else the only one, and where its token is. The secure store is not asked by this check; `account` asks it when the token is there |
| `server`, `version` | `GET /version`: whether the server answers, and its minimum client version against this one |
| `account` | `GET /v1/me`: nickname, role and this computer's name |
| `settings` | Whether `runner.toml` (or the `--config` file) is valid. The default file may be absent; a file named with `--config` must exist |
| `runner` | The running runner's own answer: its version and whether the server accepts it |
| `product_claude`, `product_codex`, `product_gemini` | The program on `PATH`, `--version`, and the sign-in: `claude auth status`, the exit code of `codex login status`. Gemini CLI has no command for it, so its sign-in is not read |
| `accept` | What this computer would take from other accounts with the settings' `[accept]`: nothing with the default `scope = "own"`; with `scope = "any"`, what that needs (a model sign-in kind that is read and is not a personal subscription; never on Windows), the kind read from the same `claude auth status` run (only its word: `api_key`, `cloud`, `company` or `consumer`), and the runner's own verdict on it, as `cosmea status` shows it for a running runner. Always a note; with a settings file the runner would not start with it is skipped (the `settings` check fails) |
| `memory` | Free memory and processors, and the `pool_max` the runner would suggest |
| `container` | Only with `[isolation] mode = "container"`: whether the runtime answers `docker version` |
| `service` | The unit of `cosmea runner service` for this server, read as `cosmea runner service status` reads it. Not installed is a note and asks no service manager; an installed unit that `install` would now write differently (or refuse) fails |

**Products.** A product is started only when it is safe to: when `PATH` leads to it through a
relative or empty entry, or when the program, its folder or its `PATH` folder can be written by
every user or belongs to another user, the check fails and the product is not started. The same
rules hold for `[isolation] docker`, also when it is an absolute path. A product that is not
installed, not signed in or does not answer within 10 seconds a call is a note, not a failure.
It is started with the fixed arguments above, no input, and a small environment (no keys or
tokens of your shell).

**What it does not quote.** Of what a product, docker or the server says, only a version number
is shown (`version not read` when there is none). A server's error is shown as its HTTP status.
A settings file that cannot be used is reported with its path and, for a TOML error, the line
and column; `cosmea runner run --config FILE` shows the full message, which can quote values of
the file.

**`--json`** prints one object: `ok`, `server` (null when not known), `version` and `checks`, a
list in the order above of `id`, `state` (`ok`, `failed`, `note` or `skipped`), `required`,
`text` and `fix` (null unless failed).

**Exit code:** 0 when no required check failed, else 1. In a worker both commands are refused,
like `whoami`.

`tests/doctor.rs` checks these rules with fake products only.

## When the server needs a newer cosmea

A server can set a minimum client version (`min_client_version`). It refuses every request of
an older `cosmea`, and the command prints

    this server needs cosmea 0.5.0 or newer (this is cosmea 0.4.9): update cosmea, then run the command again

and exits with code 3 (1 is any other failure, 2 a usage error). Only the version number comes
from the server; it never sends an address or a command to run. Update cosmea the way you
installed it: cosmea never downloads or replaces itself.

A runner that is running when the server starts to refuse it keeps running, but:

- it takes no task, and its bundle relay pauses;
- its leases are no longer renewed, so a running worker is stopped after 60 s without a renewal
  and nothing more is written for its task; the server gives the task back when the lease ends;
- it sends one request after 5 s, then after 10 s, 20 s, … up to one a minute; everything else
  is refused on this computer;
- `cosmea runner status` shows a `refused:` line with the text above.

When the server allows this version again, the runner goes on by itself within about a minute.
After updating cosmea, restart the runner: the running one is still the old version.

## Build and test

    cargo build -p cosmea --locked
    cargo test -p cosmea --locked                      # unit tests; the login test skips
    BBARIT_TEST_PG_URL=postgres://postgres:change-me@127.0.0.1:5432/postgres \
    BBARIT_TEST_PG_REQUIRED=1 cargo test -p cosmea --locked

The `BBARIT_TEST_PG_*` names come from the shared board store crate (`store/`); these tests use
the same names. `tests/login.rs` serves a real Barycenter on a loopback port against PostgreSQL (a fresh schema
per test, left in the throwaway server), runs the real login with a stand-in for the person in
the browser (it approves through the server's pages over HTTP), then `whoami` and `logout`, and
checks the token is refused afterwards. `tests/runner.rs` runs the runner against a scripted
server on loopback (no database): listing, a stream event, `Last-Event-ID` resume, `reset`, a
silent stream, the poll fallback and a server that echoes the token. `tests/worker.rs` runs
the runner with workers against a real Barycenter and an in-process fake product (claim,
worktree, submit with tokens; crash; `lease_lost`; shutdown; the worker MCP tools staying on
their task; the child's environment); `tests/claude_child.rs` runs the Claude Code product
against a shell-script stand-in for `claude`. The real program runs only on request:

    COSMEA_REAL_CLAUDE=1 BBARIT_TEST_PG_URL=… BBARIT_TEST_PG_REQUIRED=1 \
      cargo test -p cosmea --test worker real_claude -- --ignored --nocapture

Dependencies are the ones the server already uses (one `Cargo.lock`): `reqwest` with rustls and
the system trust store (no OpenSSL), `tokio`, `clap`, `serde`, `toml`, `url`. The server's
container image does not build this crate (it copies only this manifest, which cargo needs to
read the workspace).
