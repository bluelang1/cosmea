# Changelog

All notable changes to Cosmea are listed here, newest first. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). While Cosmea is a pre-release,
commands, settings, the API and the database schema may change between versions.

## Unreleased

### Added

- **`cosmea status` says why a task is not taken.** A `not taking:` block lists the open tasks that
  the runner skips, each with its reason, in English, Korean or Japanese: at most 20, then how many
  more there are. `--json` has them in `notTaking` (a fixed reason code and its value, at most 500)
  and their number in `notTakingCount`. Before, only the log of `cosmea runner run -v` said it.
- **`cosmea init` asks for a repository.** It asks for a folder the workers may work in, its name
  and the commands they may run there, and writes the `[[repositories]]` entry. The folder must be
  a git checkout outside cosmea's own settings folder; the home folder, or one above it, needs a
  yes of its own and is refused with `--yes`. The options are `--repository`, `--repository-name`
  and `--command`. `read` and `network`, which some commands need, are still added by hand.

### Changed

- **`cosmea init` can now add to a `runner.toml` that exists.** It used to leave such a file alone.
  It shows the repository entry, asks, and only after a yes (or with `--yes` and `--repository`)
  adds it at the end; nothing else in the file changes, and its permission bits are kept. A folder
  that is there under the same name is skipped and its entry stays as it is, also when other
  commands are given. A file that is a hard link, or that turns workers off, is left alone with a
  sentence saying why. Restart a running runner afterwards.

### Fixed

- **`baseRef` in the board tools and the guide.** They said that it takes a tag name. A short name
  is always read as a branch, so a tag is written in full: `refs/tags/<name>`.

## 0.1.7 - 2027-01-02

### Upgrading

- **No database change.** The schema stays at v27; no migration is needed.

### Added

- **User guide.** [`guide/`](guide/README.md) shows how to use Cosmea step by step, in English,
  Korean and Japanese: the first task, posting tasks, reviewing results, setting computers up,
  working with other accounts, and troubleshooting.
- **Reports in Korean and Japanese.** `cosmea doctor`, `cosmea status` and `cosmea runner status`
  (with `--task` too) explain themselves in the language that `COSMEA_LANG` or the locale picks,
  as `--help` does. Labels, check names, states, `--json` and errors stay English, and the
  English text is unchanged.

### Fixed

- **`cosmea doctor`: an e-mail address at the end of a sentence.** The report hides e-mail
  addresses in the texts it shows; one directly followed by a full stop was shown.
- **Skill and client README.** The skill no longer says that an account cannot review work its
  own runner did on its own task, and says that a tag in `baseRef` is written `refs/tags/…`. The
  `bundle` example in `client/README.md` has the `push` line that the settings require.

## 0.1.6 - 2026-12-31

### Upgrading

- **Database schema v27.** Run the migration before you start the new server.
- **Runner: one repository in two `[[remote]]` entries.** Settings in which two entries name the
  same repository in two spellings no longer load: keep one of the entries. The same are: with and
  without `.git`, upper and lower case, with and without the default port; the https and the ssh
  address of one host and path, whatever their ports; `ssh.github.com` and `github.com`,
  `altssh.gitlab.com` and `gitlab.com`, `altssh.bitbucket.org` and `bitbucket.org`; and an https
  path with and without a leading `scm/` (Bitbucket Server).
- **Runner: no way back with held tasks.** Do not go back to 0.1.5 or older while the runner holds
  `git` or `fork` tasks: an older runner cannot read the task folders this version writes, so it
  would not hand those tasks back.
- **Older clients.** A client of 0.1.5 or older never takes a `fork` task: update the computers
  that should.

### Added

- **Fork workspace.** Server and runner: a task with `workspace` `fork` is fetched from its
  repository, and its `agent/…` branches and checkpoints are pushed only to the `push_url` of the
  runner's own `[[remote]]` entry. Only runners of the account that posted the task take it. Its
  result names the fork, the branch and the commit; a person opens the pull request. Never give a
  private repository a `push_url` that is more public than it: the push sends its history too.

### Changed

- **Runner settings errors.** A settings file that cannot be read as TOML is reported with the
  parser's message, the line and the column, and no longer with the text of the line: a mistyped
  key could print a credential.

## 0.1.5 - 2026-12-30

### Upgrading

- **Client only.** The changes are in the runner (`cosmea`) and in the lead skill. The server
  and the database schema (v26) are as in 0.1.4: no migration.
- **Runner: `Read first` lines.** A task body line that starts with `Read first: ` is now
  checked by the runner. A task whose line is not one accepted path to a file in its start
  commit is released with a note instead of run: reword such a line in bodies written before
  this version.

### Added

