/**
 * Human-readable rendering of core events for `harmus ask` / `harmus run`.
 */

import type { CoreEvent } from "./core-bridge.ts";
import { accent, dim, green, red } from "./ansi.ts";

interface RenderedPlanStep {
        title?: string;
        status?: string;
}

function renderPlan(plan: unknown): string {
        const p = (plan ?? {}) as { goal?: string; steps?: RenderedPlanStep[] };
        const lines = [`${accent("plan")} ${p.goal ?? ""}`.trimEnd()];
        for (const [index, step] of (p.steps ?? []).entries()) {
                const mark =
                        step.status === "completed"
                                ? green("[x]")
                                : step.status === "failed"
                                  ? red("[!]")
                                  : step.status === "in_progress"
                                    ? accent("[~]")
                                    : dim("[ ]");
                lines.push(`  ${mark} ${index + 1}. ${step.title ?? ""}`);
        }
        return `\n${lines.join("\n")}`;
}

/** `1 turn`, `2 turns`. */
export function plural(count: number, noun: string): string {
        return `${count} ${noun}${count === 1 ? "" : "s"}`;
}

export function renderEvent(event: CoreEvent): string | null {
        switch (event.type) {
                case "turn_start":
                        return null;
                case "text_delta":
                        process.stdout.write(event.text ?? "");
                        return null;
                case "tool_start": {
                        const input = (event.input ?? {}) as Record<string, unknown>;
                        let preview = "";
                        for (const key of ["command", "path", "pattern", "query", "action"]) {
                                if (typeof input[key] === "string") {
                                        preview = String(input[key]);
                                        break;
                                }
                        }
                        if (!preview && typeof input.patch === "string") {
                                preview = String(input.patch).split("\n").find((l) => l.startsWith("+++ ") || l.startsWith("--- ")) ?? "patch";
                        }
                        preview = preview.slice(0, 90);
                        return `\n${accent("●")} ${event.name} ${dim(preview)}`;
                }
                case "tool_end": {
                        const output = (event.output ?? "").split("\n").slice(0, 3).join("\n    ");
                        const clipped = output.length > 400 ? output.slice(0, 400) + "…" : output;
                        const mark = event.error ? red("✗") : dim("↳");
                        const timing = typeof event.durationMs === "number" ? dim(` ${event.durationMs}ms`) : "";
                        return `${mark} ${clipped}${timing}`;
                }
                case "turn_end":
                        return null;
                case "usage":
                        return null;
                case "plan":
                        return renderPlan(event.plan);
                case "compaction":
                        return dim(
                                `# compacted ${event.removed} message(s), kept ${event.kept} (${event.beforeTokens} → ${event.afterTokens} tokens)`,
                        );
                case "verification":
                        if (event.skipped) return dim(`# ${event.summary}`);
                        return event.ok ? green(`✓ ${event.summary}`) : red(`✗ ${event.summary}`);
                case "notice":
                        return dim(`· ${event.text}`);
                case "subagent":
                        return dim(
                                `# subagent ${event.role ?? "?"} ${event.status ?? ""}: ${event.summary ?? ""}`.trimEnd(),
                        );
                case "task": {
                        const status = event.status ?? "";
                        const agent = event.agent ? ` ${dim(event.agent)}` : "";
                        const summary = event.summary ? dim(` — ${event.summary}`) : "";
                        const mark = status === "completed" ? green("✓") : status === "failed" || status === "conflict" ? red("✗") : status === "started" ? accent("●") : dim("○");
                        return `${mark} ${dim(event.id ?? "")}${agent} ${event.title ?? ""}${summary}`.trimEnd();
                }
                case "workflow":
                        return dim(`# workflow ${event.name ?? "?"} ${event.status ?? ""}: ${event.summary ?? ""}`.trimEnd());
                default:
                        return null;
        }
}
