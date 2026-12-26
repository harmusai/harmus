# Changelog

All notable changes to Harmus are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

Nothing yet.

## [0.8.0] - 2026-12-26

Multi-agent orchestration, isolated parallel execution, and external tools.
See [docs/releases/v0.8.0.md](docs/releases/v0.8.0.md) for testing evidence and
[docs/releases/v0.8.0-audit.md](docs/releases/v0.8.0-audit.md) for the baseline
audit.

### Added

- Eleven agent roles over the existing agent loop: `research`, `planning`,
  `architecture`, `coding`, `frontend`, `backend`, `testing`, `debugging`,
  `security`, `review`, and `documentation`. Each has its own tool subset,
  write permission, and default limits; no role reimplements the loop
- `agents.<role>.*` configuration for model, ordered fallbacks, `maxSteps`,
  `maxToolCalls`, `timeoutSecs`, `tokenBudget`, and a `tools` allow list that
  can only narrow a role's tool set, never widen it
- `artifacts.rs`: structured agent communication. Agents report facts as
  `harmus-artifact` blocks (`research`, `requirements`, `decision`,
  `ownership`, `test_result`, `blocker`, `integration`, `review`); they are
  parsed, validated, persisted per session, streamed as `artifact` events, and
  exposed through `artifacts.list` and `harmus artifacts`
- Result validation. A write task that requires a check and runs none is
  rejected with "no evidence of success"; a write task that changed no files is
  rejected; a reported `blocker` fails the task; a change outside the declared
  files is refused. Claims of success are not accepted on the agent's word
- Ownership conflicts from artifacts: two independent tasks that claim the
  same file are detected before integration
- `workspace.rs`: isolated git-worktree workspaces per write task, with
  creation, reuse, listing, collection as a patch, and removal. Worktrees are
  discoverable from disk after a crash, so interrupted work is recoverable
- `workspaces.parallelWrites` with `maxParallelWrites` (default 3, capped at
  8): bounded concurrent write tasks, each isolated. Off by default
- `integration.rs`: collect, inspect, detect overlap between independent
  tasks, refuse paths with uncommitted user changes, refuse out-of-scope
  writes, dry-run the patch, apply, verify, and report. Nothing is overwritten
  and a conflict stops that task instead of guessing
- `routing.rs`: per-role model resolution, capability validation (a model
  without tool support is refused for a role that needs tools), context-window
  checks, and an ordered provider fallback chain
- `review.gate` with `off`, `advisory`, and `blocking`. A blocking finding
  prevents integration of that task, and the review runs on the actual diff
  without write tools
- `mcp.rs`: Model Context Protocol client over stdio. Explicit server
  configuration, discovery, JSON-Schema argument validation, `allowTools` /
  `denyTools`, approval gate, per-request timeouts, per-session connection
  reuse, `secret` redaction, and `mcp.list` / `mcp.call`. MCP tools execute
  through the existing external-tool path, not a second architecture
- Dynamic task graphs: add, remove, depend, update, retry, and cancel tasks by
  stable id while a run is in flight, with cycle and dangling-id rejection
- Supervision: per-task turn/tool/token/time progress, stall and repeated-failure
  detection, pause and resume, per-task cancellation, bounded retry with
  recorded reasons, and a validation list in the orchestration report
- Orchestration metrics: scheduler, agent, and integration milliseconds, task
  and batch counts, and observed parallelism, reported to the parent
- TUI control center: live per-task progress (turns, tools, tokens, elapsed),
  isolation and integration status, a task board with dependency state, and
  `/agents`, `/workspaces`, `/artifacts`, `/pause`, `/continue`,
  `/cancel <task>`
- CLI: `harmus workspaces [list|clean]`, `harmus artifacts`, `harmus mcp`.
  `harmus tasks` shows attempts, workspace, integration result, and rejection
  reasons; `harmus agents` shows effective models, budgets, isolation policy,
  review gate, and MCP servers
- JSON-RPC: `session.pause`, `session.resume`, `session.taskCancel`,
  `session.orchestration`, `workspaces.list`, `workspaces.clean`,
  `artifacts.list`, `mcp.list`, `mcp.call`, plus `artifact` events and
  `task_progress` / `task_blocked` / `integration` task events
