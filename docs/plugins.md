# Plugins

Harmus plugins are TypeScript modules that run on Bun and extend the agent
with **tools the model calls**, **commands you run**, and **hooks that
observe everything**.

The Plugin Development SDK is `@harmusai/harmus-plugin-sdk` — in this
repository at `packages/harmus-plugin-sdk`.

## A complete plugin

```ts
import { definePlugin, defineTool, defineCommand, textOutput } from "@harmusai/harmus-plugin-sdk";

const wordCount = defineTool({
	name: "word_count",
	description: "Count words, lines, and characters in text.",
	inputSchema: {
		type: "object",
		properties: { text: { type: "string", description: "Text to analyze" } },
		required: ["text"],
	},
	async execute(input) {
		const text = String(input.text ?? "");
		return textOutput(JSON.stringify({
			words: text.trim().split(/\s+/).length,
			lines: text.split("\n").length,
			characters: text.length,
		}));
	},
});

export default definePlugin({
	name: "word-count",
	version: "0.1.0",
	description: "Counts text — as a model tool and as a user command.",
	tools: [wordCount],
	commands: [
		defineCommand({
			name: "word-count",
			description: "Count words in text.",
			async run(argv, ctx) {
				ctx.stdout(`${argv.join(" ").trim().split(/\s+/).length} words`);
				return 0;
			},
		}),
	],
	onEvent(event, ctx) {
		if (event.type === "tool_end" && !event.error) ctx.log(`tool ${event.name} done`);
	},
});
```

That is `examples/plugins/word-count` in this repo — a real, running
plugin, used by the test-suite to verify the entire pipeline.

## How tools reach the model

1. `harmus ask "..."` discovers and loads plugins.
2. Every plugin tool spec is registered at session creation (JSON-RPC
   `session.create` → `tools: [...]`).
3. When the model calls a plugin tool, the Rust core sends a
   `harmus/externalTool` request back to the Bun process, which executes
   the plugin's `execute()` and returns `{output, error}`.
4. The result flows back into the agent loop like any tool result.

So: the loop is Rust, the extension is TypeScript. Plugin tools appear to
the model exactly like built-ins.

## Discovery

A plugin is a directory with a `package.json` (`main: index.ts`) or a
plain `index.ts` exporting the plugin as its default export (or `plugin`).
Harmus looks in:

1. `.harmus/plugins/*` — the project's plugins
2. `~/.harmus/plugins/*` — your global plugins
3. `node_modules` — packages carrying the `harmus-plugin` keyword
   (published plugins, installed with the SDK as a dependency)

## CLI

```sh
harmus plugins                          # list + capabilities
harmus plugins info word-count          # metadata, permissions, config
harmus plugins validate word-count      # validate without loading
harmus plugins disable word-count       # hide from discovery
harmus plugins enable word-count
harmus plugins config word-count '{"max": 10}'
harmus plugins create my-plugin         # scaffold .harmus/plugins/my-plugin
harmus plugins run word-count -- "…"   # run a plugin command directly
```

Validation checks the name, semver version, `apiVersion`, permissions,
tool/command names, duplicate tool names, and collisions with built-ins.
Invalid plugins are reported by `list` and `validate` and are never
loaded into a session. Disabled plugins live in `.harmus/plugins.json`:

```json
{ "disabled": ["word-count"], "config": { "word-count": { "max": 10 } } }
```

Configuration is exposed to tools as `ctx.config`. `ctx.resolvePath()`
resolves a path and throws when it escapes the workspace or violates the
plugin's `filesystem` permission. The default permissions are workspace
filesystem access, no shell, and no network.

Permissions are enforced by the runtime, not just documented:

- `ctx.resolvePath()` refuses `filesystem: "none"` and paths outside the
  workspace.
- `ctx.exec()` refuses to start a process unless `shell: true`; it runs
  without a shell, caps output at 1 MB, and times out after 30 seconds
  (configurable up to 5 minutes).
- `ctx.fetch()` refuses to make a request unless `network: true`, and only
  accepts `http://` and `https://` URLs, so `file://` cannot be used to read
  the local filesystem.
- At load time, `harmus plugins validate` and session startup statically
  check the entry module. A plugin that imports `node:child_process`, calls
  `fetch`, or uses filesystem write APIs without the matching permission is
  rejected with an error naming the missing permission. This is a guard rail
  against accidental capability use, not a sandbox: plugins still run in the
  host process, so review code before installing one. Dynamic imports and
  string evaluation are outside the static check.

