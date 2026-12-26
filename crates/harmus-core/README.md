# harmus-core

**The Harmus agent engine** — the coding-agent behavior, extracted from the
upstream coding-agent package and rebuilt in Rust.

## What was extracted and rebuilt

| Upstream (`packages/coding-agent`, TypeScript) | Harmus (this crate, Rust) |
| --- | --- |
| `src/core/agent-session.ts` — the agent loop | `src/agent.rs` |
| `src/core/tools/{read,bash,edit,write}.ts` | `src/tools/{read,bash,edit,write}.rs` |
| `src/core/tools/{find,grep,ls}.ts` | `src/tools/{glob,grep,ls}.rs` |
| `src/core/resource-loader.ts` — AGENTS.md/CLAUDE.md context loading, directory inheritance, override priority | `src/context.rs` — `harmus.md` first, then AGENTS.md, CLAUDE.md, and every well-known `.md`; same root→cwd walk and dedup semantics |
| ignore semantics via the `ignore` npm package | `src/ignore.rs` via the Rust `ignore` crate (ripgrep's) with `.harmusignore` as a custom ignore file |
| `src/core/session-manager.ts` — JSONL sessions | `src/session.rs` — same JSONL shape (header + message records) under `.harmus/sessions/` |
| `src/core/model-registry.ts`, provider adapters | `src/providers/` — Anthropic native, OpenAI-compatible (incl. Ollama /v1, LM Studio, custom), Google Gemini native, offline mock |
| `src/core/system-prompt.ts` | `src/system.rs` |
| RPC layer / modes | `src/rpc.rs` — JSON-RPC 2.0 over stdio with bidirectional tool calls |

Rebuilt from scratch in Rust for Harmus: no upstream code, no upstream
assets, no upstream branding. Harmus is a Fumaly project.

## Layout

```
src/
├── main.rs            CLI: ask / models / tools / context / sessions / doctor / rpc
├── agent.rs           the agent loop (stream → tool calls → results → repeat)
├── rpc.rs             JSON-RPC 2.0 server on stdio (the TS host drives this)
├── config.rs          settings merge + provider registry + model resolution
├── context.rs         harmus.md & all other .md loading
├── ignore.rs          .harmusignore (gitignore semantics, ripgrep engine)
├── session.rs         JSONL sessions under .harmus/sessions/
├── system.rs          system prompt assembly
├── types.rs           chat/tool types
├── util.rs            ids, timestamps, env helpers
├── providers/         anthropic / openai_compat / google / mock
└── tools/             read, write, edit, bash, glob, grep, ls
```

## Build

```sh
cargo build -p harmus-core        # from crates/ or the repo root
cargo test -p harmus-core         # 21 unit tests, no network needed
```

No build prerequisites beyond the Rust toolchain (no OpenTUI native
library needed — that is only for harmus-tui).

## Try it without a model

```sh
harmus-core ask "hello" --model mock/echo          # streams a reply
harmus-core ask "hello" --model mock/tools          # full tool round-trip
harmus-core doctor                                 # self-test report
```

## Protocol

Run `harmus-core rpc` and speak JSON-RPC 2.0 (one JSON object per line).
See `docs/architecture.md` in the repository root for the method table and
the external-tool callback.
