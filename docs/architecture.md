# Architecture

Harmus is deliberately split in three layers with one wire between them.

```
┌─────────────────────────────┐        ┌──────────────────────────────┐
│  packages/harmus            │        │  crates/harmus-tui           │
│  TypeScript on Bun           │        │  Rust on OpenTUI             │
│  - command routing          │        │  - chat interface            │
│  - configuration UX         │        │  - streaming transcript      │
│  - plugin runtime           │        │  - embeds harmus-core as lib  │
│  - model catalog            │        └──────────────────────────────┘
└────────────┬────────────────┘
             │ JSON-RPC over stdio (one JSON object per line)
             ▼
┌───────────────────────────────────────────────────────────────────┐
│  crates/harmus-core — the engine                                   │
│  agent loop · tools · sessions · context files · ignore · providers │
└───────────────────────────────────────────────────────────────────┘
```

## Why this split

- **The engine is Rust** (`harmus-core`). The agent loop, planning,
  context compaction, verification, the built-in tools, Git awareness,
  session persistence, markdown-context loading, `.harmusignore`, and
  model provider live here — small, fast, and testable without any
  network.
- **The interface is OpenTUI** (`harmus-tui`). It links `harmus-core`
  directly as a Rust library and runs agent turns on worker threads. The UI
  thread drains their events without blocking on the session or the provider.
- **The app layer is TypeScript on Bun** (`packages/harmus`). Everything
  ergonomic — the CLI, config commands, the model catalog, and the plugin
  runtime — is where plugin authors live, so it belongs in the language
  plugins are written in.

## TUI event loop and rendering

`harmus-tui` runs the agent on a worker thread and sends UI messages over an
`mpsc` channel. The UI thread never blocks on the session lock or on provider
I/O. A pump drains the channel at about 30 Hz, coalesces text deltas, and
redraws only when the state is dirty. Agent history is snapshotted before each
provider request, so UI reads never wait for a stream.

The transcript (`crates/harmus-tui/src/transcript.rs`) owns the conversation
model. It renders entries into rows and appends only new rows to the OpenTUI
scrollback. The footer (prompt, status, hints) is laid out separately and its
height scales with the terminal. Resizes recompute the layout and replay the
transcript. Cancellation sets an atomic flag that the provider checks between
stream chunks; the worker returns `cancelled`, the UI shows a neutral notice,
and the session is ready for the next turn.

Rows wrap by terminal cells, not characters: CJK and emoji count as two cells
and combining marks as zero, so a wide character is never split and the right
edge stays aligned. Width is clamped to at least one cell, and the footer
collapses from seven rows to one as height shrinks, so very small windows
still show a usable prompt instead of overflowing the screen.

Task and workflow events drive a compact board in the status area: the
workflow name, completed/total counts, the running task with its assigned
role, and failures. `/tasks` prints the board or the session plan and
`/workflow` lists, shows, and runs workflows on a worker thread, so the
interface stays responsive while subagents run.

Before OpenTUI is initialized, `harmus-tui` verifies that stdin and stdout are
TTYs and exits with code 2 and an actionable message otherwise. If the PTY
disappears mid-session (SSH hangup, terminal closed), the native drain fails
with EIO; the UI reports that the session was saved and can be resumed with
`--continue`. `harmus-tui version` and `--help` work without a TTY, so binary
discovery and `doctor` can probe the executable.

## The JSON-RPC protocol

The TS CLI spawns `harmus-core rpc` and speaks JSON-RPC 2.0 over stdio,
one JSON object per line.

**Client → core (requests):**