- `mock/write` provider for offline end-to-end runs of the write path
- [docs/workspaces.md](docs/workspaces.md), [docs/mcp.md](docs/mcp.md),
  [docs/releases/v0.8.0.md](docs/releases/v0.8.0.md), and
  [docs/releases/v0.8.0-audit.md](docs/releases/v0.8.0-audit.md)

### Changed

- `config.get` now reports per-role agents, workspace isolation, the review
  gate, and MCP servers, so `harmus config` shows the whole policy
- Write tasks run in a worktree when one is available, and the change is
  integrated explicitly instead of being written in place
- Plan parsing accepts `depends_on` / `dependencies` by id OR position, and
  reports an unknown id instead of silently dropping the edge
- Task prompts carry a role-appropriate artifact example instead of one
  generic example for every role, and the sample is fenced as
  `harmus-artifact-example` so echo of a prompt is never parsed as a fact
- MCP connections live for a session instead of being created and killed per
  turn
- Denied MCP tools are no longer offered to the model; `harmus mcp` lists them
  marked `[denied]` so the policy is visible
- `harmus agents` reports the effective configuration rather than only the
  built-in defaults
- Rebranded the `harmusai` GitHub organization to `Fumaly`. Repository URLs,
  installers, and the npm scope (`@fumaly/harmus`,
  `@fumaly/harmus-plugin-sdk`) now use the new organization

### Fixed

- An agent echoing its own task prompt fabricated artifacts, including a
  `blocker` that failed the task that reported it; prompt samples are now
  inert and a regression test covers it
- A write task that produced no diff was reported as delivered; it is now
  rejected
- The TUI task board kept saying `Workflow: … (running)` after a run finished;
  it now derives `finished` / `incomplete` from the board
- Id-based task dependencies were silently dropped, producing a plan with no
  edge and no error
- The review gate could not be configured: `OrchestratorSettings` read a
  literal, so `blocking` was reachable only from tests
- The orchestrator warned about a task cap after the last task had already
  completed and nothing remained
- `harmus workspaces` existed in the core CLI but was missing from the
  documented command list
- A `match` on an irrefutable pattern in `artifacts.rs` and a large enum
  variant in the TUI workflow message, both clippy errors under `-D warnings`
- MCP tool refusals said "not permitted by configuration" where they now name
  `allowTools`/`denyTools` and are rejected before the server is contacted

### Security

- A worktree task runs with its own tool context rooted at the worktree and
  without a session handle: it cannot touch the parent transcript or the
  user's checkout
- Integration refuses any path with uncommitted user changes and keeps the
  user's file, even when the agent's patch would apply cleanly
- A run with an interactive approval gate stays serialized; concurrency never
  removes an approval
- Subagents inherit the parent's autonomy level, approval hook, ignore rules,
  and MCP policy, and cannot elevate them
- No MCP server starts unless configured; `mcp.enabled` defaults to false and
  `requireApproval` defaults to true

### Compatibility

- Existing configuration keys, CLI flags, and JSON-RPC methods keep working.
  New methods and fields are additive; clients that ignore unknown fields are
  unaffected
- Delegation, file-writing subagents, parallel writes, and MCP stay off by
  default, so an upgrade does not change behavior until a setting is enabled
- Plans persisted by 0.7.0 load in 0.8.0; new fields default when absent

## [0.7.0] - 2026-12-25

### Added

- Truncation is a first-class outcome. Every provider reports when a response
  stopped at the output token limit (OpenAI-compatible `length` and
  `max_tokens`, Anthropic `max_tokens`, Gemini `MAX_TOKENS`). The agent marks
  the turn, asks the model to continue, and ends with an actionable error
  after repeated truncation instead of reporting the task complete
- `AssistantTurn.truncated`, propagated through the agent loop, review, and
  mock provider, with unit and provider-stream regression tests
- Explainable context loading. `harmus context`, `harmus context --json`, and
  JSON-RPC `context.load` report each file's role, size, estimated tokens,
  the context budget, and every skipped file with a reason. The loader and
  the report share one implementation
