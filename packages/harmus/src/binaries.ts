/**
 * Locate the Harmus binaries (`harmus-core`, `harmus-tui`) and the
 * installation root: env overrides first, then `~/.harmus/bin`, then PATH,
 * then the repository layout.
 */

import { existsSync } from "node:fs";
import { join } from "node:path";
import { homedir } from "node:os";
import { spawnSync } from "node:child_process";

export const VERSION = "0.6.0";
export const PRODUCT = "Harmus";
export const VENDOR = "Harmus";

function candidates(name: string): string[] {
	const out: string[] = [];
	if (process.env.HARMUS_BIN_DIR) out.push(join(process.env.HARMUS_BIN_DIR, name));
	out.push(join(homedir(), ".harmus", "bin", name));
	const fromPath = spawnSync("which", [name], { encoding: "utf8" });
	if (fromPath.status === 0 && fromPath.stdout) out.push(fromPath.stdout.trim());
	out.push(name); // resolved via PATH by spawn itself
	// Repo layout fallbacks (development).
	for (const root of [process.env.HARMUS_REPO_DIR, process.cwd()]) {
		if (!root) continue;
		out.push(join(root, "bin", name));
		out.push(join(root, "crates", "target", "release", name));
		out.push(join(root, "crates", "target", "debug", name));
	}
	return out;
}

export function findBinary(name: string): string | null {
	for (const c of candidates(name)) {
		if (c.includes("/")) {
			if (existsSync(c)) return c;
		} else {
			const probe = spawnSync(c, ["version"], { encoding: "utf8" });
			if (!probe.error && probe.status === 0) return c;
		}
	}
	return null;
}

export function findCore(): string {
	const bin = findBinary("harmus-core");
	if (!bin) {
		console.error(
			`harmus: the Rust core binary \`harmus-core\` was not found.\n` +
				`  install it:    curl -fsSL https://harmus.dev/install.sh | sh\n` +
				`  or build it:   cargo build --release -p harmus-core (from the repo root)\n` +
				`  or set:        HARMUS_BIN_DIR=/path/to/bin`,
		);
		process.exit(1);
	}
	return bin;
}

export function findTui(): string | null {
	return findBinary("harmus-tui");
}

export const isWindows = process.platform === "win32";
