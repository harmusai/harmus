/**
 * `harmus context` / `harmus sessions` — context files and saved sessions.
 */

import { CoreBridge } from "../core-bridge.ts";
import { findCore } from "../binaries.ts";
import { readFileSync, existsSync } from "node:fs";
import { bold, dim, accent, green, red } from "../ansi.ts";
import { cmdAsk } from "./ask.ts";

interface SessionSummary {
        id: string;
        path: string;
        model: string;
        createdAt: string;
        updatedAt: string;
        cwd: string;
        name?: string | null;
        messageCount: number;
        preview: string;
        inputTokens: number;
        outputTokens: number;
        plan?: string | null;
}

function flag(args: string[], name: string): string | undefined {
        const i = args.indexOf(name);
        return i >= 0 ? args[i + 1] : undefined;
}

interface ContextFileEntry {
        path: string;
        role: string;
        bytes: number;
        tokens: number;
}

interface OmittedEntry {
        path: string;
        role: string;
        reason: string;
}

interface ContextLoadResult {
        files: ContextFileEntry[];
        omitted?: OmittedEntry[];
        totalBytes?: number;
        totalTokens?: number;
        budgetTokens?: number;
        budgetPercent?: number | null;
}

export async function cmdContext(args: string[]): Promise<number> {
        const cwd = flag(args, "--cwd") ?? process.cwd();
        const bridge = new CoreBridge(findCore(), cwd);
        await bridge.start();
        const result: ContextLoadResult = await bridge.request("context.load", { cwd });
        await bridge.shutdown();

        const files = result.files ?? [];
        const omitted = result.omitted ?? [];
        if (args.includes("--json")) {
                console.log(JSON.stringify({ cwd, ...result }, null, 2));
                return 0;
        }

        console.log(bold(`markdown context for ${cwd}`));
        if (files.length === 0) {
                console.log(dim("  (none — create harmus.md, or run `harmus init`)"));
        } else {
                for (const f of files) {
                        console.log(
                                `  ${accent(f.role.padEnd(14))} ${String(f.tokens).padStart(7)} tok  ${String(f.bytes).padStart(8)} B  ${f.path}`,
                        );
                }
                const total = result.totalTokens ?? files.reduce((sum, f) => sum + f.tokens, 0);
                const budget = result.budgetTokens ?? 0;
                if (budget > 0) {
                        const percent = result.budgetPercent ?? (total / budget) * 100;
                        console.log(
                                dim(
                                        `  total: ~${total} tokens (${percent.toFixed(1)}% of a ${budget} token window)`,
                                ),
                        );
                } else {
                        console.log(dim(`  total: ~${total} tokens (context window unknown)`));
                }
        }
        if (omitted.length > 0) {
                console.log(bold("omitted"));
                for (const o of omitted) {
                        console.log(`  ${red(o.role.padEnd(14))} ${o.path} — ${o.reason}`);
                }
        }
        if (args.includes("--render")) {
                for (const f of files) {
                        console.log(`\n${dim(`── ${f.path} ──`)}`);
                        if (existsSync(f.path)) console.log(readFileSync(f.path, "utf8"));
                }
        }
        return 0;
}

