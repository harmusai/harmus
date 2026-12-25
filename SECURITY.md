# Security Policy

Harmus is a coding agent that reads files, edits code, and runs shell commands on your machine. We take its security seriously, and we appreciate responsible disclosure.

## Supported versions

Security fixes are applied to the latest release on the `main` branch. Please reproduce any issue against the most recent version before reporting.

| Version | Supported |
| --- | --- |
| Latest release | Yes |
| Older releases | No |

## Reporting a vulnerability

**Please do not open a public issue for security vulnerabilities.**

Report privately through GitHub's private vulnerability reporting:

1. Go to the [Security tab](https://github.com/harmusai/harmus/security) of the repository.
2. Select **Report a vulnerability**.
3. Include as much detail as you can (see below).

If you cannot use GitHub's reporting flow, open a minimal public issue asking for a private contact channel, without including any details of the vulnerability.

### What to include

- A description of the issue and its impact
- Steps to reproduce, or a proof of concept
- Affected version (`harmus version`), OS, and model provider
- Output of `harmus doctor`, with any secrets removed
- Any suggested fix or mitigation

## What to expect

| Stage | Target |
| --- | --- |
| Acknowledgement | within 3 business days |
| Initial assessment | within 7 days |
| Fix or mitigation plan | communicated after assessment, based on severity |

We will keep you informed throughout, credit you in the release notes if you wish, and ask that you give us reasonable time to ship a fix before public disclosure.

## Scope

Reports we are especially interested in:

- Command execution or file access that bypasses `confirmBash`, `.harmusignore`, or other configured safeguards
- Path traversal or sandbox escapes in the built-in tools (`read`, `write`, `edit`, `bash`, `glob`, `grep`, `ls`)
- Flaws in the JSON-RPC boundary between the Rust core and the TypeScript layer, including plugin tool callbacks
- Leakage of API keys or other credentials through logs, session transcripts (`.harmus/sessions/`), or configuration files
- Installer issues (`install.sh`, `install.ps1`) that could lead to tampered or unintended installs
- Supply-chain issues in the build or release process

### Out of scope

- Vulnerabilities in third-party model providers or local runtimes (Ollama, LM Studio, llama.cpp)
- Vulnerabilities in third-party plugins not shipped in this repository
- Prompt injection that causes a model to produce undesirable output, where no Harmus safeguard is bypassed
- Issues requiring an attacker who already has full control of your user account or shell
- Findings from automated scanners without a demonstrated impact

## Security considerations for users

- **Review commands.** Keep `confirmBash` enabled in `.harmus/settings.json` when working with untrusted repositories or models.
- **Protect secrets.** Add sensitive paths to `.harmusignore` so they stay out of search tools and out of automatically loaded context, and avoid committing `.harmus/sessions/`, which contains full transcripts.
- **Trust your plugins.** Plugins run as TypeScript on Bun with your user's permissions. Only install plugins you have reviewed. Harmus enforces declared `filesystem`, `shell`, and `network` permissions at runtime (`ctx.resolvePath`, `ctx.exec`, `ctx.fetch`) and rejects an entry module that uses those capabilities without declaring them, but this is a static guard rail, not a sandbox: code reached through dynamic imports or evaluation is not inspected.
- **Stay inside the workspace.** Tool paths are resolved and canonicalized, and a path that escapes the workspace through a symlink is refused — including a dangling symlink whose target does not exist yet. Set `workspace.allowOutside` only when you intend to let the agent work outside the project.
- **Inspect before piping to a shell.** You can read [`install.sh`](install.sh) and [`install.ps1`](install.ps1) before running them.
- **Mind context files.** Markdown files loaded into the system prompt (`harmus.md`, `AGENTS.md`, and others) influence the agent. Review them in repositories you did not write, using `harmus context`.
- **Keep autonomy conservative.** `supervised` (the default) asks before destructive commands and always before publishing. `assisted` asks before every change; `trusted` still asks before publishing. Check the active policy with `harmus autonomy` and see [docs/autonomy.md](docs/autonomy.md).
- **Review delegated work.** Subagents inherit your approval policy and cannot raise it, but they act on model output. Leave `subagents.enabled` off, and `subagents.allowImplementation` off, until you trust the plans being produced.
- **Treat skills and memory as input, not authority.** A skill cannot grant permissions, and proposed skills stay inert until activated. Memory refuses credential-shaped text, but review entries with `harmus memory` before sharing a repository.
- **Audit what ran.** `harmus tasks`, `harmus sessions show <id>`, and the checkpoint list reconstruct every task, tool call, and file change after the fact.

## Third-party components

The OpenTUI native library ships with its own licenses and security posture. Report issues in that component to its upstream maintainers, and tell us if Harmus is affected.
