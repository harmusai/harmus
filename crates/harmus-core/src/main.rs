//! `harmus-core` binary: one-shot CLI (`ask`, `plan`, `verify`, `git`,
//! `models`, `tools`, `context`, `sessions`, `doctor`) and the stdio
//! JSON-RPC server used by the TypeScript host (`rpc`).

mod cli_extra;

use harmus_core::agent::{provider_for, run_planning_turn, run_turn, AgentEvent, AgentHooks};
use harmus_core::config::{instantiate, Config, ResolvedModel, TaskKind};
use harmus_core::context::{load_context_files, load_context_report, render_context};
use harmus_core::session::{Session, SessionSummary};
use harmus_core::system::build_system_prompt_for;
use harmus_core::types::StreamEvent;
use harmus_core::util::format_size;
use serde_json::json;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = run(args);
    std::process::exit(code);
}

fn run(args: Vec<String>) -> i32 {
    match args.first().map(String::as_str) {
        None | Some("help") | Some("--help") | Some("-h") => {
            print_help();
            0
        }
        Some("version") | Some("--version") | Some("-V") => {
            println!(
                "harmus-core {} — {} v{} by {}",
                env!("CARGO_PKG_VERSION"),
                harmus_core::PRODUCT,
                harmus_core::VERSION,
                harmus_core::VENDOR
            );
            0
        }
        Some("rpc") => harmus_core::rpc::serve(),
        Some("ask") => cmd_ask(&args[1..]),
        Some("plan") => cmd_plan(&args[1..]),
        Some("verify") => cmd_verify(&args[1..]),
        Some("review") => cmd_review(&args[1..]),
        Some("checkpoint") => cmd_checkpoint(&args[1..]),
        Some("map") => cmd_map(&args[1..]),
        Some("index") => cli_extra::cmd_index(&args[1..]),
        Some("skills") => cli_extra::cmd_skills(&args[1..]),
        Some("memory") => cli_extra::cmd_memory(&args[1..]),
        Some("tasks") => cli_extra::cmd_tasks(&args[1..]),
        Some("workflows") => cli_extra::cmd_workflows(&args[1..]),
        Some("agents") => cli_extra::cmd_agents(&args[1..]),
        Some("workspaces") => cli_extra::cmd_workspaces(&args[1..]),
        Some("mcp") => cli_extra::cmd_mcp(&args[1..]),
        Some("artifacts") => cli_extra::cmd_artifacts(&args[1..]),
        Some("autonomy") => cli_extra::cmd_autonomy(&args[1..]),
        Some("git") => cmd_git(&args[1..]),
        Some("models") => cmd_models(&args[1..]),
        Some("tools") => cmd_tools(),
        Some("context") => cmd_context(&args[1..]),
        Some("sessions") => cmd_sessions(&args[1..]),
        Some("doctor") => cmd_doctor(&args[1..]),
        Some(other) => {
            eprintln!("harmus-core: unknown command `{other}`");
            print_help();
            2
        }
    }
}

fn print_help() {
    println!(
        "harmus-core — the Harmus agent core

USAGE:
  harmus-core rpc                                  run the stdio JSON-RPC server (used by the harmus CLI)
  harmus-core ask <prompt> [options]               one-shot agent request
  harmus-core plan <goal> [--model id]             produce a plan without changing files
  harmus-core verify [--cwd <dir>]                 run the project's checks
  harmus-core review [--staged] [--focus <text>] [paths...]
                                                   review changes without modifying files
  harmus-core checkpoint [list|restore] [--session <id>] [--force]
                                                   inspect or restore agent-generated changes
  harmus-core map [--json]                         repository overview and dependencies
  harmus-core index [--refresh] [--json]           build or refresh the incremental repository index
  harmus-core tasks [list|show|cancel|retry] [--session <id>]
                                                   inspect or change a session's task graph
  harmus-core workflows [list|show|run <name> <goal>] [--yes]
                                                   run a reusable engineering workflow
  harmus-core skills [list|show|validate|approve|disable|enable]
                                                   inspect and manage project skills
  harmus-core memory [list|search|add|forget|prune]
                                                   inspect and manage project memory
  harmus-core agents [--json]                      list specialized subagent roles and their effective model/limits
  harmus-core workspaces [list|clean] [--json]     inspect or remove isolated task workspaces
  harmus-core artifacts [--session <id>] [--json]  inspect the artifacts agents posted
  harmus-core mcp [list] [--json]                  inspect configured MCP servers and tools
  harmus-core autonomy [--json]                    show the autonomy level and approval policy
  harmus-core git [status|diff|summary] [--cwd]    inspect the repository (read-only)
  harmus-core models [--provider <id>]             list models (API + local)
  harmus-core tools                                list built-in tools
  harmus-core context [--cwd <dir>]                list loaded markdown context files
  harmus-core sessions [list|show|search|rename|delete|stats] [--cwd <dir>]
  harmus-core doctor                               environment and self-test report
  harmus-core version                              print the version

OPTIONS for ask:
  --model <provider/model>   model to use (default: resolved from config/env)
  --cwd <dir>                working directory
  --json                     emit JSONL events instead of human output
  --max-turns <n>            cap the agent loop turns (default 48)
  --plan                     produce a plan first, then execute it
  --resume <id>              continue a saved session
  --yes                      approve destructive commands without prompting
  --no-verify                do not run automatic verification"
    );
}