- `.harmusignore` now governs automatic context loading as well as `glob`,
  `grep`, and `ls`, so an ignored file is never injected into the system
  prompt and the report says why
- Plugin capability API: `ctx.exec()` (no shell, bounded output, timeout) and
  `ctx.fetch()` (requires `network: true`, accepts only http/https), plus
  typed `ExecOptions` and `ExecResult`
- Plugin permission preflight. `harmus plugins validate`, `list`, and session
  startup read the entry module and reject undeclared shell, network, or
  filesystem-write use with the missing permission named. Plugin runtime
  failures become failed tool results rather than crashing the agent
- `examples/plugins/http-get`, a complete network plugin with a declared
  permission and a bounded response body
- TUI wrapping by terminal cells: CJK and emoji count as two cells, combining
  marks as zero, and a wide character is never split. Width clamps to one
  cell so narrow terminals still make progress
- `security::contains_path` for canonicalized workspace containment, with
  regression tests for symlink and dangling-symlink escapes
- [docs/troubleshooting.md](docs/troubleshooting.md) and
  [docs/releases/v0.7.0-audit.md](docs/releases/v0.7.0-audit.md)

### Changed

- `load_context_files` delegates to `load_context_report`, so the CLI, RPC,
  and the prompt builder cannot disagree about what was loaded
- Plugin permissions are enforced by the runtime; `shell` and `network` are no
  longer declaration-only
- Plugin SDK and package versions are 0.7.0. No JSON-RPC method was removed or
  renamed; `context.load` returns a richer object that still includes the
  file list

### Fixed

- A response cut off by the token limit is no longer treated as a completed
  turn, and `finish_reason: "max_tokens"` is recognized alongside `"length"`
- An OpenAI-compatible `finish_reason: "content_filter"` is reported as an
  error instead of a completed answer
- A path that escapes the workspace through a symlink, including a dangling
  link whose target does not exist, is refused after canonicalization
- Context files listed in `.harmusignore` were still injected into the system
  prompt; they are now omitted and reported
- Very narrow terminals wrapped at a minimum of eight cells and overflowed;
  wrapping now degrades to one cell, and the footer collapses as height
  shrinks
- Wide characters shifted the right edge because wrapping counted characters
  instead of display cells

### Security

- Workspace containment checks canonicalize the resolved path and compare it
  with the canonical root, closing symlink boundary bypasses
- Plugin `shell`, `network`, and filesystem capabilities are checked at load
  time and at call time; the docs state clearly that this is a guard rail,
  not a sandbox

## [0.6.0] - 2026-12-24

### Added

- Task graphs. A plan is now a dependency-aware set of tasks with id,
  objective, assigned role, priority, affected files, verification
  requirements, status, attempts, and results. Dependencies cannot form
  cycles, a step cannot start before its dependencies complete, and a failed
  dependency blocks its dependents while unrelated tasks continue
- Subagent orchestration. `research`, `planning`, `coding`, `testing`,
  `review`, and `debugging` run on the same agent loop with role-specific
  tools and model routing. The orchestrator schedules ready tasks, runs
  independent read-only work in parallel up to `subagents.maxParallel`,
  serializes write tasks, enforces step, tool-call, token, and wall-clock
  budgets, propagates cancellation, and reports conflicts when two tasks
  change the same file
- Reusable workflows. `feature-development`, `bug-investigation`,
  `refactoring`, `code-review`, `test-generation`, and `documentation` are
  defined as data with per-step roles, dependencies, and verification, and
  can be added or overridden in `.harmus/workflows/`. `harmus workflows run`
  executes one and reports per-task results
- Skills. Markdown procedures under `.harmus/skills` and `~/.harmus/skills`
  with optional frontmatter, validation, compatibility checks, activation,
  and lifecycle commands. The agent can propose new skills, which are written
  as `status: proposed` and never overwrite an existing skill
- Project memory. Curated facts in `.harmus/memory.jsonl` (and the global
  store) with kinds, sources, files, tags, pinning, expiry, duplicate merging,
  relevance-scored retrieval, and refusal to store credential-shaped text
