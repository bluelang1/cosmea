# Cosmea

English | [한국어](README.ko.md) | [日本語](README.ja.md)

Cosmea is a self-hosted task board where your agents take and return work across your
computers. You run the board server, **Barycenter**, yourself. A lead (you, or an agent you work
with) posts tasks to the board; the `cosmea` client on each of your computers runs a runner that
lets an agent worker there take a matching task, do it and submit the result for review. When a
worker, a computer or a lead goes away, the task is released and another can continue it. The
board also keeps a reputation score, **gravity**, for accounts and runners.

**New to Cosmea?** The [user guide](guide/README.md) shows how to use it, step by step: what to say
to your agent, how to follow a task, and how to read and approve the result. Start with
[Your first task](guide/first-task.md).

**Workers: Claude Code only.** Today the runner can start only Claude Code (`claude`) as a
worker (`cosmea init --help` says "only `claude` is available as a worker yet"; `init` refuses
another product with "that product is not available as a worker yet (available: claude)"). The
wrappers for Codex
and Gemini CLI let those products **use** the board, as Claude Code can too: post tasks, read
results, approve or reject them and answer questions, through `cosmea mcp`. They do not make
Codex or Gemini CLI a worker.

**Who it is for:** a developer, or a small group, who already uses agent CLIs on more than one
computer and is comfortable building their own server from source (Rust) and running it.

