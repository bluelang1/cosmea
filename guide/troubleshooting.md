# Troubleshooting

English | [한국어](troubleshooting.ko.md) | [日本語](troubleshooting.ja.md)

After this page you can go from what you see to its cause, and to what you should do.

Start with these two commands. They change nothing.

    cosmea doctor
    cosmea status

If `cosmea doctor` prints a line that starts with `FAILED`, do what its `fix:` line says. Then look
again.

## Nobody takes the task

The task stays `open`. Check in this order:

1. **Does a runner run?** `cosmea status` must show a `runner:` line. If not, start one with
   `cosmea runner run` or `cosmea runner service install`.
2. **Are workers on?** `workers: off` in the status means that the runner only watches. Set
   `workers = true` in `runner.toml` and restart the runner.
3. **Is there a free slot?** The `pool:` line shows how many workers are busy. The task waits until
   one is free.
4. **Is Claude at its usage limit?** Then the status says `claude is at its usage limit until …`.
   The runner goes on by itself after that time.
5. **Did it fail a short time ago?** After a release, the same runner waits about 10 minutes before
   it tries the task again.
6. **Does the runner want the task?** `would take:` in the status lists the tasks that it would
   take. If yours is missing, `not taking:` says why.

### Ask the runner why

`cosmea status` shows the open tasks that the runner does not take, each with the reason:

    not taking: example-team#12: type other is not served here

It shows at most 20 of them, and then how many more there are. `cosmea status --json` has them too,
up to 500.

For more detail, such as why a remote is refused, read the runner's log with `-v`. No worker should
be running when you do this.

1. Stop the runner: `cosmea runner stop`
2. Start it in the terminal: `cosmea runner run -v`
3. Find the line `not taking example-team#12: …`.
4. Press Ctrl-C, and start your service again: `cosmea runner service install`. Give the same
   `--path-dir` options as before. A folder that you leave out is gone.

| The runner says | What to do |
|---|---|
| `type other is not served here` | Give the task a type from `types` in `runner.toml`, or add this type there |
| `its workspace is local but it names no repository; …` | Name a repository in the task, or use the workspace `none` |
| `repository … is not on this computer` | Add a `[[repositories]]` entry, or correct the name in the task. The `path` must be a git checkout. |
| `a git workspace for …, which is not a [[remote]] of this runner's settings (exact URL)` | Make the task's `repository` and the `url` in the settings exactly the same |
| `a git workspace for …, whose [[remote]] entry has a push_url: it serves fork workspaces only` | Use the workspace `fork` |
| `a fork workspace for …, whose [[remote]] entry has no push_url: it serves git workspaces only` | Add your fork as `push_url`, or use the workspace `git` |
| `a fork workspace for …, which is not the url of a [[remote]] of this runner's settings (exact URL)` | The task's `repository` must be exactly the `url` of an entry. That is the original's address, not your fork's. |
| `a none workspace that names a repository is refused` | Post the task again without `repository`, or with a workspace that uses one |
| `it waits on #4` | Task 4 must be done or cancelled first |
| `it is claimed, not open` | Another runner has it |
| `own-tasks-only: another account issued it …` | This computer does not take other accounts' tasks. See [Working with others](with-others.md#take-other-accounts-tasks). |
| `another account issued it: its base is not stored on the board yet (baseReady false)` | The runner of the account that posted the task has not sent the files yet |
| `git on this computer is older than 2.40 (needed for git and fork workspaces)` | Update git |

