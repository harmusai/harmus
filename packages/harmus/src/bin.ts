#!/usr/bin/env bun
/**
 * `harmus` — the CLI entrypoint. TypeScript, runs on Bun.
 *
 * Usage:
 *   harmus                       interactive TUI (OpenTUI)
 *   harmus tui [args]            same, explicit
 *   harmus ask|run "task"        one-shot agent request (plugins active)
 *   harmus models [list] [--set] model catalog + selection
 *   harmus init                  scaffold .harmus/, harmus.md, .harmusignore
 *   harmus context               list loaded markdown context files
 *   harmus sessions [show <id>]  saved sessions
 *   harmus plugins [create|run]  plugin management
 *   harmus config [get|set]      settings
 *   harmus tasks|workflows|skills|memory|agents|index|autonomy
 *                                task graph, workflows, skills, memory, roles, index
 *   harmus workspaces [clean]    isolated task workspaces (git worktrees)
 *   harmus mcp [list]            configured MCP servers and their tools
 *   harmus artifacts             artifacts agents posted for a session
 *   harmus doctor                environment self-test
 *   harmus version
 */

import { spawnSync } from "node:child_process";
import { VERSION, PRODUCT, findCore } from "./binaries.ts";
import { cmdAsk, cmdRun } from "./cli/ask.ts";
import { cmdTui } from "./cli/tui.ts";
import { cmdModels, cmdModelsLocal } from "./cli/models.ts";
import { cmdInit } from "./cli/init.ts";
import { cmdContext, cmdSessions } from "./cli/context.ts";
import { cmdPlugins } from "./cli/plugins.ts";
import { cmdConfig } from "./cli/config.ts";
import { cmdDoctor } from "./cli/doctor.ts";
import { bold, dim, accent } from "./ansi.ts";

const HELP = `${bold(`${PRODUCT} v${VERSION}`)} — ${dim("a coding agent")}
${accent("USAGE")} harmus <command> [args]

${accent("COMMANDS")}
  ${" ".padEnd(2)}(no command)    interactive TUI (OpenTUI)
  tui [args]         interactive TUI, passing args to harmus-tui
  ask <prompt>       one-shot agent request — tools, context, plugins active
  run <prompt>       alias of ask
  plan <goal>        produce a plan without changing files
  models [filter]    list models; info <id>; test <id>; --set <id>
  init               scaffold .harmus/, harmus.md, .harmusignore
  context            list markdown context files (--render to print them)
  sessions           list/show/search/rename/delete/stats/resume saved sessions
  plugins            list/info/enable/disable/validate/config/create/run
  config             show merged settings; get <key>; set <key> <value>
  verify             run project checks (cargo, bun, pytest, go test, make)
  review             review current changes without modifying files
  checkpoint         list or restore agent-generated changes
  map                repository overview: languages, build, tests, entry points
  index              build or refresh the incremental repository index
  tasks              list/show/cancel/retry a session's task graph
  workflows          list/show/run reusable engineering workflows
  skills             list/show/validate/approve/disable project skills
  memory             list/search/add/forget/prune durable project memory
  agents             list specialized subagent roles, models and limits
  workspaces         list isolated task workspaces; clean removes leftovers
  mcp                list configured MCP servers and discovered tools
  artifacts          artifacts the agents posted (findings, ownership, blockers)
  autonomy           show the autonomy level and approval policy
  doctor             environment and self-test report
  version            print the version

${accent("ASK OPTIONS")}
  --plan             plan first, then execute the plan
  --resume <id>      continue a saved session (sessions list to find one)
  --json             emit JSONL events and a final done object
  --no-verify        skip automatic verification after changes
  --yes              approve destructive commands without prompting
  --max-turns <n>    cap the agent loop for this request

${accent("MODEL")}
  --model <id>       any command accepts --model (e.g. ollama/llama3.3,
                     anthropic/claude-sonnet-4-5-20250929, openai/gpt-5.1)
  env HARMUS_MODEL   persistent default
  local models:      Ollama, LM Studio, llama.cpp — detected automatically

${accent("MORE")}
  docs:   https://harmus.dev        repo: github.com/harmusai/harmus
  context files: harmus.md, AGENTS.md, SKILLS.md, .harmus/**/*.md
  ignore file:   .harmusignore      agent dir: .harmus/ (global: ~/.harmus/)
`;

async function main(): Promise<number> {
        const argv = process.argv.slice(2);
        const [cmd, ...rest] = argv;

        switch (cmd) {
                case undefined:
                case "tui":
                        return cmdTui(rest);
                case "ask":
                case "run":
                        return await cmdAsk(rest);
                case "plan":
                        return await cmdAsk(["--plan-only", ...rest]);
                case "models": {
                        if (rest[0] === "local") return await cmdModelsLocal();
                        return await cmdModels(rest);
                }
                case "init":
                        return cmdInit(rest);
                case "context":
                        return await cmdContext(rest);
                case "sessions":
                        return await cmdSessions(rest);
                case "plugins":
                        return await cmdPlugins(rest);
                case "config":
                        return await cmdConfig(rest);
                case "doctor":
                        return await cmdDoctor(rest);
                case "verify": {
                        const result = spawnSync(findCore(), ["verify", ...rest], { stdio: "inherit" });
                        return result.status ?? 1;
                }
                case "review": {
                        const result = spawnSync(findCore(), ["review", ...rest], { stdio: "inherit" });
                        return result.status ?? 1;
                }
                case "checkpoint": {
                        const result = spawnSync(findCore(), ["checkpoint", ...rest], { stdio: "inherit" });
                        return result.status ?? 1;
                }
                case "map":
                case "index":
                case "tasks":
                case "workflows":
                case "skills":
                case "memory":
                case "agents":
                case "workspaces":
                case "mcp":
                case "artifacts":
                case "autonomy": {
                        const result = spawnSync(findCore(), [cmd, ...rest], { stdio: "inherit" });
                        return result.status ?? 1;
                }
                case "version":
                case "--version":
                case "-V":
                        console.log(`${PRODUCT} v${VERSION} (harmus-cli on bun ${Bun.version})`);
                        return 0;
                case "help":
                case "--help":
                case "-h":
                        console.log(HELP);
                        return 0;
                default:
                        console.error(`harmus: unknown command ${cmd}\n`);
                        console.log(HELP);
                        return 2;
        }
}

main()
        .then((code) => process.exit(code))
        .catch((e) => {
                console.error(`harmus: ${String(e)}`);
                process.exit(1);
        });