pub(crate) fn flag_value(args: &[String], name: &str) -> Option<String> {
    let mut i = 0;
    while i + 1 < args.len() {
        if args[i] == name {
            return Some(args[i + 1].clone());
        }
        i += 1;
    }
    None
}

pub(crate) fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

pub(crate) fn cwd_arg(args: &[String]) -> PathBuf {
    flag_value(args, "--cwd")
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn positional(args: &[String], skip_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg.starts_with("--") {
            if skip_flags.contains(&arg.as_str()) {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        out.push(arg.clone());
        i += 1;
    }
    out
}

pub(crate) fn create_session(
    cwd: &Path,
    config: &Config,
    resolved: &ResolvedModel,
    extra_tools: &[harmus_core::types::ToolSpec],
) -> Arc<Session> {
    let context_files = load_context_files(cwd);
    let ignore_patterns = harmus_core::ignore::harmusignore_patterns(&config.project_root);
    let system_prompt =
        build_system_prompt_for(config, cwd, &context_files, extra_tools, &ignore_patterns);
    let session = Arc::new(Session::new(
        cwd.to_path_buf(),
        config.project_root.clone(),
        resolved.id(),
        context_files,
        system_prompt,
    ));
    session.set_context_window(config.context_window_for(resolved));
    session.set_pre_dirty(harmus_core::git::dirty_paths(&config.project_root));
    session
}

pub(crate) fn approval_hook(
    auto_approve: bool,
) -> Box<dyn Fn(&harmus_core::security::ApprovalRequest) -> bool + Send> {
    Box::new(move |request| {
        if auto_approve {
            return true;
        }
        if !std::io::stdin().is_terminal() {
            eprintln!(
                "harmus-core: refusing `{}` without approval ({}); rerun with --yes to allow it",
                request.command, request.detail
            );
            return false;
        }
        eprint!(
            "\nRun this command? ({})\n  {}\n[y/N] ",
            request.detail, request.command
        );
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err() {
            return false;
        }
        matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
    })
}

fn cmd_ask(args: &[String]) -> i32 {
    let json_mode = has_flag(args, "--json");
    let plan_first = has_flag(args, "--plan");
    let auto_approve = has_flag(args, "--yes");
    let cwd = harmus_core::util::absolute(&cwd_arg(args));
    let mut config = Config::load(&cwd);
    if let Some(n) = flag_value(args, "--max-turns").and_then(|v| v.parse::<u32>().ok()) {
        config.max_turns = n;
    }
    if has_flag(args, "--no-verify") {
        config.verify.auto = false;
    }
    let flags = ["--model", "-m", "--cwd", "--max-turns", "--resume"];
    let prompt = positional(args, &flags).join(" ");
    let resume = flag_value(args, "--resume");

    let (session, resolved) = if let Some(id) = resume.as_deref() {
        let Some(summary) = harmus_core::session::find_session(&config.project_root, id) else {
            eprintln!("harmus-core: no session matching `{id}`");
            return 1;
        };
        let model = flag_value(args, "--model");
        let context_files = load_context_files(&cwd);
        let ignore_patterns = harmus_core::ignore::harmusignore_patterns(&config.project_root);
        let system_prompt =
            build_system_prompt_for(&config, &cwd, &context_files, &[], &ignore_patterns);
        let session = match Session::resume(
            &summary.path,
            cwd.clone(),
            config.project_root.clone(),
            context_files,
            system_prompt,
            model,
        ) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                eprintln!("harmus-core: cannot resume: {e}");
                return 1;
            }
        };
        let resolved = match config.resolve_task_model(
            harmus_core::config::TaskKind::Implementation,
            Some(&session.model_id()),
        ) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("harmus-core: {e}");
                return 1;
            }
        };
        session.set_context_window(config.context_window_for(&resolved));
        session.set_pre_dirty(harmus_core::git::dirty_paths(&config.project_root));
        (session, resolved)
    } else {
        let model = flag_value(args, "--model")
            .or_else(|| {
                config
                    .routing
                    .for_task(harmus_core::config::TaskKind::Implementation)
                    .map(str::to_string)
            })
            .or_else(|| config.model.clone());
        let resolved = match config.resolve_model(model.as_deref()) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("harmus-core: {e}");
                eprintln!("  fix: `harmus models` to pick a model, or export an API key");
                return 1;
            }
        };
        (create_session(&cwd, &config, &resolved, &[]), resolved)
    };

    if prompt.trim().is_empty() {
        if resume.is_some() {
            print_session(&session);
            return 0;
        }
        eprintln!("harmus-core ask: missing prompt");
        return 2;
    }

    if !json_mode {
        eprintln!(
            "# Harmus ({}) — cwd {}{}",
            resolved.id(),
            cwd.display(),
            if resume.is_some() {
                format!(", resumed {}", session.id)
            } else {
                String::new()
            }
        );
    }

    let provider = provider_for(&resolved);
    let mut hooks = AgentHooks {
        emit: Box::new(move |event: AgentEvent| print_event(&event, json_mode, false)),
        external: None,
        approve: Some(approval_hook(auto_approve)),
    };

    if plan_first {
        let mut planning_hooks = AgentHooks {
            emit: Box::new(move |event: AgentEvent| print_event(&event, json_mode, true)),
            external: None,
            approve: None,
        };
        match run_planning_turn(
            &session,
            provider.as_ref(),
            &config,
            &prompt,
            &mut planning_hooks,
        ) {
            Ok(plan) => {
                if !json_mode {
                    eprintln!("\n{}\n", plan.render());
                }
            }
            Err(e) => {
                if e == "cancelled" {
                    return 130;
                }
                if json_mode {
                    println!("{}", json!({ "type": "error", "message": e }));
                } else {
                    eprintln!("# planning error: {e}");
                }
                return 1;
            }
        }
    }

    match run_turn(
        &session,
        provider.as_ref(),
        &config,
        &[],
        &prompt,
        &mut hooks,
    ) {
        Ok(outcome) => {
            let success = outcome
                .report
                .as_ref()
                .map(|report| report.success)
                .unwrap_or(outcome.verified != Some(false));
            if !json_mode {
                let usage = outcome.usage;
                eprintln!(
                    "\n# done: {}, {}, {} in / {} out tokens",
                    harmus_core::util::plural(outcome.turns as usize, "turn"),
                    harmus_core::util::plural(outcome.tool_calls as usize, "tool call"),
                    usage.input_tokens,
                    usage.output_tokens
                );
                if let Some(report) = &outcome.verification {
                    eprintln!("# {}", report.summary_line());
                }
                if !outcome.changes.is_empty() {
                    eprintln!("# {} file(s) changed this session", outcome.changes.len());
                    if outcome.verified.is_none() {
                        eprintln!("# warning: these changes are unverified");
                    }
                }
                if let Some(report) = &outcome.report {
                    if !report.remaining.is_empty() {
                        eprintln!("# remaining issues:");
                        for issue in &report.remaining {
                            eprintln!("#   - {issue}");
                        }
                    }
                }
                if let Some(git) = &outcome.git {
                    for line in git.lines().take(12) {
                        eprintln!("# git: {line}");
                    }
                }
                eprintln!("# session: {}", session.path.display());
            } else {
                println!(
                    "{}",
                    json!({
                        "type": "done",
                        "turns": outcome.turns,
                        "toolCalls": outcome.tool_calls,
                        "usage": outcome.usage,
                        "verified": outcome.verified,
                        "verification": outcome.verification,
                        "changes": outcome.changes,
                        "plan": outcome.plan.map(|p| p.to_json()),
                        "report": outcome.report,
                        "git": outcome.git,
                        "session": session.path.to_string_lossy(),
                    })
                );
            }
            if success {
                0
            } else {
                1
            }
        }
        Err(e) => {
            if e == "cancelled" {
                return 130;
            }
            if json_mode {
                println!("{}", json!({ "type": "error", "message": e }));
            } else {
                eprintln!("# error: {e}");
            }
            1
        }
    }
}

