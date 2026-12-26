# MCP servers

Harmus can call tools from [Model Context Protocol](https://modelcontextprotocol.io)
servers. MCP is off by default: no external process is ever started unless the
user names it in configuration and enables MCP.

The client speaks MCP `2025-06-18` over stdio. Each configured server is a
child process that Harmus starts, initializes, and discovers tools from. Tools
are offered to the agent as ordinary tools, executed through the same external
tool path as plugins, and gated by the same approval prompt as any other side
effect.

## Configuration

```json
{
  "mcp": {
    "enabled": true,
    "servers": {
      "filesystem": {
        "command": "npx",
        "args": ["-y", "@modelcontextprotocol/server-filesystem", "."],
        "timeoutSecs": 30,
        "requireApproval": true
      },
      "notes": {
        "command": "/usr/local/bin/notes-mcp",
        "env": { "NOTES_DB": "/home/me/notes.db" },
        "cwd": ".",
        "allowTools": ["search", "read_note"],
        "denyTools": ["delete_note"]
      }
    }
  }
}
```

| Key | Default | Effect |
| --- | --- | --- |
| `mcp.enabled` | `false` | Master switch; without it no server is started |
| `mcp.servers.<name>.command` | — | Executable to start. A server without a command is ignored |
| `mcp.servers.<name>.args` | `[]` | Arguments passed to the command |
| `mcp.servers.<name>.env` | `{}` | Extra environment variables for the child process |
| `mcp.servers.<name>.cwd` | project root | Working directory (relative paths resolve against the project root) |
| `mcp.servers.<name>.enabled` | `true` | Set to `false` to keep a definition but skip it |
| `mcp.servers.<name>.allowTools` | `[]` | When non-empty, only these tools may be called |
| `mcp.servers.<name>.denyTools` | `[]` | Tools that may never be called |
| `mcp.servers.<name>.requireApproval` | `true` | Ask before every call |
| `mcp.servers.<name>.timeoutSecs` | `30` | Per-request timeout, clamped to 1–3600 |

Server names are the identity Harmus reports. A tool is qualified as
`<server>__<tool>`, so two servers with a `search` tool do not collide.

## Discovering tools

```sh
harmus mcp               # enabled state, servers, tool names
harmus mcp list
harmus mcp --json
```

The output shows each server's status, the number of tools it advertised, and
any error. A server that fails to start or initialize is reported as a
failure and does not stop the others. `mcp.list` is the JSON-RPC equivalent.

A stdio server's stderr is captured and included in a failure message (with
secrets redacted), which is usually enough to see a missing dependency or a
bad argument.

## Calling tools

Inside an agent turn:

- when `mcp.enabled` is true, Harmus connects to every enabled server at the
  start of the session and offers the discovered tools to the model;
- a call is routed to the MCP server when the tool name matches a discovered
  qualified tool, otherwise it stays a plugin tool;
- the arguments are validated against the tool's JSON Schema (object type,
  required keys, primitive types, enums) before the server is contacted;
- an approval prompt is shown unless the server sets
  `requireApproval: false`;
- output is size-bounded and passed through the same secret redaction as every
  other tool result.

Directly from a client:

```json
{"method": "mcp.call", "params": {"server": "notes", "tool": "search", "arguments": {"q": "release"}}}
```

## Permissions and safety

| Rule | Why |
| --- | --- |
| Only servers named in configuration are started | Nothing is fetched or executed implicitly |
| `allowTools` / `denyTools` are enforced before the server is contacted | A tool outside the allow list is refused, not silently attempted |
| A denied tool is not offered to the model at all | `harmus mcp` still lists it, marked `[denied]`, so the policy is visible |
| `requireApproval` defaults to true | Every external side effect goes through the approval gate |
| Every permission decision is recorded on the tool result | A refusal is visible, not silent |
| Requests time out | A hanging server cannot hang the session |
| Child processes are shut down when the session ends or the core exits | No orphaned servers |
| Tool output is redacted before it enters the transcript | A server cannot leak a token into the conversation |

Subagents inherit the same server set and the same permission rules; they
cannot relax them.

## Limitations in 0.8.0

- Only the stdio transport is implemented. HTTP/SSE transports are not part of
  this release; the client is structured so a second transport can be added
  without touching the agent loop.
- Resources, prompts, sampling, and server→client requests are not
  implemented. Harmus uses tools only.
- MCP tool specs are offered to the top-level agent loop (interactive and
  `ask`). Orchestrated workflow tasks and `delegate` subagents do not receive
  MCP tools in 0.8.0: the approval gate is scoped to one turn and cannot be
  handed to a worker thread, and Harmus will not run an external tool inside a
  subagent without a gate. Threading an owned gate into the orchestrator is the
  next step; until then, use `mcp.call` for a one-off invocation.
- Tool discovery runs once per session. A server that adds tools later needs a
  new session.
