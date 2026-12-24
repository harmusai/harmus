//! Subcommands for the v0.6.0 orchestration surfaces: the repository index,
//! skills, memory, the persisted task graph, workflows, agent roles, and the
//! autonomy policy.
//!
//! These read and write the same state the agent loop uses, so the output never
//! drifts from what the agent sees.

use std::path::Path;

use harmus_core::config::{Config, TaskKind};
use harmus_core::session::SessionSummary;
use serde_json::{json, Value};

use crate::{
    approval_hook, create_session, cwd_arg, flag_value, has_flag, positional, print_event,
};

pub fn cmd_index(args: &[String]) -> i32 {
    let cwd = cwd_arg(args);
    let config = Config::load(&cwd);
    if !config.index.enabled {
        eprintln!("# the repository index is disabled (index.enabled = false)");
    }
    let (index, stats) = harmus_core::index::refresh(
        &config.project_root,
        has_flag(args, "--refresh"),
        config.index.max_files,
    );
    if has_flag(args, "--json") {
        println!(
            "{}",
            json!({
                "stats": stats,
                "files": index.files.len(),
                "edges": index.edges.len(),
                "entryPoints": index.entry_points(),
                "modules": index.modules(),
                "builtAt": index.built_at,
            })
        );
        return 0;
    }
    println!("{}", stats.summary_line());
    println!("  root        : {}", index.root);
    println!("  built at    : {}", index.built_at);
    if !index.entry_points().is_empty() {
        println!("  entry points: {}", index.entry_points().join(", "));
    }
    let modules = index.modules();
    if !modules.is_empty() {
        println!("  modules:");
        for (name, summary) in modules.iter().take(20) {
            println!(
                "    {:<24} {} file(s), {} symbol(s)",
                name, summary.files, summary.symbols
            );
        }
    }
    0
}

fn print_skill_issues(issues: &[harmus_core::skills::SkillIssue]) {
    if issues.is_empty() {
        return;
    }
    println!("\nDiagnostics:");
    for issue in issues {
        println!("  [{}] {}: {}", issue.severity, issue.path, issue.message);
    }
}

pub fn cmd_skills(args: &[String]) -> i32 {
    const FLAGS: &[&str] = &["--cwd"];
    let cwd = cwd_arg(args);
    let config = Config::load(&cwd);
    let catalog = harmus_core::skills::discover(&config.project_root);
    let words = positional(args, FLAGS);
    match words.first().map(String::as_str) {
        None | Some("list") => {
            if has_flag(args, "--json") {
                println!(
                    "{}",
                    json!({ "skills": catalog.skills, "issues": catalog.issues })
                );
                return 0;
            }
            if catalog.skills.is_empty() {
                println!(
                    "No skills found. Add Markdown files under {} to create one.",
                    config.project_root.join(".harmus/skills").display()
                );
            } else {
                println!("{:<24} {:<9} {:<9} DESCRIPTION", "NAME", "STATUS", "SCOPE");
                for skill in &catalog.skills {
                    println!("{}", skill.summary_line());
                }
            }
            print_skill_issues(&catalog.issues);
            i32::from(catalog.errors() > 0)
        }
        Some("validate") => {
            let mut failed = 0;
            for skill in &catalog.skills {
                let issues = harmus_core::skills::validate(skill);
                if issues.iter().any(|issue| issue.is_error()) {
                    failed += 1;
                    println!("FAIL {}", skill.name);
                } else {
                    println!("ok   {}", skill.name);
                }
                for issue in issues {
                    println!("     [{}] {}", issue.severity, issue.message);
                }
            }
            print_skill_issues(&catalog.issues);
            if has_flag(args, "--json") {
                println!(
                    "{}",
                    json!({ "skills": catalog.skills.len(), "failed": failed, "issues": catalog.issues })
                );
            }
            i32::from(failed > 0)
        }
        Some("show") => {
            let Some(name) = words.get(1) else {
                eprintln!("usage: harmus-core skills show <name>");
                return 2;
            };
            let Some(skill) = catalog.find(name) else {
                eprintln!("# no skill named `{name}`");
                return 1;
            };
            if has_flag(args, "--json") {
                println!(
                    "{}",
                    json!({
                        "skill": skill,
                        "issues": harmus_core::skills::validate(skill),
                        "blocker": harmus_core::skills::activation_blocker(skill),
                    })
                );
            } else {
                print!("{}", skill.render());
                println!(
                    "\nstatus: {}\nscope: {}\npath: {}",
                    skill.status.as_str(),
                    skill.scope.as_str(),
                    skill.path
                );
                if let Some(blocker) = harmus_core::skills::activation_blocker(skill) {
                    println!("blocked: {blocker}");
                }
            }
            0
        }
        Some(action @ ("approve" | "enable" | "disable")) => {
            let Some(name) = words.get(1) else {
                eprintln!("usage: harmus-core skills {action} <name>");
                return 2;
            };
            let status = if action == "disable" {
                harmus_core::skills::SkillStatus::Disabled
            } else {
                harmus_core::skills::SkillStatus::Active
            };
            match harmus_core::skills::set_status(&config.project_root, name, status) {
                Ok(path) => {
                    println!("{}: {} → {}", name, path.display(), status.as_str());
                    0
                }
                Err(error) => {
                    eprintln!("# {error}");
                    1
                }
            }
        }
        Some(other) => {
            eprintln!(
                "harmus-core skills: unknown subcommand `{other}` (list, show, validate, approve, enable, disable)"
            );
            2
        }
    }
}