fn cmd_plan(args: &[String]) -> i32 {
    let json_mode = has_flag(args, "--json");
    let cwd = harmus_core::util::absolute(&cwd_arg(args));
    let config = Config::load(&cwd);
    let model = flag_value(args, "--model")
        .or_else(|| {
            config
                .routing
                .for_task(harmus_core::config::TaskKind::Planning)
                .map(str::to_string)
        })
        .or_else(|| config.model.clone());
    let resolved = match config.resolve_model(model.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("harmus-core: {e}");
            return 1;
        }
    };
    let goal = positional(args, &["--model", "-m", "--cwd"]).join(" ");
    if goal.trim().is_empty() {
        eprintln!("harmus-core plan: missing goal");
        return 2;
    }
    let session = create_session(&cwd, &config, &resolved, &[]);
    let provider = provider_for(&resolved);
    let mut hooks = AgentHooks {
        emit: Box::new(move |event: AgentEvent| print_event(&event, json_mode, true)),
        external: None,
        approve: None,
    };
    match run_planning_turn(&session, provider.as_ref(), &config, &goal, &mut hooks) {
        Ok(plan) => {
            if json_mode {
                println!(
                    "{}",
                    json!({ "type": "plan", "plan": plan.to_json(), "session": session.path.to_string_lossy() })
                );
            } else {
                println!("{}", plan.render());
                eprintln!("\n# plan saved to {}", session.path.display());
            }
            0
        }
        Err(e) => {
            if json_mode {
                println!("{}", json!({ "type": "error", "message": e }));
            } else {
                eprintln!("harmus-core plan: {e}");
            }
            1
        }
    }
}

