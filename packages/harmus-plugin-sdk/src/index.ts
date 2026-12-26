/**
 * @harmusai/harmus-plugin-sdk — the Plugin Development SDK for Harmus.
 *
 * Write Harmus plugins in TypeScript, run them on Bun. A plugin is a module
 * whose default export (or `plugin` export) is a `HarmusPlugin` object:
 * it can contribute tools the model can call, commands the user can call,
 * and observe session events.
 *
 * ```ts
 * import { definePlugin, defineTool } from "@harmusai/harmus-plugin-sdk";
 *
 * const wordCount = defineTool({
 *   name: "word_count",
 *   description: "Count words in text.",
 *   inputSchema: {
 *     type: "object",
 *     properties: { text: { type: "string", description: "Text to count" } },
 *     required: ["text"],
 *   },
 *   async execute(input) {
 *     return { output: String(input.text.trim().split(/\s+/).length) };
 *   },
 * });
 *
 * export default definePlugin({
 *   name: "word-count",
 *   version: "0.1.0",
 *   apiVersion: "1",
 *   tools: [wordCount],
 * });
 * ```
 */

export const SDK_VERSION = "0.8.0";
export const HARMUS_PRODUCT = "Harmus";
export const HARMUS_VENDOR = "Harmus";

/** A JSON Schema (subset used for tool inputs). */
export interface InputSchema {
	type: "object";
	properties?: Record<string, unknown>;
	required?: string[];
	[k: string]: unknown;
}

/** What a plugin is allowed to touch. Defaults are conservative. */
export interface PluginPermissions {
	/** `none`, `read` (workspace read), or `workspace` (read/write). */
	filesystem?: "none" | "read" | "workspace";
	/** Whether the plugin expects to start processes. */
	shell?: boolean;
	/** Whether the plugin expects network access. */
	network?: boolean;
}

/** Plugin configuration supplied by `.harmus/plugins.json`. */
export type PluginConfig = Record<string, unknown>;

/** Options for `ctx.exec`. */
export interface ExecOptions {
	/** Working directory; defaults to the session cwd and must stay inside the workspace. */
	cwd?: string;
	/** Kill the process after this many milliseconds (default 30000). */
	timeoutMs?: number;
}

/** Result of `ctx.exec`. */
export interface ExecResult {
	code: number;
	stdout: string;
	stderr: string;
}

/** Minimal request shape for `ctx.fetch` (no DOM types required). */
export interface PluginFetchInit {
	method?: string;
	headers?: Record<string, string>;
	body?: string;
}

/** Minimal response shape for `ctx.fetch`. */
export interface PluginFetchResponse {
	ok: boolean;
	status: number;
	text(): Promise<string>;
	json(): Promise<unknown>;
}

/** Context passed to a tool execution. */
export interface ToolContext {
	/** Working directory of the session. */
	cwd: string;
	/** Project root (where `.harmus/` lives). */
	root: string;
	/** Session identity. */
	session: { id: string; model: string };
	/** Harmus environment values (HARMUS_*). */
	env: Record<string, string>;
	/** Plugin configuration from `.harmus/plugins.json`. */
	config: PluginConfig;
	/** Declared permissions, with defaults applied. */
	permissions: Required<PluginPermissions>;
	/**
	 * Resolve a path against the workspace and enforce the plugin's
	 * filesystem permission. Throws when the path is not allowed.
	 */
	resolvePath(path: string): string;
	/**
	 * Run a process without a shell. Throws unless the plugin declared
	 * `permissions.shell: true`.
	 */
	exec(command: string, args?: string[], options?: ExecOptions): Promise<ExecResult>;
	/**
	 * Fetch a URL. Throws unless the plugin declared
	 * `permissions.network: true`.
	 */
	fetch(url: string, init?: PluginFetchInit): Promise<PluginFetchResponse>;
}

/** Result of a tool execution. */
export interface ToolOutput {
	/** Model-facing text. */
	output: string;
	/** Mark the result as an error so the model can recover. */
	error?: boolean;
}

/** A tool contributed by a plugin; the model may call it. */
export interface ToolDefinition {
	/** Tool name, snake_case, must not collide with built-ins. */
	name: string;
	description: string;
	/** JSON Schema for the input object. */
	inputSchema: InputSchema;
	execute(input: Record<string, unknown>, ctx: ToolContext): Promise<ToolOutput> | ToolOutput;
}

/** Arguments passed to a user-invoked command. */
export interface CommandContext extends ToolContext {
	argv: string[];
	stdout: (line: string) => void;
}

/** A command contributed by a plugin, run by the user via `harmus plugins run`. */
export interface CommandDefinition {
	/** Command name, kebab- or snake_case. */
	name: string;
	description: string;
	run(argv: string[], ctx: CommandContext): Promise<number | void> | number | void;
}

/** Streaming events observed by plugin event hooks. */
export type CoreEvent =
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

/** Context given to plugin lifecycle hooks. */
export interface PluginContext {
	/** The plugin's own directory (for reading bundled assets). */
	pluginDir: string;
	cwd: string;
	root: string;
	/** Plugin configuration from `.harmus/plugins.json`. */
	config: PluginConfig;
	/** Declared permissions, with defaults applied. */
	permissions: Required<PluginPermissions>;
	/** Write a line to the user (respects quiet flags). */
	log: (line: string) => void;
}

/** The plugin object itself. */
export interface HarmusPlugin {
	/** Plugin name; defaults to the package/directory name. */
	name: string;
	/** Semantic version, e.g. `0.1.0`. Validated when present. */
	version?: string;
	/** Plugin API version. The current API is `1`. */
	apiVersion?: "1";
	description?: string;
	/** What the plugin needs. Defaults: workspace files, no shell, no network. */
	permissions?: PluginPermissions;
	/** Tools the model can call. */
	tools?: ToolDefinition[];
	/** Commands the user can run. */
	commands?: CommandDefinition[];
	/** Called once when the plugin loads. */
	setup?: (ctx: PluginContext) => Promise<void> | void;
	/** Called when a session starts (after context files load). */
	onSessionStart?: (
		ctx: PluginContext & { session: { id: string; model: string } },
	) => Promise<void> | void;
	/** Observes every streaming event of every turn. */
	onEvent?: (event: CoreEvent, ctx: PluginContext) => Promise<void> | void;
}

/** Identity helper: declare a plugin with full type-checking. */
export function definePlugin(plugin: HarmusPlugin): HarmusPlugin {
	return plugin;
}

/** Identity helper: declare a tool with full type-checking. */
export function defineTool(tool: ToolDefinition): ToolDefinition {
	return tool;
}

/** Identity helper: declare a command with full type-checking. */
export function defineCommand(command: CommandDefinition): CommandDefinition {
	return command;
}

/** Build a plain-text tool output. */
export function textOutput(output: string): ToolOutput {
	return { output };
}

/** Build an error tool output (the model sees it and can retry). */
export function errorOutput(output: string): ToolOutput {
	return { output, error: true };
}