| Method | Purpose |
| --- | --- |
| `initialize` | handshake: versions, agent dir |
| `ping` | liveness |
| `models.list` `{provider?, query?}` | provider catalogs + local models |
| `model.resolve` `{model?}` | what a model id resolves to |
| `tools.list` | built-in tool specs |
| `context.load` `{cwd}` | explainable context report: loaded files, sizes, estimated tokens, budget, and omitted files with reasons |
| `config.get` `{cwd}` | merged configuration, including per-role agents, workspaces, review gate, and MCP servers |
| `session.create` `{cwd, model?, tools?}` | new session; `tools` registers plugin tools |
| `session.resume` `{id}` | reopen a saved session with its history |
| `session.send` `{sessionId, text, verify?}` | run one request through the loop |
| `session.info` | session metadata, usage, plan, tasks, changes |
| `session.changes` | files changed by the agent |
| `task.begin` / `task.end` / `task.list` | task workspaces |
| `repo.map` / `repo.dependencies` / `repo.impact` | repository overview and dependency graph |
| `repo.index` / `repo.symbol` | refresh the incremental index; definitions in one file |
| `tasks.list` / `tasks.show` | read the persisted task graph |
| `tasks.cancel` / `tasks.retry` | change task state and persist it |
| `session.pause` / `session.resume` | hold or continue task scheduling |
| `session.taskCancel` | cancel one task by id |
| `session.orchestration` | the last orchestration report |
| `workspaces.list` / `workspaces.clean` | isolated worktrees and cleanup |
| `artifacts.list` | structured agent artifacts for a session |
| `mcp.list` / `mcp.call` | MCP servers, discovered tools, and invocation |
| `workflows.list` / `workflows.show` | workflow definitions and diagnostics |
| `agents.list` | agent roles with mode, effective model, budgets, and tool set |
| `skills.list` / `skills.validate` / `skills.setStatus` | skill catalog and lifecycle |
| `memory.list` / `memory.search` | project memory |
| `review.run` | read-only code review |
| `session.plan` `{sessionId, goal}` | plan without offering tools |
| `session.cancel` `{sessionId}` | cancel the running request |
| `session.list` / `session.load` | saved sessions and transcripts |
| `session.search` / `rename` / `delete` / `summary` / `stats` | session management |
| `provider.test` `{model?}` | provider connectivity and tool-call capability check |
| `git.status` / `git.diff` / `git.summary` | read-only repository inspection |
| `shutdown` | clean exit |

**Core → client (notifications):** `harmus/event` carries the agent
stream — `turn_start`, `text_delta`, `tool_start`, `tool_end`, `usage`,
`turn_end`, `plan`, `compaction`, `verification`, `subagent`, `task`,
`workflow`, `artifact`, and `notice`. Task events carry `task_started`,
`task_progress` (turns, tool calls, tokens, elapsed, isolated workspace),
`task_finished`, `task_blocked`, and `integration` updates.

**Core → client (requests):** when the model calls a *plugin* tool, the
core sends a `harmus/externalTool` request with `{name, input}` and blocks
the loop until the client responds `{output, error}`. That is how a tool
written in TypeScript on Bun executes inside a Rust agent loop.

## The agent loop

One `session.send` request:

1. the user message is persisted to `.harmus/sessions/<id>.jsonl`;
2. the system prompt is assembled (identity, environment, `.harmusignore`
   patterns, every context file with its role, plugin tool list);
3. the provider streams a response — text deltas are events;
4. tool calls execute sequentially (built-in in Rust, plugin tools via the
   callback above); results return as tool-result blocks;
5. tool arguments are parsed leniently (code fences, prose around the
   object, trailing commas); unrepairable arguments return a clear error
   so the model can retry instead of running a tool with empty input.
   Repeated identical calls, repeated error/call cycles, the turn cap
   (`maxTurns`, default 48), and the per-turn deadline (`turnTimeout`)
   stop runaway loops; cancellation is checked between calls and while a
   shell command runs;
6. each turn opens a task workspace with the goal and records affected
   files; failed tools are classified with recovery guidance before the
   result goes back to the model;
7. every message is appended to the JSONL transcript as it happens;
8. when the estimated history exceeds the compaction threshold, older
   messages are replaced by a summary while recent messages, the task
   summary, and the system prompt are preserved;
9. if verification is requested and files changed, project checks run and
   the result is attached to the turn. Edits made after a successful run
   invalidate the verification, so a corrective edit forces the checks to
   run again; the CLI never reports an unverified change as verified;
10. the turn ends with a completion report: goal, files, commands,
    verification, plan, and remaining issues.

Planning mode uses the same provider without tools: the goal goes in, a
JSON plan comes out, and the plan is stored on the session. `update_plan`
lets the model revise it during execution.

## Task graph and orchestration

A plan is a DAG of tasks (`crates/harmus-core/src/plan.rs`): id, objective,
assigned role, priority, files, verification, status, attempts, timing, and
results. `Plan` enforces the invariants the rest of the system relies on:
dependencies cannot form cycles, a step cannot start before its dependencies
complete, and a failed dependency blocks its dependents.

