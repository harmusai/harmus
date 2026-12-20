/**
 * `harmus tui` — launch the OpenTUI-based interactive interface.
 */

import { spawn } from "node:child_process";
import { findCore, findTui, VERSION } from "../binaries.ts";
import { accent, dim, red } from "../ansi.ts";

export function cmdTui(args: string[]): Promise<number> {
	const tui = findTui();
	if (!tui) {
		console.error(
			`${red("harmus:")} the OpenTUI interface binary \`harmus-tui\` was not found.\n` +
				`  install it:  curl -fsSL https://harmus.dev/install.sh | sh\n` +
				`  build it:    cargo build --release -p harmus-tui (requires the OpenTUI native library — see docs/architecture.md)\n` +
				`  meanwhile:   harmus ask "..."  works without the TUI`,
		);
		return Promise.resolve(1);
	}
	// Resolve the core path before spawning: findCore exits the process when the
	// binary is missing, and that must not orphan a running TUI.
	const core = process.env.HARMUS_QUIET ? null : findCore();
	return new Promise<number>((resolve) => {
		const child = spawn(tui, args, { stdio: "inherit", cwd: process.cwd() });
		if (core) {
			console.error(dim(`launching Harmus TUI (core ${core} …) v${VERSION}`));
		}
		let settled = false;
		const finish = (code: number) => {
			if (settled) return;
			settled = true;
			resolve(code);
		};
		child.on("error", (e) => {
			console.error(`harmus: failed to launch harmus-tui: ${e}`);
			finish(1);
		});
		// Keep the parent alive for the whole TUI session. Exiting here closes
		// the inherited terminal and the TUI fails with EIO while starting.
		child.on("exit", (code, signal) => {
			finish(code ?? (signal ? 1 : 0));
		});
	});
}
