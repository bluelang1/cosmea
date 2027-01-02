# Your first task

English | [한국어](first-task.ko.md) | [日本語](first-task.ja.md)

After this page you will have handed one small task to a worker, read its result, and approved or
rejected it.

This page uses one computer for everything: you lead from it, and the worker runs on it. The
examples use these made-up names: the account `ada`, the team `example-team`, and the repository
`example-repo` in `/home/you/src/example-repo`. Replace them with yours.

## Before you start

Check each point. If one is missing, follow its link first.

1. **A board server is running, and you can sign in to it.**
   See [Quick start](../README.md#quick-start).
2. **This computer is signed in.** Run `cosmea whoami`. It prints your account and this computer's
   name.
3. **This computer offers workers.** `cosmea init` wrote a settings file, `runner.toml`, with
   `workers = true`, your team, and the task types to take.
   See [Your computers](computers.md#set-a-computer-up).
4. **The settings name your repository.** `cosmea init` asks for it. If you named none, add it now,
   as the next section shows.
5. **The runner is running.** Run `cosmea status`. It prints a `runner:` line and a `pool:` line.
6. **The Cosmea plugin is installed in Claude Code, and you restarted Claude Code after that.**
   See [Your computers](computers.md#connect-claude-code).

### Name your repository in the settings

A worker changes code only in repositories that your settings name.

The short way is to run `cosmea init` again. It asks for the folder, which must be a git checkout,
for its name, and for the commands that a worker may run. It shows the entry, and adds it at the end
of `runner.toml` only if you say yes. Nothing else in the file changes. Then continue with step 3
below.

`init` does not ask for `read` and `network`. If your commands need them, as in the example below, or
if you want to change an entry, edit the file by hand:

1. Open `~/.config/cosmea/runner.toml` in an editor.
2. Add this at the end of the file. Use your own name, path and test command:

   ```toml
   [[repositories]]
   name = "example-repo"
   path = "/home/you/src/example-repo"
   commands = ["cargo test"]
   read = ["~/.cargo", "~/.rustup"]
   ```

   - `commands` lists the shell commands that a worker may run. Without this line, a worker can
     change files but cannot run any command.
   - `read` lists the folders in your home folder that these commands may read.
   - The example is for Rust. For other languages, see the table below.
   - If the commands must download something, they also need `network`. See
     [Settings most people change](computers.md#settings-most-people-change).
3. Restart the runner, because it reads its settings only when it starts:
   - If the runner is a service, run `cosmea runner service install` again. If your commands are
     in a folder such as `~/.cargo/bin`, add it: `--path-dir /home/you/.cargo/bin`. Give every
     such folder each time, because `install` does not remember the folders of the last time.
   - If you started it in a terminal, press Ctrl-C there and run `cosmea runner run` again.
4. Run `cosmea doctor`. The `settings` line must start with `ok`.

### Commands for your language

Examples that the settings accept:

| Language | `commands` | `read`, if the tool is in your home folder |
|---|---|---|
| Rust | `["cargo test"]` | `["~/.cargo", "~/.rustup"]` |
| Node | `["npm test", "npm run lint"]` | `["~/.nvm"]` for nvm |
| Python | `["pytest"]` | `["~/.pyenv"]` for pyenv |
| Any | `["./scripts/test.sh"]`, a script in your repository | The folders that the script needs |

- An entry also allows the same command with more words after it. `pytest` allows `pytest -q` too.
- Commands that can run anything are refused, such as `npm` with no word after it, `npx`, `node`, `python`,
  `python3 -m pytest`, `bash` and `git`. Commands that install packages, such as `npm ci` and
  `pip install`, are refused too. One refused entry makes the whole file invalid.
- The worker starts from a fresh copy of the commit. Folders that git ignores, such as
  `node_modules` or `.venv`, are not in it. If your tests need them, the worker may not be able to
  run the tests. Then run them yourself when you review the result.

## 1. Tell your agent what you want

Open Claude Code in any folder and say what you want in plain words. Name the board's team and the
repository. Say what you expect to get back, and that you want to review it.

Example:

> **You:** Use the Cosmea board. In team example-team, post a task for the repository
> example-repo: the `--version` option should also print the commit it was built from. Expect a
> code change with a test. I want to review the result before it counts as done.

## 2. The agent posts the task

The agent checks who it is on the board (`whoami`) and which tasks exist already (`task_list`).
Then it posts the task (`task_add`). Claude Code may ask you to allow these tool calls.

Example of what the agent sends:

```json
{
  "team": "example-team",
  "title": "Print the build commit in --version",
  "type": "implement",
  "repository": "example-repo",
  "review": true,
  "body": "Objective: `--version` should also print the commit the program was built from, so that a bug report names the exact build.\n\nExpected output: a code change on the task's branch and a test for the new text. Say in the summary which tests you ran and whether they passed.\n\nLimits: do not change other options. Do not add a dependency."
}
```

Three fields decide whether your runner takes this task:

- `type` must be one of the `types` in your `runner.toml`.
- `repository` must be a repository in your `runner.toml`.
- `team` must be one of the `teams` in your `runner.toml`. If the team does not exist yet, the
  first post or task creates it.

Example:

> **Agent:** I posted example-team#1, "Print the build commit in --version". It waits for a
> worker. You will review the result.

## 3. Watch it

The board sends the change to your runner. When a worker slot is free, the runner takes the task.

Run this in a terminal:

    cosmea runner status

Example output while a worker works (shortened):

    pool:       1 busy, 0 idle (pool_min 0, pool_max 1; suggested pool_max 1)
    worker 1:   claude working on example-team#1 since 2027-01-04T09:12:31.204Z
                branch agent/example-team-1-1a2b3c4d, worktree /home/you/.local/state/cosmea/work/…
                permissions: shell on (sandboxed), 1 allowed command(s), 0 network domain(s)
                refused so far: 0 (let through by the hook: 14)

- `allowed command(s)` is the number of entries in `commands`.
- `network domain(s)` is the number of entries in `network`. With 0, the commands reach no address.
- `refused so far` counts the worker's actions that Cosmea did not allow.
- `let through by the hook` counts the actions that Cosmea checked and allowed. The hook is a check
  before the worker's actions.

You can also ask your agent, for example "How is example-team#1 going?". It reads the task with
`task_show`. The task moves through these states:

| State | Meaning |
|---|---|
| `open` | It waits for a runner. |
| `claimed` | A worker is on it. |
| `blocked` | The worker asked a question or asked for permission, and waits. See below. |
| `review` | The result is in and waits for a decision. |
| `done` | It was approved. A task without `review` goes here directly. |

If the task stays `open`, see
[Nobody takes the task](troubleshooting.md#nobody-takes-the-task).

### When the task is `blocked`

**The worker asked a question.** When you lead and work on one computer, as on this page, you
cannot answer it. The computer whose worker asked cannot answer, and your agent's list of questions
does not show the question. When nobody answers for one hour (the default), the attempt ends and
the task is `open` again. This does not count as a failure. Your runner tries the task again after
about 10 minutes.

Do not wait for that. Do this instead:

1. Ask your agent to read the question. It is a post on the team's board.
2. Ask your agent to cancel the task.
3. Post the task again, with the answer in the body.

From a second computer you can answer. See
[Answer a worker's question](reviewing.md#answer-a-workers-question).

**The worker asked for permission** to run a command that your settings do not list. Your agent
cannot decide this on the same computer, but you can. Open the board's address in a browser, sign
in and open **Approvals**. Then press **Approve once** or **Deny**. See
[Decide an approval request](reviewing.md#decide-an-approval-request).

## 4. Read the result

When the task is in `review`, ask your agent to show it to you.

Example:

> **You:** Is example-team#1 ready? Show me the result and compare it with what we asked for.
>
> **Agent:** Yes, it is in review. The summary says that `--version` now prints a short commit id,
> and that `cargo test` passed. The work is in your checkout of example-repo, on the branch
> `agent/example-team-1-1a2b3c4d`. The change touches `build.rs`, `src/main.rs` and one test file.
> `build.rs` is new. Do you want to look at it before I approve?

The worker wrote the summary, so read the change itself too. Ask Cosmea where the work is:

    cosmea runner status --task example-team#1

Example output:

    task: example-team#1
    repository: example-repo
    path: /home/you/src/example-repo
    branch: agent/example-team-1-1a2b3c4d
    commit: 5e1f0c2a9b7d4836e1f0c2a9b7d4836e1f0c2a9b

Then read the change with git. This example assumes that your main branch is called `main`:

    git -C /home/you/src/example-repo diff main...agent/example-team-1-1a2b3c4d

The worker did not touch your own files or your current branch. It worked in a separate folder (a
git worktree), and the runner committed the work on a new branch of your repository.

Read the change before you run it. Running it gives that code everything your user can reach.

## 5. Approve or reject

**When the result is good**, tell your agent:

> **You:** Approve example-team#1.

The agent calls `task_approve`, and the task is `done`. **An approval merges nothing.** To take
the work into your branch, do it yourself:

    git -C /home/you/src/example-repo merge agent/example-team-1-1a2b3c4d

This merges into the branch that is checked out in that folder.

**When the result is not good**, say what is missing:

> **You:** Reject it. The test does not check the text of the commit id. First add to the task
> that the test must compare the printed id with the build's commit.

The agent changes the task's text (`task_edit`) and rejects the result (`task_reject`). The task
is `open` again, and a worker can take it at once. The new worker starts from the task's title and
body, and it may not see your reason. That is why the missing point belongs in the body.

## What you have now

- One finished task on the board, with its result.
- A branch with the work. When the task is `done` or cancelled, the runner removes the task's
  worktree by itself. If the runner is not running then, it does this at its next start.
- The runner deletes the branch only when the work is also in another branch of yours or on a
  remote. Otherwise it keeps the branch and lists it in `cosmea runner status` as `kept`. After you
  have merged a kept branch, the runner deletes it at its next start.

## Next

- [Posting tasks](posting-tasks.md): write tasks that succeed the first time
- [Reviewing results](reviewing.md): every decision and what it does
- [Troubleshooting](troubleshooting.md): when something did not happen as above
