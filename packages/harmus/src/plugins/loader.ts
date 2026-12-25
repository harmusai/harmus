/**
 * Plugin discovery, validation, enable/disable state, and configuration.
 *
 * Search order:
 *  1. `.harmus/plugins/*` in the project
 *  2. `~/.harmus/plugins/*` globally
 *  3. workspace packages with the `harmus-plugin` keyword (node_modules)
 *
 * A plugin directory exports its `HarmusPlugin` as the default export or as
 * `plugin` from `index.ts` (or the `main` field of its package.json).
 *
 * State lives in `.harmus/plugins.json`:
 *   { "disabled": ["name"], "config": { "name": { ... } } }
 */

import type {
	HarmusPlugin,
	PluginConfig,
	PluginPermissions,
} from "@harmusai/harmus-plugin-sdk";
import { existsSync, mkdirSync, readdirSync, readFileSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";

/** Tools that plugins may not shadow. */
export const BUILTIN_TOOL_NAMES = [
	"read",
	"write",
	"edit",
	"apply_patch",
	"bash",
	"glob",
	"grep",
	"ls",
	"git",
	"diagnostics",
	"find_symbol",
	"test",
	"verify",
	"update_plan",
];

export const DEFAULT_PERMISSIONS: Required<PluginPermissions> = {
	filesystem: "workspace",
	shell: false,
	network: false,
};

// Make the SDK importable from any plugin on disk (`.harmus/plugins/...`
// has no node_modules of its own): resolve the specifier to the SDK that
// ships with this CLI installation.
try {
	const sdkPath = resolveSDK();
	if (sdkPath) {
		// deno-lint-ignore no-explicit-any
		(Bun as any).plugin({
			name: "harmus-plugin-sdk-resolver",
			// deno-lint-ignore no-explicit-any
			setup(build: any) {
				build.onResolve({ filter: /^@harmusai\/harmus-plugin-sdk$/ }, () => ({ path: sdkPath }));
			},
		});
	}
} catch {
	/* older Bun or unsupported environment: plugins should install the SDK themselves */
}

function resolveSDK(): string | null {
	const candidates = [
		// Workspace layout (repo + bun workspaces).
		new URL("../../../harmus-plugin-sdk/src/index.ts", import.meta.url).pathname,
		// npm layout (installed package with a sibling SDK).
		new URL("../../node_modules/@harmusai/harmus-plugin-sdk/src/index.ts", import.meta.url).pathname,
	];
	for (const c of candidates) {
		if (existsSync(c)) return c;
	}
	return null;
}

export interface PluginValidation {
	ok: boolean;
	errors: string[];
	warnings: string[];
}

export interface LoadedPlugin {
	plugin: HarmusPlugin;
	dir: string;
	source: "project" | "global" | "node_modules";
	enabled: boolean;
	permissions: Required<PluginPermissions>;
	config: PluginConfig;
	validation: PluginValidation;
}

export interface PluginIssue {
	dir: string;
	source: "project" | "global" | "node_modules";
	name?: string;
	errors: string[];
	warnings: string[];
}

export interface PluginReport {
	loaded: LoadedPlugin[];
	issues: PluginIssue[];
}

export interface PluginSettings {
	disabled: string[];
	config: Record<string, PluginConfig>;
}

export function pluginSettingsPath(root: string): string {
	return join(root, ".harmus", "plugins.json");
}

export function loadPluginSettings(root: string): PluginSettings {
	const path = pluginSettingsPath(root);
	if (!existsSync(path)) return { disabled: [], config: {} };
	try {
		const parsed = JSON.parse(readFileSync(path, "utf8"));
		return {
			disabled: Array.isArray(parsed.disabled) ? parsed.disabled.filter((n: unknown) => typeof n === "string") : [],
			config:
				parsed.config && typeof parsed.config === "object" && !Array.isArray(parsed.config)
					? (parsed.config as Record<string, PluginConfig>)
					: {},
		};
	} catch {
		return { disabled: [], config: {} };
	}
}

export function savePluginSettings(root: string, settings: PluginSettings): void {
	const path = pluginSettingsPath(root);
	mkdirSync(join(path, ".."), { recursive: true });
	writeFileSync(path, JSON.stringify(settings, null, 2) + "\n");
}

function semver(value: string): boolean {
	return /^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$/.test(value);
}

const PLUGIN_NAME = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/;
const TOOL_NAME = /^[a-z][a-z0-9_]{0,63}$/;
const COMMAND_NAME = /^[a-z0-9][a-z0-9_-]{0,63}$/;

/** Validate plugin metadata, tools, commands, and permissions. */
export function validatePlugin(plugin: unknown, dir = "<plugin>"): PluginValidation {
	const errors: string[] = [];
	const warnings: string[] = [];
	const p = plugin as Partial<HarmusPlugin> | null;
	if (!p || typeof p !== "object" || Array.isArray(p)) {
		return { ok: false, errors: [`${dir}: plugin export is not an object`], warnings };
	}
	if (typeof p.name !== "string" || !p.name) {
		errors.push(`${dir}: plugin.name is required`);
	} else if (!PLUGIN_NAME.test(p.name)) {
		errors.push(`${dir}: plugin.name "${p.name}" must match ${PLUGIN_NAME}`);
	}
	if (p.version !== undefined) {
		if (typeof p.version !== "string" || !semver(p.version)) {
			errors.push(`${dir}: plugin.version "${String(p.version)}" is not semver (e.g. 0.1.0)`);
		}
	} else {
		warnings.push(`${dir}: plugin.version is missing`);
	}
	if (p.apiVersion !== undefined && p.apiVersion !== "1") {
		errors.push(`${dir}: plugin.apiVersion must be "1" (got ${JSON.stringify(p.apiVersion)})`);
	}
	if (p.description !== undefined && typeof p.description !== "string") {
		errors.push(`${dir}: plugin.description must be a string`);
	}
	if (p.permissions !== undefined) {
		if (typeof p.permissions !== "object" || p.permissions === null || Array.isArray(p.permissions)) {
			errors.push(`${dir}: plugin.permissions must be an object`);
		} else {
			const filesystem = p.permissions.filesystem;
			if (filesystem !== undefined && !["none", "read", "workspace"].includes(filesystem)) {
				errors.push(`${dir}: permissions.filesystem must be "none", "read", or "workspace"`);
			}
			for (const key of ["shell", "network"] as const) {
				if (p.permissions[key] !== undefined && typeof p.permissions[key] !== "boolean") {
					errors.push(`${dir}: permissions.${key} must be a boolean`);
				}
			}
		}
	}

	const toolNames = new Set<string>();
	if (p.tools !== undefined) {
		if (!Array.isArray(p.tools)) {
			errors.push(`${dir}: plugin.tools must be an array`);
		} else {
			for (const tool of p.tools) {
				if (!tool || typeof tool !== "object") {
					errors.push(`${dir}: a tool entry is not an object`);
					continue;
				}
				if (typeof tool.name !== "string" || !TOOL_NAME.test(tool.name)) {
					errors.push(`${dir}: tool name "${String(tool.name)}" must be snake_case`);
				} else if (BUILTIN_TOOL_NAMES.includes(tool.name)) {
					errors.push(`${dir}: tool "${tool.name}" collides with a built-in tool`);
				} else if (toolNames.has(tool.name)) {
					errors.push(`${dir}: duplicate tool "${tool.name}"`);
				} else {
					toolNames.add(tool.name);
				}
				if (typeof tool.description !== "string" || !tool.description.trim()) {
					errors.push(`${dir}: tool "${tool.name}" needs a description`);
				}
				if (!tool.inputSchema || typeof tool.inputSchema !== "object") {
					errors.push(`${dir}: tool "${tool.name}" needs an inputSchema object`);
				}
				if (typeof tool.execute !== "function") {
					errors.push(`${dir}: tool "${tool.name}" needs an execute function`);
				}
			}
		}
	}

	const commandNames = new Set<string>();
	if (p.commands !== undefined) {
		if (!Array.isArray(p.commands)) {
			errors.push(`${dir}: plugin.commands must be an array`);
		} else {
			for (const command of p.commands) {
				if (!command || typeof command !== "object") {
					errors.push(`${dir}: a command entry is not an object`);
					continue;
				}
				if (typeof command.name !== "string" || !COMMAND_NAME.test(command.name)) {
					errors.push(`${dir}: command name "${String(command.name)}" is invalid`);
				} else if (commandNames.has(command.name)) {
					errors.push(`${dir}: duplicate command "${command.name}"`);
				} else {
					commandNames.add(command.name);
				}
				if (typeof command.description !== "string" || !command.description.trim()) {
					errors.push(`${dir}: command "${command.name}" needs a description`);
				}
				if (typeof command.run !== "function") {
					errors.push(`${dir}: command "${command.name}" needs a run function`);
				}
			}
		}
	}

	if ((p.tools ?? []).length === 0 && (p.commands ?? []).length === 0) {
		warnings.push(`${dir}: plugin adds no tools or commands`);
	}
	return { ok: errors.length === 0, errors, warnings };
}

/** Validate the package.json before importing the plugin. */
export function validateManifest(pkg: unknown, dir: string): PluginValidation {
	const errors: string[] = [];
	const warnings: string[] = [];
	if (!pkg || typeof pkg !== "object") return { ok: false, errors: [`${dir}: package.json is not an object`], warnings };
	const p = pkg as Record<string, unknown>;
	if (typeof p.name !== "string" || !p.name) errors.push(`${dir}: package.json needs a name`);
	if (p.version !== undefined && (typeof p.version !== "string" || !semver(p.version))) {
		errors.push(`${dir}: package.json version is not semver`);
	}
	if (p.main !== undefined && typeof p.main !== "string") errors.push(`${dir}: package.json main must be a string`);
	return { ok: errors.length === 0, errors, warnings };
}

function mergePermissions(plugin: HarmusPlugin): Required<PluginPermissions> {
	return {
		filesystem: plugin.permissions?.filesystem ?? DEFAULT_PERMISSIONS.filesystem,
		shell: plugin.permissions?.shell ?? DEFAULT_PERMISSIONS.shell,
		network: plugin.permissions?.network ?? DEFAULT_PERMISSIONS.network,
	};
}

export interface PermissionUsage {
	errors: string[];
	warnings: string[];
}

const SHELL_PATTERNS: Array<[RegExp, string]> = [
	[/from\s+["'](?:node:)?child_process["']/, "imports node:child_process"],
	[/require\(\s*["'](?:node:)?child_process["']\s*\)/, "requires node:child_process"],
	[/\bBun\.(?:spawn|spawnSync|\$)\b/, "uses Bun.spawn / Bun.$"],
	[/\bDeno\.(?:run|Command)\b/, "uses Deno.run / Deno.Command"],
	[/\b(?:execSync|execFileSync|spawnSync|execFile)\s*\(/, "calls a process API"],
];

const NETWORK_PATTERNS: Array<[RegExp, string]> = [
	[/from\s+["'](?:node:)?(?:https?|net|tls|dgram|http2)["']/, "imports a network module"],
	[/require\(\s*["'](?:node:)?(?:https?|net|tls|dgram|http2)["']\s*\)/, "requires a network module"],
	[/\b(?:globalThis\.)?fetch\s*\(/, "calls fetch"],
	[/\bnew\s+WebSocket\s*\(/, "opens a WebSocket"],
	[/\bBun\.connect\b/, "uses Bun.connect"],
];

const FS_IMPORT: Array<[RegExp, string]> = [
	[/from\s+["'](?:node:)?fs(?:\/promises)?["']/, "imports node:fs"],
	[/require\(\s*["'](?:node:)?fs(?:\/promises)?["']\s*\)/, "requires node:fs"],
	[/\bBun\.(?:file|write)\b/, "uses Bun.file / Bun.write"],
];

const FS_WRITE_PATTERNS: Array<[RegExp, string]> = [
	[/\b(?:writeFile|writeFileSync|appendFile|appendFileSync)\s*\(/, "writes files"],
	[/\b(?:unlink|unlinkSync|rm|rmSync|rmdir|rmdirSync)\s*\(/, "deletes files"],
	[/\b(?:mkdir|mkdirSync|rename|renameSync|copyFile|copyFileSync|truncate|truncateSync)\s*\(/, "changes the filesystem"],
	[/\bcreateWriteStream\s*\(/, "opens a write stream"],
];

/** Remove comments so a documented example does not trip the preflight. */
function stripComments(source: string): string {
	return source.replace(/\/\*[\s\S]*?\*\//g, "").replace(/(^|[^:])\/\/[^\n]*/g, "$1");
}

/**
 * Best-effort static preflight of a plugin's entry module against its
 * declared permissions. This is a guard rail, not a sandbox: it catches the
 * common direct uses at load time so a plugin cannot quietly run processes,
 * reach the network, or touch the filesystem without declaring it. Code
 * hidden behind dynamic imports or string evaluation is out of scope, which
 * is documented in docs/plugins.md.
 */
export function checkPermissionUsage(
	source: string,
	permissions: Required<PluginPermissions>,
	dir = "<plugin>",
): PermissionUsage {
	const errors: string[] = [];
	const warnings: string[] = [];
	const code = stripComments(source);
	const check = (patterns: Array<[RegExp, string]>, allowed: boolean, permission: string) => {
		if (allowed) return;
		for (const [pattern, action] of patterns) {
			if (pattern.test(code)) {
				errors.push(
					`${dir}: the plugin ${action} but permissions.${permission} is false; declare it explicitly in the plugin object`,
				);
				return;
			}
		}
	};
	check(SHELL_PATTERNS, permissions.shell, "shell");
	check(NETWORK_PATTERNS, permissions.network, "network");
	if (permissions.filesystem === "none") {
		for (const [pattern, action] of FS_IMPORT) {
			if (pattern.test(code)) {
				errors.push(
					`${dir}: the plugin ${action} but permissions.filesystem is "none"; declare "read" or "workspace"`,
				);
				break;
			}
		}
	} else if (permissions.filesystem === "read") {
		for (const [pattern, action] of FS_WRITE_PATTERNS) {
			if (pattern.test(code)) {
				errors.push(
					`${dir}: the plugin ${action} but permissions.filesystem is "read"; declare "workspace" to modify files`,
				);
				break;
			}
		}
	}
	if (permissions.shell) {
		warnings.push(`${dir}: permissions.shell is true; the plugin may start processes`);
	}
	if (permissions.network) {
		warnings.push(`${dir}: permissions.network is true; the plugin may reach the network`);
	}
	return { errors, warnings };
}

async function loadPluginDir(
	dir: string,
	source: LoadedPlugin["source"],
	settings: PluginSettings,
): Promise<{ loaded?: LoadedPlugin; issue?: PluginIssue }> {
	const pkgPath = join(dir, "package.json");
	let entry = join(dir, "index.ts");
	if (existsSync(pkgPath)) {
		try {
			const pkg = JSON.parse(readFileSync(pkgPath, "utf8"));
			const manifest = validateManifest(pkg, dir);
			if (!manifest.ok) {
				return { issue: { dir, source, errors: manifest.errors, warnings: manifest.warnings } };
			}
			if (pkg.main) entry = join(dir, pkg.main);
		} catch {
			return { issue: { dir, source, errors: [`${dir}: package.json is not valid JSON`], warnings: [] } };
		}
	}
	if (!existsSync(entry)) {
		for (const alt of ["index.js", "index.tsx", "plugin.ts", "plugin.js"]) {
			if (existsSync(join(dir, alt))) {
				entry = join(dir, alt);
				break;
			}
		}
	}
	if (!existsSync(entry)) {
		return { issue: { dir, source, errors: [`${dir}: no plugin entry file (index.ts)`], warnings: [] } };
	}

	linkSdk(dir);

	let mod: any;
	try {
		mod = await import(entry);
	} catch (e) {
		return { issue: { dir, source, errors: [`${dir}: failed to import: ${String(e)}`], warnings: [] } };
	}
	const plugin: HarmusPlugin | undefined =
		mod.default ?? mod.plugin ?? (typeof mod === "object" && "name" in mod ? mod : undefined);
	if (!plugin || typeof plugin !== "object") {
		return { issue: { dir, source, errors: [`${dir}: no HarmusPlugin export`], warnings: [] } };
	}
	if (!plugin.name) {
		plugin.name = resolve(dir).split(/[\\/]/).pop() ?? "plugin";
	}
	const validation = validatePlugin(plugin, dir);
	if (!validation.ok) {
		return { issue: { dir, source, name: plugin.name, errors: validation.errors, warnings: validation.warnings } };
	}
	const permissions = mergePermissions(plugin);
	let entrySource = "";
	try {
		entrySource = readFileSync(entry, "utf8");
	} catch {
		/* preflight is best-effort; a missing source file fails at import */
	}
	const usage = checkPermissionUsage(entrySource, permissions, dir);
	if (usage.errors.length > 0) {
		return {
			issue: {
				dir,
				source,
				name: plugin.name,
				errors: usage.errors,
				warnings: [...validation.warnings, ...usage.warnings],
			},
		};
	}
	return {
		loaded: {
			plugin,
			dir: resolve(dir),
			source,
			enabled: !settings.disabled.includes(plugin.name),
			permissions,
			config: settings.config[plugin.name] ?? {},
			validation: {
				...validation,
				warnings: [...validation.warnings, ...usage.warnings],
			},
		},
	};
}

/** Link `<pluginDir>/node_modules/@harmusai/harmus-plugin-sdk` to the SDK
 * shipped with this CLI, so bare imports resolve for local plugins. */
function linkSdk(pluginDir: string) {
	try {
		const sdk = resolveSDK();
		if (!sdk) return;
		const target = join(pluginDir, "node_modules", "@harmusai", "harmus-plugin-sdk");
		if (existsSync(target)) return;
		mkdirSync(join(pluginDir, "node_modules", "@harmusai"), { recursive: true });
		symlinkSync(resolve(join(sdk, "..")), target, "dir");
	} catch {
		/* non-fatal: published plugins bring their own dependencies */
	}
}

function isDir(path: string): boolean {
	try {
		return statSync(path).isDirectory();
	} catch {
		return false;
	}
}

/** Discover and validate plugins. Disabled plugins are skipped unless
 * `includeDisabled` is set. */
export async function discoverPlugins(
	cwd: string,
	options: { includeDisabled?: boolean } = {},
): Promise<LoadedPlugin[]> {
	const report = await discoverPluginReport(cwd, options);
	return report.loaded;
}

/** Full discovery report: valid plugins (including disabled when asked) and
 * every invalid plugin with its errors. */
export async function discoverPluginReport(
	cwd: string,
	options: { includeDisabled?: boolean } = {},
): Promise<PluginReport> {
	const settings = loadPluginSettings(cwd);
	const loaded: LoadedPlugin[] = [];
	const issues: PluginIssue[] = [];
	const seen = new Set<string>();

	const roots: Array<[string, LoadedPlugin["source"]]> = [
		[join(cwd, ".harmus", "plugins"), "project"],
		[join(homedir(), ".harmus", "plugins"), "global"],
	];
	for (const [root, source] of roots) {
		if (!existsSync(root)) continue;
		for (const entry of readdirSync(root)) {
			const dir = join(root, entry);
			if (!isDir(dir)) continue;
			if (entry.startsWith(".") || entry === "node_modules") continue;
			const result = await loadPluginDir(dir, source, settings);
			if (result.issue) issues.push(result.issue);
			if (result.loaded && !seen.has(result.loaded.plugin.name)) {
				seen.add(result.loaded.plugin.name);
				if (result.loaded.enabled || options.includeDisabled) loaded.push(result.loaded);
			}
		}
	}

	const nm = join(cwd, "node_modules");
	if (existsSync(nm)) {
		for (const scope of ["", "@harmusai"]) {
			const base = scope ? join(nm, scope) : nm;
			if (!existsSync(base)) continue;
			for (const entry of readdirSync(base)) {
				const dir = join(base, entry);
				if (!isDir(dir)) continue;
				const pkgPath = join(dir, "package.json");
				if (!existsSync(pkgPath)) continue;
				try {
					const pkg = JSON.parse(readFileSync(pkgPath, "utf8"));
					if (!pkg.keywords?.includes("harmus-plugin")) continue;
				} catch {
					continue;
				}
				const result = await loadPluginDir(dir, "node_modules", settings);
				if (result.issue) issues.push(result.issue);
				if (result.loaded && !seen.has(result.loaded.plugin.name)) {
					seen.add(result.loaded.plugin.name);
					if (result.loaded.enabled || options.includeDisabled) loaded.push(result.loaded);
				}
			}
		}
	}

	return { loaded, issues };
}
