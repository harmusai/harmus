# Orchestration: agents, tasks, and workflows

Harmus can break a substantial objective into a task graph and run each task
through a specialized agent role. The parent agent stays responsible for the
objective; the orchestrator schedules work, enforces budgets, supervises the
agents, isolates their writes, integrates the result, and reports what
happened.

This is controlled autonomy. Delegation is disabled by default, write roles
need a second opt-in, parallel writes need a third, and every approval rule
that applies to the parent applies to a subagent. A subagent cannot widen its
own permissions.

## Specialized agents

A role is a configuration over the existing agent loop, not a separate
implementation. The role decides which built-in tools are available, whether
files may be modified, which model routes to it, and which limits apply.

| Role | Mode | Purpose |
| --- | --- | --- |
| `research` | read-only | Investigates modules, dependencies, and existing implementations |
| `planning` | read-only | Produces ordered steps with dependencies, files, and checks |
| `architecture` | read-only | Designs module boundaries, data flow, and integration contracts |
| `coding` | writes | Implements an assigned change |
| `frontend` | writes | Implements UI, styling, and client-side behavior |
| `backend` | writes | Implements services, persistence, and API behavior |
| `testing` | writes | Writes and runs tests for assigned behavior |
| `debugging` | writes | Reproduces a failure, finds the cause, applies the smallest fix |
| `security` | read-only | Audits changes for trust boundaries, injection, secrets, unsafe input |
| `review` | read-only | Independently reviews changes for defects and missing tests |
| `documentation` | writes | Writes and updates documentation for a delivered change |

Read-only roles receive only `read`, `glob`, `grep`, `ls`, `find_symbol`,
`git`, and `project`. Write roles additionally receive `write`, `edit`,
`apply_patch`, `bash`, `diagnostics`, `test`, and `verify`. A role's tool set
can be narrowed in configuration but never widened.

`harmus agents` lists every role with its mode, effective model, step and
token budget, and timeout.

### Per-role configuration

```json
{
  "agents": {
    "planning": { "model": "anthropic/claude-sonnet-4-5-20250929" },
    "coding": {
      "model": "openai/gpt-5.1",
      "fallbacks": ["openrouter/anthropic/claude-sonnet-4-5"],
      "maxSteps": 24,
      "maxToolCalls": 60,
      "tokenBudget": 400000,
      "timeoutSecs": 900
    },
    "review": {
      "model": "anthropic/claude-sonnet-4-5-20250929",
      "tools": ["read", "grep", "git"]
    }
  }
}
```

| Key | Effect |
| --- | --- |
| `model` | Model for this role (`provider/model`) |
| `fallbacks` | Models tried in order when the primary provider fails |
| `maxSteps` | Model turns for one task (1–200) |
| `maxToolCalls` | Tool calls for one task (1–1000) |
| `tokenBudget` | Token cap for one task |
| `timeoutSecs` | Wall-clock cap for one task (10–86400) |
| `tools` | Allowed tool names, intersected with the role's own tools |

