/**
 * `harmus plugins` — list, inspect, enable/disable, validate, configure,
 * create (scaffold), and run plugin commands.
 */

import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { basename, join, resolve } from "node:path";
import {
        discoverPluginReport,
        loadPluginSettings,
        savePluginSettings,
        validatePlugin,
} from "../plugins/loader.ts";
import type { LoadedPlugin, PluginIssue, PluginSettings } from "../plugins/loader.ts";
import { activate } from "../plugins/runtime.ts";
import { bold, dim, green, red, yellow, accent } from "../ansi.ts";
import { projectRoot } from "../settings.ts";
import { plural } from "../ui.ts";

const PLUGIN_TEMPLATE = `import { definePlugin, defineTool, defineCommand } from "@harmusai/harmus-plugin-sdk";

/**
 * __NAME__ — a Harmus plugin.
 * Tools are callable by the model; commands run by you via
 * \`harmus plugins run __CMD__ -- …\`.
 */

const __TOOL__ = defineTool({
	name: "__TOOL__",
	description: "Describe what this tool does for the model.",
	inputSchema: {
		type: "object",
		properties: {
			input: { type: "string", description: "The input to transform" },
		},
		required: ["input"],
	},
	async execute(input, ctx) {
		return { output: JSON.stringify({ input, cwd: ctx.cwd }) };
	},
});

export default definePlugin({
	name: "__NAME__",
	version: "0.1.0",
	apiVersion: "1",
	description: "TODO: what this plugin adds to Harmus.",
	permissions: { filesystem: "workspace", shell: false, network: false },
	tools: [__TOOL__],
	commands: [
		defineCommand({
			name: "__CMD__",
			description: "TODO: what this command does.",
			run: async (argv, ctx) => {
				ctx.stdout("argv: " + argv.join(" "));
				return 0;
			},
		}),
	],
});
`;

const PLUGIN_PKG = (name: string) => `{
	"name": "${name}",
	"version": "0.1.0",
	"type": "module",
	"main": "index.ts",
	"keywords": ["harmus-plugin"],
	"dependencies": {
		"@harmusai/harmus-plugin-sdk": "workspace:0.5.0"
	}
}
`;

function argValue(args: string[], flag: string): string | undefined {
        const i = args.indexOf(flag);
        return i >= 0 ? args[i + 1] : undefined;
}

export async function cmdPlugins(args: string[]): Promise<number> {
        const cwd = resolve(argValue(args, "--cwd") ?? process.cwd());
        const root = projectRoot(cwd);
        const positional: string[] = [];
        for (let i = 0; i < args.length; i++) {
                if (args[i] === "--cwd") {
                        i++;
                        continue;
                }
                positional.push(args[i]);
        }
        const action = positional[0] && !positional[0].startsWith("-") ? positional[0] : "list";

        if (action === "create" && positional[1]) {
                return createPlugin(positional[1], join(cwd, ".harmus", "plugins"));
        }
        if (action === "run") {
                return runPluginCommand(positional.slice(1), cwd, root);
        }
        if (action === "info") {
                return pluginInfo(positional[1], cwd);
        }
        if (action === "enable" || action === "disable") {
                return setEnabled(positional[1], action === "enable", cwd, root);
        }
        if (action === "validate") {
                return validatePlugins(positional[1], cwd);
        }
        if (action === "config") {
                return configurePlugin(positional.slice(1), cwd, root);
        }
        if (action === "list") {
                return listPlugins(cwd);
        }
        console.error(`harmus plugins: unknown action ${action}`);
        console.error("  use: list, info <name>, enable <name>, disable <name>, validate [name], config <name> [json], create <name>, run <command>");
        return 2;
}

