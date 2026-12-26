# Isolated workspaces and integration

Harmus protects the user's working tree. By default a write task mutates the
shared checkout, one task at a time. With isolated workspaces, each
write-capable task gets its own git worktree, and the resulting change is
integrated explicitly after review and validation.

This is the mechanism that makes concurrent implementation safe.

## Isolation modes

`workspaces.isolation` selects the policy:

| Mode | Behavior |
| --- | --- |
| `off` | Never isolate. Write tasks run in the shared working tree. |
| `auto` (default) | Use a worktree when the project is a git repository with at least one commit; otherwise run sequentially in the working tree. |
| `worktree` | Require a worktree. Write tasks are refused when isolation is unavailable instead of degrading silently. |

`harmus workspaces` prints the mode, whether a worktree is available, whether
parallel writes are enabled, and every workspace Harmus currently tracks.

### Parallel writes

Isolation alone gives you attributable, reviewable changes. Concurrency is a
separate, explicit opt-in:

```json
{
  "workspaces": {
    "isolation": "worktree",
    "parallelWrites": true,
    "maxParallelWrites": 3,
    "keep": false
  }
}
```

| Key | Default | Effect |
| --- | --- | --- |
| `workspaces.isolation` | `auto` | Isolation policy above |
| `workspaces.parallelWrites` | `false` | Allow several write tasks at once, each in its own worktree |
| `workspaces.maxParallelWrites` | `3` | Cap on write tasks in one batch (1–8) |
| `workspaces.keep` | `false` | Keep worktrees after the run for inspection |

Two conditions must both hold for parallel writes: the mode must allow
isolation, and `parallelWrites` must be true. A run with an interactive
approval gate is serialized even then, because an approval callback cannot be
shared across threads and Harmus never drops the gate to gain speed.

Non-git directories and repositories without a commit cannot be isolated, so
write tasks there always run one at a time in the working tree.

## Workspace lifecycle

1. **Create.** `git worktree add .harmus/worktrees/<task-id>` detached at the
   repository's `HEAD`. The task id is the directory name, and the base commit
   is read back from the worktree. Nothing is written outside `.harmus/`.
2. **Run.** The agent's tool context is rooted at the worktree. Its session is
   `None`, so it cannot write to the parent transcript. `HARMUS_TASK_ID` and
   `HARMUS_WORKSPACE` are exported to `bash`, and the agent's file scope is
   the task's declared files.
3. **Collect.** After the task, Harmus stages everything inside the worktree,
   then diffs against the base commit. The change is a patch plus the list of
   changed paths. Files outside the task's declared scope are reported as
   `out_of_scope` and are not integrated.
4. **Clean up.** The worktree is removed with `git worktree remove --force`
   and pruned, unless `workspaces.keep` is true or integration needs it.
5. **Recover.** A crash leaves the worktree behind. Harmus finds workspaces
   from disk and `git worktree list`, so there is no metadata file to fall out
   of sync: `harmus workspaces` lists what exists, a resumed task with the same
   id reopens its worktree (`open_or_create`) instead of starting over, and
   `harmus workspaces clean` removes live worktrees and stale directories.

`.harmus/worktrees/` is inside the agent directory, which is already ignored
by Harmus and is never treated as a user change.

## Integration

When a task finishes in an isolated workspace, the orchestrator collects its
patch and integrates it. Nothing is applied blindly.

### Checks before a patch is applied

| Check | Result when it fails |
| --- | --- |
| The patch is a valid unified diff that applies cleanly to the target | `invalid` |
| No independent task in the same run changed the same path | `conflict` |
| The path has no uncommitted user change | `user_change` — the user's content is kept |
| Every path is inside the task's declared scope | `out_of_scope` |
| The task completed and was not rejected | `skipped` |
| The applied file is not something the write tools would refuse (for example a device path) | `invalid`, and the patch is rolled back |

A dependent task may touch a file its dependency touched: that is a planned
sequence, not a conflict. Only independent tasks that overlap are reported.

### Statuses

`integrated`, `empty`, `conflict`, `invalid`, `user_change`, `out_of_scope`,
`skipped`. A report counts each, and the run's summary says what still needs a
human.

### After integration

- With `integrationVerify` enabled, the project checks run over the
  integrated paths. A failing check is reported and the task is not presented
  as verified.
- A successful patch application is not proof of correctness: the review gate
  and the verification step are separate, and both are reported separately.
- If safe integration cannot be established, Harmus stops integrating, keeps
  the workspace, and reports the conflict instead of overwriting anything.

## Protecting user changes

- Uncommitted user edits are recorded at session start
  (`session.set_pre_dirty`) and again before each turn.
- Integration refuses to touch a path that is dirty in the user's tree.
- The agent's own directory (`.harmus/`, including worktrees, sessions,
  checkpoints, and artifacts) is never counted as a user change.
- Checkpoints still snapshot files before Harmus writes them, including inside
  a worktree.
- A patch that would produce content the write tools reject is rolled back
  immediately, so a refused integration leaves the tree as it was.

## Commands and RPC

```sh
harmus workspaces           # mode, availability, tracked workspaces
harmus workspaces list      # same, explicit
harmus workspaces clean     # remove stale worktrees and records
harmus workspaces --json    # machine-readable
```

| Method | Purpose |
| --- | --- |
| `workspaces.list` | tracked workspaces with task id, path, base commit, and whether git still registers them |
| `workspaces.clean` | prune stale worktrees and directories |

`config.get` and `agents.list` also report `workspaces` (mode, availability,
parallel-write settings), so a client can show the policy without a second
call.

The TUI shows the same state as an `agents ▸` header on the task board, marks
tasks that ran isolated, and prints the integration status next to each task.
