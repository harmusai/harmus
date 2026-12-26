/**
 * CoreBridge: the JSON-RPC client that drives the Rust `harmus-core`
 * process over stdio (one JSON object per line).
 *
 * Also answers core→client requests (`harmus/externalTool` for plugin tools
 * and `harmus/approval` for destructive shell commands), and forwards
 * `harmus/event` notifications.
 */

import { spawn } from "node:child_process";
import type { CoreEvent as SdkCoreEvent } from "@fumaly/harmus-plugin-sdk";

export type CoreEvent = SdkCoreEvent;

export interface JsonRpcResponse {
        jsonrpc: "2.0";
        id?: number | string | null;
        result?: unknown;
        error?: { code: number; message: string };
}

export interface ExternalToolSpec {
        name: string;
        description: string;
        inputSchema: Record<string, unknown>;
}

export type ExternalToolExecutor = (
        input: Record<string, unknown>,
) => Promise<{ output: string; error?: boolean }>;

/** A destructive command that needs the user's approval. */
export interface ApprovalRequest {
        sessionId: string;
        command: string;
        reason: string;
        detail: string;
}

/** Return true to run the command. Defaults to denying. */
export type ApprovalHandler = (request: ApprovalRequest) => Promise<boolean> | boolean;

export class CoreBridge {
        private proc: ReturnType<typeof spawn> | null = null;
        private nextId = 1;
        private pending = new Map<
                number,
                { resolve: (v: unknown) => void; reject: (e: Error) => void }
        >();
        private eventHandlers: Array<(event: CoreEvent) => void> = [];
        private toolExecutors = new Map<string, ExternalToolExecutor>();
        private approvalHandler: ApprovalHandler | null = null;
        private buffer = "";
        private exited = false;

        constructor(private binPath: string, private cwd: string) {}

        /** Spawn the core process. */
        async start(): Promise<void> {
                this.proc = spawn(this.binPath, ["rpc"], {
                        cwd: this.cwd,
                        stdio: ["pipe", "pipe", "inherit"],
                });
                const proc = this.proc;
                if (!proc.stdout) throw new Error("harmus-core: no stdout");
                proc.stdout.setEncoding("utf8");
                proc.stdout.on("data", (chunk: string) => this.onChunk(chunk));
                proc.on("exit", () => {
                        this.exited = true;
                        for (const p of this.pending.values()) {
                                p.reject(new Error("harmus-core exited"));
                        }
                        this.pending.clear();
                });
                await this.request("initialize", { cwd: this.cwd });
        }

        onEvent(handler: (event: CoreEvent) => void) {
                this.eventHandlers.push(handler);
        }

        registerExternalTool(spec: ExternalToolSpec, executor: ExternalToolExecutor) {
                this.toolExecutors.set(spec.name, executor);
        }

        /** Set the handler asked to approve destructive shell commands. */
        setApprovalHandler(handler: ApprovalHandler | null) {
                this.approvalHandler = handler;
        }

        request(method: string, params: Record<string, unknown>): Promise<any> {
                if (this.exited || !this.proc?.stdin) {
                        return Promise.reject(new Error("harmus-core is not running"));
                }
                const id = this.nextId++;
                const msg = { jsonrpc: "2.0", id, method, params };
                return new Promise((resolve, reject) => {
                        this.pending.set(id, { resolve, reject });
                        this.proc!.stdin!.write(JSON.stringify(msg) + "\n", (err) => {
                                if (err) {
                                        this.pending.delete(id);
                                        reject(err);
                                }
                        });
                        setTimeout(
                                () => {
                                        if (this.pending.has(id)) {
                                                this.pending.delete(id);
                                                reject(new Error(`harmus-core: timeout waiting for ${method}`));
                                        }
                                },
                                method === "session.send" ? 1000 * 60 * 30 : 1000 * 60 * 5,
                        ).unref();
                });
        }

        notify(method: string, params: Record<string, unknown>) {
                if (!this.proc?.stdin) return;
                this.proc.stdin.write(JSON.stringify({ jsonrpc: "2.0", method, params }) + "\n");
        }

        async shutdown() {
                try {
                        await this.request("shutdown", {});
                } catch {
                        /* already gone */
                }
                this.proc?.kill();
        }

        private onChunk(chunk: string) {
                this.buffer += chunk;
                let idx: number;
                while ((idx = this.buffer.indexOf("\n")) >= 0) {
                        const line = this.buffer.slice(0, idx).trim();
                        this.buffer = this.buffer.slice(idx + 1);
                        if (!line) continue;
                        try {
                                this.onMessage(JSON.parse(line));
                        } catch {
                                /* skip malformed line */
                        }
                }
        }

        private async onMessage(msg: JsonRpcResponse) {
                const anyMsg = msg as any;
                // A response to one of our requests.
                if (msg.id !== undefined && msg.id !== null && !("method" in msg)) {
                        const id = Number(msg.id);
                        const p = this.pending.get(id);
                        if (!p) return;
                        this.pending.delete(id);
                        if (msg.error) p.reject(new Error(msg.error.message));
                        else p.resolve(msg.result);
                        return;
                }
                // A notification from the core.
                if (anyMsg.method === "harmus/event") {
                        const event = anyMsg.params?.event as CoreEvent;
                        for (const handler of this.eventHandlers) handler(event);
                        return;
                }
                // A core→client request: an external (plugin) tool call.
                if (anyMsg.method === "harmus/externalTool") {
                        const id = anyMsg.id as number;
                        const name = anyMsg.params?.name as string;
                        const input = (anyMsg.params?.input ?? {}) as Record<string, unknown>;
                        const executor = this.toolExecutors.get(name);
                        let result: { output: string; error?: boolean };
                        if (executor) {
                                try {
                                        result = await executor(input);
                                } catch (e) {
                                        result = { output: `plugin tool error: ${String(e)}`, error: true };
                                }
                        } else {
                                result = { output: `no executor registered for tool ${name}`, error: true };
                        }
                        this.writeLine({ jsonrpc: "2.0", id, result });
                        return;
                }
                // A core→client request: approval for a destructive command.
                if (anyMsg.method === "harmus/approval") {
                        const id = anyMsg.id as number;
                        const request = anyMsg.params as ApprovalRequest;
                        let approved = false;
                        if (this.approvalHandler) {
                                try {
                                        approved = !!(await this.approvalHandler(request));
                                } catch {
                                        approved = false;
                                }
                        }
                        this.writeLine({ jsonrpc: "2.0", id, result: { approved } });
                }
        }

        private writeLine(obj: unknown) {
                if (!this.proc?.stdin) return;
                this.proc.stdin.write(JSON.stringify(obj) + "\n");
        }
}