pub fn cmd_memory(args: &[String]) -> i32 {
    const FLAGS: &[&str] = &["--cwd", "--kind", "--scope"];
    let cwd = cwd_arg(args);
    let config = Config::load(&cwd);
    let root = &config.project_root;
    let words = positional(args, FLAGS);
    let rest = words.iter().skip(1).cloned().collect::<Vec<_>>().join(" ");
    match words.first().map(String::as_str) {
        None | Some("list") => {
            let store = harmus_core::memory::load(root);
            if has_flag(args, "--json") {
                println!(
                    "{}",
                    json!({ "entries": store.entries, "issues": store.issues })
                );
                return 0;
            }
            if store.entries.is_empty() {
                println!("No memory entries recorded.");
            }
            for entry in &store.entries {
                println!("{}", entry.render());
                println!();
            }
            for issue in &store.issues {
                println!("warning: {issue}");
            }
            0
        }
        Some("search") => {
            let entries = harmus_core::memory::search(root, &rest, 50);
            if has_flag(args, "--json") {
                println!("{}", json!({ "entries": entries }));
                return 0;
            }
            if entries.is_empty() {
                println!("No memory entries match `{rest}`.");
            }
            for entry in &entries {
                println!("{}", entry.render());
                println!();
            }
            0
        }
        Some("add") => {
            let kind = flag_value(args, "--kind")
                .and_then(|raw| harmus_core::memory::MemoryKind::parse(&raw))
                .unwrap_or(harmus_core::memory::MemoryKind::Note);
            let scope = flag_value(args, "--scope")
                .and_then(|raw| harmus_core::memory::MemoryScope::parse(&raw))
                .unwrap_or(harmus_core::memory::MemoryScope::Project);
            match harmus_core::memory::add(
                root,
                scope,
                kind,
                &rest,
                "user",
                Vec::new(),
                Vec::new(),
                false,
                None,
            ) {
                Ok(outcome) => {
                    println!(
                        "{} {} ({})",
                        if outcome.duplicate {
                            "updated"
                        } else {
                            "recorded"
                        },
                        outcome.entry.id,
                        outcome.entry.kind.as_str()
                    );
                    0
                }
                Err(error) => {
                    eprintln!("# {error}");
                    1
                }
            }
        }
        Some("forget") => {
            let Some(id) = words.get(1) else {
                eprintln!("usage: harmus-core memory forget <id>");
                return 2;
            };
            match harmus_core::memory::forget(root, id) {
                Ok(entry) => {
                    println!("forgot {}: {}", entry.id, entry.text);
                    0
                }
                Err(error) => {
                    eprintln!("# {error}");
                    1
                }
            }
        }
        Some("prune") => {
            let removed = harmus_core::memory::prune_expired(root);
            println!(
                "removed {removed} expired entr{}",
                if removed == 1 { "y" } else { "ies" }
            );
            0
        }
        Some(other) => {
            eprintln!(
                "harmus-core memory: unknown subcommand `{other}` (list, search, add, forget, prune)"
            );
            2
        }
    }
}