An unknown role name is ignored, an out-of-range number is clamped, and a
model that cannot call tools is refused for a role that needs them (see
[model routing](#model-routing)).

### Delegation from the agent loop

With `subagents.enabled = true`, the model can call:

```json
{ "tool": "delegate", "role": "research", "task": "Find where the plan is persisted" }
```

The call runs a full agent loop for that role and returns a structured
outcome: summary, turns, tool calls, tools used, token usage, files changed,
artifacts, and any validation problems. Write roles are refused unless
`subagents.allowImplementation` is also `true`.

A subagent cannot delegate again, so delegation never recurses.

### Budgets and cancellation

| Setting | Default | Effect |
| --- | --- | --- |
| `subagents.enabled` | `false` | Enables `delegate` and orchestration |
| `subagents.allowImplementation` | `false` | Allows coding, frontend, backend, testing, debugging, documentation |
| `subagents.maxDelegations` | `2` | Delegations per turn |
| `subagents.maxSteps` | `12` | Model turns per subagent (unless a role overrides) |
| `subagents.maxToolCalls` | `40` | Tool calls per subagent |
| `subagents.maxParallel` | `2` | Read-only subagents running at once |
| `subagents.timeoutSecs` | `300` | Wall-clock cap per subagent |
| `subagents.tokenBudget` | `200000` | Token cap per subagent and per orchestration run |

A watchdog enforces the deadline even while a provider request is blocked.
Cancelling the parent turn (Esc in the TUI, Ctrl+C in the CLI) propagates to
running agents and cancels the rest of the graph.

## Agent communication

Agents report structured facts, not just prose. A role is told which kinds it
should produce, and each fact is a fenced block in its answer:

````markdown
```harmus-artifact
{"kind":"test_result","title":"cargo test","data":{"ok":true,"command":"cargo test"}}
```
````

| Kind | Meaning |
| --- | --- |
| `research` | What the agent learned (files, symbols, findings) |
| `requirements` | What the implementation must satisfy |
| `decision` | A design or sequencing decision and its reason |
| `ownership` | Which files this task touched or claims |
| `test_result` | A command that ran and its outcome |
| `blocker` | Something that stops the work |
| `integration` | What still needs wiring after this task |
| `review` | A review verdict with severity |

The samples a task prompt carries use the fence tag `harmus-artifact-example`,
which the parser ignores, so an agent that echoes its instructions back cannot
fabricate a fact.

Artifacts are validated on receipt (kind, non-empty title, size), recorded on
the session (`artifacts.list`), shown by `harmus artifacts` and `/artifacts`,
surfaced as `harmus/event` `artifact` events, and attached to the report.
Ownership artifacts from independent tasks that name the same file are
reported as an ownership conflict before integration runs.

A `blocker` artifact fails the task; the parent does not accept "done" from an
agent that also reported a blocker.

### Result validation

Before a result is accepted the parent checks:

- the agent did not report a blocker;
- a write task that declared `verification` ran `test`, `verify`, `build`, or
  a matching `bash` command — a summary alone is not evidence;
- the result is not empty and not a stall (the same tool call repeated);
- every changed file is inside the task's declared scope;
- the result did not exceed its step, tool-call, token, or time budget.

A rejected result is retried while `attempts < max_attempts`, then the task
fails and its dependents become blocked. Rejections are listed in the report
(`validation`), not swallowed.

## Task graph

A plan is a list of steps. Each step carries:

- `id` — stable identifier (`t1`, `t2`, … by default)
- `title` and `description` — what to do
- `agent` — the role that should do it
- `priority` — scheduling order among ready steps (1 high … 3 low)
- `files` — files in scope; a write outside them is a scope violation
- `verification` — checks required before reporting success
- `status`, `attempts`, `max_attempts`, `note`
- `deadline_secs` — per-task wall-clock cap
- timing fields (`started_at`, `ended_at`) and results

Dependencies form a DAG expressed with task ids (`"depends_on": ["t1"]`,
`"t1"`, `1`, or `["t1","t2"]`). A step is **ready** when every dependency is
complete; it is **blocked** when any dependency failed, was cancelled, or is
itself blocked. Cycles and dangling references are rejected, and the plan is
left untouched when an update is refused.

Task states: `pending`, `ready`, `in_progress`, `blocked`,
`awaiting_approval`, `completed`, `failed`, `cancelled`.

### Dynamic planning

The `update_plan` tool and the task RPC methods can change the graph while it
runs:

| Operation | Behavior |
| --- | --- |
| `add` | Add a task with dependencies by id or position; a cycle is refused |
| `remove` | Remove a task; refused while another task depends on it or it is running |
| `depend` | Replace a task's dependencies; a cycle is refused |
| `update` | Patch title, description, note, status, priority, files, verification, deadline |
| `retry` | Reset a failed or cancelled task to `pending` |
| `cancel` | Cancel one task, or the whole graph |

Ids are resolved after all steps are known, so a task may depend on a task
declared later in the list. Unknown ids produce an error that lists the known
ones instead of being dropped.

### Scheduling rules

- Only ready steps run.
- Read-only roles share a batch up to `maxParallel`, and only when their
  declared files do not overlap.
- Write roles run one at a time in the shared tree unless isolated workspaces
  **and** parallel writes are both enabled (see [workspaces.md](workspaces.md)).
- A run with an interactive approval gate executes its batch serially: the
  approval callback is not shareable across threads, and Harmus never drops a
  gate to gain concurrency.
- A failed step is retried while `attempts < max_attempts`, then fails.
  Its dependents become blocked; unrelated tasks keep running.
- A paused run finishes the agents already in flight and starts no new task
  until it is resumed (`session.pause` / `/pause`).
- Task cancellation is per task (`session.taskCancel`, `/cancel <id>`) and
  does not stop the rest of the run.

### Persistence and recovery

The plan is written to the session transcript after every transition, along
with a `workflow` name when the plan came from one. Isolated workspaces are
recorded in `.harmus/workspaces.json`, artifacts in
`.harmus/sessions/<id>/artifacts.jsonl`. On `harmus --resume`:

- steps that were `in_progress` were interrupted, so they return to
  `pending` with a note, and are retried rather than assumed complete;
- steps that were waiting for approval also return to `pending`, because the
  approval no longer applies after a restart;
- completed and failed steps keep their results;
- the number of recovered steps is recorded (`recoveredTasks` over RPC) and
  shown by `harmus tasks`;
- a workspace left behind by a crash is reopened by task id —
  `harmus workspaces` lists it and `harmus workspaces clean` removes stale
  ones.

Harmus never re-runs a completed step on recovery, and never claims an
interrupted step produced a result.

## Supervision and metrics

The parent inspects each task while it runs and at completion:

| Condition | Reaction |
| --- | --- |
| Same tool call repeated past `maxRepeatedCalls` | Stop the agent, reject the result as stalled |
| Wall-clock deadline reached | Cancel the agent, fail the attempt |
| Step, tool-call, or token budget exceeded | Stop the agent, fail the attempt |
| Changed a file outside the declared scope | Reject as an out-of-scope change; integration refuses it |
| Reported success without running a declared check | Reject as "no evidence" |
| Empty output or a reported blocker | Reject the result |
| Provider failure | Try the role's fallbacks, then fail the attempt with the provider's hint |

Every task reports turns, tool calls, tokens, and elapsed time as
`task_progress` events. The report carries `metrics` (scheduler time, agent
time, integration time, task count, batch count, observed parallelism),
per-task usage, and total usage — no external monitoring service required.

## Model routing

When a task starts, the orchestrator resolves a route for its role:

1. `agents.<role>.model`, then
2. `routing.<planning|implementation|review|summarization>`, then
3. the session model.

The route is validated before dispatch: a model whose provider declares no
tool support is refused for a role that needs tools, and a model whose context
window cannot hold the request is refused. `agents.<role>.fallbacks` are tried
in order when the primary provider fails; the winning model is recorded on the
task and reported. Harmus never silently switches to a model the role cannot
use.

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
the same task graph above, so budgets, retries, integration, review, and
recovery are shared.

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

## Review gate

A completed write task can get an independent review pass that receives the
task's diff plus the surrounding source. Findings carry severity, category,
file, line, explanation, and a suggested correction.

| `review.gate` | Behavior |
| --- | --- |
| `advisory` (default) | Review runs, findings are reported, nothing is blocked |
| `blocking` | A high-severity finding, or a medium finding in a correctness, security, regression, or requirement category, blocks integration of that task |
| `off` | No review pass |

A blocked task is marked failed with the finding attached, its change is not
integrated, and its dependents become blocked. The review role is read-only,
so it cannot modify the code it is judging.

## Verification of delegated work

Automatic verification selects checks from the changed paths: a
documentation-only change runs no build checks; any source, manifest, or
unknown file type runs the project's compile, lint, and test commands.
Integration optionally re-runs the project checks over the integrated paths
(`integrationVerify`), and a failed check is reported rather than assumed
away.

## JSON-RPC methods

| Method | Purpose |
| --- | --- |
| `tasks.list`, `tasks.show` | read the persisted task graph for a session |
| `tasks.cancel`, `tasks.retry` | cancel a task (or the whole graph) or reset one |
| `session.pause`, `session.resume` | hold or continue scheduling |
| `session.taskCancel` | cancel one task by id |
| `session.orchestration` | the last orchestration report |
| `workflows.list`, `workflows.show` | inspect workflow definitions and diagnostics |
| `agents.list` | roles, modes, effective model, budgets, limits |
| `workspaces.list`, `workspaces.clean` | isolated workspaces and cleanup |
| `artifacts.list` | structured artifacts for a session |
| `mcp.list`, `mcp.call` | configured MCP servers and tool invocation |
| `repo.index`, `repo.symbol` | refresh/inspect the repository index |
| `skills.*`, `memory.*` | see [skills.md](skills.md) and [memory.md](memory.md) |

`session.create`, `session.resume`, and `session.send` include `orchestration`
(paused state, pause duration, last report) so a client can render supervision
state without polling.