`ctx.exec()` and `ctx.fetch()` are the supported capability APIs:

```ts
const run = await ctx.exec("git", ["status", "--short"], { timeoutMs: 10_000 });
if (run.code !== 0) return { output: run.stderr, error: true };
const response = await ctx.fetch("https://example.com", { headers: { accept: "text/plain" } });
return { output: `${response.status}\n${await response.text()}` };
```

`examples/plugins/http-get` is a complete network example. It declares
`{ filesystem: "none", shell: false, network: true }`, bounds the response
body, and is rejected if the `network` declaration is removed.

`harmus plugins create` writes a working skeleton (tool + command +
hooks) that imports the SDK. Local plugins get a `node_modules` link to
the SDK automatically, so no install step is needed inside the repo.

## API surface (SDK)

```ts
export const SDK_VERSION: string;

export interface HarmusPlugin {
	name: string; version?: string; apiVersion?: "1"; description?: string;
	permissions?: PluginPermissions;
	tools?: ToolDefinition[];
	commands?: CommandDefinition[];
	setup?(ctx: PluginContext): Promise<void> | void;
	onSessionStart?(ctx: PluginContext & { session: { id: string; model: string } }): Promise<void> | void;
	onEvent?(event: CoreEvent, ctx: PluginContext): Promise<void> | void;
}

export interface PluginPermissions {
	filesystem?: "none" | "read" | "workspace";
	shell?: boolean;
	network?: boolean;
}

export interface ToolDefinition {
	name: string; description: string; inputSchema: InputSchema;
	execute(input: Record<string, unknown>, ctx: ToolContext): Promise<ToolOutput> | ToolOutput;
}

export interface ToolContext {
	cwd: string; root: string;
	session: { id: string; model: string };
	env: Record<string, string>;
	config: Record<string, unknown>;
	permissions: Required<PluginPermissions>;
	resolvePath(path: string): string;
	exec(command: string, args?: string[], options?: { cwd?: string; timeoutMs?: number }):
		Promise<{ code: number; stdout: string; stderr: string }>;
	fetch(url: string, init?: { method?: string; headers?: Record<string, string>; body?: string }):
		Promise<{ ok: boolean; status: number; text(): Promise<string>; json(): Promise<unknown> }>;
}

export interface CommandDefinition {
	name: string; description: string;
	run(argv: string[], ctx: CommandContext): Promise<number | void> | number | void;
}

// identity helpers with full type-checking:
export function definePlugin(p: HarmusPlugin): HarmusPlugin;
export function defineTool(t: ToolDefinition): ToolDefinition;
export function defineCommand(c: CommandDefinition): CommandDefinition;
export function textOutput(output: string): ToolOutput;
export function errorOutput(output: string): ToolOutput;
```

### Events (`onEvent`)

Every streaming event of every turn:

```ts
type CoreEvent =
	| { type: "turn_start"; turn: number }
	| { type: "text_delta"; text: string }
	| { type: "tool_start"; name: string; input: Record<string, unknown> }
	| { type: "tool_end"; name: string; output: string; error: boolean; durationMs?: number }
	| { type: "turn_end"; turn: number }
	| { type: "usage"; usage: { input_tokens: number; output_tokens: number } }
	| { type: "plan"; plan: unknown }
	| { type: "compaction"; removed: number; kept: number; beforeTokens: number; afterTokens: number }
	| { type: "verification"; ok: boolean; skipped: boolean; summary: string }
	| { type: "subagent"; role: string; status: string; summary: string }
	| { type: "task"; id: string; title: string; agent: string; status: string; summary: string }
	| { type: "workflow"; name: string; status: string; summary: string }
	| { type: "notice"; text: string };
```

Use them for logging, dashboards, policy, cost tracking — hook failures
never break the agent loop.

## Rules and tips

- Tool names are global across the session: don't collide with built-ins
  (`read`, `write`, `edit`, `apply_patch`, `bash`, `glob`, `grep`, `ls`,
  `git`, `diagnostics`, `find_symbol`, `project`, `test`, `verify`,
  `update_plan`) — Harmus
  rejects colliding tools at load time.
- Tool outputs are model-facing text: return compact, structured data.
  Throw and it becomes an error result the model can recover from.
- Keep `execute` fast — the agent loop waits on it (5-minute timeout).
- `inputSchema` is JSON Schema; the model sees it verbatim.