fn latest_session_with_tasks(summaries: Vec<SessionSummary>) -> Option<SessionSummary> {
    summaries.into_iter().find(|summary| summary.plan.is_some())
}

pub fn cmd_tasks(args: &[String]) -> i32 {
    const FLAGS: &[&str] = &["--cwd", "--session"];
    let cwd = cwd_arg(args);
    let config = Config::load(&cwd);
    let words = positional(args, FLAGS);
    let session_id = flag_value(args, "--session").or_else(|| {
        latest_session_with_tasks(harmus_core::session::list_sessions(&config.project_root))
            .map(|summary| summary.id)
    });
    let Some(session_id) = session_id else {
        eprintln!("# no session with tasks; pass --session <id>");
        return 1;
    };
    let Some(summary) = harmus_core::session::find_session(&config.project_root, &session_id)
    else {
        eprintln!("# no session matching `{session_id}`");
        return 1;
    };
    let Ok(transcript) = harmus_core::session::load_transcript(&summary.path) else {
        eprintln!("# cannot read {}", summary.path.display());
        return 1;
    };
    let Some(mut plan) = transcript.plan else {
        eprintln!("# session {session_id} has no task graph");
        return 1;
    };

    match words.first().map(String::as_str) {
        None | Some("list") => {
            if has_flag(args, "--json") {
                println!(
                    "{}",
                    json!({ "plan": plan.to_json(), "summary": plan.summary_line() })
                );
            } else {
                print!("{}", plan.render());
                println!("\n{}", plan.summary_line());
                if !plan.workflow.is_empty() {
                    println!("workflow: {}", plan.workflow);
                }
            }
            0
        }
        Some("show") => {
            let Some(id) = words.get(1) else {
                eprintln!("usage: harmus-core tasks show <id> [--session <id>]");
                return 2;
            };
            let Some(index) = plan.find_task(id) else {
                eprintln!("# no task matching `{id}`");
                return 1;
            };
            let step = &plan.steps[index];
            let status = plan.effective_status(index);
            if has_flag(args, "--json") {
                println!(
                    "{}",
                    json!({
                        "task": step,
                        "status": status.as_str(),
                        "blocked": plan.is_blocked(index),
                        "ready": plan.is_ready(index),
                        "dependsOn": plan.dependencies.iter().filter(|d| d.from == index).map(|d| plan.steps[d.to].id.clone()).collect::<Vec<_>>(),
                    })
                );
            } else {
                println!(
                    "{} [{}] {} ({} · {} attempt(s))",
                    if step.id.is_empty() {
                        format!("t{}", index + 1)
                    } else {
                        step.id.clone()
                    },
                    status.as_str(),
                    step.title,
                    if step.agent.is_empty() {
                        "unassigned"
                    } else {
                        step.agent.as_str()
                    },
                    step.attempts
                );
                if !step.description.is_empty() {
                    println!("{}", step.description);
                }
                if !step.note.is_empty() {
                    println!("note: {}", step.note);
                }
                println!("status: {}", status.as_str());
                let deps = plan
                    .dependencies
                    .iter()
                    .filter(|dep| dep.from == index)
                    .map(|dep| plan.steps[dep.to].id.as_str())
                    .collect::<Vec<_>>();
                if !deps.is_empty() {
                    println!("depends on: {}", deps.join(", "));
                }
                println!(
                    "blocked: {} · ready: {}",
                    plan.is_blocked(index),
                    plan.is_ready(index)
                );
            }
            0
        }
        Some(action @ ("cancel" | "retry")) => {
            let target = words.get(1);
            let result = match (action, target) {
                ("cancel", Some(id)) => plan
                    .find_task(id)
                    .ok_or_else(|| format!("no task matching `{id}`"))
                    .and_then(|index| plan.cancel(index)),
                ("cancel", None) => {
                    plan.cancel_all();
                    Ok(())
                }
                ("retry", Some(id)) => plan
                    .find_task(id)
                    .ok_or_else(|| format!("no task matching `{id}`"))
                    .and_then(|index| plan.retry(index)),
                ("retry", None) => Err("usage: harmus-core tasks retry <id>".into()),
                _ => unreachable!(),
            };
            match result {
                Ok(()) => match append_plan_record(&summary.path, &plan) {
                    Ok(()) => {
                        println!("{}", plan.summary_line());
                        0
                    }
                    Err(error) => {
                        eprintln!("# {error}");
                        1
                    }
                },
                Err(error) => {
                    eprintln!("# {error}");
                    1
                }
            }
        }
        Some(other) => {
            eprintln!(
                "harmus-core tasks: unknown subcommand `{other}` (list, show, cancel, retry)"
            );
            2
        }
    }
}