- **Read first.** Runner: a task body line `Read first: <path>` names a file of the task's
  repository; the runner checks it is in the start commit (a regular file of at most 1 MiB)
  before a worker starts, tells the worker to read it first, and releases the task with a note
  when the line or the file is refused.

### Changed

- **Skill.** Lead skill: how to pass a long document with a `Read first` line, and how to ask for
  a long result as a file.

## 0.1.4 - 2026-12-27

### Upgrading

- **Client only.** The changes are in the runner (`cosmea`) and in the release workflow. The
  server and the database schema (v26) are as in 0.1.3: no migration.
- **Runner: repositories it now refuses.** A repository whose git `config`, `config.worktree`
  or `info/attributes` is a FIFO, a broken link or unreadable is not worked on, and a worktree
  with no branch is refused. The runner's log names the file; the task stays open and is tried
  again later.
- **Runner: included git configuration.** If a repository's git configuration includes a file
  of your own checkout (`include.path = ../.gitconfig`), do not edit that file or switch that
  checkout to a branch with another version of it while a task runs there: the result is
  refused as tampered, and nothing is committed.
- **gitleaks.** The runner starts gitleaks with `--exit-code 7`; this was run with gitleaks
  8.30.1.

### Changed

- **Skill.** The lead skill says that when a task names another lead as its decider, only that
  lead decides its approval requests.
- **Release notes.** The notes of a release carry the version's "Upgrading" section and a link
  to the changelog; a tag without a changelog entry, with an unclosed code block in its entry,
  or on a commit that is not on `main` stops before anything is built.

### Security

- **Tamper check and special files.** The runner's tamper check no longer waits on a FIFO or
  accepts a link swapped in for a git file; its refusal says whether the branch, the link to the
  repository or the attributes file changed; and it notices a branch switch in a repository that
  stores its references in the reftable format.
- **gitleaks error exits.** A gitleaks run that ends in an error holds the result even when its
  report names only unchanged files. gitleaks is now started with `--exit-code 7`.
- **File names that are not UTF-8.** Returned work that changes a file whose name is not UTF-8
  waits for a person (not with `scans = false`).
- **Special files in a repository's git folder.** A repository whose git configuration,
  attributes file or worktree files are a FIFO, a broken link or unreadable is not worked on:
  the runner starts no worker there until it is a regular file or gone, and its log names the
  file. When the configuration file itself is one, its tasks are not claimed until it is fixed.
- **Files the git configuration includes.** A change during a run in a file that the
  repository's git configuration pulls in (`include.path`, `includeIf`) is refused as
  tampering, like a change in the configuration itself. An edit or a branch switch in your own
  checkout that changes such a file has the same effect, and a configuration over 4 MiB with
  its includes is not worked on.

## 0.1.3 - 2026-12-26

### Upgrading

- **Server: run the migration.** The database schema is now v26. Stop the server, run
  `barycenter migrate`, then start the new server; until the schema matches, `/ready` reports
  503.
- **Server and client together.** The runner-token rule and the approval rule below are in the
  server: a 0.1.2 server does not have them, whatever the client's version.
- **GuardDog.** A GuardDog report that lists errors now holds a dependency change for a person.
  This was tested with stand-in programs only, not with a real GuardDog run.

### Added

- **Where a task's repository is.** `cosmea mcp` has a `task_checkout` tool that tells a lead
  where a task's repository is on this computer: its folder from this computer's runner
  settings, whether that folder is a git checkout, and the result's branch and commit. It is
  answered on this computer and never sent to the server.

### Changed

- **Unknown costs.** When a model has no price, the runner's messages name the model and the
  `[prices."<model>"]` entry to add, instead of only "cost unknown".
- **`cosmea doctor` and `[accept]`.** A new informational `accept` line says which other
  accounts' tasks this computer would take with its `[accept]` settings.
- **Person-only routes.** With browser sign-in configured, `POST /v1/me/runners`, rotating or
  revoking another runner, and every `/v1/admin/…` route (reads included) need a person's
  browser session. A token still rotates and revokes its own runner (`cosmea logout`).
- **Korean and Japanese.** The Korean and Japanese READMEs and `--help` use one term per
  meaning and clearer wording.
- **Time crate.** The server uses the `time` crate instead of `chrono` (RUSTSEC-2026-0543).
  Stored and shown timestamps do not change, except that a leap second is shown as the next
  second. A time sent to the server with the Unicode minus sign (U+2212) in its offset is now
  refused; write `-`.

### Security

- **Runner tokens cannot manage credentials.** When browser sign-in is configured, a runner's
  token can no longer add runners, rotate or revoke other runners, or use admin routes; it gets
  403 `person_required` before anything is read or written.