pub(crate) fn print_event(event: &AgentEvent, json_mode: bool, suppress_text: bool) {
    if json_mode {
        if suppress_text && matches!(event, AgentEvent::TextDelta { .. }) {
            return;
        }
        println!("{}", event.to_json());
        return;
    }
    match event {
        AgentEvent::TextDelta { text } => {
            if suppress_text {
                return;
            }
            let mut out = std::io::stdout();
            let _ = out.write_all(text.as_bytes());
            let _ = out.flush();
        }
        AgentEvent::ToolStart { name, input } => {
            let preview = harmus_core::tools::input_preview(name, input);
            let preview = preview.chars().take(90).collect::<String>();
            eprintln!("\n● {name} — {preview}");
        }
        AgentEvent::ToolEnd {
            name,
            output,
            error,
            duration_ms,
        } => {
            let clipped = output.lines().take(4).collect::<Vec<&str>>().join("\n");
            let mark = if *error { "error" } else { "ok" };
            eprintln!(
                "  ↳ {name} {mark} ({}): {}",
                harmus_core::util::format_duration_ms(*duration_ms),
                harmus_core::util::truncate_str(&clipped, 600)
            );
        }
        AgentEvent::Plan { plan } => {
            if let Some(plan) = harmus_core::plan::Plan::from_json(plan) {
                eprintln!("\n{}", plan.render());
            }
        }
        AgentEvent::Compaction {
            removed,
            kept,
            before_tokens,
            after_tokens,
        } => {
            eprintln!(
                "\n# compacted {removed} message(s), kept {kept} ({before_tokens} → {after_tokens} tokens)"
            );
        }
        AgentEvent::Verification { summary, .. } => eprintln!("# {summary}"),
        AgentEvent::Subagent {
            role,
            status,
            summary,
        } => eprintln!("\n# subagent {role} {status}: {summary}"),
        AgentEvent::Task {
            id,
            title,
            agent,
            status,
            summary,
        } => {
            let agent = if agent.is_empty() {
                "-"
            } else {
                agent.as_str()
            };
            eprintln!(
                "# task {id} [{status}] {title} ({agent}){}",
                if summary.is_empty() {
                    String::new()
                } else {
                    format!(": {summary}")
                }
            );
        }
        AgentEvent::Workflow {
            name,
            status,
            summary,
        } => eprintln!("\n# workflow {name} {status}: {summary}"),
        AgentEvent::TaskProgress {
            id,
            agent,
            turns,
            tool_calls,
            tokens,
            elapsed_ms,
        } => eprintln!(
            "# progress {id} ({agent}): {turns} turn(s), {tool_calls} tool call(s), {tokens} token(s), {}",
            harmus_core::util::format_duration_ms(*elapsed_ms)
        ),
        AgentEvent::Artifact {
            task_id,
            kind,
            title,
        } => eprintln!("# artifact {task_id} {kind}: {title}"),
        AgentEvent::Integration {
            task_id,
            status,
            summary,
        } => eprintln!("# integration {task_id} {status}: {summary}"),
        AgentEvent::Notice { text } => eprintln!("# {text}"),
        AgentEvent::Usage { .. } | AgentEvent::TurnStart { .. } | AgentEvent::TurnEnd { .. } => {}
    }
}

fn print_session(session: &Session) {
    let usage = session.usage_snapshot();
    println!("session {} — {}", session.id, session.model_id());
    if let Some(name) = session.name() {
        println!("  name       : {name}");
    }
    println!("  transcript : {}", session.path.display());
    println!("  messages   : {}", session.message_count());
    println!(
        "  tokens     : {} in / {} out",
        usage.input_tokens, usage.output_tokens
    );
    println!(
        "  context    : {} / {} ({}%)",
        harmus_core::compact::history_tokens(&session.messages(), &session.system_prompt),
        session.context_window(),
        (harmus_core::compact::history_tokens(&session.messages(), &session.system_prompt) as f64
            / session.context_window().max(1) as f64
            * 100.0) as u64
    );
    if let Some(plan) = session.plan() {
        println!("\n{}", plan.render());
    }
}

fn cmd_verify(args: &[String]) -> i32 {
    let cwd = harmus_core::util::absolute(&cwd_arg(args));
    let config = Config::load(&cwd);
    let profile = harmus_core::verify::detect(&config.project_root, &config.verify);
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let report = harmus_core::verify::run_verification(
        &profile,
        &cwd,
        &cancel,
        std::time::Duration::from_secs(config.verify.timeout_secs),
    );
    print!("{}", report.render());
    if report.skipped || report.ok {
        0
    } else {
        1
    }
}

fn cmd_review(args: &[String]) -> i32 {
    let cwd = cwd_arg(args);
    let config = Config::load(&cwd);
    let staged = has_flag(args, "--staged");
    let focus = flag_value(args, "--focus").unwrap_or_default();
    let paths = positional(args, &["--cwd", "--focus", "--model"]);
    let resolved = match flag_value(args, "--model") {
        Some(model) => config.resolve_model(Some(&model)),
        None => config.resolve_task_model(TaskKind::Review, None),
    };
    let resolved = match resolved {
        Ok(model) => model,
        Err(e) => {
            eprintln!("# review: {e}");
            return 2;
        }
    };
    let provider = provider_for(&resolved);
    let cancel = AtomicBool::new(false);
    match harmus_core::review::review(
        &config.project_root,
        &config,
        provider.as_ref(),
        staged,
        &paths,
        &focus,
        &cancel,
    ) {
        Ok(report) => {
            if has_flag(args, "--json") {
                println!("{}", report.to_json());
            } else {
                print!("{}", report.render());
                eprintln!("# reviewed with {}", resolved.id());
            }
            if report.ok() {
                0
            } else {
                1
            }
        }
        Err(e) => {
            eprintln!("# review failed: {e}");
            1
        }
    }
}