/// Appends the updated plan to the transcript so the CLI and the agent loop
/// agree after a manual cancel or retry.
fn append_plan_record(path: &Path, plan: &harmus_core::plan::Plan) -> Result<(), String> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let record = json!({
        "type": "plan",
        "plan": plan.to_json(),
        "at": harmus_core::util::timestamp_iso(),
    });
    writeln!(file, "{record}").map_err(|e| format!("cannot write {}: {e}", path.display()))
}

pub fn cmd_workflows(args: &[String]) -> i32 {
    const FLAGS: &[&str] = &["--cwd", "--model"];
    let cwd = cwd_arg(args);
    let config = Config::load(&cwd);
    let words = positional(args, FLAGS);
    match words.first().map(String::as_str) {
        None | Some("list") => {
            let workflows = harmus_core::workflow::discover(&config.project_root);
            if has_flag(args, "--json") {
                println!("{}", serde_json::to_value(&workflows).unwrap_or_default());
                return 0;
            }
            println!("{:<20} {:<6} DESCRIPTION", "NAME", "STEPS");
            for workflow in &workflows {
                println!("{}", workflow.summary_line());
            }
            0
        }
        Some("show") => {
            let Some(name) = words.get(1) else {
                eprintln!("usage: harmus-core workflows show <name>");
                return 2;
            };
            match harmus_core::workflow::find(&config.project_root, name) {
                Some(workflow) => {
                    if has_flag(args, "--json") {
                        println!("{}", serde_json::to_value(&workflow).unwrap_or_default());
                    } else {
                        print!("{}", workflow.render());
                        let issues = harmus_core::workflow::validate(&workflow);
                        if !issues.is_empty() {
                            println!("issues:");
                            for issue in issues {
                                println!("  - {issue}");
                            }
                        }
                    }
                    0
                }
                None => {
                    eprintln!("# no workflow named `{name}`");
                    1
                }
            }
        }
        Some("run") => {
            let Some(name) = words.get(1) else {
                eprintln!("usage: harmus-core workflows run <name> <goal> [--yes] [--model id]");
                return 2;
            };
            let goal = words[2..].join(" ");
            if goal.trim().is_empty() {
                eprintln!("usage: harmus-core workflows run <name> <goal> [--yes] [--model id]");
                return 2;
            }
            let Some(workflow) = harmus_core::workflow::find(&config.project_root, name) else {
                eprintln!("# no workflow named `{name}`");
                return 1;
            };
            let resolved = match config.resolve_task_model(
                TaskKind::Implementation,
                flag_value(args, "--model").as_deref(),
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    eprintln!("harmus-core: {error}");
                    return 1;
                }
            };
            let provider = harmus_core::agent::provider_for(&resolved);
            let session = create_session(&cwd, &config, &resolved, &[]);
            let auto = has_flag(args, "--yes");
            let approve = approval_hook(auto);
            let json_mode = has_flag(args, "--json");
            let mut emit = |event: harmus_core::orchestrator::TaskEvent| {
                print_event(&event.to_agent_event(), json_mode, false);
            };
            match harmus_core::workflow::run(
                &session,
                &config,
                &workflow,
                &goal,
                provider.as_ref(),
                auto,
                Some(&approve),
                &mut emit,
            ) {
                Ok(report) => {
                    if json_mode {
                        println!("{}", serde_json::to_value(&report).unwrap_or_default());
                    } else {
                        println!("\n{}", report.render());
                    }
                    if report.failed() > 0 || !report.conflicts.is_empty() {
                        1
                    } else {
                        0
                    }
                }
                Err(error) => {
                    eprintln!("# {error}");
                    1
                }
            }
        }
        Some(other) => {
            eprintln!("harmus-core workflows: unknown subcommand `{other}` (list, show, run)");
            2
        }
    }
}