- Repository index. An incremental index of files, imports, symbols, entry
  points, and reverse dependencies that reuses unchanged files by hash and
  backs impact analysis without loading the repository into context
- Autonomy levels. `assisted`, `supervised`, and `trusted` gate mutating
  tools; publishing commands and download-pipes always require approval.
  `harmus autonomy` reports the active policy
- Risk-based verification. The detected checks follow the change: Rust
  crates, TypeScript packages, Python projects, database migrations, and
  documentation each get the relevant build, test, lint, and format steps
- Session recovery. A resumed session restores its task graph; steps that
  were running or awaiting approval return to `pending` with a note instead
  of being assumed complete
- TUI task board and workflow visibility: workflow name, task counts, the
  running task and its role, failures, and cancellation, plus `/tasks` and
  `/workflow`
- CLI: `harmus index`, `harmus tasks`, `harmus workflows`, `harmus skills`,
  `harmus memory`, `harmus agents`, and `harmus autonomy`, with matching
  `harmus-core` subcommands
- JSON-RPC: `tasks.list`, `tasks.show`, `tasks.cancel`, `tasks.retry`,
  `workflows.list`, `workflows.show`, `agents.list`, `skills.list`,
  `skills.validate`, `skills.setStatus`, `memory.list`, `memory.search`,
  `repo.index`, and `repo.symbol`; `task` and `workflow` events on the agent
  stream
- Documentation: [docs/orchestration.md](docs/orchestration.md),
  [docs/skills.md](docs/skills.md), [docs/memory.md](docs/memory.md), and
  [docs/autonomy.md](docs/autonomy.md)

### Changed

- Subagents are controlled by default: delegation is off, write roles need
  `subagents.allowImplementation`, and every role inherits the parent's
  approval hook and cannot delegate again
- The plugin SDK event union includes `task` and `workflow`, so plugin UIs can
  render orchestration progress

### Fixed

- Task cancellation blocks dependents instead of leaving them runnable, and a
  failed task no longer invalidates unrelated completed work

## [0.5.0] - 2026-12-22

### Added

- The `project` tool is available to the agent: a bounded repository overview
  (languages, build systems, entry points, tests, dependencies) and reverse
  dependency impact analysis for files about to change. `test` and `verify`
  are registered as first-class tools as well
- Edits refuse to overwrite a file that changed on disk after the session read
  it, unless `force` is passed. The check covers agent writes, user edits, and
  files with uncommitted Git changes that were never read
- Multi-file patches are validated and applied transactionally; conflict
  markers introduced by a patch are rejected before anything is written
- A turn records a persistent task summary that survives compaction and
  `--resume`, so unfinished work and constraints remain available after a
  restart
- `harmus doctor --network` sends one short request to the active model and
  reports latency or the provider's error. `doctor` also checks terminal
  capability and size, workspace and agent-directory writability, provider key
  presence, detected verification commands, and plugin load errors
- `harmus-tui version` prints the interface version without requiring a TTY, so
  binary discovery and diagnostics can probe the executable

### Changed

- Verification detection recognizes a `build` script in `package.json` (and
  still prefers `typecheck`, `lint`, and `check`) and uses the Bun runner when
  the project declares it
- A successful verification is invalidated by later file edits, so corrective
  changes force the checks to run again before the turn can report success
- Gemini requests authenticate with the `x-goog-api-key` header instead of a
  query parameter, and tool schemas keep `required` while dropping JSON Schema
  keys the API rejects, so tool calling works with strict schema validation
- PageUp/PageDown, Home/End (with an empty prompt), and the mouse wheel scroll
  the transcript. While scrolled, the status line shows the visible row range
  and streaming output no longer moves the view; sending or End returns to the
  bottom
- `/find <text>` searches user and assistant messages, jumps to the first
  match, highlights matches in place, and steps through matches with
  `/find next`, `/find prev`, and `/find clear`. `/find clear` restores the
  previous scroll position. Quote the query to search for a reserved word
- Fenced code is highlighted by language: Rust, Python, JavaScript/TypeScript,
  shell, JSON, TOML, YAML, SQL, C-like languages, Ruby, Lua, CSS, and diff.
  Block comments carry across lines, and unknown languages render as plain code

