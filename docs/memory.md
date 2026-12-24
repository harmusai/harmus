# Project memory

Memory keeps durable facts about a repository so a later session does not
rediscover them: where the engine lives, which command runs the tests, which
design decision explains a strange module, which workaround fixed a known
flaky test.

Memory is a small, curated store, not a notebook. Entries are short, they
record where they came from, duplicates are merged, and credentials are
refused.

## Stores

| Scope | Path | Use |
| --- | --- | --- |
| project | `.harmus/memory.jsonl` | facts about this repository, committed or ignored as you prefer |
| global | `~/.harmus/memory.jsonl` | knowledge that applies across repositories |

Both are append-only JSONL: a `memory` record per entry and a `forget` record
when an entry is removed. Loading replays the file, so the format stays
diff-friendly and survives manual edits.

## Entry shape

| Field | Meaning |
| --- | --- |
| `id` | Stable identifier derived from the entry (`m-<hash>`) |
| `kind` | `architecture`, `module`, `dependency`, `convention`, `command`, `decision`, `issue`, `solution`, `note` |
| `text` | The fact, at most 2000 characters |
| `source` | Who recorded it: `user`, `agent`, `verify`, a workflow name |
| `files` | Files the fact refers to |
| `tags` | Free-form labels |
| `pinned` | Pinned entries are never expired |
| `created_at`, `updated_at`, `expires_at` | Timestamps; `expires_at` drives pruning |

## What is refused

- **Credentials.** Text that matches a key, token, or password pattern is
  rejected. Record where the secret lives instead of the secret.
- **Merge conflict markers.**
- **Oversized entries.** Keep the detail in a file and store a pointer.

## Duplicate handling

Adding an entry whose normalized text matches an existing entry in the same
scope updates that entry (files and tags are merged, `updated_at` moves)
instead of creating a second one. The CLI reports `updated` rather than
`recorded` when this happens.

## Retrieval

`memory::search` scores each entry by token overlap against its text, kind,
tags, and files; pinned entries gain a large bonus and conventions and
commands a small one. Ties break toward the most recently updated entry.

The system prompt gets a compact index of pinned and recent entries (up to
`memory.maxInjected`, default 12), and the agent can search on demand through
the `memory` tool:

| Action | Effect |
| --- | --- |
| `search` | scored results for a query |
| `list` | recent entries |
| `add` | record an entry, with optional `kind`, `files`, `tags`, `pinned`, `scope` |
| `forget` | delete an entry by id |

## Inspection and cleanup

```sh
harmus memory                       # everything, with ids and sources
harmus memory search "cargo test"   # scored matches
harmus memory add "the TUI reads state through a channel" --kind architecture --scope project
harmus memory forget m-18f42d6604d9
harmus memory prune                 # drop expired, unpinned entries
```

`memory prune` removes only entries that have an `expires_at` in the past and
are not pinned. A restart or a resumed session sees the same store, because it
is a file in the project.

## Settings

```json
{
  "memory": {
    "enabled": true,
    "inject": true,
    "maxInjected": 12,
    "allowGlobal": true
  }
}
```

With `enabled: false` the store is neither read nor written. With
`allowGlobal: false` the agent may only write project entries.