`orchestrator.rs` runs a plan: it selects ready steps, groups non-overlapping
read-only work up to `subagents.maxParallel`, serializes write roles unless
isolated workspaces and parallel writes are both enabled, enforces per-task
budgets, deadlines, and file scopes, records every transition, and reports
conflicts when two independent tasks change the same file. `subagent.rs`
defines the eleven roles as tool subsets, limits, and model routing over the
same agent loop, plus the watchdog that cancels a subagent that overruns its
deadline.

Four modules support it:

| Module | Responsibility |
| --- | --- |
| `artifacts.rs` | Parses and validates the structured facts agents report (`research`, `requirements`, `decision`, `ownership`, `test_result`, `blocker`, `integration`, `review`), stores them per session, and decides whether a result is acceptable evidence |
| `workspace.rs` | Creates, reopens, lists, and removes git worktree workspaces per task; collects each task's change as a patch with its out-of-scope paths |
| `integration.rs` | Applies collected changes: rejects invalid patches, overlaps between independent tasks, paths with uncommitted user changes, and out-of-scope writes; verifies afterwards when asked |
| `routing.rs` | Resolves and validates the model for a role, refuses a model without tool support or with too small a context window, and wraps providers in an ordered failover |

### Concurrency model

Read-only tasks share a batch. Write tasks are isolated per task when
`workspaces.isolation` allows it, and only then may several run at once
(`workspaces.parallelWrites`, capped by `maxParallelWrites`). A run with an
interactive approval gate is serialized, because the gate callback is not
shareable across threads and Harmus never drops a gate for speed. Provider
requests are bounded by the batch size, so a run cannot fan out without limit.

Isolation is a git worktree, so a write task cannot reach the user's checkout,
and its change is a patch that is integrated explicitly. Left-behind worktrees
from a crash are discovered from disk and `git worktree list`; there is no
side metadata file to reconcile.

Plans are persisted as `plan` records in the transcript. On resume, steps that
were running or awaiting approval return to `pending` with an explanatory note
so an interrupted operation is retried rather than assumed complete. Completed
steps are never re-run, and an interrupted step never counts as a result.

`plan.rs` also supports dynamic planning while a run is in flight: tasks can be
added, removed, re-scoped, re-prioritized, re-linked, retried, or cancelled,
with dependency cycles and dangling ids rejected. See
[orchestration.md](orchestration.md) and [workspaces.md](workspaces.md).

## Workflows

`workflow.rs` stores reusable multi-step procedures as data: a name, version,
description, and ordered steps with `dependsOn`, role, files, and verification.
Built-in workflows cover feature development, bug investigation, refactoring,
code review, test generation, and documentation. `.harmus/workflows/*.json`
adds or overrides project workflows. Running one converts it to the same task
graph above, so scheduling, budgets, retries, conflict detection, and recovery
are shared rather than reimplemented.

## MCP tools

`mcp.rs` is an MCP client for stdio servers. A configured server is spawned,
initialized, and asked for its tools; the tools are offered to the agent loop
alongside plugin tools and built-ins. The call path is the same one plugins
use — `tools::ExternalTools` — so there is a single external-tool execution
architecture, one approval gate, one redaction pass, and one place where
permissions are enforced. Tool arguments are validated against the advertised
JSON Schema before a request leaves the process, `allowTools`/`denyTools` are
checked before the server is contacted, and connections live for the session
so servers are not respawned per turn. Server environment variables and tool
output pass through secret redaction. See [mcp.md](mcp.md).

## Skills

`skills.rs` discovers Markdown skills under `.harmus/skills` and
`~/.harmus/skills`, parses optional frontmatter, validates metadata, and
reports diagnostics. Active skills contribute a compact index to the system
prompt; full instructions load on activation after compatibility checks.
Agent-proposed skills are written to `.harmus/skills/proposed` with
`status: proposed` and never overwrite an existing skill. Skills cannot grant
permissions: declared permissions are informational, and the approval policy
applies unchanged. See [skills.md](skills.md).

## Project memory

`memory.rs` keeps curated repository facts in `.harmus/memory.jsonl` and
`~/.harmus/memory.jsonl`: kind, text, source, files, tags, pin and expiry
state. Writes reject credential-shaped text and oversized entries; duplicate
text updates the existing entry. Retrieval scores token overlap plus pinned
and kind bonuses, and the system prompt carries a bounded index of pinned and
recent entries. See [memory.md](memory.md).

