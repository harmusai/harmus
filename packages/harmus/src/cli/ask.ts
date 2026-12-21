/**
 * `harmus ask` / `harmus run` — one-shot agent request through the RPC
 * bridge, with plugins active: plugin tools are callable by the model and
 * plugin hooks observe every event.
 *
 * Supports planning, resuming saved sessions, approval prompts for
 * destructive commands, JSONL event output, and verification exit codes.
 */

import { CoreBridge } from "../core-bridge.ts";
import type { ApprovalRequest } from "../core-bridge.ts";
import { discoverPluginReport } from "../plugins/loader.ts";
import { activate, bindToBridge } from "../plugins/runtime.ts";
import { plural, renderEvent } from "../ui.ts";
import { findCore } from "../binaries.ts";
import { dim } from "../ansi.ts";
import { projectRoot } from "../settings.ts";
import { createInterface } from "node:readline/promises";
import { resolve } from "node:path";

interface AskOptions {
        model?: string;
        cwd: string;
        quiet: boolean;
        json: boolean;
        plan: boolean;
        planOnly: boolean;
        resume?: string;
        verify: boolean;
        yes: boolean;
        maxTurns?: number;
}

function parseArgs(args: string[]): { options: AskOptions; prompt: string } {
        const options: AskOptions = {
                cwd: process.cwd(),
                quiet: false,
                json: false,
                plan: false,
                planOnly: false,
                verify: true,
                yes: false,
        };
        const promptParts: string[] = [];
        for (let i = 0; i < args.length; i++) {
                const a = args[i];
                if (a === "--model" || a === "-m") options.model = args[++i];
                else if (a === "--cwd") options.cwd = args[++i];
                else if (a === "--quiet" || a === "-q") options.quiet = true;
                else if (a === "--json") options.json = true;
                else if (a === "--plan") options.plan = true;
                else if (a === "--plan-only") options.planOnly = true;
                else if (a === "--resume" || a === "-r") options.resume = args[++i];
                else if (a === "--no-verify") options.verify = false;
                else if (a === "--yes" || a === "-y") options.yes = true;
                else if (a === "--max-turns") options.maxTurns = Number(args[++i]) || undefined;
                else promptParts.push(a);
        }
        options.cwd = resolve(options.cwd);
        return { options, prompt: promptParts.join(" ").trim() };
}

async function askApproval(request: ApprovalRequest): Promise<boolean> {
        if (!process.stdin.isTTY) {
                console.error(
                        `harmus: refusing \`${request.command}\` without approval (${request.detail}); rerun with --yes to allow it`,
                );
                return false;
        }
        const rl = createInterface({ input: process.stdin, output: process.stderr });
        try {
                const answer = await rl.question(
                        `\nRun this command? (${request.detail})\n  ${request.command}\n[y/N] `,
                );
                return /^y(es)?$/i.test(answer.trim());
        } finally {
                rl.close();
        }
}

export async function cmdAsk(args: string[]): Promise<number> {
        const { options, prompt } = parseArgs(args);
        const { cwd } = options;
        if (!prompt && !options.resume) {
                console.error('harmus ask: missing prompt — e.g. harmus ask "explain the build"');
                return 2;
        }

        const root = projectRoot(cwd);
        const bridge = new CoreBridge(findCore(), cwd);
        await bridge.start();

        // Plugins: validate before activation; report invalid ones but keep going.
        const report = await discoverPluginReport(cwd);
        const runtime = await activate(report.loaded, cwd, root, options.quiet || options.json);
        for (const issue of report.issues) {
                if (!options.json) console.error(dim(`plugin skipped: ${issue.dir}: ${issue.errors.join("; ")}`));
        }
        if (!options.quiet && !options.json && report.loaded.length > 0) {
                console.error(dim(`plugins: ${runtime.pluginNames.join(", ")}`));
        }

        // Session.
        let session: { sessionId: string; model: string };
        if (options.resume) {
                session = await bridge.request("session.resume", {
                        cwd,
                        id: options.resume,
                        model: options.model,
                        tools: runtime.toolSpecs,
                });
                if (!options.quiet && !options.json) {
                        console.error(dim(`resumed ${session.sessionId} (${session.model})`));
                }
        } else {
                session = await bridge.request("session.create", {
                        cwd,
                        model: options.model,
                        tools: runtime.toolSpecs,
                });
        }

        bindToBridge(bridge, runtime, { id: session.sessionId, model: session.model });
        await runtime.startSession({ id: session.sessionId, model: session.model });

        if (options.resume && !prompt) {
                const stats = await bridge.request("session.stats", { sessionId: session.sessionId });
                console.log(JSON.stringify(stats, null, 2));
                await bridge.shutdown();
                return 0;
        }

        bridge.setApprovalHandler(options.yes ? () => true : askApproval);

        try {
                if (options.plan || options.planOnly) {
                        const planned = await bridge.request("session.plan", {
                                sessionId: session.sessionId,
                                text: prompt,
                                cwd,
                        });
                        if (options.json) {
                                console.log(JSON.stringify({ type: "plan", plan: planned.plan }));
                        } else if (!options.quiet) {
                                console.log(`\n${planned.rendered}\n`);
                        }
                        if (options.planOnly) {
                                await bridge.shutdown();
                                return 0;
                        }
                }

                if (options.json) {
                        bridge.onEvent((event) => {
                                if (event.type !== "plan") console.log(JSON.stringify(event));
                        });
                } else if (!options.quiet) {
                        bridge.onEvent((event) => {
                                const line = renderEvent(event);
                                if (line !== null) console.log(line);
                        });
                } else {
                        bridge.onEvent(() => {});
                }

                const result = await bridge.request("session.send", {
                        sessionId: session.sessionId,
                        text: prompt,
                        cwd,
                        verify: options.verify,
                        maxTurns: options.maxTurns,
                });
                const usage = result.usage ?? { input_tokens: 0, output_tokens: 0 };
                if (options.json) {
                        console.log(
                                JSON.stringify({
                                        type: "done",
                                        turns: result.turns,
                                        toolCalls: result.toolCalls,
                                        usage,
                                        verified: result.verified,
                                        verification: result.verification,
                                        changes: result.changes,
                                        plan: result.plan,
                                        report: result.report,
                                        git: result.git,
                                        session: session.sessionId,
                                }),
                        );
                } else if (!options.quiet) {
                        console.log("");
                        console.error(
                                dim(
                                        `# ${plural(result.turns, "turn")}, ${plural(result.toolCalls, "tool call")}, ${usage.input_tokens} in / ${usage.output_tokens} out tokens · session ${session.sessionId}`,
                                ),
                        );
                        if (result.verified === false) {
                                console.error("harmus: verification failed — the changes are not verified");
                        } else if (result.verified === null && (result.changes ?? []).length > 0) {
                                console.error("harmus: warning: changes are unverified");
                        }
                        for (const issue of result.report?.remaining ?? []) {
                                console.error(`harmus: remaining: ${issue}`);
                        }
                }
                await bridge.shutdown();
                return result.verified === false || result.report?.success === false ? 1 : 0;
        } catch (e) {
                const message = String(e);
                if (options.json) {
                        console.log(JSON.stringify({ type: "error", message }));
                } else {
                        console.error(`\nharmus: ${message}`);
                }
                await bridge.shutdown();
                return message.includes("cancelled") ? 130 : 1;
        }
}

export async function cmdRun(args: string[]): Promise<number> {
        return cmdAsk(args);
}