### Changed

- Counts read `1 turn`, `2 turns` instead of `1 turn(s)` in the TUI, `ask`,
  `plugins`, completion reports, and subagent summaries
- Tool calls report their duration for tools other than `bash`
- Short transcripts stay bottom-aligned above the prompt, with the banner kept
  visible, and the composer grows with the draft up to eight rows on taller
  terminals
- Strings, keywords, numbers, and comments use distinct colors in code blocks
- A non-zero shell exit shows `✗` and keeps the exit status and final output
  lines visible in the collapsed view
- Collapsed failed tool output keeps its final lines, and long diff lines wrap
  with a hanging indent instead of being cut off

### Fixed

- Malformed tool arguments (code fences, surrounding prose, trailing commas)
  are repaired before dispatch; arguments that cannot be repaired return a
  clear error instead of running the tool with empty input
- An empty model response is retried twice and then reported as an incomplete
  turn instead of a silent success
- The TUI checks for a TTY before initializing OpenTUI and explains how to fix
  a pipe, a supervisor without a PTY, or an SSH session that needs `ssh -t`.
  A terminal hangup mid-session reports EIO/`output transport failed` with the
  saved-session recovery command instead of a bare native error
- The transcript viewport now repaints only the visible rows and reuses a
  cached render between scroll steps, instead of rebuilding the entire
  scrollback on every key
- `/clear` during a running turn cancels the turn, denies a pending approval,
  discards late events, and keeps the cleared view while preserving the session
  and any queued prompt. Slash commands now work while an approval is pending
- `/clear` keeps the banner and pins the prompt to the bottom of the screen
  instead of leaving the footer floating under the cleared transcript
- A transcript replay fills the visible rows, so the footer stays at the bottom
  on short conversations after a resize, Ctrl+L, or `/clear`
- A prompt typed while an approval is pending is queued without panicking when
  the turn finishes
- A second Esc quits promptly after a cancellation, and held-key repeats no
  longer count as extra Esc presses
- Provider failures render as one `✗` block with indented recovery text instead
  of a stray empty `✗` line
- Tool entries no longer repeat the tool name in the label (`bash bash — ...`)
- The approval notice ends the model message instead of appearing behind it
- Search hits are recomputed after output expansion and terminal resizes, so
  the current match stays visible; repeated `/find` commands keep the
  pre-search scroll position for `/find clear`
- Queued messages enter input history, a failed turn reveals its error even
  when the view is scrolled up, and typing during a scrolled turn shows
  `Enter queues`
- A provider stream that closes before its finish marker is reported as an
  interrupted stream instead of a successful partial reply
- The status line keeps `awaiting approval` visible if an approval arrives as a
  turn settles, and the scrolled row count refreshes when a turn ends without
  moving the viewport
- The approval footer keeps `y/n`, the queued marker, and `Esc cancels` visible
  at 80 columns instead of truncating the controls after the command
- Cancelling a turn with a queued message restores the message without a
  `RefCell already mutably borrowed` panic while the footer repaints
- At very narrow widths the footer names only the keys that fit, such as
  `y/n · Esc cancels` and `Enter sends · Esc`, instead of cutting a control
  name in half
- A second prompt sent while one is already queued stays in the composer and
  reports that a message is already queued, instead of replacing the first one
- Cancelling while a prompt is queued and a separate draft is in the composer
  restores the queued prompt and keeps the draft in input history
- Search highlights accented text and jumps to the wrapped transcript row;
  Home and PageUp on a transcript that fits the window return to follow mode
- Small terminals keep two transcript rows down to five terminal rows (one at
  four), and a one- or two-row scrollback no longer hides the newest row
- The scrolled row count updates while a reply streams, without moving the
  viewport, and repeated `/find next`/`/find prev` reuse cached matches until
  the transcript or width changes

## [0.4.0] - 2026-12-20

### Added

- The TUI stays interactive while the agent streams, runs tools, or waits for
  approval. The event loop no longer blocks on the session lock, and redraws
  follow state changes instead of a fixed frame timer
