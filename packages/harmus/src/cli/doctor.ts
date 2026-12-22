/**
 * `harmus doctor` — environment, configuration, and self-test report from both
 * layers. Checks are offline by default; `--network` adds a real provider call.
 */

import { spawnSync } from "node:child_process";
import { accessSync, constants, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { VERSION, findBinary } from "../binaries.ts";
import { discoverPluginReport } from "../plugins/loader.ts";
import { globalConfigPath, readJson } from "../settings.ts";
import { bold, dim, green, red, yellow } from "../ansi.ts";
import { CoreBridge } from "../core-bridge.ts";

const KEY_ENV: Record<string, string> = {
        anthropic: "ANTHROPIC_API_KEY",
        openai: "OPENAI_API_KEY",
        google: "GEMINI_API_KEY (or GOOGLE_API_KEY)",
        openrouter: "OPENROUTER_API_KEY",
        groq: "GROQ_API_KEY",
        deepseek: "DEEPSEEK_API_KEY",
        mistral: "MISTRAL_API_KEY",
        xai: "XAI_API_KEY",
        together: "TOGETHER_API_KEY",
        fireworks: "FIREWORKS_API_KEY",
};

export function providerKeyEnv(id: string): string | null {
        return KEY_ENV[id] ?? null;
}

function errorText(error: unknown): string {
        return error instanceof Error ? error.message : String(error);
}

function firstLine(value: unknown, fallback: string): string {
        const text = String(value ?? "").trim();
        if (!text) return fallback;
        return text.split("\n")[0];
}

export async function cmdDoctor(args: string[] = []): Promise<number> {
        if (args.includes("--help") || args.includes("-h")) {
                console.log(
                        "harmus doctor [--network]\n" +
                                "  checks runtimes, binaries, terminal, workspace, configuration, providers, and plugins\n" +
                                "  --network  also send one small request to the active model",
                );
                return 0;
        }
        const network = args.includes("--network");
        const cwd = process.cwd();
        let failures = 0;
        const check = (label: string, ok: boolean, note = "") => {
                console.log(`  ${ok ? green("✓") : red("✗")} ${label.padEnd(13)} ${dim(note)}`);
                if (!ok) failures++;
        };
        const warn = (label: string, note = "") => {
                console.log(`  ${yellow("!")} ${label.padEnd(13)} ${dim(note)}`);
        };
        const section = (title: string) => console.log(bold(`\n${title}`));

        console.log(bold(`Harmus doctor — v${VERSION}`));

        section("Runtime");
        const bun = spawnSync("bun", ["--version"], { encoding: "utf8" });
        check(
                "bun",
                bun.status === 0,
                bun.status === 0
                        ? `v${bun.stdout.trim()}`
                        : "missing — install: curl -fsSL https://bun.sh/install | bash",
        );

        const core = findBinary("harmus-core");
        if (core) {
                const probe = spawnSync(core, ["version"], { encoding: "utf8", timeout: 10_000 });
                const ok = probe.status === 0;
                check(
                        "harmus-core",
                        ok,
                        ok
                                ? `${core} (${firstLine(probe.stdout, "version ok")})`
                                : `${core} exists but \`version\` failed — rebuild or reinstall the core`,
                );
        } else {
                check(
                        "harmus-core",
                        false,
                        "not found — install Harmus, build with `cargo build --release -p harmus-core`, or set HARMUS_BIN_DIR",
                );
        }

        const tui = findBinary("harmus-tui");
        if (tui) {
                const probe = spawnSync(tui, ["version"], { encoding: "utf8", timeout: 10_000 });
                const ok = probe.status === 0;
                check(
                        "harmus-tui",
                        ok,
                        ok
                                ? `${tui} (${firstLine(probe.stdout, "version ok")})`
                                : `${tui} exists but \`version\` failed — rebuild it with \`cargo build --release -p harmus-tui\``,
                );
        } else {
                warn(
                        "harmus-tui",
                        "not installed — the interactive TUI is unavailable; harmus ask and review still work",
                );
        }

        const stdinTty = Boolean(process.stdin.isTTY);
        const stdoutTty = Boolean(process.stdout.isTTY);
        const term = process.env.TERM ?? "(unset)";
        if (stdinTty && stdoutTty) {
                check(
                        "terminal",
                        true,
                        `${term} · ${process.stdout.columns ?? "?"}x${process.stdout.rows ?? "?"}`,
                );
        } else {
                warn(
                        "terminal",
                        `not a TTY (stdin=${stdinTty ? "tty" : "no"}, stdout=${stdoutTty ? "tty" : "no"}) — the TUI needs an interactive terminal; ask, verify, and review work here`,
                );
        }
        if (term === "dumb") {
                warn(
                        "TERM",
                        "TERM=dumb cannot address the screen — set TERM=xterm-256color before starting the TUI",
                );
        }

        try {
                accessSync(cwd, constants.W_OK);
                check("workspace", true, `${cwd} (writable)`);
        } catch {
                check(
                        "workspace",
                        false,
                        `${cwd} is not writable — choose another directory or fix its permissions`,
                );
        }

        const agentDir = process.env.HARMUS_HOME
                ? join(process.env.HARMUS_HOME, ".harmus")
                : join(homedir(), ".harmus");
        try {
                mkdirSync(agentDir, { recursive: true });
                const probe = join(agentDir, `.doctor-${process.pid}`);
                writeFileSync(probe, "ok");
                rmSync(probe, { force: true });
                check("agent dir", true, agentDir);
        } catch (error) {
                check(
                        "agent dir",
                        false,
                        `${agentDir} is not writable (${errorText(error)}) — set HARMUS_HOME to a writable path`,
                );
        }

        section("Configuration");
        const global = readJson(globalConfigPath());
        console.log(
                `  ${dim(`config: ${globalConfigPath()} ${global.model ? `(model: ${global.model})` : "(no model set)"}`)}`,
        );

        if (core) {
                const bridge = new CoreBridge(core, cwd);
                let started = false;
                try {
                        await bridge.start();
                        started = true;
                } catch (error) {
                        check("core rpc", false, `cannot start harmus-core: ${errorText(error)}`);
                }
                if (started) {
                        try {
                                const init = await bridge.request("initialize", { cwd });
                                console.log(
                                        `  ${dim(`core: v${init.version} · agent dir ${init.agentDir} · protocol ${init.protocol}`)}`,
                                );

                                let info: any = null;
                                try {
                                        info = await bridge.request("model.info", {});
                                        check(
                                                "model",
                                                true,
                                                `${info.id} (${info.contextWindow} ctx, tools ${info.tools ? "yes" : "no"})`,
                                        );
                                } catch (error) {
                                        check(
                                                "model",
                                                false,
                                                firstLine(errorText(error), "unresolved"),
                                        );
                                }
                                if (info?.capabilities) {
                                        const caps = info.capabilities;
                                        console.log(
                                                `  ${dim(`capabilities: tools=${caps.tools} streaming=${caps.streaming} structured=${caps.structuredOutput} vision=${caps.vision}`)}`,
                                        );
                                }

                                const cfg = await bridge.request("config.get", { cwd });
                                const providers = cfg.providers ?? [];
                                const active = info ? providers.find((p: any) => p.id === info.provider) : null;
                                if (active) {
                                        const local = active.kind === "local" || active.id === "ollama" || active.id === "local";
                                        if (local) {
                                                check("provider", true, `${active.id} (local: ${active.baseUrl})`);
                                        } else if (active.hasKey) {
                                                check("provider", true, `${active.id} (API key configured)`);
                                        } else {
                                                const env = providerKeyEnv(active.id);
                                                check(
                                                        "provider",
                                                        false,
                                                        env
                                                                ? `${active.id} has no API key — set ${env} or \`harmus config set providers.${active.id}.apiKey <key>\``
                                                                : `${active.id} has no API key — add one with \`harmus config set providers.${active.id}.apiKey <key>\``,
                                                );
                                        }
                                }

                                if (network && info) {
                                        const result = await bridge.request("provider.test", {
                                                cwd,
                                                model: info.id,
                                        });
                                        if (result?.ok) {
                                                check(
                                                        "network",
                                                        true,
                                                        `${info.id} answered in ${result.latencyMs}ms${result.text ? `: "${result.text}"` : ""}`,
                                                );
                                        } else {
                                                check(
                                                        "network",
                                                        false,
                                                        `${info.id}: ${firstLine(result?.error, "provider test failed")}`,
                                                );
                                        }
                                } else if (network) {
                                        console.log(
                                                `  ${dim("network: skipped (no model configured; run 'harmus models' first)")}`,
                                        );
                                } else {
                                        console.log(
                                                `  ${dim("network: skipped (pass --network to call the active model)")}`,
                                        );
                                }

                                const locals = providers.filter((p: any) => p.id === "ollama" || p.id === "local");
                                const ctx = await bridge.request("context.load", { cwd });
                                const tools = await bridge.request("tools.list", {});
                                const git = await bridge
                                        .request("git.summary", { cwd })
                                        .catch(() => null);
                                console.log(
                                        `  ${dim(`context: ${(ctx.files ?? []).length} markdown file(s); tools: ${(tools.tools ?? []).length}`)}`,
                                );
                                console.log(
                                        `  ${dim(`project: ${cfg.projectRoot} · compact at ${Math.round((cfg.context?.compactThreshold ?? 0.8) * 100)}%`)}`,
                                );
                                const routing = cfg.routing ?? {};
                                console.log(
                                        `  ${dim(`routing: planning=${routing.planning ?? "default"} · implementation=${routing.implementation ?? "default"} · review=${routing.review ?? "default"} · summarization=${routing.summarization ?? "default"}`)}`,
                                );
                                const subagents = cfg.subagents ?? {};
                                console.log(
                                        `  ${dim(`checkpoints: ${cfg.checkpoints === false ? "off" : "on"} · subagents: ${subagents.enabled ? "on" : "off"} · turn timeout: ${cfg.turnTimeout ? `${cfg.turnTimeout}s` : "off"}`)}`,
                                );
                                const verifyCommands = cfg.verify?.detected?.commands ?? [];
                                const testCommands = cfg.verify?.detected?.testCommands ?? [];
                                if (verifyCommands.length || testCommands.length) {
                                        console.log(
                                                `  ${dim(`verify: ${verifyCommands.join("; ") || "none"} · tests: ${testCommands.join("; ") || "none"}`)}`,
                                        );
                                } else {
                                        warn(
                                                "checks",
                                                "no build or test commands detected — the agent will fall back to language defaults; add them under `verify` in .harmus/settings.json",
                                        );
                                }
                                console.log(`  ${dim(`git: ${firstLine(git?.summary, "not a repository")}`)}`);
                                for (const p of locals) {
                                        console.log(`  ${dim(`${p.id}: ${p.baseUrl}`)}`);
                                }
                        } catch (error) {
                                check("core rpc", false, errorText(error));
                        } finally {
                                await bridge.shutdown();
                        }
                }

                const probe = spawnSync(
                        core,
                        ["ask", "self test", "--model", "mock/tools", "--json", "--cwd", cwd],
                        { encoding: "utf8", timeout: 60_000 },
                );
                const loopOk = probe.status === 0 && probe.stdout.includes("done");
                check(
                        "agent loop",
                        loopOk,
                        loopOk
                                ? "tools + streaming verified offline"
                                : probe.status === 0
                                        ? probe.stdout.slice(0, 80)
                                        : "mock self-test failed — run `harmus-core ask \"self test\" --model mock/tools` to see the error",
                );

                const plan = spawnSync(
                        core,
                        ["plan", "self test plan", "--model", "mock/plan", "--json", "--cwd", cwd],
                        { encoding: "utf8", timeout: 60_000 },
                );
                const planOk = plan.status === 0 && plan.stdout.includes('"type":"plan"');
                check(
                        "planning",
                        planOk,
                        planOk ? "plan mode verified offline" : "mock planning failed",
                );
        }

        section("Plugins");
        const plugins = await discoverPluginReport(cwd, { includeDisabled: true });
        const enabled = plugins.loaded.filter((p) => p.enabled);
        const disabled = plugins.loaded.filter((p) => !p.enabled);
        if (enabled.length) {
                console.log(
                        `  ${green("✓")} plugins      ${dim(enabled.map((p) => p.plugin.name).join(", "))}`,
                );
        } else {
                console.log(`  ${dim("plugins: none enabled")}`);
        }
        if (disabled.length) {
                console.log(`  ${dim(`plugins disabled: ${disabled.map((p) => p.plugin.name).join(", ")}`)}`);
        }
        for (const issue of plugins.issues) {
                console.log(`  ${red("✗")} plugin      ${dim(`${issue.dir}: ${issue.errors.join("; ")}`)}`);
                failures++;
        }

        if (failures > 0) {
                console.log(`\n${red(`${failures} check(s) failed`)}`);
                return 1;
        }
        console.log(`\n${green("all checks passed")}`);
        return 0;
}
