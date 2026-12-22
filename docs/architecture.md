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
| `context.load` `{cwd}` | markdown files that will be injected |
| `config.get` `{cwd}` | merged configuration |
| `session.create` `{cwd, model?, tools?}` | new session; `tools` registers plugin tools |
| `session.resume` `{id}` | reopen a saved session with its history |
| `session.send` `{sessionId, text, verify?}` | run one request through the loop |
| `session.info` | session metadata, usage, plan, tasks, changes |
| `session.changes` | files changed by the agent |
| `task.begin` / `task.end` / `task.list` | task workspaces |
| `repo.map` / `repo.dependencies` / `repo.impact` | repository overview and dependency graph |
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
`turn_end`, `plan`, `compaction`, `verification`, `subagent`, and
`notice`.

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
usage counters, and continues appending to the same file. Session
transcripts are excluded from Git status summaries because they are
Harmus state, not user changes.

## Design lineage

Harmus's engine is a from-scratch Rust rebuild of the behavior of an
upstream coding-agent (its toolset, session format,
context-file conventions, and provider patterns), re-expressed for
Harmus's architecture. The project shares no code with, and is not
endorsed by, any upstream vendor.
