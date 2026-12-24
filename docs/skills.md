# Skills

A skill is a reusable engineering procedure stored as Markdown: how to add a
migration, how to review a Rust change, how this project builds and tests.
Harmus lists the skills it can see in the system prompt and can activate one
when a task matches it.

Skills are documentation plus metadata. They never grant permissions, never
run code, and never bypass approval rules.

## Where skills live

| Location | Scope | Notes |
| --- | --- | --- |
| `.harmus/skills/<name>.md` | project | shared with the repository |
| `.harmus/skills/<name>/SKILL.md` | project | grouped skill directory |
| `.harmus/skills/proposed/<name>.md` | project | agent proposals awaiting approval |
| `~/.harmus/skills/...` | global | reusable across repositories |

A project skill shadows a global skill with the same name; the global one is
reported as shadowed rather than loaded twice.

## Format

Frontmatter is optional. Without it the file name becomes the name and the
first non-heading line becomes the description.

```markdown
---
name: rust-development
description: Build, test, and lint a Rust crate the way this repo does
version: 1.2.0
applies_to: rust, crates/**
requires: cargo
tools: bash, test, verify
permissions: workspace-write
min_harmus: 0.6.0
tags: rust, build
---

# Rust development

1. `cargo fmt --all` before finishing.
2. `cargo clippy --all-targets -- -D warnings`.
3. `cargo test`, then report the real result.
```

| Field | Meaning |
| --- | --- |
| `name` | Identifier used by `skills show`, `activate`, and the CLI |
| `description` | One line shown in the prompt index |
| `version` | Skill version, for compatibility checks |
| `status` | `active`, `proposed`/`draft`, or `disabled` |
| `applies_to` | Languages or path patterns the skill targets |
| `requires` | Commands or files the skill assumes exist |
| `tools` | Built-in tools the procedure uses |
| `permissions` | Declared capabilities; informational only |
| `min_harmus` | Minimum Harmus version |
| `tags` | Free-form labels |

## Discovery and validation

`discover` reads both scopes, parses each file, and reports problems instead
of failing silently:

- a malformed name, an unknown `status`, or a `min_harmus` newer than the
  running version is an **error** and blocks activation;
- a missing `version`, an empty body, or a tool name that is not a built-in
  tool is a **warning**.

```sh
harmus skills                 # list with status and scope
harmus skills validate        # per-skill diagnostics; exit 1 on errors
harmus skills show rust-development
harmus skills disable rust-development
harmus skills approve proposed/retry-flaky-tests
```

The same information is available over JSON-RPC (`skills.list`,
`skills.validate`, `skills.setStatus`) and with `--json` on the CLI.

## Activation

Activation is explicit and checked. `activation_blocker` returns the reason a
skill cannot be used: it is disabled, it has a validation error, its
`min_harmus` is too new, or its declared `requires` are missing from the
project. Only an active, valid skill contributes its full instructions.

The `skill` tool exposes four actions to the model:

| Action | Effect |
| --- | --- |
| `list` | names, status, and descriptions |
| `show` | the full text of one skill |
| `activate` | load a skill after the compatibility checks pass |
| `propose` | write a new skill as `status: proposed` |

## Proposals

After a repetitive or intricate workflow the agent can propose a skill. A
proposal:

- is written under `.harmus/skills/proposed/` with `status: proposed`;
- never overwrites an existing skill, and refuses if the name already exists;
- has credentials redacted before it is written;
- is inert until a user changes its status, so nothing new runs automatically.

Review proposals with `harmus skills show <name>` and accept them with
`harmus skills approve <name>`, which rewrites only the `status:` line and
refuses to touch files outside the two skill directories. Edit or delete the
Markdown file directly to change or remove a skill.

## Settings

```json
{
  "skills": {
    "enabled": true,
    "injectIndex": true,
    "allowProposal": true
  }
}
```

`injectIndex` adds a compact list of active skills to the system prompt.
`allowProposal` controls the `propose` action; with it off, the tool reports
that proposals are disabled.
