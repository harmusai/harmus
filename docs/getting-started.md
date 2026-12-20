# Getting started

Five minutes from zero to a running agent.

## 1. Install

**Linux / macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/harmusai/harmus/main/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/harmusai/harmus/main/install.ps1 | iex
```

The installer:

1. installs Bun if missing,
2. downloads the checksum-verified prebuilt `harmus-core` (and, on Linux and
   macOS, `harmus-tui`) for your platform when a matching release exists,
3. otherwise installs the Rust toolchain and performs a locked source build,
4. puts `harmus` and `harmus-core` (plus `harmus-tui` on Linux/macOS) into
   `~/.harmus/bin` and adds it to PATH. Windows uses the CLI; its TUI is not
   part of the prebuilt archive yet.

With no tag, the installer resolves the latest published release and checks out
that tag, so the launcher and prebuilt binaries share one version. Existing
configuration in `~/.harmus/config.json` is never overwritten.

Building from a local checkout:

```sh
git clone https://github.com/harmusai/harmus
cd harmus && sh install.sh --src "$(pwd)"
```

## 2. Pick a model

Any provider, local or hosted:

```sh
harmus models                          # everything reachable
export ANTHROPIC_API_KEY=sk-ant-…      # or OPENAI_API_KEY, GEMINI_API_KEY, …
harmus models --set anthropic/claude-sonnet-4-5-20250929
```

Local, no API key:

```sh
ollama serve                           # or LM Studio / llama.cpp server
harmus models                          # shows ollama/* models, marked local
harmus models --set ollama/llama3.3
```

## 3. Initialize the project

```sh
cd my-project
harmus init
```

Creates:

- `harmus.md` — the context file with your project instructions
- `.harmus/` — the agent directory (settings, sessions, plugins, skills)
- `.harmusignore` — paths the search tools skip

## 4. Run

Interactive:

```sh
harmus              # the OpenTUI interface
harmus tui --model ollama/llama3.3
```

One-shot:

```sh
harmus ask "find the failing test and fix it"
harmus ask "summarize the build" --model openai/gpt-5.1
```

## 5. Review and restore changes

```sh
harmus review                 # read-only review of the working tree
harmus review --staged        # review staged changes
harmus checkpoint             # list files snapshotted before Harmus wrote them
harmus checkpoint restore     # restore only when no later edits conflict
```

Harmus never resets your Git repository. Checkpoints only cover files the
agent recorded, and restoration refuses to overwrite files changed after the
agent wrote them.

## 6. Verify

```sh
harmus doctor       # environment report + offline agent-loop self-test
```

`harmus doctor` runs a full tool-calling loop against the offline mock
provider, so "all checks passed" means the entire pipeline — model stream,
tool execution, event flow — works, without spending tokens.

## What next

- [Context files](context-files.md) — harmus.md, AGENTS.md, skills, agents
- [Models](models.md) — every provider and how resolution works
- [Plugins](plugins.md) — the Plugin Development SDK
- [CLI reference](cli-reference.md) — every command and flag
- [Architecture](architecture.md) — how the layers fit together