async function listPlugins(cwd: string): Promise<number> {
        const report = await discoverPluginReport(cwd, { includeDisabled: true });
        console.log(bold("Harmus plugins"));
        if (report.loaded.length === 0 && report.issues.length === 0) {
                console.log(dim("  (none installed)"));
                console.log(dim("  create one:  harmus plugins create my-plugin"));
                return 0;
        }
        for (const { plugin, dir, source, enabled, permissions, validation } of report.loaded) {
                const state = enabled ? green("enabled") : yellow("disabled");
                console.log(`\n${accent(plugin.name)} ${dim(`v${plugin.version ?? "0.0.0"} · ${source} · ${state}`)}`);
                console.log(dim(`  ${dir}`));
                if (plugin.description) console.log(`  ${plugin.description}`);
                console.log(dim(`  permissions: filesystem=${permissions.filesystem} shell=${permissions.shell} network=${permissions.network}`));
                for (const t of plugin.tools ?? []) console.log(`  ${green("tool")}    ${t.name} — ${t.description}`);
                for (const c of plugin.commands ?? []) console.log(`  ${green("cmd")}     ${c.name} — ${c.description}`);
                for (const warning of validation.warnings) console.log(`  ${yellow("!")} ${warning}`);
        }
        for (const issue of report.issues) printIssue(issue);
        console.log(dim("\ninfo: harmus plugins info <name> · validate: harmus plugins validate"));
        return 0;
}

async function pluginInfo(name: string | undefined, cwd: string): Promise<number> {
        if (!name) {
                console.error("harmus plugins info <name>");
                return 2;
        }
        const report = await discoverPluginReport(cwd, { includeDisabled: true });
        const found = report.loaded.find((p) => p.plugin.name === name || p.plugin.name.startsWith(name));
        if (!found) {
                const issue = report.issues.find((i) => i.name === name || basename(i.dir) === name);
                if (issue) {
                        printIssue(issue);
                        return 1;
                }
                console.error(`harmus: no plugin matching ${name}`);
                return 1;
        }
        const { plugin, dir, source, enabled, permissions, config, validation } = found;
        console.log(`${accent(plugin.name)} ${dim(`v${plugin.version ?? "0.0.0"}`)}`);
        console.log(`  source      : ${source}`);
        console.log(`  directory   : ${dir}`);
        console.log(`  status      : ${enabled ? green("enabled") : yellow("disabled")}`);
        console.log(`  apiVersion  : ${plugin.apiVersion ?? "1 (assumed)"}`);
        if (plugin.description) console.log(`  description : ${plugin.description}`);
        console.log(`  permissions : filesystem=${permissions.filesystem} shell=${permissions.shell} network=${permissions.network}`);
        console.log(`  config      : ${JSON.stringify(config)}`);
        for (const tool of plugin.tools ?? []) {
                console.log(`\n  ${green("tool")} ${tool.name}`);
                console.log(`    ${tool.description}`);
        }
        for (const command of plugin.commands ?? []) {
                console.log(`\n  ${green("command")} ${command.name}`);
                console.log(`    ${command.description}`);
        }
        for (const warning of validation.warnings) console.log(`  ${yellow("!")} ${warning}`);
        return 0;
}

function setEnabled(name: string | undefined, enabled: boolean, cwd: string, root: string): number {
        if (!name) {
                console.error(`harmus plugins ${enabled ? "enable" : "disable"} <name>`);
                return 2;
        }
        const settings = loadPluginSettings(root);
        const disabled = new Set(settings.disabled);
        if (enabled) disabled.delete(name);
        else disabled.add(name);
        savePluginSettings(root, { ...settings, disabled: [...disabled] });
        console.log(green(`✓ ${name} ${enabled ? "enabled" : "disabled"} (${join(root, ".harmus", "plugins.json")})`));
        return 0;
}

async function validatePlugins(name: string | undefined, cwd: string): Promise<number> {
        const report = await discoverPluginReport(cwd, { includeDisabled: true });
        let errors = 0;
        let checked = 0;
        for (const loaded of report.loaded) {
                if (name && loaded.plugin.name !== name) continue;
                checked++;
                const result = validatePlugin(loaded.plugin, loaded.dir);
                const warnings = [...loaded.validation.warnings, ...result.warnings];
                if (!result.ok) {
                        errors += result.errors.length;
                        console.log(`${red("✗")} ${loaded.plugin.name}`);
                        for (const error of result.errors) console.log(`    ${error}`);
                } else {
                        console.log(`${green("✓")} ${loaded.plugin.name} ${dim(`(${plural(loaded.plugin.tools?.length ?? 0, "tool")}, ${plural(loaded.plugin.commands?.length ?? 0, "command")})`)}`);
                }
                for (const warning of warnings) console.log(`    ${yellow("!")} ${warning}`);
        }
        for (const issue of report.issues) {
                if (name && issue.name !== name && basename(issue.dir) !== name) continue;
                checked++;
                errors += issue.errors.length;
                printIssue(issue);
        }
        if (checked === 0) {
                console.log(name ? `no plugin matching ${name}` : "no plugins installed");
                return name ? 1 : 0;
        }
        if (errors > 0) {
                console.log(`\n${red(`${errors} validation error(s)`)}`);
                return 1;
        }
        console.log(`\n${green("all plugins valid")}`);
        return 0;
}

