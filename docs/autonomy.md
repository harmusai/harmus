# Autonomy and approvals

Harmus runs work on your machine, so every capability that changes something
is gated. Autonomy levels decide how much runs without asking; the approval
policy decides what is always asked. Neither can be relaxed by the model, a
skill, a plugin, or a subagent.

## Levels

```json
{ "autonomy": "supervised" }
```

| Level | Behaviour |
| --- | --- |
| `assisted` (1) | Every mutating tool (`write`, `edit`, `apply_patch`, `bash`) needs approval |
| `supervised` (2, default) | Normal work runs; destructive commands and publishing actions need approval |
| `trusted` (3) | Work runs within the configured permissions; publishing still needs approval |

`harmus autonomy` prints the active level, what it means, and whether
destructive commands are allowed.

## What always needs approval

These are refused unless you approve them, at every autonomy level, and even
with `security.allowDestructive`:

- `git commit`, `git push`, `git merge`, `git tag`, `git reset --hard`,
  branch deletion, `gh pr create`, and other publishing commands;
- `curl … | sh` and `wget … | bash`;
- the destructive patterns in `security.rs` (`rm -rf`, `sudo`, writes to
  system paths, force pushes, and so on) unless
  `security.allowDestructive` is set.

`security.confirmBash: true` asks before every shell command regardless of the
level. In a non-interactive host (a pipe, a script, CI) an unapproved command
is refused and reported; pass `--yes` to approve commands for one run.

## How approval is requested

Each request carries a `reason`:

| Reason | Meaning |
| --- | --- |
| `side-effect` | Publishing or history-rewriting command; never automatic |
| `destructive` | Matches a destructive pattern |
| `confirm-bash` | `confirmBash` is on |
| `autonomy` | The autonomy level requires approval for this call |

The TUI shows the command and reason on the detail line and accepts `y`/`n`.
The CLI prompts on stderr and reads one line; with `--yes` the hook approves
everything, which is why it is an explicit flag rather than a setting.

## Workflows and subagents

- A workflow that writes files requires `workflows.enabled`,
  `subagents.allowImplementation`, and approval before it starts
  (`workflows.requireApproval`, default true). `--yes` is the approval.
- A subagent inherits the parent's autonomy level, approval hook, and
  `.harmusignore` handling. It cannot raise its own permissions, cannot
  delegate further, and stops at the same approval prompts.
- Write roles run one at a time, so two agents cannot interleave writes, unless
  isolated workspaces and parallel writes are both enabled. In that case each
  write task gets its own git worktree, and the change is integrated through
  the checks in [workspaces.md](workspaces.md): overlapping edits by
  independent tasks, paths with uncommitted user changes, out-of-scope writes,
  and patches that do not apply are refused and reported.
- A worktree task runs with its own tool context rooted at the worktree and
  with no session handle, so it cannot change the parent transcript or reach
  the user's checkout.
- A run with an interactive approval gate is serialized. Harmus will not trade
  an approval gate for concurrency.
- The parent validates what a subagent claims: a write task that declared a
  check and ran none is rejected as "no evidence", a reported `blocker` fails
  the task, and a change outside the declared files is refused.

## External tool servers (MCP)

- No MCP server is started unless it is named under `mcp.servers` and
  `mcp.enabled` is true. Nothing is fetched or launched implicitly.
- `allowTools` and `denyTools` are enforced before the server is contacted;
  `requireApproval` defaults to true, so each call goes through the same
  approval hook as a shell command.
- Requests time out, child processes are shut down when the session ends, and
  server output plus configured environment values are redacted before they
  reach the transcript.
- A subagent inherits the configured server set and rules; it cannot add a
  server or relax a denial.
- See [mcp.md](mcp.md) for the configuration reference.

## Resource limits

| Setting | Default | Bounds |
| --- | --- | --- |
| `maxTurns` | 48 | Model turns per request |
| `turnTimeout` | project default | Wall clock per turn |
| `subagents.maxSteps` | 12 | Turns per subagent |
| `subagents.maxToolCalls` | 40 | Tool calls per subagent |
| `subagents.tokenBudget` | 200000 | Tokens per subagent |
| `subagents.timeoutSecs` | 300 | Wall clock per subagent |
| `subagents.maxDelegations` | 2 | Delegations per turn and tasks per run |
| `subagents.maxParallel` | 2 | Concurrent read-only subagents |
| `workspaces.maxParallelWrites` | 3 | Concurrent write tasks in isolated worktrees |
| `agents.<role>.tokenBudget` | — | Tokens per task for one role |
| `agents.<role>.timeoutSecs` | — | Wall clock per task for one role |
| `mcp.servers.<name>.timeoutSecs` | 30 | Per-request timeout for an external tool |
| `index.maxFiles` | 5000 | Files in the repository index |
| `memory.maxInjected` | 12 | Memory entries in the prompt |

Cancellation (Esc in the TUI, Ctrl+C in the CLI) stops the provider request,
the running tool, the remaining task graph, and any subagents.

## Audit trail

Every task transition is written to the session transcript, together with the
tool calls and their results. `harmus tasks` and `harmus sessions show <id>`
reconstruct what ran, which agent did it, and what it changed, after the
process is gone. Checkpoints snapshot files before Harmus writes them, so a
bad change can be reviewed and restored.

## Recommended posture

Start at `supervised` with `subagents.enabled: false`. Enable delegation once
you are comfortable with the plans it produces, then enable
`subagents.allowImplementation` when you are ready to let coding subagents
write. Keep `security.allowDestructive` off unless you have a specific reason.
