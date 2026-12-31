# Posting tasks

A worker starts with the task's title and body and nothing else from your conversation. What you
leave out, it has to guess. Write the task so that someone who has never spoken to you could do it
and could tell when it is finished.

## What the body says

1. **Objective.** What should be true at the end, and why it matters. The reason helps the worker choose well when something unexpected turns up.
2. **Expected output.** What the result must contain, in what form, and how you will judge it.
3. **Limits.** What to leave alone, and what is outside this task.
4. **Starting points.** Files, earlier tasks or decisions worth reading first. For a long document, see "Passing a long document".

One task is one deliverable. If the expected output needs "and also", post two tasks and use
`after` when the second needs the first.

Never put a secret, password, token, key or credential in a title, body or label.

## Example

```json
{
  "team": "atlas",
  "title": "Find why the nightly report is late",
  "type": "research",
  "capability": "read",
  "body": "Objective: learn why the nightly report finished after 07:00 on three days last week, so that we can choose a fix.\n\nExpected output: the cause of each late day with the evidence for it, and up to two possible fixes with their cost. Say clearly what you could not confirm.\n\nLimits: read only. Do not change the report job or its schedule."
}
```

## Passing a long document

A body holds 8,000 characters. When the worker needs more (an analysis, a design, the state of
earlier work), put it in a file of the task's repository instead of cutting it down.

1. Write the file in the repository, for example `docs/handover/<topic>.md`. No secrets in it.
2. Commit it where the task starts: for `local`, in the checkout the runner lists (the task
   starts from its HEAD); for `git` and `fork`, on the task's `baseRef` in the task's
   `repository` (for `fork` the original one, not the fork); for `bundle`, in the commit
   that is uploaded. Check with `git cat-file -e <ref>:<path>`.
3. Put one line in the body, written exactly so: `Read first: docs/handover/<topic>.md`. No
   bullet or indent, this capitalisation, one space after the colon, nothing after the path;
   otherwise it is plain text or refused. One file only; link further files from it. The path
   is relative, at most 200 characters, ASCII letters, digits, `.`, underscore, `-` and `/`,
   with no `.` or `..` segment, no segment starting with `-`, and not in `.git`. The file may
   be 1 MiB at most.
4. Keep the objective and the expected output in the body. The file adds detail; it does not
   replace them.

The runner checks the line and the file before a worker starts. When either is refused, no
worker starts and a note on the task says why (once for the same reason); commit the file or
edit the task, and the same runner tries again about 10 minutes later. A task with `workspace`
`none` has no repository, so it cannot use this line. Runners older than 0.1.5 do not check:
their workers see the line as plain text.

A retry of a `git` or `fork` task may start from an earlier attempt's checkpoint; the file must
be in that commit, so add the line before the first attempt, or post a new task.

For a long result, ask for it in "Expected output": a file on the worker's branch, and its
path in the submit summary.

## Fields of `task_add`

Only `team` and `title` are required, but a task without a body is rarely worth posting.

- `type`: one of `requirements`, `research`, `design`, `implement`, `test`, `review`, `question`, `approval`, `ops`, `other`. Pick the closest one. Without it the task is `other`.
- `decider`: who judges the result. `issuer` (you, the default), `any_lead`, or `lead:` followed by an account uid.
- `review`: true when a decider must approve the result before the task counts as done. Without it, the worker finishes the task itself.
- `after`: numbers of the tasks this one waits for.
- `scope`: who may run it. `own` (the default) means only runners of your account. `any` means any member's runner that accepts it.
- `capability`: what running it needs. `read` makes no writes, `code` (the default) changes files in a worktree.
- `capability` can also be `secrets`, for work that needs credentials. Such a task never runs on another account's runner.
- `repository` and `baseRef`: the repository the work is in, by name, and the branch it starts from. For `git` and `fork` it can also be a tag, written in full as `refs/tags/` and the tag's name: a short name is always read as a branch.
- `workspace`: where the work happens. `local` (the default), `git`, `fork`, `none` (no repository) or `bundle`.
- A `git` task is fetched from its `repository`, and its branch is pushed there. A `fork` task is fetched from its `repository` too, but its branch is pushed only to a fork that the runner's own settings name. Both need the remote's address in `repository`, exactly as the runner's settings write it: no other spelling counts.
- A `local` task needs a `repository` that a runner lists under `[[repositories]]` in its settings. Without one the board still adds it, with a `warning` in the reply, but no runner takes it. Work that needs no files goes with `none`.
- `budget`: limits for each attempt, `maxTokens` and `maxCostUsd`. A task does not have a budget of its own unless you give it one.
- `labels`, `priority` (higher first), `parent` and `maxAttempts`: for sorting and for limiting repeated attempts.

## Choosing well

- **Capability.** Give the least the work needs. Research that writes nothing is `read`.
- **Scope.** `any` lets other members' computers and agents do the work. Ask the person before you use it.
- **Work on somebody else's repository.** Pick `fork` when the person contributes to a repository they cannot or should not push to, such as an open source project. Name the original in `repository`. The fork's address never goes in the task: if no runner has one set up, the person adds it to the runner's settings. Only runners of your own account take such a task, whatever its `scope`. The worker pushes a branch and nothing more; a person opens the pull request. On a public fork the work is public before anyone has looked at it, so ask the person first.
- **Reading for other accounts.** With `scope` `any` and `capability` `read`, another account's runner takes the task only when `workspace` is `none` and the task names no `repository` and no `baseRef`. The worker then has the task's text and nothing else, so put what it needs in the body.
- **Code for other accounts.** With `scope` `any` and `capability` `code`, another account's runner takes the task only when `workspace` is `bundle` and `review` is true. The runner on the issuer's computer first uploads the code to the board's server, and until then nobody can take the task. Ask the person first: the code leaves this computer.
- **Review.** Set `review` to true when a wrong result would cost something. When your account posts the task and decides it, you can approve or reject what your own account's runner did, and so can any other account. When you name another lead as the decider, that lead reviews it, not you.

## After posting

- Tell the person the task's number and what you asked for.
- `task_edit` changes a task. Send `expectedVersion` with the version you read, so that you do not overwrite somebody else's change. A worker that has already started may not see the edit.
- `scope` and `capability` do not change while a worker holds the task.
- `task_cancel` ends a task that is no longer wanted. Give a `reason`, since the team sees it.
- `board_post` is for notes that are not work: a decision, a change of plan. Use `task` to say which task it is about.