pub fn cmd_agents(args: &[String]) -> i32 {
    if has_flag(args, "--json") {
        let roles: Vec<Value> = harmus_core::subagent::AgentRole::ALL
            .iter()
            .map(|role| {
                json!({
                    "role": role.as_str(),
                    "description": role.description(),
                    "readOnly": role.read_only(),
                    "writesFiles": role.writes_files(),
                    "tools": role.allowed_tools(),
                })
            })
            .collect();
        println!("{}", json!({ "agents": roles }));
        return 0;
    }
    println!("{:<12} {:<10} DESCRIPTION", "ROLE", "MODE");
    for role in harmus_core::subagent::AgentRole::ALL {
        println!(
            "{:<12} {:<10} {}",
            role.as_str(),
            if role.read_only() {
                "read-only"
            } else {
                "writes"
            },
            role.description()
        );
    }
    let cwd = cwd_arg(args);
    let config = Config::load(&cwd);
    println!(
        "\nDelegation: {} (max {} per turn, {} parallel, {}s timeout)",
        if config.subagents.enabled {
            "enabled"
        } else {
            "disabled"
        },
        config.subagents.max_delegations,
        config.subagents.max_parallel,
        config.subagents.timeout_secs
    );
    println!(
        "File changes by subagents: {}",
        if config.subagents.allow_implementation {
            "allowed"
        } else {
            "disabled (subagents.allowImplementation)"
        }
    );
    0
}

pub fn cmd_autonomy(args: &[String]) -> i32 {
    let cwd = cwd_arg(args);
    let config = Config::load(&cwd);
    if has_flag(args, "--json") {
        println!(
            "{}",
            json!({
                "level": config.autonomy.as_str(),
                "description": config.autonomy.description(),
                "allowDestructive": config.allow_destructive,
                "confirmBash": config.confirm_bash,
            })
        );
        return 0;
    }
    println!("autonomy: {}", config.autonomy.as_str());
    println!("  {}", config.autonomy.description());
    println!(
        "  destructive commands: {}",
        if config.allow_destructive {
            "allowed without approval (security.allowDestructive)"
        } else {
            "require approval"
        }
    );
    println!(
        "  confirmBash: {}",
        if config.confirm_bash { "on" } else { "off" }
    );
    println!("  publishing (commit, push, merge, tag, PR): always requires approval");
    0
}