- Live execution state in the status line: planning, generating, running a
  tool, waiting for approval, verifying, cancelling, ready, cancelled, failed
- A transcript model (`crates/harmus-tui/src/transcript.rs`) that emits
  scrollback incrementally, renders markdown, and replays on resize or Ctrl+L
- `/resume` keeps the banner and transcript header, and refuses to switch
  sessions while a turn is running
- Esc cancels a run, a second Esc quits, and an Esc that lands as the turn
  finishes no longer exits the application

### Changed

- Status, prompt, and footer heights scale with the terminal height. Narrow
  terminals truncate the status line and shorten the hint line instead of
  overflowing
- Bash tool results report `(exit 0, 30ms)` instead of
  `(exit code Some(0), ...)`
- `harmus-core` snapshots the conversation before a provider request instead of
  holding the message lock across the stream

### Fixed

- The TUI no longer freezes while a provider streams. The agent held the
  message lock for the whole request, so the interface could not read the
  session and the screen went blank
- Cancelling a run reports a neutral "cancelled" notice, not an error with a
  recovery hint, and leaves the session ready for the next message
- Resizing during generation recalculates the layout and re-renders the
  transcript without overlapping the prompt
- The banner is not duplicated after replay, and `/resume` no longer drops it
- Terminal state (raw mode and cursor) is restored after normal exit,
  cancellation, and errors
- The release workflow marks the container workspace as a git safe directory,
  so timestamp lookups no longer fail on the ARM64 Linux build, and it reads
  `ldd --version` without `head` to avoid a SIGPIPE failure under `pipefail`.
  Workflow dispatches from branches now take the package version from
  `Cargo.toml` instead of using the branch name in the asset path
- Linux release binaries are built inside Ubuntu 20.04 with a pinned Rust
  toolchain, so `harmus-core` and `harmus-tui` need glibc 2.31 instead of the
  newer glibc of `ubuntu-latest`. This removes the `GLIBC_2.43 not found`
  failure in GitHub Codespaces and other hosts with glibc 2.39. The release
  workflow checks the symbol versions and dynamic dependencies of both
  binaries, then runs the packaged archives on glibc 2.39 for x86_64 and ARM64
  before publishing.
- Release builds fetch the correct OpenTUI native library on macOS
  (`darwin-arm64`/`darwin-x64`) and Windows (`windows-x64`/`windows-arm64`),
  and the Windows build extracts the archive and hands cargo a native
  `OPENTUI_LIB_DIR` path
- The TUI launcher now waits for `harmus-tui` to exit instead of ending the
  Bun parent immediately. The early exit closed the inherited terminal, so the
  TUI failed with `Input/output error` (EIO) in GitHub Codespaces, Google Cloud
  Shell, and other terminals where the launcher owns the PTY
- TUI startup errors now name the failing stage and explain EIO and non-terminal
  stdin/stdout instead of reporting only the raw OS error

## [0.3.0]

### Added

**Autonomous execution**
- Task workspaces: each turn opens a task record with status, affected
  files, timestamps, and persistence in the session transcript
- `task.begin`, `task.end`, and `task.list` JSON-RPC methods
- Failure classification with recovery guidance attached to failed tool
  results (shell, build, tests, patches, provider, missing files,
  invalid arguments)
- Repeated tool-call cycle detection in addition to repeated identical
  calls and repeated identical errors
- Per-turn execution deadline (`turnTimeout`), configurable repetition
  limits, and cancellation propagation
- Final completion report with goal, files, commands, verification,
  plan, and remaining issues; emitted by the CLI, TUI, and RPC
- Automatic verification failures are fed back to the model for repair
  before completion is reported

**Repository intelligence**
- `harmus map` repository overview: languages, frameworks, build systems,
  package managers, entry points, test roots, config files, dependencies
- Local import dependency graph and impact analysis (dependents and
  relevant tests) used by review and planning
- `repo.map`, `repo.dependencies`, and `repo.impact` JSON-RPC methods

**Review and change management**
- `harmus review [--staged] [--focus text] [paths...]` reviews changes
  without modifying files