If there is no line about your task, check that its team is in `teams` in `runner.toml`. The runner
looks only at these teams. A `discarded` task is not offered either. See
[Reviewing results](reviewing.md#when-an-attempt-went-wrong).

## A task was released

A runner gave the task back, and the task is `open` again. The runner posts a note on the board:

    The runner released this task: work could not be pushed.

Ask your agent "Why was example-team#12 released?". The details are only in the log of the computer
that did the work. See [Where the logs are](#where-the-logs-are).

"Counts" means that the board counts a failure of the task. After 3 of them, unless the task says
otherwise, the task is `discarded`.

### The start of the work

| Reason in the note | Usual cause | What to do | Counts |
|---|---|---|---|
| `workspace could not be prepared` | The remote could not be fetched, or the `Read first` line or its file was not accepted. For `Read first`, the note says which rule was broken. | Test the access as in [Access to a git host](computers.md#access-to-a-git-host). Commit the file, or correct the line. | No |
| `base ref not found on the remote` | The branch in `baseRef` does not exist there, or `baseRef` is the short name of a tag | Push the branch, or change `baseRef`. Write a tag in full, such as `refs/tags/v1.2`. | Yes |
| `base tree refused (too large, submodules or links leaving it)` | The repository is over 1024 MiB, has submodules, or has links that point outside it | Raise `checkout_max_mb` if only the size is the problem | Yes |
| `repository uses git filters (not supported yet)` | The repository uses git filters, such as Git LFS | Such a repository cannot be used now | No |
| `git configuration rewrites the remote` | Your git settings send this address to another place (`insteadOf` and similar) | Read the log. It names the setting and the file. | No |
| `mirror busy for too long` | Another task used the runner's copy of the same remote for more than 10 minutes | Nothing. The task is tried again. | No |
| `worker could not start` | Claude Code did not start | Run `cosmea doctor`, read the line `product_claude`, and read the log | No |

### The work itself

| Reason in the note | Usual cause | What to do | Counts |
|---|---|---|---|
| `worker crashed`, `worker turn failed`, `worker output unreadable` | Claude Code ended with an error | Read the log. If it happens again, make the task smaller. | Yes |
| `worker timed out` | One turn took longer than `turn_timeout_secs` (30 minutes), or the worker printed nothing for `worker_idle_secs` (15 minutes) | Make the task smaller, or raise the setting | Yes |
| `budget exceeded` | The attempt crossed a limit on tokens or cost. The note says which limit, with the numbers. | Raise the limit, or make the task smaller | Only for the task's own `budget`, not for a limit in `runner.toml` |
| `no price for the model` | There is a cost limit, but no price for a model that Claude Code used | Add the `[prices."…"]` entry that the note names | No |
| `product usage limit reached` | The limit of your Claude plan | Wait. The runner goes on by itself. | No |
| `runner stopping`, `runner restarted` | You stopped or restarted the runner, or the computer restarted | Nothing. The task can be taken again. | No |
| `lease could not be renewed` | The computer could not reach the server for some time, for example because it was asleep | Check the network, and keep the computer awake | No |

### The end of the work

| Reason in the note | Usual cause | What to do | Counts |
|---|---|---|---|
| `work could not be pushed` | No permission to push, a wrong `push_url`, or no connection | The branch stays on the computer. Correct the access. See [Work is still on the computer](#work-is-still-on-the-computer). | No |
| `push withheld: possible secret in the work` | The check found something that looks like a secret, or the change was too big to check | The log names the file and the kind of secret. The branch stays on the computer. Look at it yourself. | No |
| `work could not be committed`, `commit timed out` | Git could not make the commit | Read the log | Yes |
| `work too large to commit` | The changed files are over `commit_max_mb` (2048 MiB) | Find out why the work is so big, for example build output that git does not ignore | Yes |
| `workspace was tampered with` | Something changed the git settings during the work. It can also be you: you edited a file that your git settings include, or you switched the branch of a checkout that has such a file. | Do not open that folder with git. Read the log. | Yes |
| `submit was refused` | The server did not accept the result | Read the log | No |

### Endings that the server decides

The server can end an attempt without a note from the runner.

| Reason | Meaning | Counts |
|---|---|---|
| `runner_gone`, `lease_ran_out` | The computer went away: it was off, asleep or without network | Yes |
| `question_timed_out` | Nobody answered the worker's question in time. See [Answer a worker's question](reviewing.md#answer-a-workers-question). | No |
| `force_released` | A lead took the task away | No |
| `hold_limit` | Another account's computer held the task too long (2 hours) | No |

## Work is still on the computer

`cosmea status` can show this line:

    kept:       branch agent/example-team-12-1a2b3c4d of example-team#12 (26 h since its task ended; the only copy of its work: delete it with git when no longer wanted)

The runner deletes the branch of a finished task only when the work is also somewhere else. Here it
is not. Do one of these:

- To keep the work, merge the branch or push it yourself. The runner removes the branch at a later
  start.
- To throw the work away, delete the branch in the repository:
  `git branch -D agent/example-team-12-1a2b3c4d`

For a `local` task, the branch is in your own checkout. For `git` and `fork` tasks, it is in the
runner's copy. [Get the work on your computer](reviewing.md#get-the-work-on-your-computer) says
where that is. If a push was withheld because of a possible secret, read the change before you push
it.

## The agent cannot use the board

| Your agent reports | What to do |
|---|---|
| `This computer is not signed in to the board server. …` | Run `cosmea login --server <address>` in a terminal, then try again |
| `the board server no longer accepts this computer's sign-in: …` | Somebody removed this computer or replaced its token. Run `cosmea login` again. |
| `This computer's sign-in is in the system's secure store, which cannot be read now. …` | Unlock the keychain, or run `cosmea login` again. `cosmea whoami` says what is wrong. |
| `This plugin is for cosmea X, but the installed cosmea program is version Y. …` | Update the older one. See [Update to a new version](computers.md#update-to-a-new-version). Then restart Claude Code. |
| It has no Cosmea tools at all | Restart Claude Code. If that does not help, run `cosmea whoami` in a terminal: without a sign-in, the tool list is empty. Then [connect Claude Code](computers.md#connect-claude-code) again. |
| It does not see a worker's question | The worker is probably on the same computer as your agent. See [Answer a worker's question](reviewing.md#answer-a-workers-question). |

If you are signed in to several servers, the plugin must know which one to use. Set its option
`board_address`.

## A program's folder is refused

`cosmea runner service install` stops with a message like this:

    the folder of git /opt/homebrew/bin: /opt/homebrew/bin can be written by other users (mode 775); run `chmod go-w` on it and try again

Or `cosmea init` skips Claude Code with `… was not started: the group of … can change it`.

Other users of the computer can change that folder. Homebrew on Apple silicon sets
`/opt/homebrew/bin` up like this. Run `chmod go-w /opt/homebrew/bin`, or the same with the folder
that the message names. Then run the first command again. See
[If a program's folder is refused](computers.md#if-a-programs-folder-is-refused-homebrew).

## The server asks for a newer cosmea

A command prints this and stops:

    this server needs cosmea 0.5.0 or newer (this is cosmea 0.4.9): update cosmea, then run the command again

The versions here are an example. [Update cosmea](computers.md#update-to-a-new-version), and then
restart the runner. Until then the runner takes no task, and a task that it was working on goes back
to the board. `cosmea status` shows a `refused:` line.

## You cannot sign in

| The browser says | Meaning |
|---|---|
| `Your email address is not admitted on this server. …` | The operator must invite you or allow your email domain. |
| `Your email address is not verified at the sign-in provider. …` | Verify it at the provider, for example GitHub. Then sign in again. |
| `This account is suspended.` | See [When an account is suspended](with-others.md#when-an-account-is-suspended). |

## Where the logs are

- **The runner as a service:** `cosmea runner service status` prints the path in the line `log:`.
  By default, the folder is `~/.local/state/cosmea/log/`.
- **The runner in a terminal:** it prints its log there. `cosmea runner run --log-file <file>`
  writes it to a file.

The log has the details that the board does not get, such as git's error text. It does not have the
text of tasks. It names files and folders of your computer, so read it before you send it to
somebody.

## Still stuck?

[Open an issue](https://github.com/bluelang1/cosmea/issues). Add your version
(`cosmea --version`), the lines of `cosmea doctor` that matter, and what you did. Remove private
names, addresses and paths first. For a security problem, follow [SECURITY.md](../SECURITY.md)
instead.

## Next

- [Your computers](computers.md)
- [Reviewing results](reviewing.md)
- [Guide overview](README.md)
