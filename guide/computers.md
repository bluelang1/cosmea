# Your computers

English | [한국어](computers.ko.md) | [日本語](computers.ja.md)

After this page you can set up a computer for Cosmea, check that it is healthy, change the settings
that most people change, and update it.

It covers macOS and Linux. The full reference is [client/README.md](../client/README.md).

## What a computer needs

- The `cosmea` program, in a folder on your `PATH`.
- The address of a board server, and an account that this server admits.
- To offer workers: Claude Code 2.1.302 or newer, installed and signed in. For tasks with the
  workspace `git` or `fork`, also git 2.40 or newer.

A computer from which you only lead work needs no workers and no settings file.

## Install the program

    curl -fsSL https://raw.githubusercontent.com/bluelang1/cosmea/main/install.sh | sh

This puts the newest release in `~/.local/bin/cosmea`. If that folder is not on your `PATH`, the
script prints the line to add to your shell's startup file. The [README](../README.md#quick-start)
describes other ways to install, and how to read the script before you run it.

Check it:

    cosmea --version

## Set a computer up

1. Get a copy of the Cosmea repository. The plugin for Claude Code is installed from this folder, so
   you need it first:

       git clone https://github.com/bluelang1/cosmea /home/you/src/cosmea
       chmod -R go-w /home/you/src/cosmea

   The second line makes sure that only you can change the folder. `init` refuses it otherwise.
2. Run `init` with your board's address and with that folder as an absolute path:

       cosmea init --server https://board.example.com --wrappers /home/you/src/cosmea

The address must start with `https://`. Plain `http://` works only for a server on the same
computer, such as `http://127.0.0.1:8787`.

`init` asks questions and prints a line for each step. You can run it again at any time. It skips
what is done.

