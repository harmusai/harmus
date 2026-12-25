# Troubleshooting

Start with `harmus doctor`. It checks the terminal, workspace, provider keys,
plugins, and the Rust/TypeScript boundary, runs an offline mock turn, and never
prints secret values. Add `--network` to make one real request.

## The TUI does not start

- **Not a TTY.** `harmus-tui` exits with code 2 when stdin or stdout is not a
  terminal. Run it directly, not through a pipe or a job that captures output.
- **Missing native library.** From a source checkout run
  `sh scripts/fetch-opentui-native.sh`, then export the printed
  `OPENTUI_LIB_DIR` (the script does this for the current shell) before
  `cargo build`.
- **Very small window.** The footer collapses as height shrinks and wrapping
  falls back to one cell, so the prompt stays usable. If a terminal emulator
  reports a size of zero during startup, resize it once; the layout is
  recomputed on the resize event.
- **Windows.** The interactive TUI is built from source on Unix hosts. Use
  `harmus ask` and `harmus review` on Windows.

## The model stops mid-answer

If the transcript says the output token limit was reached, the response was
truncated and Harmus asked the model to continue. It will not claim the task
succeeded. Raise `max_output_tokens`, narrow the request, or switch to a model
with a larger output budget. Repeated truncation ends the turn with an error
that names the limit. See [models.md](models.md#truncated-responses).

## Provider errors

| Message | What to check |
| --- | --- |
| authentication failed | The provider's env var (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, …) or config key |
| endpoint not found | `providers.<name>.baseUrl`; it should end at the API root, not `/chat/completions` |
| rate limited | Harmus retries 429 and 5xx with bounded backoff and honors `Retry-After`; wait or switch models |
| stream ended early | A transient connection drop; the request is retried. If it persists, check the proxy or VPN |
| safety stop | Gemini blocked the request (`SAFETY`, `RECITATION`, …); revise the prompt |

Errors are redacted before they reach the transcript or a log. If you report a
problem, include the message with any key-shaped text removed.

## A plugin is rejected

`harmus plugins validate <name>` prints the reason. Common cases:

- **Undeclared capability.** The entry module calls `fetch`, imports
  `node:child_process`, or writes files without `network: true`,
  `shell: true`, or a filesystem permission. Declare it, or remove the call.
  `ctx.fetch` also rejects non-http(s) URLs such as `file://`.
- **Duplicate tool name.** Plugin tool names must not collide with built-ins
  or another loaded plugin.
- **Bad metadata.** `name`, semver `version`, and `apiVersion: "1"` are
  required.
- **Disabled.** `harmus plugins enable <name>` removes it from
  `.harmus/plugins.json`.

A plugin that throws at runtime is reported as a failed tool result; it does
not crash the agent. The error text is returned to the model with recovery
guidance.

## A path is refused

Tools resolve and canonicalize paths against the workspace. A path that
escapes it — including through a symlink, or through a dangling symlink whose
target does not exist yet — is refused with an error naming the boundary. Move
the file inside the workspace, or set `workspace.allowOutside` deliberately.

`.harmusignore` and `.gitignore` hide files from `glob`, `grep`, `ls`, and
automatic context loading. They do not block an explicit `read`, `edit`, or
`write` of a path the user named.

## A context file is not loaded

Run `harmus context`. The report lists loaded files with roles, sizes, and
estimated tokens, and lists omitted files with a reason:

- `ignored by .harmusignore`
- `empty`
- `cannot read: …`

Context loads when the session starts. After editing `harmus.md`, start a new
session or use `/resume` after restarting. See
[context-files.md](context-files.md).

## Verification says it could not run

`harmus verify` and the `test`/`verify` tools distinguish a failing test from
infrastructure that could not run (missing toolchain, no test command, network
failure). Read the reported reason before changing code. A check that could
not run is not reported as passing.

## Recovering a change

`harmus checkpoint list` shows snapshots taken before Harmus wrote a file.
`harmus checkpoint restore` restores them. The edit tool also refuses to
overwrite a file that changed on disk after it was read, unless `force` is
passed, so your own edits are not silently replaced.

## Still stuck

`harmus sessions show <id>` reconstructs the turn, including tool calls and
results. `harmus ask --json` emits JSONL events for scripting. Report
reproducible bugs with the version from `harmus version`, the OS, the model
id, and the relevant transcript excerpt.