- Deterministic findings plus one model review pass; provider failures are
  reported without discarding deterministic findings
- Findings carry severity, file, location, category, reasoning, and a
  suggested correction
- Checkpoints snapshot files before Harmus writes them; restoration
  refuses to overwrite files changed after the agent wrote them
- `harmus checkpoint [list|restore] [--session id] [--force]`
- Checkpoints can be disabled with `checkpoints: false`

**TUI**
- `/diff [path]` terminal diff viewer with added/removed coloring
- `/review` review panel with severity coloring
- `/checkpoint [restore]` inspection and safe restoration
- Subagent, compaction, verification, and final-report notices
- Existing plan display stays synchronized through `update_plan` events

**Providers and routing**
- Model capability detection (`tools`, `streaming`, `structuredOutput`,
  `vision`, context window) exposed through `model.info`,
  `model.resolve`, `config.get`, and `doctor`
- Optional per-role model routing: `planning`, `implementation`, `review`,
  `summarization`; unset roles use the session/default model
- Routing is used for planning, implementation, review, and
  summarization without requiring multiple models

**Experimental subagents**
- `delegate` tool with research, review, and implementation roles
- Explicit task descriptions, role-limited tools, step limits,
  delegation limits, cancellation, and structured outcomes
- Disabled by default; implementation delegation requires an extra opt-in
- Subagents cannot delegate again and cannot bypass approval rules

**Installation and diagnostics**
- Release workflow building Linux x86_64/ARM64, macOS x86_64/ARM64, and
  Windows x86_64 archives with SHA-256 checksums
- Installers prefer verified prebuilt binaries and fall back to a locked
  source build
- `harmus doctor` reports capabilities, routing, subagents, checkpoints,
  turn timeout, providers, project checks, and offline self-tests

### Changed
- Version bumped to 0.3.0 across Rust crates, TypeScript packages, and the
  plugin SDK
- Review, planning, and summarization can use routed models
- Session transcripts persist task summaries, task workspaces, change
  records, and verification state

### Security
- Checkpoint restoration never runs destructive Git commands and leaves
  conflicts untouched
- Review mode is read-only
- Subagents remain disabled by default and inherit the parent's approval
  policy
- Release downloads are checksum-verified before installation

## [0.2.0]

### Added

**Planning and execution**
- `harmus plan <goal>` and `--plan` / `--plan-only` produce a structured,
  revisable plan without offering tools
- `update_plan` lets the model mark steps completed, pending, or failed
- Repeated identical tool calls and turn caps stop runaway loops
- Cancellation propagates to the agent loop and to running shell commands

**Verification**
- Project detection for Rust, Node/Bun, Python, Go, Make, and custom
  `verify` settings
- Automatic verification after file changes runs project checks and tests,
  plus `harmus verify`
- Structured `VerificationReport` distinguishes verified changes from
  unverified or failed ones; the CLI never reports success for failed checks

**Context**
- Automatic compaction with model-generated summaries and a deterministic
  extractive fallback
- Preserves the system prompt, task summary, and recent messages; keeps
  tool results and file paths in the summary
- Per-model context-window budgets and token estimates

**Tools**
- `apply_patch` for structured multi-file patches with atomic writes and
  Git-conflict protection
- `git` for read-only status, diff, log, branches, and show
- `diagnostics` for compiler/linter output
- `find_symbol` for definitions and references
- `test` for project test execution with structured results
- `read`, `write`, `edit`, `glob`, `grep`, and `ls` gained line numbers,
  binary detection, large-file limits, atomic writes, consistent ignore
  rules, and workspace enforcement

**Git awareness**
- Repository detection, before/after snapshots, diffs, dirty-file tracking,
  and summaries
- Refuses to overwrite files with pre-existing uncommitted changes unless
  they were read in the session or `force` is set
- Session transcripts are excluded from Git summaries

**Sessions**
- `sessions list`, `show`, `search`, `resume`, `rename`, `delete`, and
  `stats`
- Persistent task summaries, plans, usage, verification state, and change
  records in JSONL
- Session resume through the CLI and JSON-RPC