export async function cmdSessions(args: string[]): Promise<number> {
        const cwd = flag(args, "--cwd") ?? process.cwd();
        const action = args[0] && !args[0].startsWith("-") ? args[0] : "list";
        const id = action !== "list" ? args[1] : undefined;

        const bridge = new CoreBridge(findCore(), cwd);
        await bridge.start();
        try {
                if (action === "list") {
                        const result = await bridge.request("session.list", { cwd });
                        const sessions: SessionSummary[] = result.sessions ?? [];
                        console.log(bold("saved sessions (.harmus/sessions)"));
                        if (sessions.length === 0) {
                                console.log(dim("  (none yet — sessions are created by harmus ask / harmus tui)"));
                                return 0;
                        }
                        for (const s of sessions.slice(0, 30)) {
                                const tokens = (s.inputTokens ?? 0) + (s.outputTokens ?? 0);
                                const label = s.name ?? s.model;
                                console.log(
                                        `  ${s.id}  ${dim(label.slice(0, 30).padEnd(30))} ${String(s.messageCount).padStart(4)} msgs  ${String(tokens).padStart(7)} tok  ${dim((s.preview ?? "").slice(0, 50))}`,
                                );
                                if (s.plan) console.log(`  ${" ".repeat(s.id.length)}  ${accent(s.plan)}`);
                        }
                        console.log(dim("\nshow: harmus sessions show <id> · resume: harmus sessions resume <id>"));
                        return 0;
                }

                if (!id) {
                        console.error(`harmus sessions ${action}: missing session id`);
                        return 2;
                }

                if (action === "show") {
                        const result = await bridge.request("session.list", { cwd });
                        const sessions: SessionSummary[] = result.sessions ?? [];
                        const found = sessions.find((s) => s.id === id || s.id.startsWith(id));
                        if (!found) {
                                console.error(`harmus sessions show: no session matching ${id}`);
                                return 1;
                        }
                        const loaded = await bridge.request("session.load", { path: found.path });
                        for (const message of loaded.messages ?? []) {
                                for (const block of message.content ?? []) {
                                        if (block.type === "text") {
                                                console.log(`${message.role === "user" ? "›" : "‹"} ${block.text}`);
                                        } else if (block.type === "tool_use") {
                                                console.log(dim(`  ● ${block.name} ${JSON.stringify(block.input).slice(0, 120)}`));
                                        } else if (block.type === "tool_result") {
                                                console.log(dim(`  ↳ ${String(block.content).split("\n")[0].slice(0, 140)}`));
                                        }
                                }
                        }
                        if (loaded.plan) console.log(accent(`\nplan: ${loaded.plan.goal}`));
                        return 0;
                }

                if (action === "search") {
                        const result = await bridge.request("session.search", { cwd, query: id, limit: 100 });
                        const matches: Array<{ id: string; role: string; line: number; text: string }> = result.matches ?? [];
                        if (matches.length === 0) console.log("(no matches)");
                        for (const m of matches) {
                                console.log(`${m.id} [${m.role}] line ${m.line}: ${m.text}`);
                        }
                        return 0;
                }

                if (action === "rename") {
                        const name = args[2];
                        if (!name) {
                                console.error("harmus sessions rename <id> <name>");
                                return 2;
                        }
                        const result = await bridge.request("session.rename", { cwd, id, name });
                        console.log(green(`✓ renamed ${result.session.id} → ${name}`));
                        return 0;
                }

                if (action === "delete") {
                        const result = await bridge.request("session.delete", { cwd, id });
                        console.log(green(`✓ deleted ${result.deleted}`));
                        return 0;
                }

                if (action === "stats") {
                        const result = await bridge.request("session.list", { cwd });
                        const sessions: SessionSummary[] = result.sessions ?? [];
                        const found = sessions.find((s) => s.id === id || s.id.startsWith(id));
                        if (!found) {
                                console.error(`harmus sessions stats: no session matching ${id}`);
                                return 1;
                        }
                        console.log(`session      : ${found.id}`);
                        if (found.name) console.log(`name         : ${found.name}`);
                        console.log(`model        : ${found.model}`);
                        console.log(`messages     : ${found.messageCount}`);
                        console.log(`tokens       : ${found.inputTokens} in / ${found.outputTokens} out`);
                        console.log(`created      : ${found.createdAt}`);
                        console.log(`updated      : ${found.updatedAt}`);
                        if (found.plan) console.log(`plan         : ${found.plan}`);
                        console.log(`transcript   : ${found.path}`);
                        return 0;
                }

                if (action === "resume") {
                        await bridge.shutdown();
                        const prompt = args.slice(2).join(" ").trim();
                        const passthrough = ["--resume", id, "--cwd", cwd];
                        if (prompt) passthrough.push(prompt);
                        return cmdAsk(passthrough);
                }

                console.error(`harmus sessions: unknown action ${action}`);
                console.error("  use: list, show <id>, search <query>, rename <id> <name>, delete <id>, stats <id>, resume <id> [prompt]");
                return 2;
        } catch (e) {
                console.error(`${red("harmus:")} ${String(e)}`);
                return 1;
        } finally {
                await bridge.shutdown().catch(() => {});
        }
}