## Repository index

`index.rs` builds an incremental index of source files: path, language, size,
hash, imports, and symbols, plus a reverse-dependency graph. Unchanged files
are reused by hash, so a refresh after a small edit re-parses only what
changed. `symbols.rs` extracts definitions per language with line-oriented
heuristics rather than a universal parser. The index feeds impact analysis and
the `project` tool without loading the repository into model context. See
[orchestration.md](orchestration.md).

## Autonomy and approvals

`security.rs` holds the approval policy. `AutonomyLevel` (`assisted`,
`supervised`, `trusted`) decides when mutating tools need approval;
`bash_approval` classifies shell commands; publishing commands and
download-pipes always need approval. `tool_approval` combines both and runs
before every tool call, in the parent and in every subagent. See
[autonomy.md](autonomy.md).

## Model providers

One trait, four protocol implementations:

| Implementation | Used by |
| --- | --- |
| Anthropic native (`/v1/messages`, SSE) | Anthropic |
| OpenAI-compatible (`/chat/completions`, SSE) | OpenAI, OpenRouter, Groq, DeepSeek, Mistral, xAI, Together, Fireworks, custom endpoints, Ollama's `/v1`, LM Studio, llama.cpp |
| Google Gemini native (`streamGenerateContent`, SSE) | Google |
| Mock (offline, in-process) | the test-suite and `harmus doctor` |

Everything streams; everything supports tool calling; `models.list`
probes each provider live and falls back to a curated catalog when
unreachable. Requests retry transient failures (429, 5xx, transport errors)
with bounded backoff and honor `Retry-After`. Authentication, missing
endpoint, rate-limit, and server errors are reported with provider-specific
guidance, and stream interruptions are distinguished from empty completions.

Finish reasons are normalized into one `truncated` flag: OpenAI-compatible
`length`/`max_tokens`, Anthropic `max_tokens`, and Gemini `MAX_TOKENS`. The
agent treats a truncated turn as incomplete — it continues the answer or
returns an actionable error after repeated truncation — instead of reporting
success because bytes arrived.

## OpenTUI notes

`harmus-tui` uses the `opentui` crate (v0.9.18), which links OpenTUI's
native renderer. The native library is not vendored in the repo: run
`scripts/fetch-opentui-native.sh` (the installers do this automatically),
which downloads the per-platform build from OpenTUI's GitHub release into
`crates/opentui-native/lib` and exports `OPENTUI_LIB_DIR` for cargo.
Linking is static by default, so the resulting binary is self-contained.
The native library includes FFmpeg under LGPL-2.1-or-later — see the
license files shipped inside the downloaded archive; release archives
include those notices under `licenses/opentui/`.

Linux release binaries are linked inside Ubuntu 20.04 with a pinned Rust
toolchain, which makes glibc 2.31 the compatibility baseline for both
`harmus-core` and `harmus-tui` on x86_64 and ARM64. Building on
`ubuntu-latest` would raise the minimum to that image's glibc and break
hosts such as GitHub Codespaces (glibc 2.39). The release workflow rejects
a binary whose GLIBC symbol versions exceed 2.31 or that gains an
unexpected shared-library dependency, then executes the packaged archives
on glibc 2.39.

## Sessions

`.harmus/sessions/<timestamp>-<id>.jsonl` — a header record
(`type: session`, model, cwd, product), then append-only records:
`message`, `usage`, `plan`, `compact`, `meta` (rename), `summary`,
`task`, and `change` records. Checkpoints live in
`.harmus/checkpoints/<session>/`, outside the transcript.
Older transcripts remain readable because every new record type is
additive.

`harmus sessions` lists, shows, searches, resumes, renames, and deletes
transcripts. Resuming loads the recorded messages and plan, restores the
usage counters, and continues appending to the same file. Interrupted task
steps are recovered: `in_progress` and `awaiting_approval` steps return to
`pending` with a note, completed and failed steps keep their results, and the
recovery count is reported (`recoveredTasks`). Session
transcripts are excluded from Git status summaries because they are
Harmus state, not user changes.

## Design lineage

Harmus's engine is a from-scratch Rust rebuild of the behavior of an
upstream coding-agent (its toolset, session format,
context-file conventions, and provider patterns), re-expressed for
Harmus's architecture. The project shares no code with, and is not
endorsed by, any upstream vendor.