**TUI**
- Markdown rendering, code highlighting, collapsible tool output, streaming
  status, model/context/token indicators, input history, multiline input,
  and terminal resizing

**Providers**
- Exponential-backoff retries, rate-limit detection, request timeouts, and
  clearer errors
- Malformed and fenced tool arguments are repaired or reported instead of
  executed
- Provider connection testing and model capability checks
- OpenRouter-compatible streaming and usage handling

**Plugins**
- Metadata and semver validation, API-version checks, permission
  declarations, configuration, and workspace-safe path resolution
- `plugins list`, `info`, `enable`, `disable`, `validate`, and `config`
- Invalid plugins are reported and never loaded

**Security**
- Workspace-confined filesystem tools and plugin path resolution
- Configurable shell approval, destructive-command detection, and
  command timeouts
- Commit, push, merge, tag, and PR commands always require approval
- API-key redaction in logs and error paths
- Plugin permission declarations with enforced workspace path resolution

### Changed

- `harmus ask` now supports `--plan`, `--plan-only`, `--resume`,
  `--no-verify`, `--yes`, and `--max-turns`
- Session records are append-only and older transcripts remain readable
- Version bumped to 0.2.0 across Rust crates, TypeScript packages, and the
  plugin SDK

### Fixed

- Streaming interruptions and malformed tool arguments no longer corrupt a
  turn
- Verification failures are reported separately from model output
- Git summaries no longer include Harmus session files

## [0.1.0]

Initial release.

### Added

**Core engine (Rust)**
- Agent loop with tool calling
- Built-in tools: `read`, `write`, `edit`, `bash`, `glob`, `grep`, `ls`
- Session persistence as JSONL transcripts in `.harmus/sessions/`
- Markdown context loading: `harmus.md` (plus `.override` and `.local` variants), `AGENTS.md`, `SKILLS.md`, `PLUGINS.md`, `TEAM.md`, `TOOLS.md`, `REVIEW.md`, `TESTING.md`, `SECURITY.md`, `README.md`, and everything under `.harmus/context/`, `.harmus/agents/`, and `.harmus/skills/`
- Global context via `~/.harmus/harmus.md` and parent-directory context, deduplicated
- `.harmusignore` support (gitignore syntax) applied alongside `.gitignore` to `glob`, `grep`, and `ls`

**Models**
- API providers: Anthropic, OpenAI, Google Gemini, OpenRouter, Groq, DeepSeek, Mistral, xAI, Together, Fireworks
- Custom OpenAI-compatible endpoints via `providers.<name>.baseUrl`
- Local runtimes: Ollama, LM Studio, llama.cpp, auto-detected on default ports (or `OLLAMA_HOST`)
- API keys from environment variables, each with an `HARMUS_`-prefixed alias
- Model resolution order: flag, `HARMUS_MODEL`, project settings, global config, auto-detect
- Offline `mock/echo` model for testing

**Interface**
- Interactive terminal UI built on OpenTUI
- Live model switching with `harmus tui --model <id>`

**CLI (TypeScript + Bun)**
- Commands: `tui`, `ask` / `run`, `models`, `init`, `context`, `sessions`, `plugins`, `config`, `doctor`, `version`
- Project and global configuration in `.harmus/settings.json` and `~/.harmus/config.json`
- JSON-RPC protocol over stdio between the TypeScript layer and the Rust core

**Plugins**
- Plugin runtime on Bun supporting tools, commands, and hooks
- Plugin Development SDK (`@fumaly/harmus-plugin-sdk`) with `definePlugin` and `defineTool`
- `harmus plugins create` scaffolding
- Example plugin: `examples/plugins/word-count`

**Distribution**
- `install.sh` (Linux, macOS) and `install.ps1` (Windows) installers that set up Bun and Rust if missing
- Binaries installed to `~/.harmus/bin`: `harmus`, `harmus-core`, `harmus-tui`

**Documentation**
- README, architecture, models, context files, plugins, and CLI reference guides
- `SECURITY.md`, `CONTRIBUTING.md`, and `AGENTS.md`

[0.1.0]: https://github.com/Fumaly/harmus/releases/tag/v0.1.0
