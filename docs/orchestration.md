# Orchestration: subagents, tasks, and workflows

Harmus can break a substantial objective into a task graph and run each task
through a specialized agent role. The parent agent stays responsible for the
objective; the orchestrator schedules work, enforces budgets, detects
conflicts, and reports what happened.

This is controlled autonomy. Delegation is disabled by default, write roles
need a second opt-in, and every approval rule that applies to the parent
applies to a subagent.

## Specialized agents

A role is a configuration over the existing agent loop, not a separate
implementation. The role decides which built-in tools are available, whether
files may be modified, and which model kind it routes to.

| Role | Mode | Purpose |
| --- | --- | --- |
| `research` | read-only | Investigates modules, dependencies, and existing implementations |
| `planning` | read-only | Produces ordered steps with dependencies, files, and checks |
| `coding` | writes | Implements an assigned change |
| `testing` | writes | Writes and runs tests for assigned behavior |
| `review` | read-only | Independently reviews changes for defects and missing tests |
| `debugging` | writes | Reproduces a failure, finds the cause, applies the smallest fix |

Read-only roles receive only `read`, `glob`, `grep`, `ls`, `find_symbol`,
`git`, and `project`. Write roles additionally receive `write`, `edit`,
`apply_patch`, `bash`, `diagnostics`, `test`, and `verify`.

`harmus agents` lists the roles, their mode, and the delegation settings in
effect.

### Delegation from the agent loop

With `subagents.enabled = true`, the model can call:

```json
{ "tool": "delegate", "role": "research", "task": "Find where the plan is persisted" }
```

The call runs a full agent loop for that role and returns a structured
outcome: summary, turns, tool calls, tools used, token usage, and files
changed. Write roles are refused unless `subagents.allowImplementation` is
also `true`.

A subagent cannot delegate again, so delegation never recurses.

### Budgets and cancellation

| Setting | Default | Effect |
| --- | --- | --- |
| `subagents.enabled` | `false` | Enables `delegate` and orchestration |
| `subagents.allowImplementation` | `false` | Allows coding, testing, debugging roles |
| `subagents.maxDelegations` | `2` | Delegations per turn; also caps tasks per orchestration run |
| `subagents.maxSteps` | `12` | Model turns per subagent |
| `subagents.maxToolCalls` | `40` | Tool calls per subagent |
| `subagents.maxParallel` | `2` | Read-only subagents running at once |
| `subagents.timeoutSecs` | `300` | Wall-clock cap per subagent |
| `subagents.tokenBudget` | `200000` | Token cap per subagent and per orchestration run |

A watchdog enforces the deadline even while a provider request is blocked.
Cancelling the parent turn (Esc in the TUI, Ctrl+C in the CLI) propagates to
running subagents and cancels the rest of the graph.

## Task graph

A plan is a list of steps. Each step carries:

- `id` — stable identifier (`t1`, `t2`, … by default)
- `title` and `description` — what to do
- `agent` — the role that should do it
- `priority` — scheduling order among ready steps
- `files` — files in scope
- `verification` — checks required before reporting success
- `status`, `attempts`, `max_attempts`, `note`
- timing fields (`started_at`, `ended_at`) and results

Dependencies form a DAG. A step is **ready** when every dependency is
complete; it is **blocked** when any dependency failed, was cancelled, or is
itself blocked. Cycles are rejected.

Task states: `pending`, `ready`, `in_progress`, `blocked`,
`awaiting_approval`, `completed`, `failed`, `cancelled`.

### Scheduling rules

- Only ready steps run.
- Write roles run one at a time, so two agents never write the workspace
  simultaneously.
- Read-only roles may share a batch up to `maxParallel`, and only when their
  declared files do not overlap.
- A failed step is retried while `attempts < max_attempts`, then fails.
  Its dependents become blocked; unrelated tasks keep running.
- If two independent steps change the same file, the run reports a
  **conflict** instead of presenting the result as coherent.

### Persistence and recovery

The plan is written to the session transcript after every transition, along
with a `workflow` name when the plan came from one. On `harmus --resume`:

- steps that were `in_progress` were interrupted, so they return to
  `pending` with a note, and are retried rather than assumed complete;
- steps that were waiting for approval also return to `pending`, because the
  approval no longer applies after a restart;
- completed and failed steps keep their results;
- the number of recovered steps is recorded and reported by
  `harmus tasks` (`recoveredTasks` over JSON-RPC).

Harmus never re-runs a completed step on recovery, and never claims an
interrupted step produced a result.

## Workflows

A workflow is a reusable multi-step procedure stored as data: built-in
definitions plus optional `.harmus/workflows/*.json` files. A project
workflow with the same name replaces the built-in.

| Workflow | Steps |
| --- | --- |
| `feature-development` | research → plan → implement → test → review → report |
| `bug-investigation` | reproduce → investigate → fix → regression test → review |
| `refactoring` | analyze → plan → refactor → test → review |
| `code-review` | inspect → defects → security → prioritized report |
| `test-generation` | inspect → gaps → generate → run → report |
| `documentation` | inspect → plan → write → validate |

A workflow step names an `id`, `title`, `agent`, optional `objective`,
`dependsOn`, `files`, and `verification`. Running a workflow converts it to
the same task graph above, so budgets, retries, conflicts, and recovery are
shared.

```json
{
  "name": "release-check",
  "description": "Verify a release candidate",
  "steps": [
    { "id": "build", "title": "Build", "agent": "testing", "verification": ["build"] },
    { "id": "review", "title": "Review", "agent": "review", "dependsOn": ["build"] }
  ]
}
```

```sh
harmus workflows list
harmus workflows show feature-development
harmus workflows run feature-development "add a --dry-run flag" --yes
```

Workflows that change files require `subagents.enabled` and
`subagents.allowImplementation`. A workflow starts only with approval
(`--yes` or `workflows.requireApproval = false`).

## Verification of delegated work

Automatic verification selects checks from the changed paths: a
documentation-only change runs no build checks; any source, manifest, or
unknown file type runs the project's compile, lint, and test commands.
Delegated write tasks report their changed files, and the orchestrator can run
an independent review pass over them (`review_writes`) when review subagents
are enabled.

## JSON-RPC methods

| Method | Purpose |
| --- | --- |
| `tasks.list`, `tasks.show` | read the persisted task graph for a session |
| `tasks.cancel`, `tasks.retry` | cancel a task (or the whole graph) or reset one |
| `workflows.list`, `workflows.show` | inspect workflow definitions and diagnostics |
| `agents.list` | role names, modes, and tools |
| `repo.index`, `repo.symbol` | refresh/inspect the repository index |
| `skills.*`, `memory.*` | see [skills.md](skills.md) and [memory.md](memory.md) |