fn cmd_checkpoint(args: &[String]) -> i32 {
    let cwd = cwd_arg(args);
    let config = Config::load(&cwd);
    let root = config.project_root;
    let sub = positional(args, &["--cwd", "--session"])
        .first()
        .cloned()
        .unwrap_or_else(|| "list".into());
    let session_id = match flag_value(args, "--session")
        .or_else(|| harmus_core::checkpoint::latest_session(&root))
    {
        Some(id) => id,
        None => {
            eprintln!("# no checkpoints found");
            return 1;
        }
    };
    match sub.as_str() {
        "list" => {
            let entries = harmus_core::checkpoint::list(&root, &session_id);
            if has_flag(args, "--json") {
                println!("{}", json!({ "sessionId": session_id, "entries": entries }));
            } else {
                println!("checkpoints for session {session_id}");
                if entries.is_empty() {
                    println!("  none");
                }
                for entry in entries {
                    println!(
                        "  [{}] {} ({}, {})",
                        entry.action, entry.relative, entry.tool, entry.at
                    );
                }
            }
            0
        }
        "restore" => {
            let force = has_flag(args, "--force");
            match harmus_core::checkpoint::restore(&root, &session_id, force) {
                Ok(report) => {
                    if has_flag(args, "--json") {
                        println!(
                            "{}",
                            json!({ "report": report, "rendered": report.render() })
                        );
                    } else {
                        print!("{}", report.render());
                    }
                    if report.conflicts.is_empty() {
                        0
                    } else {
                        1
                    }
                }
                Err(e) => {
                    eprintln!("# restore failed: {e}");
                    1
                }
            }
        }
        other => {
            eprintln!("harmus-core checkpoint: unknown subcommand `{other}` (list, restore)");
            2
        }
    }
}

