<p align="center">
  <h1 align="center">Harmus</h1>
</p>

<p align="center">
  A terminal coding agent. Rust core, OpenTUI interface, TypeScript + Bun app layer.
  <br />
  Works with every major API provider and local model runtime.
</p>

<p align="center">
  <a href="docs/architecture.md">Architecture</a> ·
  <a href="docs/cli-reference.md">CLI Reference</a> ·
  <a href="docs/models.md">Models</a> ·
  <a href="docs/plugins.md">Plugins</a> ·
  <a href="docs/context-files.md">Context Files</a>
</p>

<p align="center">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg" /></a>
  <img alt="Rust" src="https://img.shields.io/badge/core-Rust-orange.svg" />
  <img alt="Bun" src="https://img.shields.io/badge/runtime-Bun-black.svg" />
  <img alt="TypeScript" src="https://img.shields.io/badge/plugins-TypeScript-3178c6.svg" />
</p>

Harmus is an independent project.

## Install

**Linux / macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/harmusai/harmus/main/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/harmusai/harmus/main/install.ps1 | iex
```

Both installers set up Bun, then use checksum-verified prebuilt binaries from
the matching GitHub release when one exists. If no verified archive is
available they fall back to a locked source build (installing the Rust
toolchain only in that case). `harmus` and `harmus-core` are placed on your
`PATH` inside `~/.harmus/bin`; on Linux and macOS the prebuilt `harmus-tui`
is installed too. Linux archives target glibc 2.31 or newer on x86_64 and
ARM64. Windows currently uses the CLI (`harmus ask`, `harmus review`) while
the TUI is built from source on Unix hosts.

```sh
sh install.sh --tag v0.7.0      # explicit release
sh install.sh --source          # force a source build
sh install.sh --prebuilt        # fail instead of falling back
```

<details>
<summary><b>Build from source</b></summary>

<br />

```sh
git clone https://github.com/harmusai/harmus
cd harmus
sh install.sh --src "$(pwd)"   # build in place
```

</details>

## Quick start

```sh
harmus init                    # scaffold harmus.md, .harmus/, .harmusignore
harmus models                  # browse the model catalog (API + local)
harmus models --set ollama/llama3.3
harmus                         # launch the interactive TUI
harmus ask "summarize this repo"   # or run a one-shot task
```

## What's new in 0.8.0

- **Eleven specialized agents that coordinate.** `research`, `planning`,
  `architecture`, `coding`, `frontend`, `backend`, `testing`, `debugging`,
  `security`, `review`, and `documentation` roles, each with its own model,
  tool set, token budget, and deadline. Agents exchange structured artifacts
  (`research`, `requirements`, `decision`, `ownership`, `test_result`,
  `blocker`, `integration`, `review`) instead of loose prose, and the parent
  validates a result before accepting it.
- **Isolated parallel implementation.** Write tasks run in their own git
  worktree, several at once when you enable it, so one agent cannot overwrite
  another's work or your uncommitted edits. Changes are collected as patches
  and integrated through explicit conflict, scope, and validity checks.
- **A parent that supervises.** Stalled agents, agents that overrun a budget,
  agents that report success without running the check they were given, and
  agents that write outside their files are all caught and reported rather
  than trusted.
- **Independent review gate.** Code review runs as a read-only pass over the
  actual diff, with severity, file, line, and a suggested fix. Set
  `{"review": {"gate": "blocking"}}` and a critical finding stops integration.
- **Per-role model routing with fallbacks.** Cheap models for cheap work, a
  strong model for coding or review, and a validated fallback chain. A model
  that cannot call tools is refused for a role that needs them.
- **MCP tools.** Connect stdio Model Context Protocol servers, discover their
  tools, and let the agent call them through the same permission and approval
  path as every other external tool.
- **A control center, not a log.** The TUI shows the task board with live
  per-agent progress, isolation and integration status, `/agents`,
  `/workspaces`, `/artifacts`, `/pause`, `/continue`, and `/cancel <task>`.

Full details: [v0.8.0 release notes](docs/releases/v0.8.0.md) and
[v0.8.0 audit](docs/releases/v0.8.0-audit.md).

## What is Harmus?

Harmus is a coding agent that lives in your terminal. It reads, writes, and edits files, runs shell commands, searches your codebase, and keeps a transcript of every session, using whichever model you choose.

For larger tasks it can plan first, apply structured patches, run the project's tests, and report whether the result is verified. Every turn opens a task record with its affected files, and failed tool calls are classified with recovery guidance so the agent can change approach instead of looping. Checkpoints snapshot files before Harmus writes them, so agent changes can be inspected and safely restored without touching your own edits.

Sessions survive restarts and can be resumed, searched, renamed, or deleted. Git status and diffs are tracked before and after changes so pre-existing work is not overwritten silently. `harmus review` inspects changes without modifying files and reports findings with severity, location, reasoning, and a suggested fix.

It is built as three layers, each in the language best suited to the job:

| Layer | Language | Role |
| --- | --- | --- |
| [`crates/harmus-core`](crates/harmus-core) | Rust | The agent engine: agent loop, planning, orchestration, isolated workspaces, integration, artifacts, context compaction, verification, tools (`read` `write` `edit` `apply_patch` `bash` `glob` `grep` `ls` `git` `diagnostics` `find_symbol` `project` `test` `verify` `update_plan`), MCP client, sessions, markdown context loading, `.harmusignore`, model providers |
| [`crates/harmus-tui`](crates/harmus-tui) | Rust + OpenTUI | The interactive terminal interface |
| [`packages/harmus`](packages/harmus) | TypeScript + Bun | The `harmus` CLI: command routing, configuration, plugin runtime, model catalog |

The TypeScript layer talks to the Rust core over a JSON-RPC protocol on stdio, and the core calls back into TypeScript for plugin tools. Plugins run on Bun while the agent loop stays in Rust. See [docs/architecture.md](docs/architecture.md).

The TUI keeps accepting input and redrawing while a turn streams, runs a tool, or waits for approval. Resizing and cancellation are handled without freezing the interface. Short conversations stay bottom-aligned above the prompt, fenced code is highlighted by language, and `/find` jumps to matches and highlights them. Scroll with PageUp/PageDown, Home/End, or the mouse wheel; streaming output follows the bottom until you scroll up.

## Models

Use hosted APIs or run fully local.

```sh
harmus models                                  # grouped catalog: API + local
harmus models --set ollama/llama3.3            # project default
harmus models --set-global anthropic/claude-sonnet-4-5-20250929
```

**API providers**

Anthropic, OpenAI, Google Gemini, OpenRouter, Groq, DeepSeek, Mistral, xAI, Together, and Fireworks, plus any OpenAI-compatible custom endpoint via `providers.<name>.baseUrl`.

**Local runtimes**

Ollama, LM Studio, and llama.cpp, auto-detected at `localhost:11434` / `localhost:1234` (or `OLLAMA_HOST`).

**API keys**

| Provider | Environment variable |
| --- | --- |
| Anthropic | `ANTHROPIC_API_KEY` |
| OpenAI | `OPENAI_API_KEY` |
| Google Gemini | `GEMINI_API_KEY` |
| Groq | `GROQ_API_KEY` |
| DeepSeek | `DEEPSEEK_API_KEY` |
| Mistral | `MISTRAL_API_KEY` |
| xAI | `XAI_API_KEY` |
| OpenRouter | `OPENROUTER_API_KEY` |

Each variable also has an `HARMUS_`-prefixed alias (for example `HARMUS_ANTHROPIC_API_KEY`).

**Model resolution order**

`--model` flag → `HARMUS_MODEL` → project settings → global config → auto-detect

Full details in [docs/models.md](docs/models.md).

## Autonomous workflows

Complex requests become a task graph: each task has an id, objective,
assigned role, priority, dependencies, files, verification requirements,
deadline, and status. Harmus schedules ready tasks, runs independent read-only
work in parallel, isolates write tasks in git worktrees so several can run at
once, enforces per-task budgets and deadlines, validates each result, reviews
changes, and integrates them through explicit conflict checks instead of
overwriting another task's work.

| Capability | What it does | Default |
| --- | --- | --- |
| Task graph | dependencies, dynamic add/remove/relink, retries, cancellation, deadlines, persisted per session | always available |
| Agents | 11 roles over the same agent loop, each with its own model, tools, budget, and timeout | `subagents.enabled: false` |
| Artifacts | structured facts agents exchange; the parent validates results against them | with agents |
| Isolated workspaces | a git worktree per write task, crash-recoverable, cleaned up automatically | `workspaces.isolation: "auto"` |
| Parallel writes | several write tasks at once, each isolated, capped and explicit | `workspaces.parallelWrites: false` |
| Integration | overlap, scope, user-change, and patch validity checks; no blind overwrite | always on |
| Review gate | independent read-only review over the diff, blocking or advisory | `review.gate: "advisory"` |

| Workflows | feature development, bug investigation, refactoring, code review, test generation, documentation | `workflows.enabled: true`, approval required |
| MCP | external tool servers over stdio, permission- and approval-gated | `mcp.enabled: false` |
| Skills | reusable Markdown procedures with validation and activation checks | `skills.enabled: true` |
| Memory | curated project facts, deduplicated, secret-free, persisted | `memory.enabled: true` |
| Index | incremental file/import/symbol index for impact analysis | `index.enabled: true` |

```sh
harmus workflows                                  # list
harmus workflows run bug-investigation "flaky test in ci" --yes
harmus tasks                                      # task graph, attempts, integration
harmus agents                                     # roles, models, budgets, limits
harmus workspaces                                 # isolated worktrees and cleanup
harmus artifacts                                  # what the agents reported
harmus mcp                                        # external tool servers
harmus autonomy                                   # what will ask for approval
```

Delegation, file-writing subagents, and parallel writes stay off until you
enable them. The parent agent remains responsible for the overall task and
validates subagent results before integrating them. See
[docs/orchestration.md](docs/orchestration.md),
[docs/workspaces.md](docs/workspaces.md), [docs/mcp.md](docs/mcp.md),
[docs/autonomy.md](docs/autonomy.md), [docs/skills.md](docs/skills.md), and
[docs/memory.md](docs/memory.md).

## Context files

`harmus.md` is the Harmus context file: project instructions loaded into every session. Harmus also loads other well-known markdown files automatically.

| Source | Files |
| --- | --- |
| Harmus | `harmus.md`, `harmus.override.md`, `harmus.local.md` |
| Project docs (case-insensitive) | `AGENTS.md`, `SKILLS.md`, `PLUGINS.md`, `TEAM.md`, `TOOLS.md`, `REVIEW.md`, `TESTING.md`, `SECURITY.md`, `README.md` |
| Directories | everything under `.harmus/context/`, `.harmus/agents/`, `.harmus/skills/` |
| Global | `~/.harmus/harmus.md` |
| Parents | ancestor `harmus.md` / `AGENTS.md` files, root → cwd, deduplicated |

```sh
harmus init       # scaffold harmus.md, .harmus/, .harmusignore
harmus context    # show exactly what is loaded, and why
```

See [docs/context-files.md](docs/context-files.md) and [docs/troubleshooting.md](docs/troubleshooting.md).

## Project directory

The `.harmus/` directory is Harmus's project home:

```
.harmus/
├── settings.json     # model, routing, verification, security, subagents
├── sessions/         # JSONL transcripts of every session
├── checkpoints/      # pre-write snapshots for safe restoration
├── context/          # extra markdown injected into the system prompt
├── agents/           # agent notes (.md)
├── skills/           # skill docs (.md); proposed/ holds agent proposals
├── workflows/        # project workflow definitions (.json)
├── memory.jsonl      # durable project memory
├── index/            # incremental repository index cache
└── plugins/          # local plugins (TypeScript)
```

`.harmusignore` uses gitignore syntax and keeps paths out of the search tools (`glob`, `grep`, `ls`). It is applied together with `.gitignore`.

```gitignore
dist/
*.log
secrets/
```

## Plugins

Plugins are TypeScript modules that run on Bun. A plugin can contribute:

- **Tools** the model calls mid-task, executed in the plugin with results fed back into the agent loop
- **Commands** you run from the terminal
- **Hooks** that observe every event and session start

```ts
import { definePlugin, defineTool } from "@harmusai/harmus-plugin-sdk";