function configurePlugin(args: string[], cwd: string, root: string): number {
        const name = args[0];
        if (!name) {
                console.error("harmus plugins config <name> [json]");
                return 2;
        }
        const settings = loadPluginSettings(root);
        if (args.length < 2) {
                console.log(JSON.stringify(settings.config[name] ?? {}, null, 2));
                return 0;
        }
        const json = args.slice(1).join(" ");
        let value: unknown;
        try {
                value = JSON.parse(json);
        } catch (e) {
                console.error(`harmus plugins config: invalid JSON: ${String(e)}`);
                return 2;
        }
        if (!value || typeof value !== "object" || Array.isArray(value)) {
                console.error("harmus plugins config: configuration must be a JSON object");
                return 2;
        }
        settings.config[name] = value as Record<string, unknown>;
        savePluginSettings(root, settings);
        console.log(green(`✓ configuration saved for ${name}`));
        return 0;
}

function printIssue(issue: PluginIssue) {
        const label = issue.name ?? basename(issue.dir);
        console.log(`\n${red("✗")} ${label} ${dim(`(${issue.dir})`)}`);
        for (const error of issue.errors) console.log(`    ${red(error)}`);
        for (const warning of issue.warnings) console.log(`    ${yellow(warning)}`);
}

function createPlugin(rawName: string, base: string): number {
        const name = rawName.replace(/[^a-z0-9-]/g, "-").toLowerCase();
        const dir = join(base, name);
        if (existsSync(dir)) {
                console.error(`harmus plugins create: already exists: ${dir}`);
                return 1;
        }
        mkdirSync(dir, { recursive: true });
        const toolName = name.replace(/-/g, "_");
        writeFileSync(
                join(dir, "index.ts"),
                PLUGIN_TEMPLATE.replaceAll("__NAME__", name)
                        .replaceAll("__TOOL__", toolName)
                        .replaceAll("__CMD__", toolName.replace(/_/g, "-")),
        );
        writeFileSync(join(dir, "package.json"), PLUGIN_PKG(name));

        console.log(green(`✓ plugin scaffolded: ${dir}`));
        console.log(dim(`  edit index.ts, then validate:  harmus plugins validate ${name}`));
        console.log(dim(`  the model can call ${toolName} in the next session automatically.`));
        return 0;
}

async function runPluginCommand(args: string[], cwd: string, root: string): Promise<number> {
        // `harmus plugins run <command> [--] [argv...]`
        const name = args[0];
        if (!name) {
                console.error("harmus plugins run <command> [argv…]");
                return 2;
        }
        const argv = args[1] === "--" ? args.slice(2) : args.slice(1);

        const report = await discoverPluginReport(cwd);
        const runtime = await activate(report.loaded, cwd, root, true);
        const entry = runtime.commands.find((c) => c.command === name);
        if (!entry) {
                console.error(`harmus: no plugin command named ${name}`);
                const known = runtime.commands.map((c) => c.command).join(", ");
                if (known) console.error(`  available: ${known}`);
                return 1;
        }
        const plugin = report.loaded.find((p) => p.plugin.name === entry.plugin);
        const ctx = {
                cwd,
                root,
                argv,
                session: { id: "cli", model: "n/a" },
                env: { HARMUS_CWD: cwd },
                config: plugin?.config ?? {},
                permissions: plugin?.permissions ?? { filesystem: "workspace", shell: false, network: false },
                resolvePath: (path: string) => {
                        const resolved = resolve(cwd, path);
                        if (resolved !== cwd && !resolved.startsWith(`${cwd}/`)) {
                                throw new Error(`path escapes the workspace: ${path}`);
                        }
                        return resolved;
                },
                stdout: (line: string) => console.log(line),
        };
        const code = await entry.run(argv, ctx);
        return typeof code === "number" ? code : 0;
}