fn cmd_map(args: &[String]) -> i32 {
    let cwd = cwd_arg(args);
    let config = Config::load(&cwd);
    let overview = harmus_core::repo::overview(&config.project_root);
    if has_flag(args, "--json") {
        println!("{}", serde_json::to_value(&overview).unwrap_or_default());
        return 0;
    }
    println!("repository: {}", overview.root);
    println!(
        "  {} file(s), {}",
        overview.file_count,
        format_size(overview.total_bytes)
    );
    if !overview.languages.is_empty() {
        let languages = overview
            .languages
            .iter()
            .take(8)
            .map(|l| format!("{} ({} files)", l.name, l.files))
            .collect::<Vec<_>>()
            .join(", ");
        println!("  languages   : {languages}");
    }
    for (label, values) in [
        ("build", &overview.build_systems),
        ("packages", &overview.package_managers),
        ("frameworks", &overview.frameworks),
        ("entry points", &overview.entry_points),
        ("tests", &overview.test_roots),
        ("config", &overview.config_files),
    ] {
        if !values.is_empty() {
            println!("  {label:<12}: {}", values.join(", "));
        }
    }
    if !overview.dependencies.is_empty() {
        println!(
            "  dependencies: {}",
            overview
                .dependencies
                .iter()
                .take(20)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    0
}

fn cmd_git(args: &[String]) -> i32 {
    let cwd = harmus_core::util::absolute(&cwd_arg(args));
    let action = positional(args, &["--cwd", "--path"])
        .first()
        .cloned()
        .unwrap_or_else(|| "summary".into());
    let path = flag_value(args, "--path");
    let result = match action.as_str() {
        "status" => harmus_core::git::status(&cwd).map(|entries| {
            let mut out = String::new();
            for entry in entries {
                out.push_str(&format!("{} {}\n", entry.code, entry.path));
            }
            if out.is_empty() {
                out.push_str("working tree clean");
            }
            out
        }),
        "diff" => harmus_core::git::diff(&cwd, false, path.as_deref(), has_flag(args, "--stat")),
        "summary" => {
            Ok(harmus_core::git::summary(&cwd).unwrap_or_else(|| "not a git repository".into()))
        }
        other => {
            eprintln!("harmus-core git: unknown action `{other}` (status, diff, summary)");
            return 2;
        }
    };
    match result {
        Ok(out) => {
            print!("{out}");
            if !out.ends_with('\n') {
                println!();
            }
            0
        }
        Err(e) => {
            eprintln!("harmus-core git: {e}");
            1
        }
    }
}

fn cmd_models(args: &[String]) -> i32 {
    let cwd = harmus_core::util::absolute(&cwd_arg(args));
    let config = Config::load(&cwd);
    let provider_filter = flag_value(args, "--provider");
    let mut rows: Vec<(String, String, String)> = Vec::new();
    for def in config.provider_defs() {
        if let Some(p) = &provider_filter {
            if *p != def.id {
                continue;
            }
        }
        let resolved = ResolvedModel {
            def: def.clone(),
            model: String::new(),
        };
        let provider = instantiate(&resolved);
        let models = provider.list_models().unwrap_or_default();
        let reachable = models.len();
        for m in models.iter().take(100) {
            rows.push((
                m.id.clone(),
                format!("{:?}", m.kind),
                m.context
                    .map(|c| format!("{:>8}", format_size(c)))
                    .unwrap_or_default(),
            ));
        }
        if reachable == 0 {
            rows.push((format!("{}/—", def.id), "offline".into(), String::new()));
        }
    }
    if let Some(mock) = harmus_core::providers::mock::try_instantiate_mock("mock/echo") {
        if let Ok(models) = mock.list_models() {
            for m in models {
                rows.push((m.id, "local".into(), String::new()));
            }
        }
    }
    println!("{:<46} {:<7} CONTEXT", "MODEL", "KIND");
    for (id, kind, ctx) in rows {
        println!("{:<46} {:<7} {ctx}", id, kind);
    }
    0
}

fn cmd_tools() -> i32 {
    println!("{:<12} DESCRIPTION", "TOOL");
    for t in harmus_core::tools::builtin_tools() {
        let desc: String = t.description().chars().take(120).collect();
        println!("{:<12} {desc}", t.name());
    }
    0
}

fn cmd_context(args: &[String]) -> i32 {
    let cwd = harmus_core::util::absolute(&cwd_arg(args));
    let config = Config::load(&cwd);
    let budget = config
        .resolve_task_model(TaskKind::Implementation, None)
        .ok()
        .map(|resolved| config.context_window_for(&resolved))
        .unwrap_or(0);
    let report = load_context_report(&cwd, budget);
    if has_flag(args, "--json") {
        let files: Vec<serde_json::Value> = report
            .files
            .iter()
            .map(|f| {
                json!({
                    "path": f.path.to_string_lossy(),
                    "role": f.role,
                    "bytes": f.bytes(),
                    "tokens": f.tokens(),
                })
            })
            .collect();
        let omitted: Vec<serde_json::Value> = report
            .omitted
            .iter()
            .map(
                |o| json!({ "path": o.path.to_string_lossy(), "role": o.role, "reason": o.reason }),
            )
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "cwd": cwd,
                "files": files,
                "omitted": omitted,
                "totalBytes": report.total_bytes,
                "totalTokens": report.total_tokens,
                "budgetTokens": report.budget_tokens,
                "budgetPercent": report.budget_percent(),
            }))
            .unwrap_or_else(|_| "{}".into())
        );
        return 0;
    }
    if report.files.is_empty() {
        println!("(no markdown context files found)");
        println!("  create harmus.md — or run `harmus init` from the TypeScript CLI");
    } else {
        println!("MARKDOWN CONTEXT FILES for {}", cwd.display());
        println!("  {:>8} {:>8}  {:<14} PATH", "BYTES", "~TOKENS", "ROLE");
        for f in report.files.iter() {
            println!(
                "  {:>8} {:>8}  {:<14} {}",
                format_size(f.bytes() as u64),
                f.tokens(),
                f.role,
                f.path.display()
            );
        }
        match report.budget_percent() {
            Some(percent) => println!(
                "\n  total: {} bytes, ~{} tokens ({:.1}% of a {} token window)",
                report.total_bytes, report.total_tokens, percent, report.budget_tokens
            ),
            None => println!(
                "\n  total: {} bytes, ~{} tokens (context window unknown)",
                report.total_bytes, report.total_tokens
            ),
        }
    }
    if !report.omitted.is_empty() {
        println!("\nOMITTED");
        for o in &report.omitted {
            println!("  {} ({}) — {}", o.path.display(), o.role, o.reason);
        }
    }
    if has_flag(args, "--render") {
        println!("\n--- rendered ---\n{}", render_context(&report.files));
    }
    0
}

fn print_sessions(sessions: &[SessionSummary]) {
    if sessions.is_empty() {
        println!("(no saved sessions)");
        return;
    }
    println!(
        "{:<26} {:<24} {:>7} {:>9} PREVIEW",
        "ID", "NAME/MODEL", "MSGS", "TOKENS"
    );
    for s in sessions.iter().take(50) {
        let label = s.name.clone().unwrap_or_else(|| s.model.clone());
        let tokens = s.input_tokens + s.output_tokens;
        println!(
            "{:<26} {:<24} {:>7} {:>9} {}",
            s.id,
            label.chars().take(24).collect::<String>(),
            s.message_count,
            tokens,
            s.preview
        );
        if let Some(plan) = &s.plan {
            println!("{:<26} plan: {plan}", "");
        }
    }
}

