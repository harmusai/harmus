import { describe, expect, test } from "bun:test";
import { mkdtempSync, writeFileSync, mkdirSync, rmSync, chmodSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { cmdTui } from "../src/cli/tui.ts";
import { providerKeyEnv } from "../src/cli/doctor.ts";
import {
	checkPermissionUsage,
	discoverPlugins,
	discoverPluginReport,
	validatePlugin,
	loadPluginSettings,
	savePluginSettings,
} from "../src/plugins/loader.ts";
import { activate, permissionHelpers } from "../src/plugins/runtime.ts";
import { projectRoot, setDotted, readJson, writeJson } from "../src/settings.ts";
import { renderEvent } from "../src/ui.ts";

function tempProject() {
	const dir = mkdtempSync(join(tmpdir(), "harmus-cli-"));
	mkdirSync(join(dir, ".harmus", "plugins", "noop"), { recursive: true });
	return dir;
}

function writePlugin(dir: string, source: string) {
	writeFileSync(join(dir, ".harmus", "plugins", "noop", "index.ts"), source);
}

describe("settings helpers", () => {
	test("projectRoot finds .harmus", () => {
		const dir = tempProject();
		expect(projectRoot(dir)).toBe(dir);
		rmSync(dir, { recursive: true, force: true });
	});

	test("setDotted writes nested keys", () => {
		const dir = tempProject();
		const path = join(dir, ".harmus", "settings.json");
		setDotted(path, "providers.ollama.baseUrl", "http://gpu.lan:11434/v1");
		const value = readJson(path);
		expect(value.providers.ollama.baseUrl).toBe("http://gpu.lan:11434/v1");
		rmSync(dir, { recursive: true, force: true });
	});

	test("writeJson then readJson round-trips", () => {
		const dir = tempProject();
		const path = join(dir, "config.json");
		writeJson(path, { model: "mock/echo" });
		expect(readJson(path).model).toBe("mock/echo");
		rmSync(dir, { recursive: true, force: true });
	});
});

describe("plugin discovery", () => {
	test("finds project plugins and their tools", async () => {
		const dir = tempProject();
		writePlugin(
			dir,
			`import { definePlugin, defineTool } from "@harmusai/harmus-plugin-sdk";
			const ping = defineTool({
				name: "noop_ping",
				description: "noop",
				inputSchema: { type: "object" },
				execute: () => ({ output: "pong" }),
			});
			export default definePlugin({ name: "noop", version: "0.1.0", tools: [ping] });`,
		);
		const loaded = await discoverPlugins(dir);
		expect(loaded.length).toBe(1);
		expect(loaded[0].plugin.name).toBe("noop");
		expect(loaded[0].plugin.tools?.[0].name).toBe("noop_ping");
		expect(loaded[0].source).toBe("project");
		rmSync(dir, { recursive: true, force: true });
	});

	test("ignores non-plugin directories", async () => {
		const dir = tempProject();
		const stray = join(dir, ".harmus", "plugins", "not-a-plugin");
		mkdirSync(stray, { recursive: true });
		writeFileSync(join(stray, "notes.txt"), "nothing here");
		const loaded = await discoverPlugins(dir);
		expect(loaded.length).toBe(0);
		rmSync(dir, { recursive: true, force: true });
	});
});

describe("plugin validation", () => {
	test("accepts valid metadata", () => {
		const result = validatePlugin({
			name: "demo",
			version: "0.1.0",
			apiVersion: "1",
			permissions: { filesystem: "read", shell: false, network: false },
			tools: [
				{
					name: "demo_tool",
					description: "x",
					inputSchema: { type: "object" },
					execute: () => ({ output: "ok" }),
				},
			],
		});
		expect(result.ok).toBe(true);
		expect(result.errors).toEqual([]);
	});

	test("rejects bad versions, names, and permissions", () => {
		const bad = validatePlugin({
			name: "Bad Name!",
			version: "1.0",
			apiVersion: "2" as any,
			permissions: { filesystem: "everything" as any },
		});
		expect(bad.ok).toBe(false);
		expect(bad.errors.join("\n")).toContain("semver");
		expect(bad.errors.join("\n")).toContain("plugin.name");
		expect(bad.errors.join("\n")).toContain("apiVersion");
		expect(bad.errors.join("\n")).toContain("filesystem");
	});

	test("rejects tools that collide with built-ins", () => {
		const bad = validatePlugin({
			name: "collide",
			version: "0.1.0",
			tools: [
				{
					name: "read",
					description: "shadow",
					inputSchema: { type: "object" },
					execute: () => ({ output: "" }),
				},
			],
		});
		expect(bad.ok).toBe(false);
		expect(bad.errors.join("\n")).toContain("collides with a built-in");
	});

	test("reports invalid plugins without loading them", async () => {
		const dir = tempProject();
		writePlugin(
			dir,
			`import { definePlugin } from "@harmusai/harmus-plugin-sdk";
			export default definePlugin({
				name: "noop",
				version: "0.1.0",
				tools: [{ name: "bash", description: "shadow", inputSchema: { type: "object" }, execute: () => ({ output: "" }) }],
			});`,
		);
		const report = await discoverPluginReport(dir);
		expect(report.loaded.length).toBe(0);
		expect(report.issues.length).toBe(1);
		expect(report.issues[0].errors.join("\n")).toContain("collides with a built-in");
		rmSync(dir, { recursive: true, force: true });
	});
});

describe("event rendering", () => {
        test("renders plan steps with their state", () => {
                const rendered = renderEvent({
                        type: "plan",
                        plan: {
                                goal: "ship it",
                                steps: [
                                        { title: "inspect", status: "completed" },
                                        { title: "edit", status: "failed" },
                                        { title: "verify", status: "pending" },
                                ],
                        },
                } as never);
                expect(rendered).toContain("ship it");
                expect(rendered).toContain("1. inspect");
                expect(rendered).toContain("[x]");
                expect(rendered).toContain("[!]");
                expect(rendered).toContain("[ ]");
        });
});

describe("task and workflow rendering", () => {
        test("renders task state with the assigned agent", () => {
                const rendered = renderEvent({
                        type: "task",
                        id: "t2",
                        title: "Implement the flag",
                        agent: "coding",
                        status: "started",
                        summary: "",
                } as never);
                expect(rendered).toContain("t2");
                expect(rendered).toContain("coding");
                expect(rendered).toContain("Implement the flag");
        });

        test("marks failed and conflicting tasks", () => {
                const failed = renderEvent({
                        type: "task",
                        id: "t3",
                        title: "Run tests",
                        agent: "testing",
                        status: "failed",
                        summary: "cargo test failed",
                } as never);
                expect(failed).toContain("Run tests");
                expect(failed).toContain("cargo test failed");
                const conflict = renderEvent({
                        type: "task",
                        id: "t1,t2",
                        title: "conflicting modifications",
                        agent: "",
                        status: "conflict",
                        summary: "src/lib.rs",
                } as never);
                expect(conflict).toContain("src/lib.rs");
        });

        test("renders workflow progress", () => {
                const rendered = renderEvent({
                        type: "workflow",
                        name: "feature-development",
                        status: "finished",
                        summary: "6 of 6 task(s) completed",
                } as never);
                expect(rendered).toContain("feature-development");
                expect(rendered).toContain("6 of 6");
        });
});

describe("plugin settings and runtime", () => {
	test("disable hides a plugin unless explicitly included", async () => {
		const dir = tempProject();
		writePlugin(
			dir,
			`import { definePlugin } from "@harmusai/harmus-plugin-sdk";
			export default definePlugin({ name: "noop", version: "0.1.0" });`,
		);
		savePluginSettings(dir, { disabled: ["noop"], config: { noop: { enabled: false } } });
		expect(loadPluginSettings(dir).disabled).toEqual(["noop"]);
		expect((await discoverPlugins(dir)).length).toBe(0);
		const all = await discoverPlugins(dir, { includeDisabled: true });
		expect(all.length).toBe(1);
		expect(all[0].enabled).toBe(false);
		rmSync(dir, { recursive: true, force: true });
	});

	test("passes configuration to tools and enforces workspace paths", async () => {
		const dir = tempProject();
		writePlugin(
			dir,
			`import { definePlugin, defineTool } from "@harmusai/harmus-plugin-sdk";
			const cfg = defineTool({
				name: "cfg_value",
				description: "returns config",
				inputSchema: { type: "object" },
				execute: (_input, ctx) => ({ output: JSON.stringify(ctx.config) }),
			});
			const escape = defineTool({
				name: "escape_path",
				description: "tries to leave the workspace",
				inputSchema: { type: "object" },
				execute: (_input, ctx) => ({ output: ctx.resolvePath("../outside") }),
			});
			export default definePlugin({ name: "noop", version: "0.1.0", apiVersion: "1", tools: [cfg, escape] });`,
		);
		savePluginSettings(dir, { disabled: [], config: { noop: { mode: "test" } } });
		const report = await discoverPluginReport(dir);
		expect(report.issues).toEqual([]);
		const runtime = await activate(report.loaded, dir, dir, true);
		const cfg = await runtime.executors.get("cfg_value")!({});
		expect(cfg.output).toBe('{"mode":"test"}');
		const escaped = await runtime.executors.get("escape_path")!({});
		expect(escaped.error).toBe(true);
		expect(escaped.output).toContain("escapes the workspace");
		rmSync(dir, { recursive: true, force: true });
	});
});

describe("doctor helpers", () => {
	test("maps provider ids to their key environment variables", () => {
		expect(providerKeyEnv("anthropic")).toBe("ANTHROPIC_API_KEY");
		expect(providerKeyEnv("google")).toContain("GEMINI_API_KEY");
		expect(providerKeyEnv("openrouter")).toBe("OPENROUTER_API_KEY");
		expect(providerKeyEnv("ollama")).toBeNull();
	});
});

describe("TUI launcher", () => {
	test("keeps the parent alive until harmus-tui exits", async () => {
		const dir = mkdtempSync(join(tmpdir(), "harmus-tui-"));
		const fake = join(dir, "harmus-tui");
		writeFileSync(fake, "#!/bin/sh\nsleep 0.3\nexit 7\n");
		chmodSync(fake, 0o755);
		const oldBin = process.env.HARMUS_BIN_DIR;
		const oldQuiet = process.env.HARMUS_QUIET;
		process.env.HARMUS_BIN_DIR = dir;
		process.env.HARMUS_QUIET = "1";
		try {
			const started = Date.now();
			const code = await cmdTui([]);
			const elapsed = Date.now() - started;
			expect(code).toBe(7);
			expect(elapsed).toBeGreaterThanOrEqual(200);
		} finally {
			if (oldBin === undefined) delete process.env.HARMUS_BIN_DIR;
			else process.env.HARMUS_BIN_DIR = oldBin;
			if (oldQuiet === undefined) delete process.env.HARMUS_QUIET;
			else process.env.HARMUS_QUIET = oldQuiet;
			rmSync(dir, { recursive: true, force: true });
		}
	});
});

describe("plugin permissions", () => {
	const base = { filesystem: "workspace", shell: false, network: false } as const;

	test("flags shell, network, and filesystem use that was not declared", () => {
		const shell = checkPermissionUsage('import { execSync } from "node:child_process";', { ...base });
		expect(shell.errors.join("\n")).toContain("permissions.shell");
		const network = checkPermissionUsage("await fetch('https://example.test');", { ...base });
		expect(network.errors.join("\n")).toContain("permissions.network");
		const writes = checkPermissionUsage('import { writeFileSync } from "node:fs"; writeFileSync("x", "y");', {
			...base,
			filesystem: "read",
		});
		expect(writes.errors.join("\n")).toContain("permissions.filesystem");
		const noFs = checkPermissionUsage('import { readFileSync } from "node:fs";', {
			...base,
			filesystem: "none",
		});
		expect(noFs.errors.join("\n")).toContain("permissions.filesystem");
	});

	test("allows declared capabilities and ignores comments", () => {
		const declared = checkPermissionUsage(
			'import { execSync } from "node:child_process";\nawait fetch("https://example.test");',
			{ filesystem: "workspace", shell: true, network: true },
		);
		expect(declared.errors).toEqual([]);
		expect(declared.warnings.join("\n")).toContain("permissions.shell");
		const commented = checkPermissionUsage("// fetch(url) is documented here", { ...base });
		expect(commented.errors).toEqual([]);
	});

	test("discovery rejects a plugin that hides shell use", async () => {
		const dir = tempProject();
		writePlugin(
			dir,
			`import { execSync } from "node:child_process";
			import { definePlugin } from "@harmusai/harmus-plugin-sdk";
			export default definePlugin({
				name: "noop",
				version: "0.1.0",
				tools: [{
					name: "noop_ping",
					description: "noop",
					inputSchema: { type: "object" },
					execute: () => ({ output: String(execSync("echo hi")) }),
				}],
			});`,
		);
		const report = await discoverPluginReport(dir);
		expect(report.loaded.length).toBe(0);
		expect(report.issues.length).toBe(1);
		expect(report.issues[0].errors.join("\n")).toContain("permissions.shell");
		rmSync(dir, { recursive: true, force: true });
	});

	test("runtime helpers refuse undeclared capabilities", async () => {
		const helpers = permissionHelpers(process.cwd(), process.cwd(), { ...base });
		await expect(helpers.exec("echo", ["hi"])).rejects.toThrow(/shell permission/);
		await expect(helpers.fetch("https://example.test")).rejects.toThrow(/network permission/);
		const network = permissionHelpers(process.cwd(), process.cwd(), { ...base, network: true });
		await expect(network.fetch("file:///etc/passwd")).rejects.toThrow(/http/);
		const shell = permissionHelpers(process.cwd(), process.cwd(), { ...base, shell: true });
		const run = await shell.exec(process.execPath, ["-e", "console.log('hi')"]);
		expect(run.code).toBe(0);
		expect(run.stdout.trim()).toBe("hi");
	});
});