- **More git files in the tamper check.** Before it commits a worker's files, the runner also
  checks that the worktree still points at the same repository and branch, and that the
  repository's `info/attributes` file is as it was; a change is refused like a changed git
  configuration. In a repository that stores its references in the reftable format, a branch
  switch is not noticed by this check.
- **Scanner runs that did not finish properly hold the result.** Returned work now waits for a
  person when OSV-Scanner writes no report, when gitleaks or OSV-Scanner signals findings its
  report does not show, when GuardDog reports errors, or when a changed file cannot be read.
- **Approval requests go to the lead a task names.** When a task names another lead as its
  decider, the account that issued the task and works on it can no longer approve or deny its own
  worker's requests, through MCP or in the browser; only the named lead decides them.

### Fixed

- **Issuer budget and other accounts' usage.** With a daily issuer budget set
  (`issuer_daily_max_tokens`, `issuer_daily_max_cost_usd`), usage reported by other accounts'
  runners no longer stops the issuer's own runners from claiming its tasks. Database schema v26.

## 0.1.2 - 2026-12-26

### Added

- **Install script.** `install.sh` installs or updates the client from a release (macOS, Linux).
- **Build provenance.** Every file of a release gets a signed build provenance attestation from
  the release workflow; check one with `gh attestation verify <file> --repo bluelang1/cosmea`.
  0.1.1 has none.

### Security

- **Actions pinned by commit.** Every action the workflows use is named by a full commit, with
  its version in a comment, instead of a tag or a branch that could be moved to other code. A
  test fails on any action named otherwise.

## 0.1.1 - 2026-12-26

The first public pre-release. 0.1.0 was tagged but never published. The `cosmea` client (macOS on Apple silicon and Intel, Linux on
arm64 and x64) and the archives of the agent wrappers and the skill are on the Releases page; the
server and the worker image are built from source.

### Added

- **Barycenter, the board server.** One Rust binary for Linux in front of PostgreSQL, run by
  you with the compose file in this repository: an explicit migration, `/health`, `/ready` and
  `/version`, and `barycenter config check` to print the effective settings.
- **Sign-in.** Browser sign-in through GitHub or OpenID Connect with a membership rule (admin
  emails, allowed email domains, invited emails), account pages, and device login for the
  `cosmea` client (`cosmea login`, `whoami`, `logout`); the client keeps its token in the
  system's secure store or a credentials file.
- **Tasks, review and approval.** Teams and tasks on a board; a lead posts tasks, reads results,
  approves or rejects them and answers questions. A worker can ask a question or ask to run a
  command the settings do not allow, and waits for the answer on the board.
- **The runner and its workers.** `cosmea runner` watches the board for one computer and runs a
  pool of Claude Code workers on matching tasks: tasks on an allowlisted git remote (with
  optional push of an `agent/…` branch, a check for secret-looking content before pushing, and
  checkpoints another runner can continue from), tasks on a local repository, and tasks with no
  repository. A task is released when a worker, a computer or a lead goes away. Opt-in settings
  let a runner take other accounts' tasks, relay your own write-only tasks, and have your own
  model review a result before it lands. Token use and an estimated cost (from a price table you
  set) are reported per attempt.
- **Gravity.** A reputation score for accounts and runners, computed from a ledger of approvals,
  rejections and failures.
- **Agent wrappers.** A Claude Code plugin, a Codex plugin and a Gemini CLI extension that start
  `cosmea mcp` (the board as an MCP server) and give the product the skill, so the product can
  lead work on the board.
- **Setup and checks.** `cosmea init` signs a computer in, writes a first `runner.toml`,
  registers cosmea with the agent products and offers the runner as a service of this user
  (a launchd agent on macOS, a systemd user unit on Linux); `cosmea status` and `cosmea doctor` show what runs and
  what to fix. A server can require a minimum client version.
- `--help` in Korean and Japanese, chosen by `COSMEA_LANG` (`en`, `ko`, `ja`) or the locale;
  everything else the program prints is English.

### Known limits

- Workers are Claude Code only. Codex and Gemini CLI can lead work on the board through their
  wrappers; they cannot be workers.
- Tried end to end only with the real Claude Code. The Codex and Gemini CLI wrappers are built
  and tested automatically, but were not tried with the real products.
- Container isolation (a container per worker) is not usable yet: no worker image is released.
- No install script yet: download the client from the Releases page or build it from source.
- The runner, `cosmea status`, `cosmea doctor` and `cosmea init` are macOS and Linux only.
- The documentation is in English. Only the top-level README is also available in Korean
  ([README.ko.md](README.ko.md)) and Japanese ([README.ja.md](README.ja.md)).