fn cmd_sessions(args: &[String]) -> i32 {
    let cwd = harmus_core::util::absolute(&cwd_arg(args));
    let config = Config::load(&cwd);
    let root = config.project_root.clone();
    let action = positional(args, &["--cwd"])
        .first()
        .cloned()
        .unwrap_or_else(|| "list".into());

    match action.as_str() {
        "list" => {
            let sessions = harmus_core::session::list_sessions(&root);
            print_sessions(&sessions);
            0
        }
        "show" => {
            let Some(id) = positional(args, &["--cwd"]).get(1).cloned() else {
                eprintln!("harmus-core sessions show <id>");
                return 2;
            };
            let Some(summary) = harmus_core::session::find_session(&root, &id) else {
                eprintln!("harmus-core: no session matching `{id}`");
                return 1;
            };
            match harmus_core::session::load_transcript(&summary.path) {
                Ok(transcript) => {
                    for message in transcript.messages {
                        for block in message.content {
                            match block {
                                harmus_core::types::ContentBlock::Text { text } => {
                                    let mark = if message.role == harmus_core::types::Role::User {
                                        "›"
                                    } else {
                                        "‹"
                                    };
                                    println!("{mark} {text}");
                                }
                                harmus_core::types::ContentBlock::ToolUse {
                                    name, input, ..
                                } => {
                                    println!(
                                        "  ● {name} {}",
                                        harmus_core::util::truncate_str(&input.to_string(), 160)
                                    );
                                }
                                harmus_core::types::ContentBlock::ToolResult {
                                    content,
                                    is_error,
                                    ..
                                } => {
                                    let mark = if is_error.unwrap_or(false) {
                                        "✗"
                                    } else {
                                        "↳"
                                    };
                                    println!(
                                        "  {mark} {}",
                                        harmus_core::util::truncate_str(
                                            content.lines().next().unwrap_or(""),
                                            160
                                        )
                                    );
                                }
                            }
                        }
                    }
                    0
                }
                Err(e) => {
                    eprintln!("harmus-core: {e}");
                    1
                }
            }
        }
        "search" => {
            let Some(query) = positional(args, &["--cwd"]).get(1).cloned() else {
                eprintln!("harmus-core sessions search <query>");
                return 2;
            };
            let matches = harmus_core::session::search_sessions(&root, &query, 100);
            if matches.is_empty() {
                println!("(no matches)");
            }
            for m in matches {
                println!("{} [{}] line {}: {}", m.id, m.role, m.line, m.text);
            }
            0
        }
        "rename" => {
            let pos = positional(args, &["--cwd"]);
            let (Some(id), Some(name)) = (pos.get(1), pos.get(2)) else {
                eprintln!("harmus-core sessions rename <id> <name>");
                return 2;
            };
            match harmus_core::session::rename_session(&root, id, name) {
                Ok(s) => {
                    println!("renamed {} → {}", s.id, name);
                    0
                }
                Err(e) => {
                    eprintln!("harmus-core: {e}");
                    1
                }
            }
        }
        "delete" => {
            let Some(id) = positional(args, &["--cwd"]).get(1).cloned() else {
                eprintln!("harmus-core sessions delete <id>");
                return 2;
            };
            match harmus_core::session::delete_session(&root, &id) {
                Ok(s) => {
                    println!("deleted {}", s.id);
                    0
                }
                Err(e) => {
                    eprintln!("harmus-core: {e}");
                    1
                }
            }
        }
        "stats" => {
            let Some(id) = positional(args, &["--cwd"]).get(1).cloned() else {
                eprintln!("harmus-core sessions stats <id>");
                return 2;
            };
            let Some(summary) = harmus_core::session::find_session(&root, &id) else {
                eprintln!("harmus-core: no session matching `{id}`");
                return 1;
            };
            println!("session      : {}", summary.id);
            if let Some(name) = summary.name {
                println!("name         : {name}");
            }
            println!("model        : {}", summary.model);
            println!("messages     : {}", summary.message_count);
            println!(
                "tokens       : {} in / {} out",
                summary.input_tokens, summary.output_tokens
            );
            println!("created      : {}", summary.created_at);
            println!("updated      : {}", summary.updated_at);
            if let Some(plan) = summary.plan {
                println!("plan         : {plan}");
            }
            0
        }
        other => {
            eprintln!("harmus-core sessions: unknown action `{other}` (list, show, search, rename, delete, stats)");
            2
        }
    }
}

