/**
 * `harmus config` — show / get / set settings (merged view from the core).
 */

import { CoreBridge } from "../core-bridge.ts";
import { findCore } from "../binaries.ts";
import { globalConfigPath, projectSettingsPath, readJson, setDotted } from "../settings.ts";
import { bold, dim, green } from "../ansi.ts";

function dottedGet(value: any, key: string): unknown {
        let node = value;
        for (const part of key.split(".")) {
                if (node === null || typeof node !== "object") return undefined;
                node = node[part];
        }
        return node;
}

export async function cmdConfig(args: string[]): Promise<number> {
        if (args[0] === "set" && args.length >= 3) {
                const [, key, ...rest] = args;
                let value: unknown = rest.join(" ");
                if (value === "true") value = true;
                else if (value === "false") value = false;
                else if (value !== null && value !== "" && !isNaN(Number(value))) value = Number(value);
                const global = args.includes("--global");
                const path = global ? globalConfigPath() : projectSettingsPath(process.cwd());
                setDotted(path, key, value);
                console.log(green(`✓ ${key} = ${String(value)} (${path})`));
                return 0;
        }
        if (args[0] === "get" && args[1]) {
                const globalValue = dottedGet(readJson(globalConfigPath()), args[1]);
                const projectValue = dottedGet(readJson(projectSettingsPath(process.cwd())), args[1]);
                const value = projectValue ?? globalValue;
                console.log(value === undefined ? "(unset)" : typeof value === "object" ? JSON.stringify(value, null, 2) : String(value));
                return 0;
        }

        const bridge = new CoreBridge(findCore(), process.cwd());
        await bridge.start();
        const result = await bridge.request("config.get", { cwd: process.cwd() });
        await bridge.shutdown();

        console.log(bold("Harmus configuration"));
        console.log(`  project root : ${result.projectRoot}`);
        console.log(`  model        : ${result.model ?? "(unset — auto-detected)"}`);
        console.log(`  provider     : ${result.defaultProvider ?? "(auto)"}`);
        console.log(`  confirmBash  : ${result.confirmBash}`);
        console.log(`  destructive  : ${result.allowDestructive ? "allowed" : "approval required"}`);
        console.log(`  workspace    : ${result.allowOutsideWorkspace ? "unrestricted" : "restricted"}`);
        console.log(`  maxTurns     : ${result.maxTurns} (repeat cap ${result.maxRepeatedCalls})`);
        console.log(`  timeouts     : request ${result.requestTimeout}s · bash ${result.bashTimeout}s`);
        console.log(`  context      : window ${result.context?.window ?? "auto"} · compact at ${Math.round((result.context?.compactThreshold ?? 0.8) * 100)}% · keep ${result.context?.compactKeepRecent} recent`);
        console.log(`  verify       : ${result.verify?.auto ? "auto" : "manual"} · ${(result.verify?.commands ?? []).join("; ") || "no checks detected"}`);
        const routing = result.routing ?? {};
        const routes = ["planning", "implementation", "review", "summarization"]
                .filter((role) => routing[role])
                .map((role) => `${role}=${routing[role]}`);
        console.log(`  routing      : ${routes.length ? routes.join(", ") : "single model for all roles"}`);
        console.log(`  subagents    : ${result.subagents?.enabled ? "enabled" : "disabled"} · max delegations ${result.subagents?.maxDelegations ?? "?"} · parallel ${result.subagents?.maxParallel ?? "?"}`);
        const agentOverrides = (result.agents ?? []).filter((a: { model?: string | null }) => a.model);
        console.log(
                `  agents       : ${agentOverrides.length ? agentOverrides.map((a: { role: string; model: string }) => `${a.role}=${a.model}`).join(", ") : "all roles use the session model"}`,
        );
        console.log(
                `  workspaces   : isolation ${result.workspaces?.isolation ?? "auto"} · parallel writes ${result.workspaces?.parallelWrites ? "on" : "off"}${result.workspaces?.available === false ? dim(" (needs a git repo with a commit)") : ""}`,
        );
        const mcpServers = result.mcp?.servers ?? [];
        console.log(
                `  mcp          : ${result.mcp?.enabled ? `enabled · ${mcpServers.length} server(s)` : "disabled"}${mcpServers.length ? ` (${mcpServers.map((s: { name: string }) => s.name).join(", ")})` : ""}`,
        );
        console.log(`  checkpoints  : ${result.checkpoints === false ? "off" : "on"} · turn timeout ${result.turnTimeout ?? "?"}s`);
        console.log(`\n${bold("providers")}`);
        for (const p of result.providers ?? []) {
                const key = p.hasKey ? dim("● key set") : dim("○ no key");
                const tools = p.tools === false ? dim(" no-tools") : "";
                console.log(`  ${p.id.padEnd(12)} ${(p.kind as string).padEnd(10)} ${p.baseUrl}${tools}  ${key}`);
        }
        console.log(`\n${bold("files")}`);
        console.log(dim("  ~/.harmus/config.json        global (create to persist settings)"));
        console.log(dim("  .harmus/settings.json         project (overrides global)"));
        console.log(dim("  env: HARMUS_MODEL, HARMUS_PROVIDER, HARMUS_MAX_TURNS, HARMUS_CONTEXT_WINDOW, *_API_KEY"));
        console.log(dim("\nset: harmus config set model anthropic/claude-sonnet-4-5-20250929"));
        console.log(dim("     harmus config set verify.auto false"));
        return 0;
}
