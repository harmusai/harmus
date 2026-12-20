/**
 * `harmus doctor` — environment + self-test report from both layers.
 */

import { spawnSync } from "node:child_process";
import { VERSION, findBinary } from "../binaries.ts";
import { discoverPluginReport } from "../plugins/loader.ts";
import { globalConfigPath, readJson } from "../settings.ts";
import { bold, dim, green, red, yellow } from "../ansi.ts";
import { CoreBridge } from "../core-bridge.ts";

export async function cmdDoctor(): Promise<number> {
        let failures = 0;
        const check = (label: string, ok: boolean, note = "") => {
                console.log(`  ${ok ? green("✓") : red("✗")} ${label.padEnd(13)} ${dim(note)}`);
                if (!ok) failures++;
        };
        const warn = (label: string, note = "") => {
                console.log(`  ${yellow("!")} ${label.padEnd(13)} ${dim(note)}`);
        };

        console.log(bold(`Harmus doctor — v${VERSION}`));

        const bun = spawnSync("bun", ["--version"], { encoding: "utf8" });
        check("bun", bun.status === 0, bun.status === 0 ? `v${bun.stdout.trim()}` : "missing — install: curl -fsSL https://bun.sh/install | bash");

        const core = findBinary("harmus-core");
        check("harmus-core", !!core, core ?? "not found");

        const tui = findBinary("harmus-tui");
        if (tui) check("harmus-tui", true, tui);
        else warn("harmus-tui", "not installed — the interactive TUI is unavailable; harmus ask and review still work");

        const global = readJson(globalConfigPath());
        console.log(`  ${dim(`config: ${globalConfigPath()} ${global.model ? `(model: ${global.model})` : "(no model set)"}`)}`);

        if (core) {
                const bridge = new CoreBridge(core, process.cwd());
                await bridge.start();
                const init = await bridge.request("initialize", { cwd: process.cwd() });
                console.log(`  ${dim(`core: v${init.version} · agent dir ${init.agentDir} · protocol ${init.protocol}`)}`);

                const info = await bridge.request("model.info", {}).catch(() => null);
                check("model", !!info, info ? `${info.id} (${info.contextWindow} ctx, tools ${info.tools ? "yes" : "no"})` : "unresolved — run `harmus models` and set one");
                if (info?.capabilities) {
                        const caps = info.capabilities;
                        console.log(`  ${dim(`capabilities: tools=${caps.tools} streaming=${caps.streaming} structured=${caps.structuredOutput} vision=${caps.vision}`)}`);
                }

                const cfg = await bridge.request("config.get", { cwd: process.cwd() });
                const locals = (cfg.providers ?? []).filter((p: any) => p.id === "ollama" || p.id === "local");
                const ctx = await bridge.request("context.load", { cwd: process.cwd() });
                const tools = await bridge.request("tools.list", {});
                const git = await bridge.request("git.summary", { cwd: process.cwd() }).catch(() => null);
                console.log(`  ${dim(`context: ${(ctx.files ?? []).length} markdown file(s); tools: ${(tools.tools ?? []).length}`)}`);
                console.log(`  ${dim(`project: ${cfg.projectRoot} · compact at ${Math.round((cfg.context?.compactThreshold ?? 0.8) * 100)}%`)}`);
                const routing = cfg.routing ?? {};
                console.log(`  ${dim(`routing: planning=${routing.planning ?? "default"} · implementation=${routing.implementation ?? "default"} · review=${routing.review ?? "default"} · summarization=${routing.summarization ?? "default"}`)}`);
                const subagents = cfg.subagents ?? {};
                console.log(`  ${dim(`checkpoints: ${cfg.checkpoints === false ? "off" : "on"} · subagents: ${subagents.enabled ? "on" : "off"} · turn timeout: ${cfg.turnTimeout ? `${cfg.turnTimeout}s` : "off"}`)}`);
                console.log(`  ${dim(`verify: ${(cfg.verify?.detected?.commands ?? []).join("; ") || "none detected"}`)}`);
                console.log(`  ${dim(`tests: ${(cfg.verify?.detected?.testCommands ?? []).join("; ") || "none detected"}`)}`);
                const gitLine = String(git?.summary ?? "not a repository").split("\n")[0];
                console.log(`  ${dim(`git: ${gitLine}`)}`);
                for (const p of locals) {
                        console.log(`  ${dim(`${p.id}: ${p.baseUrl}`)}`);
                }
                await bridge.shutdown();

                const probe = spawnSync(core, ["ask", "self test", "--model", "mock/tools", "--json", "--cwd", process.cwd()], {
                        encoding: "utf8",
                        timeout: 60_000,
                });
                const loopOk = probe.status === 0 && probe.stdout.includes("done");
                check("agent loop", loopOk, loopOk ? "tools + streaming verified offline" : probe.status === 0 ? probe.stdout.slice(0, 80) : "mock self-test failed");

                const plan = spawnSync(core, ["plan", "self test plan", "--model", "mock/plan", "--json", "--cwd", process.cwd()], {
                        encoding: "utf8",
                        timeout: 60_000,
                });
                const planOk = plan.status === 0 && plan.stdout.includes("\"type\":\"plan\"");
                check("planning", planOk, planOk ? "plan mode verified offline" : "mock planning failed");
        }

        const plugins = await discoverPluginReport(process.cwd(), { includeDisabled: true });
        const enabled = plugins.loaded.filter((p) => p.enabled);
        const disabled = plugins.loaded.filter((p) => !p.enabled);
        if (enabled.length) {
                console.log(`  ${green("✓")} plugins      ${dim(enabled.map((p) => p.plugin.name).join(", "))}`);
        } else {
                console.log(`  ${dim("plugins: none enabled")}`);
        }
        if (disabled.length) console.log(`  ${dim(`plugins disabled: ${disabled.map((p) => p.plugin.name).join(", ")}`)}`);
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