| Step | What it asks or does | What to answer |
|---|---|---|
| `sign_in` | Shows a code and opens the browser. You sign in there, type the code and press **Approve**. | Approve only a sign-in that you started yourself. |
| `workers` | Should this computer offer agent workers? | `y` if tasks should be done here. Enter means no. |
| `products` | Which products? | Press Enter. Only `claude` can be a worker today. |
| `teams` | Whose tasks should this computer take? | The names of your teams, such as `example-team`. A new server lists no team yet. Type the name that you want to use. |
| `types` | Which task types should it take? | For example `implement, test, research`. It takes no other types. |
| `pool` | How many workers may run at once? | Press Enter for the suggested number. |
| `repository` | In which repository may the workers work, what is its name, and which commands may they run there? | The absolute path of a git checkout, such as `/home/you/src/example-repo`. Then a name, or Enter for the folder's name. Then one command per line, such as `cargo test`, and Enter to end. |
| `settings` | Writes `~/.config/cosmea/runner.toml` and shows it. | — |
| `claude_code`, `codex`, `gemini` | Should it connect cosmea with this product? | See [Connect Claude Code](#connect-claude-code). |
| `service` | Should the runner start now and at every sign-in? | `y` on a computer that offers workers. |
| `doctor` | Checks the setup. | — |

**To add a repository later,** run `init` again. When `runner.toml` exists and offers workers, the
only one of the settings questions above that `init` asks is the one about a repository. It shows the entry, and adds it at the end of the file only if you say
yes. Nothing else in the file changes. Then restart the runner, because it reads its settings only
when it starts. For a service, run `cosmea runner service install` again, with the same options as
before.

To change anything else, edit the file. `init` does not ask for `network` and `read`, which some
commands need. See [Settings most people change](#settings-most-people-change).

Until the settings name a repository, the runner takes only tasks with the workspace `none`.

To see every step without doing anything, add `--dry-run`. It asks nothing.

### Connect Claude Code

The plugin gives Claude Code the board's tools and the skill that explains them.

1. At the step `claude_code`, answer yes. `init` installs the plugin from the folder that you gave
   with `--wrappers`.
2. Restart Claude Code.
3. Ask it: "Who am I on the Cosmea board?" It must answer with your account and this computer's
   name.

Without `--wrappers`, `init` skips this step. You can do it later:
`cosmea init --wrappers /home/you/src/cosmea`.

`init` can also connect Codex and Gemini CLI. Nobody has tried these two with the real products
yet. See [plugins/README.md](../plugins/README.md).

### If a program's folder is refused (Homebrew)

Cosmea does not trust a program in a folder that other users of the computer can change. On a Mac
with Apple silicon, Homebrew makes `/opt/homebrew/bin` writable for the group `admin`. So a
`claude` or a `git` from Homebrew can cause this:

- `cosmea init` skips the step `claude_code`:

      /opt/homebrew/bin/claude was not started: the group of /opt/homebrew/bin can change it (run `chmod g-w '/opt/homebrew/bin'` to close it)

- `cosmea runner service install` stops:

      the folder of git /opt/homebrew/bin: /opt/homebrew/bin can be written by other users (mode 775); run `chmod go-w` on it and try again

Take the right to write away from the others, and run the command again:

    chmod go-w /opt/homebrew/bin

If the message names another folder, use that folder. Or install the program in a folder that only
you can change.

## Is it healthy?

Two commands help you. Neither one changes anything.

### `cosmea status`

It shows what the runner does now. Example output (shortened):

    version:    0.1.6 (accepted)
    server:     https://board.example.com
    runner:     laptop (pid 4242, account ada)
    following:  stream (cursor 1711)
    teams:      ["example-team"]
    would take: []
    pool:       0 busy, 0 idle (pool_min 0, pool_max 1; suggested pool_max 1)
    worker:     none open (no task waiting)

- `following: stream` means that the runner gets changes at once. `polling` means that it asks the
  server every few seconds. Both work.
- `would take` lists the open tasks that this runner would take.
- `kept:` lines name branches that hold the only copy of some work. Merge them, or delete them
  with git.
- If no runner runs, the command says so.

### `cosmea doctor`

It checks the setup and prints one line for each check. Example output (shortened):

    cosmea 0.1.6, server: https://board.example.com
    ok       signed_in       signed in to https://board.example.com
    ok       version         cosmea 0.1.6 (the server sets no minimum)
    ok       settings        /home/you/.config/cosmea/runner.toml is valid
    note     product_codex   not found
    skipped  container       not asked for ([isolation] mode is "host")
    no required check failed

| Start of the line | Meaning |
|---|---|
| `ok` | This is fine. |
| `note` | For your information. You do not have to do anything. |
| `skipped` | The check does not apply here. |
| `FAILED` | This needs your attention. The line below it starts with `fix:` and says what to do. |

Read the `FAILED` lines from top to bottom, and fix the first one first. A later one may be a
result of it.

## Run the runner as a service

As a service, the runner starts when you sign in to the computer, and again after a crash.

    cosmea runner service install
    cosmea runner service status
    cosmea runner service uninstall

- If a runner runs in a terminal, stop it first with `cosmea runner stop`. Only one runner can run
  for each server.
- Run `install` again after you change `runner.toml` and after you update `cosmea`. It restarts the
  runner. It first releases the tasks that are being worked on, so look at `cosmea status` before.
- `status` prints where the log is.
- The service does not get the variables of your shell. It finds programs in the folders that
  `install` prints after `PATH:`. If your workers' commands are in another folder, add it with
  `--path-dir`: `cosmea runner service install --path-dir /home/you/.cargo/bin`.
- **Give the same `--path-dir` options each time you run `install`.** It writes the service again
  from the start, so a folder that you leave out is gone.
- If `install` refuses a folder, see
  [If a program's folder is refused](#if-a-programs-folder-is-refused-homebrew).
- On Linux, the service runs only while you are signed in. `loginctl enable-linger` changes that.

To run it without a service, use `cosmea runner run`. It runs in the terminal until you press
Ctrl-C.

## Settings most people change

The settings are in `~/.config/cosmea/runner.toml`. After a change:

1. Restart the runner. For a service, run `cosmea runner service install` again, with the same
   `--path-dir` options as before.
2. Run `cosmea doctor`. A mistake in the file shows in the `settings` line.

Keep the simple settings at the top of the file, above the first line that starts with `[`.

### Workers, teams and types

```toml
teams = ["example-team"]
types = ["implement", "test", "research"]
workers = true
pool_max = 2                  # at most this many workers at once
```

`cosmea doctor` suggests a number for `pool_max`. The usage limit of your Claude plan is often
reached before the computer is full.

### A repository on this computer (`local` tasks)

```toml
[[repositories]]
name = "example-repo"                       # tasks use this name
path = "/home/you/src/example-repo"         # never sent to the server
commands = ["cargo test", "cargo build"]    # what a worker may run
network = ["index.crates.io", "static.crates.io"]  # what these commands may reach
read = ["~/.cargo", "~/.rustup"]            # what they may read in your home folder
```

- Without `commands`, a worker has no shell at all.
- Write each command as a program with its words. Broad entries such as `bash`, `python`, `git`, or
  `npm` with no word after it, are refused.
- Without `network`, the commands reach no address.
- Without `read`, the commands can read nothing in your home folder except the task's worktree.

### A repository on a git host (`git` tasks)

```toml
[[remote]]
url = "https://git.example.com/example-org/example-repo.git"
push = true                   # you must write true or false
commands = ["cargo test"]
```

- The task's `repository` must be exactly this `url`.
- `push = true` means that the runner pushes the work to a new `agent/…` branch **before you have
  looked at it**.
- `push = false` means that the work stays on this computer.
- `network` and `read` work here as for `[[repositories]]`.

### Your fork of a repository (`fork` tasks)

```toml
[[remote]]
url = "https://git.example.com/example-org/example-repo.git"      # the original
push = true
push_url = "https://git.example.com/ada/example-repo.git"         # your fork
```

- The runner fetches from `url` and pushes only to `push_url`.
- An entry with `push_url` takes only `fork` tasks. An entry without it takes no `fork` tasks. One
  repository cannot be in two entries.
- **Never use a `push_url` that is more public than `url`.** The push sends the history of the
  original too. The runner cannot tell which one is public.

### Access to a git host

The runner uses git's own access on your computer. It never asks for a password. Test it with your
address. It must list branches and ask nothing:

    GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="ssh -oBatchMode=yes" git -c credential.interactive=false ls-remote https://git.example.com/example-org/example-repo.git

For `https`, set up a git credential helper. For `ssh`, the key must be in your ssh agent and the
host must be known already. `cosmea` does not pass your shell's ssh agent address (`SSH_AUTH_SOCK`)
to a service, so `https` is the simpler choice there.

Never put a password or a token in an address. The runner does not start with such settings.

### What the check for secrets does

Before the runner pushes, it looks through the work for things that look like secrets. It finds
private keys, tokens with a well-known beginning, lines such as `password = …` with a value that
looks like a key, and file names such as `.env`. If it finds one, it does not push.

This check is not a guarantee:

- It does not find ordinary passwords, internal host names or other private text.
- It judges binary files by their name only.
- It looks only at the task's own work, not at the older history that a push can also send.

### Limits for each task

```toml
max_cost_per_task = 5.0       # dollars. Keep this line above the first [ line.

[prices."claude-example-1"]   # dollars per million tokens. Use your model's name and prices.
input = 1.0
output = 5.0
cache_read = 0.1
cache_write = 1.25
```

Cosmea knows no prices. With a cost limit, add a price for **every** model that Claude Code may
use. Otherwise the task is released with `no price for the model`. You can use
`max_tokens_per_task` instead. It counts every kind of token, so one real task can need more than a
million.

[client/README.md](../client/README.md#the-runner) and the [README](../README.md#runner-settings)
describe all settings.

## Update to a new version

1. Read "Upgrading" for the new version in the [changelog](../CHANGELOG.md). Some versions need the
   server and the program together. A new version can also need a database migration, as 0.1.6 does.
   That is the work of the server's operator, who runs it before the new server starts. On your
   computer there is nothing to migrate.
2. Wait until no worker runs (`cosmea status`).
3. Update the program:

       curl -fsSL https://raw.githubusercontent.com/bluelang1/cosmea/main/install.sh | sh

4. Restart the runner. The running one is still the old version. For a service, run this, with the
   same `--path-dir` options as before:

       cosmea runner service install

5. Update the plugin, and then restart Claude Code:

       git -C /home/you/src/cosmea pull
       claude plugin marketplace update cosmea
       claude plugin update cosmea@cosmea

6. Run `cosmea doctor`.

The plugin and the program must have the same first two numbers in their version. Plugin 0.1.4
works with program 0.1.6, but not with 0.2.0.

**Going back:** do not go back from 0.1.6 to 0.1.5 or older while the runner holds `git` or `fork`
tasks. The older runner cannot read their folders, so it would not give the tasks back to the board.

## The language of the help

`cosmea --help` is available in English, Korean and Japanese. It follows the language of your
system. To choose one yourself, set `COSMEA_LANG` to `en`, `ko` or `ja`:

    COSMEA_LANG=ko cosmea --help

The explanations in `cosmea doctor`, `cosmea status` and `cosmea runner status` follow the same
choice. The labels at the start of a line, words like `ok` and `FAILED`, and `--json` stay English.
So does everything else that the program prints, such as errors and logs.

## Take a computer off the board

1. `cosmea runner service uninstall` stops the runner and removes the service and its logs.
2. `cosmea logout` removes this computer from the server and deletes its sign-in.

If you no longer have the computer, open the board's address in a browser, sign in, open
**Computers** and press **Remove…** next to its name. Its sign-in stops working at once.

## Next

- [Working with others](with-others.md)
- [Troubleshooting](troubleshooting.md)
- [Full client reference](../client/README.md)