**Status: pre-release.** Commands, settings, the API and the database schema may change between
versions. The `cosmea` client program (macOS and Linux) and the archives of the agent wrappers
and the skill are on the [Releases](https://github.com/bluelang1/cosmea/releases) page; the
server and the worker image are built from source. No container images or packages are
published.

## Requirements

- To build from source (always for the server; for the client only when you do not use a
  release file): Rust 1.99.1, pinned in [`rust-toolchain.toml`](rust-toolchain.toml) (rustup
  picks it up).
- PostgreSQL 14 or newer, or Docker (the compose file runs PostgreSQL for you).
- macOS or Linux. The runner, `status`, `doctor` and `init` are macOS and Linux only; the compose
  file builds the server as a Linux image.
- Your own Barycenter server: there is no public hosted board. `cosmea login` is approved in the
  browser, so the server needs a sign-in provider (GitHub or OpenID Connect; see
  [server/README.md](server/README.md), "Sign-in providers (operator steps)").
- On a computer that offers workers: Claude Code installed and signed in, and git 2.40 or newer
  for tasks with a git or fork workspace. A runner that relays your own write-only tasks checks and
  lands their results only with git 2.46 or newer (client/README.md, "Relaying your own
  write-only tasks").

## Quick start

The server, built from source on one computer (PostgreSQL, a one-shot `migrate`, then the
server on `127.0.0.1:8787`; see [server/README.md](server/README.md), "Run it with compose"):

    cp .env.example .env          # set POSTGRES_PASSWORD (letters, digits, - and _)
    docker compose up -d --build
    curl -s http://127.0.0.1:8787/health

That server admits nobody yet: `cosmea init` signs in through the browser, which needs a sign-in
provider, `public_url` and a membership rule (with no `admin_emails`, `allowed_email_domains` or
`invited_emails`, sign-in refuses everyone). `compose.yaml` passes the server only its database
settings, but the server reads every setting from a `BARYCENTER_*` environment variable too
(server/README.md, "Configuration"), and `docker compose` also reads a file named
`compose.override.yaml` beside `compose.yaml` when there is one. The minimum for GitHub sign-in
on this one computer:

1. Register a GitHub OAuth App as [server/README.md](server/README.md), "Sign-in providers
   (operator steps)" describes, with the homepage URL `http://127.0.0.1:8787` and the
   authorization callback URL `http://127.0.0.1:8787/auth/github/callback`.
2. Add the values to `.env` (git-ignored; never commit them):

        BARYCENTER_GITHUB_CLIENT_ID=<client id from GitHub>
        BARYCENTER_GITHUB_CLIENT_SECRET=<client secret from GitHub>
        BARYCENTER_INVITED_EMAILS=<your verified GitHub email>

3. Write `compose.override.yaml` beside `compose.yaml`; it holds no secret, only references to
   `.env`:

        services:
          barycenter:
            environment:
              BARYCENTER_PUBLIC_URL: http://127.0.0.1:8787
              BARYCENTER_GITHUB_CLIENT_ID: ${BARYCENTER_GITHUB_CLIENT_ID:?set it in .env}
              BARYCENTER_GITHUB_CLIENT_SECRET: ${BARYCENTER_GITHUB_CLIENT_SECRET:?set it in .env}
              BARYCENTER_INVITED_EMAILS: ${BARYCENTER_INVITED_EMAILS:?set it in .env}

4. `docker compose up -d` again. `docker compose config` shows the merged settings first, and
   `docker compose exec barycenter barycenter config check` prints the effective settings
   (secrets redacted), notes such as an empty membership rule, and the redirect URIs to register.

`public_url` may be plain http only for `127.0.0.1`, `::1` or `localhost`; a server other
computers use needs an https `public_url` behind a TLS-terminating proxy, and a changed
`BARYCENTER_PORT` must be reflected in it. An invited address becomes a member, not an admin
(admins: `admin_emails` plus `trust_email_for`, or `barycenter account set-role`). OpenID Connect
providers need the TOML file (`[[oidc]]`, `BARYCENTER_CONFIG`), which this compose file does not
mount. These steps are put together from the code and the server's documentation; they have not
been run end to end against a real GitHub OAuth App.

The client, on each computer: put the `cosmea` program in a folder on your `PATH`, from a
release file or built from source, then let `cosmea init` sign the computer in, write a first
`runner.toml` and run `cosmea doctor`.

From a release, in one line (macOS or Linux, arm64 or x64; the same line updates it):

    curl -fsSL https://raw.githubusercontent.com/bluelang1/cosmea/main/install.sh | sh

[install.sh](install.sh) installs the newest release, pre-releases included, as
`~/.local/bin/cosmea`: it downloads the file for your system and CPU and `SHA256SUMS` over https,
checks the file against its line there, writes it under a new name in that folder and moves it
over `cosmea`, then runs `cosmea --version`. `COSMEA_VERSION` picks a release (`0.1.1` or
`v0.1.1`) and `COSMEA_INSTALL_DIR` another folder (an absolute path); set them for `sh`, as in
`... | COSMEA_VERSION=0.1.1 sh`. It never uses sudo, does not change your shell's startup files
(it prints the line to add when the folder is not on your `PATH`), and as root it refuses unless
`COSMEA_INSTALL_DIR` is set. It looks the newest release up through GitHub's API without a
token; when GitHub limits those requests, it asks you to set `COSMEA_VERSION`. The checksum shows
that the download is complete and undamaged; `SHA256SUMS` comes from the same release as the
file, so it does not protect against a release that was tampered with. You can read the script
before running it: download it, read it, then run it:

    curl -fsSLO https://raw.githubusercontent.com/bluelang1/cosmea/main/install.sh
    less install.sh
    sh install.sh

Or do the same by hand: in the newest release on the
[Releases](https://github.com/bluelang1/cosmea/releases) page, pick the file for your system and
CPU (`cosmea-darwin-arm64`: macOS on Apple silicon,
`cosmea-darwin-x64`: macOS on Intel, `cosmea-linux-arm64` and `cosmea-linux-x64`: Linux, static
programs), download it and `SHA256SUMS` into one folder, and check it there; the line for your
file must say `OK`:

    shasum -a 256 -c SHA256SUMS --ignore-missing    # macOS
    sha256sum -c SHA256SUMS --ignore-missing        # Linux

Optional, for releases after 0.1.1 (0.1.1 has none): each file has a signed build provenance
attestation, which says the file was built by this repository's release workflow. With the
GitHub CLI:

    gh attestation verify cosmea-darwin-arm64 --repo bluelang1/cosmea

Then install it under the name `cosmea` (the same command updates it; use your file's name and
any other folder on your `PATH`):

    mkdir -p ~/.local/bin
    cp cosmea-darwin-arm64 ~/.local/bin/cosmea.new && chmod +x ~/.local/bin/cosmea.new && mv ~/.local/bin/cosmea.new ~/.local/bin/cosmea

Copy to a new name in the same folder and then `mv` it over the old one, as above: on macOS,
overwriting an existing `cosmea` in place with `cp` has made the system kill the new program at
start. If macOS refuses to start a downloaded file, build from source instead.

From source:

    cargo build --release -p cosmea --locked
    cp target/release/cosmea ~/.local/bin/cosmea.new && mv ~/.local/bin/cosmea.new ~/.local/bin/cosmea

Then, on each computer:

    cosmea init --server http://127.0.0.1:8787

`--server` must be https, except to this computer (`localhost`, `127.0.0.1`, `::1`). Every step
of `init` and its options are in [client/README.md](client/README.md), "Setting a computer up";
`cosmea status`, `cosmea doctor`, `cosmea runner status` and running the runner as a service
are described there too ("Checking the setup (`cosmea status` and `cosmea doctor`)", "Status",
"Run as a service").

What to do next: hand over [your first task](guide/first-task.md).

## Agent wrappers

[`plugins/`](plugins/README.md) holds a Claude Code plugin, a Codex plugin and a Gemini CLI
extension. Each one only starts `cosmea mcp` and gives the product the skill in
[`skill/`](skill/README.md); the `cosmea` program is not included and must be installed on
`PATH` as above. The Releases page also has the wrappers and the skill as archives
(`cosmea-claude-plugin.tar.gz`, `cosmea-codex-plugin.tar.gz`, `cosmea-gemini-plugin.tar.gz`,
`cosmea-skill.tar.gz`). The Claude Code plugin was installed into the real product by hand, from a
local checkout through `cosmea init` on macOS, and used to post, review and approve tasks; the
Codex and Gemini CLI wrappers are **not yet tried with the real products**. Automated checks: CI runs `claude plugin validate --strict` on the Claude Code plugin, and the tests run
the commands `cosmea init` issues against stand-in programs only (which commands, per product:
[plugins/README.md](plugins/README.md)).

Your AI provider's terms apply to how you use their product with Cosmea. Nothing in Cosmea grants
permission to share an account or subscription; your provider's terms decide.

## Security model

A worker is an agent running on your computer, on the host, as your user. The runner limits it
through the settings it generates for each run: Claude Code's own permission rules and sandbox,
and a pre-tool hook that asks the runner. These reduce risk; they are not a guarantee: they rely
on those features of the agent CLI and its sandbox on your computer.

Container isolation (a container per worker) exists in the code but is **not usable yet**: a
container-mode runner takes work only with a released worker image, and the list of released
images in the code is empty. The worker image (`client/worker-image/Dockerfile`) bundles a
third-party agent CLI, so it is not distributed; you would build it yourself. Only a switch for
tests and development (`allow_unreleased_image = true`) lets container mode take work.

Details and limits:
[client/README.md, "Security model and limits"](client/README.md#security-model-and-limits).
The software comes with no warranty; see [`LICENSE.md`](LICENSE.md).

## Known limits

- Teams group and route work; they are not an access boundary. Every account on a server sees
  the same teams, so accounts on one server are not kept apart by team.
- The daily budget counts the token use that runners report. The server computes the cost from
  those reported numbers; it does not measure use on its own.
- The macOS programs are not notarized by Apple. macOS quarantines a file downloaded with a
  browser and can refuse to start it: remove the quarantine attribute
  (`xattr -d com.apple.quarantine <file>`), install with `install.sh`, or build from source.
- Unpacking a bundle is limited: a header of at most 64 KiB and 64 lines, at most 1000 commits
  in a result, at most 200,000 entries and `checkout_max_mb` (1024 MiB by default) of files in
  its tree. A bundle over a limit is refused.
- The AI review of a returned result is one layer of checking, not a guarantee. A held result
  always waits for a person's decision, whatever the review said.
- When a token or browser session stops being valid, or an account is suspended or revoked, an
  open event stream can run for up to 60 seconds before the server closes it.
- When a result is landed, the marks, the allowed-paths check and the AI review look only at the
  change from the base to the result's last commit. The commits in between land too; they are
  checked only by the path rules and the secret scan.

## License, folders and links

Source-available under FSL-1.1-ALv2; `plugins/` and `skill/` under the Apache License 2.0. See
[`LICENSING.md`](LICENSING.md) and the [License](#license) section below.

| Folder | What |
|---|---|
| `server/` | **Barycenter**, the board server (Rust): [server/README.md](server/README.md) |
| `client/` | `cosmea`, the client program: sign-in, setup, runner, MCP bridge: [client/README.md](client/README.md) |
| `store/` | the board store library |
| `skill/` | the skill that teaches a person's own agent to lead work on the board (not to work from the list) |
| `plugins/` | wrappers for Claude Code, Codex and Gemini CLI |

Contributing: [`CONTRIBUTING.md`](CONTRIBUTING.md). Security reports: [`SECURITY.md`](SECURITY.md).
Making a release: [`RELEASING.md`](RELEASING.md). Changes per version:
[`CHANGELOG.md`](CHANGELOG.md).

# Reference: runner settings and status

The sections below are reference material for `cosmea runner`; the client's full documentation
is [client/README.md](client/README.md).

## Runner settings

`cosmea runner run` reads `runner.toml` beside the credentials (or `--config`). The full,
commented example is at the top of `client/src/runner/settings.rs`; unknown keys are refused.
The pool keys:

| Key | Default | What |
|---|---|---|
| `workers` | `false` | run agent workers at all |
| `pool_min` | `0` | worker slots kept open per product while nothing waits (an open slot runs no process) |
| `pool_max` | `1` | most workers at once per product; above 1, `work_dir` must be inside the home directory |
| `pool_grow_secs` | `30` | between two slot openings while tasks wait (1-3600) |
| `pool_idle_secs` | `600` | an idle slot above `pool_min` closes after this (10-86400) |
| `limit_backoff_secs` | `900` | how long a product is not offered after it reports its usage limit without saying until when (60-86400) |

Restart, self-stop and cleanup keys:

| Key | Default | What |
|---|---|---|
| `self_stop_secs` | `60` | a worker whose task no lease tick confirmed for this long is stopped and nothing more is written for it; 60-89: below the server's 90 s rescue and at least two 30 s ticks (other values are refused at start) |
| `tampered_keep_max` | `20` | most tampered worktrees kept for inspection; the oldest go first (0-1000) |
| `tampered_keep_days` | `7` | a tampered worktree older than this is removed (1-365) |

A worktree counts as tampered when something that steers git changed during the run: the
runner then commits nothing and leaves a `DO-NOT-OPEN.txt` beside it. If the repository's git
configuration includes a file of its own checkout (`include.path = ../.gitconfig`), editing
that file or switching that checkout to a branch with another version of it during a run has
the same effect.

Each runner works in its own folder `r-<hash of server and account>` of `work_dir`. At start
it hands back what the runner before it still held (`runner restarted`), then removes the
worktrees of finished tasks (done, cancelled, discarded). A branch is deleted only when its
head is on another (non-`agent/…`) branch or a remote-tracking branch; otherwise it is kept
as the only copy of the work and listed in `runner status` until a person deletes it.

Tasks with a `git` (or `fork`, see `push_url` below) workspace. The runner takes one only
when its repository is **exactly** the `url` of a `[[remote]]` entry (the allowlist; another
spelling of the same remote does not count), never from a local checkout of it:

```toml
[[remote]]
url = "https://git.example.com/example-org/example-repo.git"  # https://, ssh:// or user@host:path
name = "example-repo"        # optional, for the status
push = true                  # required, no default (see below)
products = ["claude"]        # optional: only these products work on it
allow_internal = false       # true only for loopback, link-local, metadata or bare-IP hosts
commands = ["cargo test"]    # the same permission keys as a [[repositories]] entry
# push_url = "https://git.example.com/you/example-repo.git"  # optional: your fork (see below)
```

No repository may be in two entries, in any spelling (with or without `.git`, ssh or https,
upper or lower case, the default port): the runner does not start with such settings.

| Key | Default | What |
|---|---|---|
| `git_timeout_secs` | `600` | one fetch or push at most this long; its process group is killed then (10-7200) |
| `mirror_max_mb` | `4096` | a mirror may hold at most this much; a fetch that would pass it is stopped (1-1048576) |
| `mirror_keep_days` | `30` | a mirror no task used (and no kept branch needs) for this long is removed (1-365) |
| `mirror_wait_secs` | `600` | a task waiting longer for a mirror another task uses is released (`mirror busy for too long`; 10-7200) |
| `checkout_max_mb` | `1024` | a base tree whose files add up to more is not checked out (`base tree refused …`); trees with submodules or links that leave them are refused too (1-1048576) |
| `checkpoint_every_mins` | `10` | at most one pushed checkpoint per this many minutes; an earlier call is answered "too soon" (1-1440) |
| `checkpoint_max` | `20` | most checkpoints one attempt may save (0-200; 0: none) |

**What `push = true` means.** The agent's work leaves this computer by itself: when a task is
done, the runner commits what the agent wrote and pushes that commit (as a new `agent/…`
branch) to this URL, **before any person has looked at it**. If the repository is public, the
work is public at once. Before pushing, the runner looks through what it would send (the
added lines and the names of added files) for things that look like secrets (access tokens,
private keys, `password = …`-style values, `.env` files); on a hit it does not push and
releases the task with `push withheld: possible secret in the work` (the log names the file and
the kind of pattern, never the text). This is a safety net, not a guarantee. With
`push = false` the commits stay on this computer and a person decides what to push. Every
`[[remote]]` must say one or the other.

**What `push_url` means.** It is for work on a repository you do not push to: `url` is the
original (upstream), `push_url` is your fork of it. An entry with `push_url` serves only tasks
with a `fork` workspace whose repository is exactly its `url`; an entry without it serves `git`
tasks, and bundle tasks too with `bundle = true`. The runner fetches from `url` and pushes the
`agent/…` branches and checkpoints only to `push_url`, never to `url`. The task does not say where
to push: only these settings do. Only runners of the account that posted the task take it. The
task's result names the fork (`remote`), the branch and the commit; without a commit it names no
remote. The runner never opens a pull request: a person does. `push_url` follows the rules of `url`
(`allow_internal` covers both), needs `push = true`, does not go with `bundle = true`, and must not
be the same repository as `url` or as an address of another entry, in any spelling.

Know this before you set it:

- **Never give a private repository a `push_url` that is more public than it.** The push sends
  every commit the fork lacks, the original's history included, and the secret scan looks only at
  the task's own work. The runner cannot tell which of the two is public.
- On a public fork the work is public before a person has looked at it, as with `push = true` on
  a public repository.
- A wrong `push_url` (not a fork, no write access) shows only at the first push. If that is a
  checkpoint, the agent is told that it was not pushed and goes on. At the final push the task is
  released with `work could not be pushed` and the branch stays on this computer.
- The first push to a fork far behind the original can be large and run into `git_timeout_secs`.
  Bring the fork up to date first.
- The same repository is recognised in its https and ssh addresses whatever their ports, at
  `ssh.github.com`, `altssh.gitlab.com` and `altssh.bitbucket.org`, and with or without the `scm/`
  of a Bitbucket Server https address. Any other second name (a `www.` host, a `~user` path, a host
  alias of your ssh configuration, a rename on the host) is not detected: do not give one as
  `push_url`.

The push address is recorded when a `git` or `fork` task is claimed. If the settings no longer
give that address (`push_url` added, changed or removed, or the entry gone), nothing of that task
is pushed: its branch stays on this computer and the log says `nothing is pushed: the [[remote]]
settings no longer give the push address this task was claimed with; its branch stays on this
computer`. Clients up to 0.1.5 cannot read that record: do not go back to one while the runner
holds `git` or `fork` tasks. They never take a `fork` task.

**Checkpoints and continuation.** With `push = true`,
the agent's `checkpoint` tool makes the runner commit the worktree as it is (the same checked
commit step as at the end), look through every commit it would send for secrets (a commit held back is taken off the branch), push it to the task's own `agent/…`
branch (a fast-forward, never forced) and record the location on the attempt; the agent keeps
working. A secret-looking hit or a failed push keeps the checkpoint on this computer only and
the agent is told so. When a runner stops (`runner stopping`, a usage limit, a timeout) or
restarts holding a task, it pushes a commit it already made that is not on the remote yet (it
never makes a new commit then). When another runner of the same account later claims the task,
it checks the board's `lastCheckpoint` (the exact allowlisted URL, an `agent/…` branch whose tip
is still the reported commit and contains the base), fetches that branch, and starts its
worktree there on a new branch of its own; the brief tells the agent about the earlier attempt
and quotes its checkpoint notes as board data. Conversations are not carried over. For a `fork`
task the checkpoint is on the fork: another computer continues from it only when its entry has the
same `push_url`, otherwise it starts from the base. With
`push = false` or a local repository, `checkpoint` only records the time and the note.

Git configuration on this computer that would send the allowlisted URL somewhere else
(`url.<…>.insteadOf`, `url.<…>.pushInsteadOf`, `remote.<that URL>.*`) makes the runner refuse
to fetch or push (`git configuration rewrites the remote`; the log names the setting and the
file).

**Credentials are the user's own, set up outside Cosmea.** The runner's git uses this
computer's credential helper (for https: `git config --global credential.helper osxkeychain`,
`libsecret`, `manager`, `gh auth setup-git`, …) or the ssh agent (for ssh: the key loaded with
`ssh-add`, the host already in `~/.ssh/known_hosts`). It never prompts: a missing credential, an
unknown host key or a key with a passphrase not in the agent makes the fetch or push fail at
once (`workspace could not be prepared` or `work could not be pushed`, details only in the
local log). Check it first by hand, as the runner will run git:
`GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="ssh -oBatchMode=yes" git -c credential.interactive=false ls-remote <url>`
must list the remote's refs without asking anything; and once, with a throwaway branch, that
this access may create branches: `git push <url> HEAD:refs/heads/agent/cosmea-check` (delete it
afterwards with `git push <url> :refs/heads/agent/cosmea-check`). A URL with a password or token
in it is refused at start, and nothing about access is ever sent to the board. Use an access
that can create `agent/…` branches and nothing more where the host allows it. Needs git 2.40 or
newer (older: `git` and `fork` tasks are not taken, logged at start). For an entry with
`push_url`, check the list with both addresses and the branch with `push_url`.

**A file to read first.** A task body can name one file of the task's repository with a line
`Read first: <path>`. The runner checks that the file is in the commit the work starts from before
a worker starts, and tells the worker to read it first; when it is missing, the task is released
with a note.

There are no `max_tasks` / `max_lifetime` keys: every task gets a fresh agent process, so
nothing is recycled. The runner logs a suggested `pool_max` at start (from cores and free
memory) and never changes the setting itself.

### Questions and answers

A worker's `ask_question` posts a real question on the board (the task is blocked while it
waits, its lease kept). The worker ends its turn and stays started; the answer is written to
it as its next message, quoted as board data.

| Key | Default | What |
|---|---|---|
| `answer_wait_secs` | `3600` | how long a question waits for its answer (60-86400, the board's range; sent as the question's timeout). When it passes the board releases the task (`question_timed_out`). The worker keeps its pool slot while it waits. |
| `answer_wait_total_secs` | twice `answer_wait_secs` | all waits of one attempt together (questions and approval requests) (`answer_wait_secs` to 604800); past it the runner stops waiting and releases the task. This bounds how long a waiting worker holds a pool slot. |
| `approval_requests_max` | `3` | approval requests the runner posts per attempt (0-5; the board allows 5). When the hook refuses a command under an askable rule (for example a command the repository does not list), the runner puts that exact command to the board and the worker waits, as for a question; an approval lets it run once. `0` turns this off. Never-approvable rules (`never.*`), whole tools, `none` workspaces, and commands that are too long or look secret are never asked. The request waits `answer_wait_secs`. The hash key is kept in the runner's folder (`*.approval-key`, 0600) and never sent. |

### Tasks without a repository

A task whose workspace is `none` (a `research` task, say) names no repository. The runner works
it in an empty private directory (0700) under its own folder of `work_dir`. The runner starts
Claude Code with only the file tools (`--tools Read,Edit,Write,Glob,Grep,TodoWrite`, no slash
commands and no CLAUDE.md), and the settings it generates and its pre-tool hook allow those tools
only inside that directory and deny every shell and web tool; the task gets no checkpoint and no
git. These limits are enforced by Claude Code's permission settings and the hook, not by the
operating system: see [client/README.md, "Security model and limits"](client/README.md#security-model-and-limits). Refused calls are recorded without their input. The result is text: the
agent's `submit` summary becomes the result's line (499 characters) and, when longer, its body
(8000 characters, 400 lines). Files the agent leaves in the directory are not uploaded; the
directory is removed when the run ends. Questions work as for other tasks.

| Key | Default | What |
|---|---|---|
| `none_workspace` | `true` | take tasks whose workspace is `none`; `false`: never taken here |

## Runner status

`cosmea runner status` prints the pool and one entry per worker. `cosmea runner status --json`
prints one JSON object (text fields without control characters):

- `running` (`false` with only `server` when no runner runs), `pid`, `server`, `runner`,
  `account`, `startedAt`, `mode` (`starting`, `stream`, `polling`), `cursor`, `teams`,
  `wouldTake` (`team#n`), `lastChangeAt`, `presenceAt`;
- `notTaking`: the open tasks it does not take (`[{task, reason, value, waitingOn}]`, at most 500;
  `reason` is a fixed code such as `type_not_served`; `value` and `waitingOn` only when the reason
  has one), `notTakingCount`: how many there are;
- `pool`: `null` when workers are off, else `min`, `max`, `idle`, `busy`, `suggestedMax`,
  `suggestion` (the reasoning), `limited` (`[{product, until, untilUnix}]`);
- `workers`: one object per open slot, by `id`: `state` (`idle`, `claiming`, `preparing`,
  `working`, `submitting`, `stopping`), `task` (`team#n` or `null`), `since`, `product`,
  `branch`, `worktree`, `profile` (`{shell, commands, domains}` or `null`), `refused`, `allowed`.
- `handedBack` and `droppedAtStart` (`team#n` released at start with `runner
  restarted`, and dropped locally because this runner no longer held them), `cleanup`
  (`worktreesRemoved`, `branchesDeleted`, `branchesKept`, `tamperedRemoved`, `tampered`:
  `[{task, ageSecs}]` kept for inspection, `keptBranches`: `[{task, branch, ageSecs}]`, oldest
  first), `leaseFilesOtherTeams` (`team#n` of lease files of teams no longer watched).
- `remotes` (`[{url, name, push, mirrorBytes, lastFetch, lastPush}]`, the last two
  `{at, result}` with `result` one of `ok`, `ref missing`, `timed out`, `too large`, `failed`,
  `failed at pushUrl` (a checkpoint could not be fetched from the `push_url`),
  or `null`; an entry with a `push_url` also has `pushUrl`), `mirrorsRemoved`. Worker states add `fetching` and `pushing`.
- per worker `checkpoints` (`{count, lastAt, lastPushed}` or `null`) and
  `continuedFrom` (the attempt whose checkpoint the worktree started at, or `null`). Worker
  states add `checkpoint`.
- per worker `question` (`{id, waitingSince, waitSecs}` while the worker waits for
  the answer to its question, else `null`). Worker states add `waiting_answer`; the text
  output prints "waiting for the answer to question N since …".
- per worker `workspace` (`local`, `git`, `fork`, `none` once the run prepared it; absent
  before). For `none`, `branch` is `null`, `worktree` is the private directory and
  `profile.shell` is `false`; the text output prints "workspace none: empty private directory
  … (no repository, no shell)".

## License

Which license applies to which path is stated in [`LICENSING.md`](LICENSING.md): in short,
`plugins/` and `skill/` are under the Apache License 2.0 ([`plugins/LICENSE`](plugins/LICENSE))
and everything else is under the Functional Source License, Version 1.1, ALv2 Future License
(FSL-1.1-ALv2, [`LICENSE.md`](LICENSE.md)). Third-party components keep their own licenses:
[`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md).

The rest of this section is for information only. It grants nothing and is not part of any
license: the only terms are those in `LICENSE.md` and `plugins/LICENSE`. Anything not expressly
granted there is reserved. The quotations below are from `LICENSE.md`.

> A Permitted Purpose is any purpose other than a Competing Use. A Competing Use
> means making the Software available to others in a commercial product or
> service that:
>
> 1. substitutes for the Software;
>
> 2. substitutes for any other product or service we offer using the Software
>    that exists as of the date we make the Software available; or
>
> 3. offers the same or substantially similar functionality as the Software.
>
> Permitted Purposes specifically include using the Software:
>
> 1. for your internal use and access;
>
> 2. for non-commercial education;
>
> 3. for non-commercial research; and
>
> 4. in connection with professional services that you provide to a licensee
>    using the Software in accordance with these Terms and Conditions.

> We hereby irrevocably grant you an additional license to use the Software under
> the Apache License, Version 2.0 that is effective on the second anniversary of
> the date we make the Software available.

Neither license grants rights to the project's names or logos: see [`TRADEMARKS.md`](TRADEMARKS.md).
Contributions: [`CONTRIBUTING.md`](CONTRIBUTING.md). Security reports: [`SECURITY.md`](SECURITY.md).
