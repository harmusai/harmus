# Contributing to Harmus

Thanks for your interest in improving Harmus. This guide covers how to set up the project, make changes, and get them merged.

## Ways to contribute

- **Report bugs** by opening an issue with clear reproduction steps
- **Suggest features** by opening an issue describing the problem you want solved
- **Improve docs** in `docs/` or the README
- **Write plugins** using the Plugin Development SDK, and share them as examples
- **Fix issues** and submit pull requests

For security vulnerabilities, do **not** open a public issue. See [SECURITY.md](SECURITY.md).

## Project layout

| Path | What lives there |
| --- | --- |
| `crates/harmus-core` | Rust agent engine: agent loop, tools, sessions, context loading, providers |
| `crates/harmus-tui` | Rust + OpenTUI interactive interface |
| `packages/harmus` | TypeScript + Bun CLI: routing, config, plugin runtime, model catalog |
| `packages/harmus-plugin-sdk` | Plugin Development SDK |
| `examples/plugins/` | Example plugins |
| `docs/` | Guides and reference |
| `scripts/` | Tooling, including the OpenTUI native library fetcher |

Read [docs/architecture.md](docs/architecture.md) first if you are touching the boundary between Rust and TypeScript.

## Development setup

**Prerequisites:** [Bun](https://bun.sh), the [Rust toolchain](https://rustup.rs), and Git.

```sh
git clone https://github.com/Fumaly/harmus && cd harmus
bun install                                  # TypeScript dependencies
sh scripts/fetch-opentui-native.sh           # OpenTUI native library
cd crates && cargo build && cargo test       # Rust core
cd .. && bun test                            # TypeScript tests
```

Run from the checkout without installing, using the offline mock model:

```sh
bun packages/harmus/src/bin.ts ask "read package.json and summarize" --model mock/echo
```

Verify your environment with `harmus doctor`.

## Making changes

1. **Fork** the repository and create a branch from `main`:

   ```sh
   git checkout -b fix/short-description
   ```

2. **Make your change.** Keep pull requests focused: one logical change each.
3. **Add or update tests.** Rust changes need `cargo test` coverage; TypeScript changes need `bun test` coverage.
4. **Update docs** in `docs/` or the README if behavior changes.
5. **Update the [CHANGELOG](CHANGELOG.md)** under `[Unreleased]`.
6. **Run the full checks** (below) before pushing.

### Checks

```sh
# Rust
cd crates
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test

# TypeScript
cd ..
bun test
```

## Code style

**Rust**

- Format with `cargo fmt`; lint cleanly with `cargo clippy`
- Prefer returning `Result` over panicking in library code
- Keep tool implementations in `harmus-core` free of provider-specific logic

**TypeScript**

- Strict typing; avoid `any`
- Keep the JSON-RPC protocol types in sync with the Rust side when changing messages
- Plugins and the SDK should keep a small, stable public surface

**General**

- Write clear names and comments that explain *why*, not *what*
- Don't commit secrets, session transcripts (`.harmus/sessions/`), or local overrides (`harmus.local.md`)

## Commit messages

Use short, imperative subjects. [Conventional Commits](https://www.conventionalcommits.org) are welcome but not required.

```
fix(core): respect .harmusignore in grep results
feat(cli): add --render flag to harmus context
docs: clarify model resolution order
```

## Pull requests

In your PR description, include:

- What changed and why
- How you tested it (commands, models, platforms)
- Linked issues (for example `Fixes #123`)
- Screenshots or recordings for TUI changes

A maintainer will review your PR. Expect feedback; it is part of the process. Please keep the PR up to date with `main` and respond to review comments.

## Contributing a plugin

1. Scaffold with `harmus plugins create my-plugin`
2. Build on `@fumaly/harmus-plugin-sdk` (see [docs/plugins.md](docs/plugins.md))
3. For an example to be included in this repo, place it under `examples/plugins/<name>/` with its own README

## Reporting bugs

Include:

- `harmus version` and `harmus doctor` output (remove secrets)
- OS and architecture
- Model and provider used
- Steps to reproduce, expected result, and actual result
- Relevant logs or session transcript excerpts, with secrets removed

## Licensing

Harmus is released under the [MIT License](LICENSE). By submitting a contribution, you agree that it will be licensed under the same terms.

## Code of conduct

Be respectful and constructive. Harassment and personal attacks are not tolerated. Maintainers may remove comments, close issues, or ban participants who do not follow this standard.