fn cmd_doctor(args: &[String]) -> i32 {
    let cwd = harmus_core::util::absolute(&cwd_arg(args));
    let config = Config::load(&cwd);
    let mut failures = 0;

    println!("Harmus doctor — core {}", harmus_core::VERSION);
    println!("  product    : {}", harmus_core::PRODUCT);
    println!("  core       : OK (rust, this binary)");
    println!("  cwd        : {}", cwd.display());
    println!("  project    : {}", config.project_root.display());
    println!(
        "  global dir : {}",
        harmus_core::util::global_agent_dir().display()
    );

    match config.resolve_model(None) {
        Ok(r) => {
            let caps = config.capabilities_for(&r);
            println!(
                "  model      : {} ({:?}, context {}, tools {})",
                r.id(),
                r.kind(),
                config.context_window_for(&r),
                r.def.tools_enabled()
            );
            println!(
                "  capabilities: tools={}, streaming={}, structured={}, vision={}",
                caps.tools, caps.streaming, caps.structured_output, caps.vision
            );
        }
        Err(e) => {
            println!("  model      : NOT RESOLVED — {e}");
            failures += 1;
        }
    }

    let files = load_context_files(&cwd);
    println!("  context    : {} markdown file(s)", files.len());
    for f in files.iter().take(10) {
        println!("    - {} [{}]", f.path.display(), f.role);
    }

    match harmus_core::git::repo_root(&cwd) {
        Some(root) => println!(
            "  git        : {} on {}",
            root.display(),
            harmus_core::git::branch(&cwd).unwrap_or_else(|| "(detached)".into())
        ),
        None => println!("  git        : not a repository"),
    }

    let skills = harmus_core::skills::discover(&config.project_root);
    println!(
        "  skills     : {} found, {} active, {} error(s)",
        skills.skills.len(),
        skills.active().len(),
        skills.errors()
    );
    let memory = harmus_core::memory::load(&config.project_root);
    println!(
        "  memory     : {} entr{}",
        memory.entries.len(),
        if memory.entries.len() == 1 {
            "y"
        } else {
            "ies"
        }
    );
    let index_path = harmus_core::index::index_path(&config.project_root);
    println!(
        "  index      : {}",
        if index_path.is_file() {
            format!("cached at {}", index_path.display())
        } else {
            "not built yet (run `harmus index`)".to_string()
        }
    );

    let profile = harmus_core::verify::detect(&config.project_root, &config.verify);
    println!("  project    : {}", profile.kind.as_str());
    println!(
        "  verify     : {}",
        if profile.verify_commands.is_empty() {
            "no checks detected".to_string()
        } else {
            profile.verify_commands.join("; ")
        }
    );
    println!(
        "  tests      : {}",
        if profile.test_commands.is_empty() {
            "no test command detected".to_string()
        } else {
            profile.test_commands.join("; ")
        }
    );
    println!(
        "  context    : compact at {:.0}% of {} tokens, keep {} recent",
        config.compact_threshold * 100.0,
        config
            .context_window
            .unwrap_or(harmus_core::config::DEFAULT_CONTEXT_WINDOW),
        config.compact_keep_recent
    );
    println!(
        "  security   : autonomy={}, confirmBash={}, allowDestructive={}, workspaceOnly={}",
        config.autonomy.as_str(),
        config.confirm_bash,
        config.allow_destructive,
        !config.allow_outside_workspace
    );
    println!(
        "  routing    : {}",
        if config.routing.is_empty() {
            "single model for all roles".to_string()
        } else {
            [
                ("planning", config.routing.planning.as_deref()),
                ("implementation", config.routing.implementation.as_deref()),
                ("review", config.routing.review.as_deref()),
                ("summarization", config.routing.summarization.as_deref()),
            ]
            .iter()
            .filter_map(|(role, model)| model.map(|m| format!("{role}={m}")))
            .collect::<Vec<_>>()
            .join(", ")
        }
    );
    println!(
        "  subagents  : {} (max delegations {}, max steps {}, implementation {})",
        if config.subagents.enabled {
            "enabled (experimental)"
        } else {
            "disabled"
        },
        config.subagents.max_delegations,
        config.subagents.max_steps,
        if config.subagents.allow_implementation {
            "allowed"
        } else {
            "blocked"
        }
    );
    println!(
        "  checkpoints: {} (turn timeout {}s)",
        if config.checkpoints { "on" } else { "off" },
        config.turn_timeout_secs
    );

    for id in ["ollama", "local"] {
        if let Some(def) = config.provider_def(id) {
            let up = harmus_core::providers::probe_local(&def.base_url);
            println!(
                "  {id:<10}: {}",
                if up { "reachable" } else { "not reachable" }
            );
        }
    }

    let mock = harmus_core::providers::mock::try_instantiate_mock("mock/tools").unwrap();
    let session = Arc::new(Session::new(
        cwd.clone(),
        config.project_root.clone(),
        "mock/tools".into(),
        files,
        "self-test".into(),
    ));
    let mut hooks = AgentHooks::noop();
    let request = harmus_core::providers::ChatRequest {
        messages: &[harmus_core::types::Message::user_text("self test")],
        system: "self test",
        tools: &[],
        max_tokens: 64,
    };
    let mut emit = |_e: StreamEvent| {};
    let stream_ok = mock.chat(&request, &mut emit, &session.cancel).is_ok();
    println!(
        "  agent loop : {}",
        if stream_ok {
            "OK (mock stream)"
        } else {
            "FAIL"
        }
    );
    if !stream_ok {
        failures += 1;
    }

    let mut config_selftest = config.clone();
    config_selftest.verify.auto = false;
    let outcome = run_turn(
        &session,
        mock.as_ref(),
        &config_selftest,
        &[],
        "self test: echo hi and finish",
        &mut hooks,
    );
    match outcome {
        Ok(o) => {
            let ok = o.tool_calls >= 1 && o.turns >= 2;
            println!(
                "  tool loop  : {} ({} turns, {} tool calls)",
                if ok { "OK" } else { "FAIL" },
                o.turns,
                o.tool_calls
            );
            if !ok {
                failures += 1;
            }
        }
        Err(e) => {
            println!("  tool loop  : FAIL — {e}");
            failures += 1;
        }
    }

    if failures > 0 {
        println!("\n{failures} check(s) failed");
        1
    } else {
        println!("\nall checks passed");
        0
    }
}
