# Harmus context

This repository is Harmus itself — a terminal coding agent with a Rust core,
an OpenTUI interface, and a TypeScript/Bun CLI. This file is the self-build
guide: it tells Harmus how to build, test, and change its own source.

## Layout

- `crates/harmus-core/` — Rust engine: agent loop, tools, sessions, context
  loading, ignore rules, model providers
- `crates/harmus-tui/` — Rust + OpenTUI interactive interface
- `packages/harmus/` — TypeScript + Bun CLI: routing, config, plugin runtime,
  model catalog
- `packages/harmus-plugin-sdk/` — public plugin API
- `examples/plugins/word-count/` — reference plugin
- `docs/` — architecture, CLI, context files, models, plugins

The TypeScript layer talks to the Rust core over JSON-RPC on stdio; the core
calls back into TypeScript for plugin tools. Change both sides together when
you touch a message.

## Toolchain

- Rust stable with `cargo`
- Bun
- `git`

## Bootstrap and build

```sh
bun install
sh scripts/fetch-opentui-native.sh
cd crates && cargo build
```

`scripts/fetch-opentui-native.sh` downloads the platform OpenTUI native
library into `crates/opentui-native/`. Never edit that directory — it is
fetched, not source.

## Verify changes

```sh
cd crates && cargo fmt --all
cd crates && cargo clippy --all-targets -- -D warnings
cd crates && cargo test
bun test
```

Run the TypeScript type check with `bun run build` (or
`bun run --filter='@fumaly/harmus' typecheck`).

## Run from source

```sh
bun packages/harmus/src/bin.ts doctor
bun packages/harmus/src/bin.ts ask "read package.json and summarize" --model mock/echo
```

`mock/echo` is the offline provider. Use it in tests and never require a real
API key or network access.

## Conventions

- Return `Result` in Rust library code; do not panic.
- Keep provider-specific logic inside `crates/harmus-core/src/providers/`.
- Keep `.harmusignore` and `.gitignore` handling consistent across `glob`,
  `grep`, and `ls`.
- Strict TypeScript; avoid `any`.
- Keep the plugin SDK's public API small and stable.
- Update Rust and TypeScript together when a JSON-RPC message changes.

## Boundaries

- Do not commit secrets, `.harmus/sessions/`, or `harmus.local.md`.
- Do not edit `crates/opentui-native/`.
- Do not weaken `confirmBash` or `.harmusignore` handling.
- Do not add dependencies without a clear reason.
- Do not disable or delete failing tests to make a build pass.

See `AGENTS.md` for the full contributor workflow and `docs/architecture.md`
for how the layers fit together.