const wordCount = defineTool({
  name: "word_count",
  description: "Count words, lines, and characters in text.",
  inputSchema: {
    type: "object",
    properties: { text: { type: "string" } },
    required: ["text"],
  },
  async execute(input) {
    return { output: String(input.text.trim().split(/\s+/).length) };
  },
});

export default definePlugin({
  name: "word-count",
  tools: [wordCount],
});
```

```sh
harmus plugins create my-plugin         # scaffold .harmus/plugins/my-plugin
harmus plugins validate my-plugin       # metadata, permissions, tool names
harmus plugins info my-plugin           # tools, commands, config, source
harmus plugins disable my-plugin        # hide without deleting
harmus plugins run my-plugin-cmd -- …   # run a plugin command
harmus ask "..."                        # the model can now call word_count
```

The Plugin Development SDK ships in-repo at [`packages/harmus-plugin-sdk`](packages/harmus-plugin-sdk). See [docs/plugins.md](docs/plugins.md) and the complete example at [`examples/plugins/word-count`](examples/plugins/word-count).

## CLI reference

| Command | Description |
| --- | --- |
| `harmus` | Interactive TUI (OpenTUI) |
| `harmus tui [--model id]` | Same, explicit; `--model` switches providers live |
| `harmus ask\|run "task"` | One-shot request with the full loop, tools, and plugins (`--plan`, `--plan-only`, `--resume`, `--no-verify`, `--json`) |
| `harmus plan "task"` | Produce a structured plan without modifying files |
| `harmus verify` | Run detected checks and tests; exit 1 when they fail |
| `harmus review [--staged] [--focus text] [paths…]` | Read-only review of the current changes |
| `harmus checkpoint [list\|restore]` | Inspect or restore agent-generated changes |
| `harmus map [--json]` | Repository languages, build systems, tests, and entry points |
| `harmus index [--refresh] [--json]` | Incremental repository index: files, imports, symbols, entry points |
| `harmus tasks [list\|show\|cancel\|retry]` | Inspect or change a session's task graph |
| `harmus workflows [list\|show\|run]` | Run a reusable engineering workflow |
| `harmus skills [list\|show\|validate\|approve\|disable]` | Project and global skills |
| `harmus memory [list\|search\|add\|forget\|prune]` | Durable project memory |
| `harmus agents [--json]` | Subagent roles and delegation limits |
| `harmus autonomy [--json]` | Autonomy level and approval policy |
| `harmus models [--set id]` | Model catalog and selection |
| `harmus init` | Scaffold `.harmus/`, `harmus.md`, `.harmusignore` |
| `harmus context [--render] [--json]` | Explain loaded markdown: roles, sizes, estimated tokens, budget, and omitted files |
| `harmus sessions [list\|show\|search\|resume\|rename\|delete]` | Saved sessions and transcripts |
| `harmus plugins [list\|info\|enable\|disable\|validate\|config\|create\|run]` | Plugin management, including permission preflight |
| `harmus config [get\|set]` | Settings (`~/.harmus/config.json`, `.harmus/settings.json`) |
| `harmus doctor [--network]` | Environment, terminal, workspace, provider, and plugin checks plus an offline self-test; `--network` adds one real model request |
| `harmus version` | Print the version |

Details in [docs/cli-reference.md](docs/cli-reference.md).

## Safety

- File tools resolve and canonicalize paths inside the workspace. Symlinks that
  escape it are refused. Outside paths need `workspace.allowOutside`.
- Destructive shell commands need approval unless `security.allowDestructive`
  is set. `git commit`, `git push`, merges, tags, and PR creation always need
  approval; Harmus never commits or pushes on its own.
- In non-interactive hosts, unapproved commands are refused. Pass `--yes` to
  approve them for one run.
- API keys are redacted from tool output and provider errors.
- Plugins are validated before loading; invalid plugins are reported and
  skipped. Declared `filesystem`, `shell`, and `network` permissions are
  enforced by `ctx.resolvePath`, `ctx.exec`, and `ctx.fetch`, and a plugin
  that uses a capability without declaring it is rejected.
- Checkpoint restoration refuses to overwrite files changed after Harmus
  wrote them, and never runs destructive Git commands.
- Subagents are disabled by default, cannot delegate again, and inherit the
  parent's autonomy level and approval hook. Roles that write files require
  `subagents.allowImplementation`, and write tasks run one at a time.
- Autonomy levels (`assisted`, `supervised`, `trusted`) decide when changes
  need approval; publishing commands always need it. See
  [docs/autonomy.md](docs/autonomy.md).
- Skills and memory cannot grant permissions or bypass approvals. Proposed
  skills stay inert until you activate them, and memory refuses
  credential-shaped text.

## Troubleshooting

Start with `harmus doctor`. It reports the Bun and Rust binaries, terminal
capability, workspace permissions, model and provider configuration, detected
checks, and plugin load errors without printing secrets. Add `--network` to
send one real request to the configured model.

- **The TUI exits with "stdin and stdout must both be an interactive terminal"**:
  it was started through a pipe or a supervisor without a PTY. Run it from an
  interactive shell, or use `ssh -t` for a remote session.
- **The TUI reports `EIO` / `output transport failed`**: the terminal or SSH
  connection closed. The session is saved; reconnect and run
  `harmus tui --continue`.
- **A provider returns 401/403/404**: check the key and base URL in
  `harmus doctor`; the message names the provider and the missing setting.
- **Checks do not run**: run `harmus verify` to see the detected commands, and
  set `verify.commands` or `verify.testCommands` in `.harmus/settings.json` if
  detection missed your toolchain.

More detail, including terminal recovery commands, is in
[docs/cli-reference.md](docs/cli-reference.md#terminal-troubleshooting) and
[docs/troubleshooting.md](docs/troubleshooting.md).

## Development

```sh
git clone https://github.com/harmusai/harmus && cd harmus
bun install                                  # TypeScript dependencies
sh scripts/fetch-opentui-native.sh           # OpenTUI native library
cd crates && cargo build && cargo test       # Rust core tests
bun test                                     # TypeScript tests
```

Run from a checkout without installing:

```sh
bun packages/harmus/src/bin.ts ask "read package.json and summarize" --model mock/echo
```

## License

MIT © 2026 Harmus.

The OpenTUI native library brings its own licenses (MIT, plus LGPL-2.1-or-later for its FFmpeg part). See the notices shipped inside `crates/opentui-native/` after fetching, and [docs/architecture.md](docs/architecture.md).

Harmus is an independent project. It is not affiliated with, endorsed by, or derived in any operational way from any other agent vendor.
