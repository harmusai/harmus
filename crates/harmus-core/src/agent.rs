//! The agent loop: planning, model streaming, tool execution, context
//! compaction, loop guards, and self-verification.

use crate::config::{Config, ResolvedModel, TaskKind};
use crate::failure;
use crate::plan::{planning_prompt, planning_system, Plan};
use crate::providers::ChatRequest;
use crate::report::{CommandRecord, FinalReport};
use crate::security::ApprovalRequest;
use crate::session::{FileChange, Session};
use crate::tools::{builtin_tools, Tool, ToolCtx, ToolResult};
use crate::types::{AssistantTurn, ContentBlock, Message, ToolCall, ToolSpec, Usage};
use crate::verify::VerificationReport;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// External tool definitions supplied by the host (plugins).
#[derive(Debug, Clone)]
pub struct ExternalTool {
    pub spec: ToolSpec,
}

/// Events emitted while an agent turn runs.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    TurnStart {
        turn: u32,
    },
    TextDelta {
        text: String,
    },
    ToolStart {
        name: String,
        input: Value,
    },
    ToolEnd {
        name: String,
        output: String,
        error: bool,
        duration_ms: u64,
    },
    TurnEnd {
        turn: u32,
    },
    Usage {
        usage: Usage,
    },
    Plan {
        plan: Value,
    },
    Compaction {
        removed: usize,
        kept: usize,
        before_tokens: u64,
        after_tokens: u64,
    },
    Verification {
        ok: bool,
        skipped: bool,
        summary: String,
    },
    Subagent {
        role: String,
        status: String,
        summary: String,
    },
    Notice {
        text: String,
    },
}

impl AgentEvent {
    pub fn to_json(&self) -> Value {
        match self {
            AgentEvent::TurnStart { turn } => json!({ "type": "turn_start", "turn": turn }),
            AgentEvent::TextDelta { text } => json!({ "type": "text_delta", "text": text }),
            AgentEvent::ToolStart { name, input } => {
                json!({ "type": "tool_start", "name": name, "input": input })
            }
            AgentEvent::ToolEnd {
                name,
                output,
                error,
                duration_ms,
            } => json!({
                "type": "tool_end",
                "name": name,
                "output": truncate_for_event(output),
                "error": error,
                "durationMs": duration_ms,
            }),
            AgentEvent::TurnEnd { turn } => json!({ "type": "turn_end", "turn": turn }),
            AgentEvent::Usage { usage } => json!({ "type": "usage", "usage": usage }),
            AgentEvent::Plan { plan } => json!({ "type": "plan", "plan": plan }),
            AgentEvent::Compaction {
                removed,
                kept,
                before_tokens,
                after_tokens,
            } => json!({
                "type": "compaction",
                "removed": removed,
                "kept": kept,
                "beforeTokens": before_tokens,
                "afterTokens": after_tokens,
            }),
            AgentEvent::Verification {
                ok,
                skipped,
                summary,
            } => {
                json!({ "type": "verification", "ok": ok, "skipped": skipped, "summary": summary })
            }
            AgentEvent::Subagent {
                role,
                status,
                summary,
            } => json!({ "type": "subagent", "role": role, "status": status, "summary": summary }),
            AgentEvent::Notice { text } => json!({ "type": "notice", "text": text }),
        }
    }
}

fn truncate_for_event(s: &str) -> String {
    crate::util::truncate_str(s, 4000)
}

type EventSink = Box<dyn FnMut(AgentEvent) + Send>;
type ExternalToolFn = Box<dyn Fn(&ToolCall) -> ToolResult + Send>;
type ApprovalFn = Box<dyn Fn(&ApprovalRequest) -> bool + Send>;

/// Host callbacks wired into the agent loop.
pub struct AgentHooks {
    /// Streaming event sink.
    pub emit: EventSink,
    /// Execute an external (plugin) tool.
    pub external: Option<ExternalToolFn>,
    /// Approval gate for shell commands (returns true to run).
    pub approve: Option<ApprovalFn>,
}

impl AgentHooks {
    pub fn noop() -> AgentHooks {
        AgentHooks {
            emit: Box::new(|_| {}),
            external: None,
            approve: None,
        }
    }
}

/// Outcome of one user request through the loop.
#[derive(Debug, Default)]
pub struct TurnOutcome {
    pub text: String,
    pub turns: u32,
    pub tool_calls: u32,
    pub usage: Usage,
    /// `Some(true)` when verification passed, `Some(false)` when it failed,
    /// `None` when it did not run or no checks apply.
    pub verified: Option<bool>,
    pub verification: Option<VerificationReport>,
    pub changes: Vec<FileChange>,
    pub plan: Option<Plan>,
    /// Commands executed during the turn, for the final report.
    pub commands: Vec<CommandRecord>,
    /// Accurate completion report built from recorded state.
    pub report: Option<FinalReport>,
    /// Working-tree summary after the turn, when in a git repository.
    pub git: Option<String>,
}

/// Ends an automatically opened task workspace, marking it failed unless the
/// turn completes successfully.
struct TaskGuard {
    session: Arc<Session>,
    active: bool,
}

impl TaskGuard {
    fn complete(mut self) {
        if self.active {
            self.session.end_task("completed");
            self.active = false;
        }
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        if self.active {
            self.session.end_task("failed");
        }
    }
}

/// Run one user request to completion (streaming events through `hooks`).
pub fn run_turn(
    session: &Arc<Session>,
    provider: &dyn crate::providers::Provider,
    config: &Config,
    external_tools: &[ExternalTool],
    user_text: &str,
    hooks: &mut AgentHooks,
) -> Result<TurnOutcome, String> {
    session.push_message(Message::user_text(user_text));
    run_loop(session, provider, config, external_tools, user_text, hooks)
}

/// Run planning mode: produce and store a structured plan without touching
/// files. No tools are offered to the model.
pub fn run_planning_turn(
    session: &Arc<Session>,
    provider: &dyn crate::providers::Provider,
    config: &Config,
    goal: &str,
    hooks: &mut AgentHooks,
) -> Result<Plan, String> {
    if goal.trim().is_empty() {
        return Err("planning: the goal must not be empty".into());
    }
    if session.cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let mut messages = session.messages();
    messages.push(Message::user_text(planning_prompt(goal)));
    let system = format!("{}\n\n{}", session.system_prompt, planning_system());
    let request = ChatRequest {
        messages: &messages,
        system: &system,
        tools: &[],
        max_tokens: config.max_output_tokens.max(1024),
    };
    let reply = {
        let emit = &mut *hooks;
        let mut on_delta = |event: crate::types::StreamEvent| {
            if let crate::types::StreamEvent::TextDelta(text) = event {
                (emit.emit)(AgentEvent::TextDelta { text });
            }
        };
        provider
            .chat(&request, &mut on_delta, &session.cancel)
            .map_err(|error| {
                format!(
                    "{error}\n\nRecovery: {}",
                    failure::provider_failure(&error).hint()
                )
            })?
    };
    session.add_usage(reply.usage);
    (hooks.emit)(AgentEvent::Usage { usage: reply.usage });

    let plan = Plan::from_model_text(goal, &reply.text).ok_or_else(|| {
        format!(
            "could not parse a plan from the model response; expected a JSON object with a steps array. Response:\n{}",
            crate::util::truncate_str(&reply.text, 2000)
        )
    })?;
    session.set_plan(plan.clone());
    (hooks.emit)(AgentEvent::Plan {
        plan: plan.to_json(),
    });
    Ok(plan)
}

fn run_loop(
    session: &Arc<Session>,
    provider: &dyn crate::providers::Provider,
    config: &Config,
    external_tools: &[ExternalTool],
    goal: &str,
    hooks: &mut AgentHooks,
) -> Result<TurnOutcome, String> {
    let builtin: Vec<Box<dyn Tool>> = builtin_tools();
    let mut specs: Vec<ToolSpec> = builtin.iter().map(|t| t.spec()).collect();
    specs.extend(external_tools.iter().map(|t| t.spec.clone()));
    if config.subagents.enabled {
        specs.push(delegate_spec());
    }

    session.cancel.store(false, Ordering::Relaxed);
    session.set_checkpoints(config.checkpoints);
    let auto_task = session.current_task().is_none();
    if auto_task {
        let title: String = goal
            .lines()
            .next()
            .unwrap_or(goal)
            .chars()
            .take(80)
            .collect();
        session.begin_task(&title);
    }
    let mut task_guard = auto_task.then(|| TaskGuard {
        session: Arc::clone(session),
        active: true,
    });
    let ctx = ToolCtx {
        cwd: session.cwd.clone(),
        root: session.root.clone(),
        cancel: session.cancel.clone(),
        env: vec![
            ("HARMUS_SESSION_ID".into(), session.id.clone()),
            ("HARMUS_MODEL".into(), session.model_id()),
            (
                "HARMUS_CWD".into(),
                session.cwd.to_string_lossy().to_string(),
            ),
        ],
        config: Arc::new(config.clone()),
        session: Some(Arc::clone(session)),
    };

    let changes_at_start = session.changes().len();
    let mut outcome = TurnOutcome::default();
    let mut turn: u32 = 0;
    let mut call_counts: HashMap<String, u32> = HashMap::new();
    let mut error_counts: HashMap<String, u32> = HashMap::new();
    let mut verification_rounds: u32 = 0;
    let mut recent_calls: Vec<String> = Vec::new();
    let mut commands: Vec<CommandRecord> = Vec::new();
    let mut delegations: u32 = 0;
    let started_at = Instant::now();
    let summarizer = summarization_provider(config, session);

    loop {
        if session.cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        if config.turn_timeout_secs > 0
            && started_at.elapsed() >= Duration::from_secs(config.turn_timeout_secs)
        {
            return Err(format!(
                "request exceeded the {}s turn timeout; narrow the task or raise turnTimeout",
                config.turn_timeout_secs
            ));
        }
        turn += 1;
        if turn > config.max_turns {
            return Err(format!(
                "reached the maximum of {} turns for one request",
                config.max_turns
            ));
        }
        (hooks.emit)(AgentEvent::TurnStart { turn });

        // Compact before the request when history approaches the window.
        let compact_provider = summarizer.as_deref().unwrap_or(provider);
        match crate::compact::compact(session, compact_provider, config, &session.cancel) {
            Ok(Some(compaction)) => {
                (hooks.emit)(AgentEvent::Compaction {
                    removed: compaction.removed,
                    kept: compaction.kept,
                    before_tokens: compaction.before_tokens,
                    after_tokens: compaction.after_tokens,
                });
                (hooks.emit)(AgentEvent::Notice {
                    text: format!(
                        "compacted {} older message(s) into a summary ({} → {} tokens)",
                        compaction.removed, compaction.before_tokens, compaction.after_tokens
                    ),
                });
            }
            Ok(None) => {}
            Err(e) => {
                (hooks.emit)(AgentEvent::Notice {
                    text: format!("context compaction failed: {e}"),
                });
            }
        }

        let system = effective_system(session);
        // Snapshot the history before the request: holding the messages lock
        // across the provider call blocks every reader for the whole stream,
        // which freezes a UI that reports token usage.
        let history = session.messages();
        let reply: AssistantTurn = {
            let req = ChatRequest {
                messages: &history,
                system: &system,
                tools: &specs,
                max_tokens: config.max_output_tokens,
            };
            let emit = &mut *hooks;
            let mut on_delta = |event: crate::types::StreamEvent| {
                if let crate::types::StreamEvent::TextDelta(text) = event {
                    (emit.emit)(AgentEvent::TextDelta { text });
                }
            };
            provider
                .chat(&req, &mut on_delta, &session.cancel)
                .map_err(|error| {
                    if error == "cancelled" || session.cancel.load(Ordering::Relaxed) {
                        return "cancelled".to_string();
                    }
                    let failure = failure::provider_failure(&error);
                    format!("{error}\n\nRecovery: {}", failure.hint())
                })?
        };

        session.add_usage(reply.usage);
        outcome.usage.add(reply.usage);
        (hooks.emit)(AgentEvent::Usage { usage: reply.usage });

        let mut blocks: Vec<ContentBlock> = Vec::new();
        if !reply.text.is_empty() {
            blocks.push(ContentBlock::text(reply.text.clone()));
        }
        for call in &reply.tool_calls {
            blocks.push(ContentBlock::ToolUse {
                id: call.id.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
            });
        }
        if blocks.is_empty() {
            blocks.push(ContentBlock::text("(no output)"));
        }
        session.push_message(Message::assistant(blocks));

        outcome.text.push_str(&reply.text);
        outcome.turns += 1;

        if reply.tool_calls.is_empty() {
            // Self-verification before reporting completion.
            let should_verify = config.verify.auto && verification_rounds < 2;
            if should_verify {
                if let Some(report) = verify_if_needed(session, config, changes_at_start) {
                    (hooks.emit)(AgentEvent::Verification {
                        ok: report.ok,
                        skipped: report.skipped,
                        summary: report.summary_line(),
                    });
                    verification_rounds += 1;
                    if !report.ok {
                        session.push_message(Message::user_text(format!(
                            "[harmus] Automatic verification failed. Fix these failures, then verify again. Do not claim success.\n\n{}",
                            report.render()
                        )));
                        (hooks.emit)(AgentEvent::Notice {
                            text: "verification failed — asking the model to fix it".into(),
                        });
                        (hooks.emit)(AgentEvent::TurnEnd { turn });
                        continue;
                    }
                }
            }
            (hooks.emit)(AgentEvent::TurnEnd { turn });
            finish_outcome(&mut outcome, session, goal, commands, changes_at_start);
            if let Some(guard) = task_guard.take() {
                guard.complete();
            }
            return Ok(outcome);
        }

        let mut results: Vec<ContentBlock> = Vec::new();
        for (index, call) in reply.tool_calls.iter().enumerate() {
            if session.cancel.load(Ordering::Relaxed) {
                for remaining in &reply.tool_calls[index..] {
                    results.push(ContentBlock::ToolResult {
                        tool_use_id: remaining.id.clone(),
                        name: remaining.name.clone(),
                        content: "cancelled by user".into(),
                        is_error: Some(true),
                    });
                }
                session.push_message(Message::user_blocks(results));
                return Err("cancelled".into());
            }
            outcome.tool_calls += 1;

            let signature = format!("{}:{}", call.name, call.input);
            let repeats = {
                let count = call_counts.entry(signature.clone()).or_insert(0);
                *count += 1;
                *count
            };
            if repeats > config.max_repeated_calls {
                let message = format!(
                    "stopped: tool `{}` was called {} times with identical arguments. Inspect the previous result and change approach.",
                    call.name, repeats
                );
                results.push(ContentBlock::ToolResult {
                    tool_use_id: call.id.clone(),
                    name: call.name.clone(),
                    content: message.clone(),
                    is_error: Some(true),
                });
                session.push_message(Message::user_blocks(results));
                return Err(message);
            }
            recent_calls.push(signature);
            if recent_calls.len() > 12 {
                recent_calls.remove(0);
            }
            if let Some(period) = repeating_period(&recent_calls) {
                let message = format!(
                    "stopped: detected a repeating tool-call cycle of length {period} (for example, the same calls in the same order). Inspect the results and change approach."
                );
                results.push(ContentBlock::ToolResult {
                    tool_use_id: call.id.clone(),
                    name: call.name.clone(),
                    content: message.clone(),
                    is_error: Some(true),
                });
                session.push_message(Message::user_blocks(results));
                return Err(message);
            }

            // A declined command never starts, so the UI must not announce it
            // as running. Approval comes before ToolStart for the same reason.
            let mut duration_ms = 0;
            let mut result = if let Some(request) = bash_approval(config, call) {
                let approved = hooks
                    .approve
                    .as_ref()
                    .map(|approve| approve(&request))
                    .unwrap_or(false);
                if approved {
                    (hooks.emit)(AgentEvent::ToolStart {
                        name: call.name.clone(),
                        input: call.input.clone(),
                    });
                    let started = Instant::now();
                    let result = execute_call(&builtin, external_tools, call, &ctx, hooks);
                    duration_ms = started.elapsed().as_millis() as u64;
                    result
                } else if session.cancel.load(Ordering::Relaxed) {
                    ToolResult::err("approval cancelled by user".to_string())
                } else {
                    ToolResult::err(format!(
                        "user declined to run this command ({}): {}",
                        request.reason.as_str(),
                        request.detail
                    ))
                }
            } else {
                (hooks.emit)(AgentEvent::ToolStart {
                    name: call.name.clone(),
                    input: call.input.clone(),
                });
                let started = Instant::now();
                let result = if call.name == "delegate" {
                    handle_delegate(
                        config,
                        session,
                        provider,
                        &ctx,
                        call,
                        hooks,
                        &mut delegations,
                    )
                } else if let Some(parse_error) = &call.parse_error {
                    ToolResult::err(format!(
                        "{}: the tool arguments were not valid JSON ({}). Re-issue the call with a valid JSON object.",
                        call.name, parse_error
                    ))
                } else {
                    execute_call(&builtin, external_tools, call, &ctx, hooks)
                };
                duration_ms = started.elapsed().as_millis() as u64;
                result
            };
            result.output = crate::security::redact_secrets(&result.output);

            if call.name == "update_plan" && !result.error {
                if let Some(plan) = session.plan() {
                    (hooks.emit)(AgentEvent::Plan {
                        plan: plan.to_json(),
                    });
                }
            }

            if call.name == "bash" {
                let command = call
                    .input
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if !command.is_empty() {
                    commands.push(CommandRecord {
                        command,
                        source: "bash".into(),
                        ok: !result.error,
                        exit: parse_exit_code(&result.output),
                        duration_ms,
                        timed_out: result.output.contains("timed out"),
                    });
                }
            }
            (hooks.emit)(AgentEvent::ToolEnd {
                name: call.name.clone(),
                output: result.output.clone(),
                error: result.error,
                duration_ms,
            });

            let mut model_output = result.output.clone();
            if result.error {
                if let Some(classified) = failure::classify_tool(&call.name, &result.output, true) {
                    model_output.push_str(&classified.guidance());
                }
            }

            if result.error {
                let error_key = format!(
                    "{}:{}",
                    call.name,
                    crate::util::truncate_str(&result.output, 300)
                );
                let count = {
                    let count = error_counts.entry(error_key).or_insert(0);
                    *count += 1;
                    *count
                };
                if count > config.max_repeated_calls {
                    results.push(ContentBlock::ToolResult {
                        tool_use_id: call.id.clone(),
                        name: call.name.clone(),
                        content: crate::util::truncate_str(&result.output, 100 * 1024),
                        is_error: Some(true),
                    });
                    session.push_message(Message::user_blocks(results));
                    return Err(format!(
                        "stopped: `{}` failed with the same error {} times; inspect the failure and try a different approach",
                        call.name, count
                    ));
                }
            }

            results.push(ContentBlock::ToolResult {
                tool_use_id: call.id.clone(),
                name: call.name.clone(),
                content: crate::util::truncate_str(&model_output, 100 * 1024),
                is_error: Some(result.error),
            });
        }

        session.push_message(Message::user_blocks(results));
        (hooks.emit)(AgentEvent::TurnEnd { turn });
    }
}

fn bash_approval(config: &Config, call: &ToolCall) -> Option<ApprovalRequest> {
    if call.name != "bash" {
        return None;
    }
    let command = call
        .input
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    crate::security::bash_approval(config, command)
}

/// The experimental `delegate` tool spec, offered only when subagents are
/// enabled.
fn delegate_spec() -> ToolSpec {
    ToolSpec {
        name: "delegate".into(),
        description: "Delegate a bounded, independent task to a subagent. Use research for read-only investigation, review for a read-only code review, and implementation only when explicitly enabled. Subagents cannot delegate again.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "role": {
                    "type": "string",
                    "enum": ["research", "review", "implementation"],
                    "description": "Subagent role"
                },
                "task": prop_str("A concrete, self-contained task with the context needed to finish it")
            },
            "required": ["role", "task"]
        }),
    }
}

fn prop_str(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

#[allow(clippy::too_many_arguments)]
fn handle_delegate(
    config: &Config,
    _session: &Arc<Session>,
    provider: &dyn crate::providers::Provider,
    ctx: &ToolCtx,
    call: &ToolCall,
    hooks: &mut AgentHooks,
    delegations: &mut u32,
) -> ToolResult {
    if !config.subagents.enabled {
        return ToolResult::err(
            "delegate: subagents are disabled (set subagents.enabled to true to enable this experimental feature)",
        );
    }
    let role_raw = call
        .input
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(role) = crate::subagent::SubagentRole::parse(role_raw) else {
        return ToolResult::err(format!(
            "delegate: unknown role `{role_raw}` (research, review, implementation)"
        ));
    };
    let task = call
        .input
        .get("task")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if task.trim().is_empty() {
        return ToolResult::err("delegate: `task` must not be empty");
    }
    if *delegations >= config.subagents.max_delegations {
        return ToolResult::err(format!(
            "delegate: delegation limit reached ({} for this request)",
            config.subagents.max_delegations
        ));
    }
    if role == crate::subagent::SubagentRole::Implementation
        && !config.subagents.allow_implementation
    {
        return ToolResult::err(
            "delegate: implementation subagents are disabled (set subagents.allowImplementation to enable them)",
        );
    }
    *delegations += 1;
    (hooks.emit)(AgentEvent::Subagent {
        role: role.as_str().into(),
        status: "started".into(),
        summary: task.chars().take(200).collect(),
    });

    let limits = crate::subagent::SubagentLimits {
        max_steps: config.subagents.max_steps,
        allow_implementation: config.subagents.allow_implementation,
    };
    let routed = match role {
        crate::subagent::SubagentRole::Review => {
            config.resolve_task_model(TaskKind::Review, None).ok()
        }
        crate::subagent::SubagentRole::Implementation => config
            .resolve_task_model(TaskKind::Implementation, None)
            .ok(),
        crate::subagent::SubagentRole::Research => None,
    };
    let routed_provider = routed.map(|resolved| provider_for(&resolved));
    let active_provider: &dyn crate::providers::Provider = routed_provider
        .as_ref()
        .map(|provider| provider.as_ref())
        .unwrap_or(provider);
    let result = {
        let approve = hooks
            .approve
            .as_ref()
            .map(|f| f.as_ref() as &dyn Fn(&ApprovalRequest) -> bool);
        crate::subagent::run(role, task, ctx, active_provider, limits, approve)
    };

    match result {
        Ok(outcome) => {
            (hooks.emit)(AgentEvent::Subagent {
                role: outcome.role.clone(),
                status: if outcome.success {
                    "completed".into()
                } else {
                    "incomplete".into()
                },
                summary: outcome.summary.chars().take(500).collect(),
            });
            ToolResult {
                output: outcome.render(),
                error: !outcome.success,
            }
        }
        Err(e) => {
            (hooks.emit)(AgentEvent::Subagent {
                role: role.as_str().into(),
                status: "failed".into(),
                summary: e.clone(),
            });
            ToolResult::err(format!("delegate: {e}"))
        }
    }
}

/// A summarization provider when routing assigns one; otherwise `None`.
fn summarization_provider(
    config: &Config,
    session: &Session,
) -> Option<Box<dyn crate::providers::Provider>> {
    config.routing.summarization.as_ref()?;
    let resolved = config
        .resolve_task_model(TaskKind::Summarization, Some(&session.model_id()))
        .ok()?;
    if resolved.id() == session.model_id() {
        return None;
    }
    Some(provider_for(&resolved))
}

/// Parse `(exit 1, ...)` from a bash tool result. Older transcripts wrote
/// `(exit code Some(1), ...)`; both are accepted.
fn parse_exit_code(output: &str) -> Option<i32> {
    let start = output
        .rfind("(exit code ")
        .map(|at| at + "(exit code ".len())
        .or_else(|| output.rfind("(exit ").map(|at| at + "(exit ".len()))?;
    let rest = &output[start..];
    let end = rest.find([',', ')'])?;
    let code = rest[..end]
        .trim()
        .trim_start_matches("Some(")
        .trim_end_matches(')');
    if code == "None" || code == "?" {
        return None;
    }
    code.parse().ok()
}

/// Detect A,B,A,B,A,B or A,B,C repeated three times. Period 1 is handled
/// by the identical-call counter.
fn repeating_period(calls: &[String]) -> Option<usize> {
    for period in 2..=3 {
        let span = period * 3;
        if calls.len() < span {
            continue;
        }
        let tail = &calls[calls.len() - span..];
        let pattern = &tail[..period];
        if (0..3).all(|i| &tail[i * period..(i + 1) * period] == pattern) {
            return Some(period);
        }
    }
    None
}

fn execute_call(
    builtin: &[Box<dyn Tool>],
    external_tools: &[ExternalTool],
    call: &ToolCall,
    ctx: &ToolCtx,
    hooks: &AgentHooks,
) -> ToolResult {
    if let Some(external) = &hooks.external {
        if external_tools.iter().any(|t| t.spec.name == call.name) {
            return external(call);
        }
    }
    let Some(tool) = builtin.iter().find(|t| t.name() == call.name) else {
        return ToolResult::err(format!(
            "unknown tool `{}` — available: {}",
            call.name,
            builtin
                .iter()
                .map(|t| t.name())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };
    if !call.input.is_object() && !call.input.is_null() {
        return ToolResult::err(format!("{}: tool input must be a JSON object", call.name));
    }
    tool.execute(&call.input, ctx)
}

/// The system prompt for a request: the session prompt plus the persistent
/// task summary and the current plan.
fn effective_system(session: &Session) -> String {
    let mut system = session.system_prompt.clone();
    if let Some(summary) = session.task_summary() {
        system.push_str("\n\n## Task summary\n\n");
        system.push_str(&summary);
        system.push('\n');
    }
    if let Some(plan) = session.plan() {
        system.push_str("\n\n## Current plan\n\n");
        system.push_str(&plan.render());
        system.push_str(
            "\n\nKeep this plan current with the `update_plan` tool: mark the step you are working on `in_progress`, and mark steps `completed` or `failed` as you finish them. Send the full step list each time.\n",
        );
        if plan.blocked_count() > 0 {
            system.push_str(
                "\nSome steps are blocked because their dependencies are not completed. Do not start a blocked step; finish or revise the dependency first.\n",
            );
        }
    }
    system
}

/// Run verification when the turn changed files and the last verification
/// is older than the last change. Returns the report when a run happened.
fn verify_if_needed(
    session: &Session,
    config: &Config,
    changes_at_start: usize,
) -> Option<VerificationReport> {
    let changes = session.changes();
    if changes.len() <= changes_at_start {
        return None;
    }
    let last_change = changes.last().map(|c| c.at.clone()).unwrap_or_default();
    if let Some(report) = session.verification() {
        if report.at >= last_change {
            return None;
        }
    }
    let profile = crate::verify::detect(&session.root, &config.verify);
    if profile.verify_commands.is_empty() && profile.test_commands.is_empty() {
        return None;
    }
    let report = crate::verify::run_verification(
        &profile,
        &session.cwd,
        &session.cancel,
        std::time::Duration::from_secs(config.verify.timeout_secs.clamp(10, 86_400)),
    );
    session.record_verification(&report);
    Some(report)
}

fn finish_outcome(
    outcome: &mut TurnOutcome,
    session: &Session,
    goal: &str,
    commands: Vec<CommandRecord>,
    changes_at_start: usize,
) {
    outcome.changes = session
        .changes()
        .into_iter()
        .skip(changes_at_start)
        .collect();
    outcome.plan = session.plan();
    outcome.verification = session.verification();
    outcome.verified = outcome.verification.as_ref().and_then(|report| {
        if report.skipped {
            None
        } else {
            Some(report.ok)
        }
    });
    outcome.git = crate::git::summary(&session.cwd);
    outcome.commands = commands.clone();
    let mut report = FinalReport::build(
        goal,
        outcome.turns,
        outcome.tool_calls,
        &outcome.changes,
        commands,
        outcome.verification.clone(),
        outcome.plan.clone(),
        outcome.git.clone(),
        outcome.usage,
    );
    if let Some(error) = session.checkpoint_error() {
        report
            .remaining
            .push(format!("checkpoint unavailable: {error}"));
    }
    outcome.report = Some(report);
}

/// Convenience: build a provider for a resolved model (with mock override).
pub fn provider_for(resolved: &ResolvedModel) -> Box<dyn crate::providers::Provider> {
    if let Some(m) = crate::providers::mock::try_instantiate_mock(&format!(
        "{}/{}",
        resolved.def.id, resolved.model
    )) {
        return m;
    }
    crate::config::instantiate(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::Provider;
    use crate::types::{ModelInfo, StreamEvent};
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    /// A deterministic provider that replays scripted turns.
    struct ScriptedProvider {
        turns: Mutex<Vec<AssistantTurn>>,
    }

    impl ScriptedProvider {
        fn new(turns: Vec<AssistantTurn>) -> ScriptedProvider {
            ScriptedProvider {
                turns: Mutex::new(turns),
            }
        }
    }

    impl Provider for ScriptedProvider {
        fn id(&self) -> &str {
            "scripted"
        }
        fn api_base(&self) -> &str {
            "mock://scripted"
        }
        fn list_models(&self) -> Result<Vec<ModelInfo>, String> {
            Ok(vec![])
        }
        fn chat(
            &self,
            _req: &ChatRequest<'_>,
            emit: &mut dyn FnMut(StreamEvent),
            _cancel: &AtomicBool,
        ) -> Result<AssistantTurn, String> {
            let mut turns = self.turns.lock().unwrap();
            if turns.is_empty() {
                return Ok(AssistantTurn {
                    text: "done".into(),
                    tool_calls: vec![],
                    usage: Usage {
                        input_tokens: 1,
                        output_tokens: 1,
                    },
                });
            }
            let turn = turns.remove(0);
            if !turn.text.is_empty() {
                emit(StreamEvent::TextDelta(turn.text.clone()));
            }
            Ok(turn)
        }
    }

    fn session() -> (std::path::PathBuf, Arc<Session>) {
        let dir = std::env::temp_dir().join(format!("harmus-agent-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = Arc::new(Session::new(
            dir.clone(),
            dir.clone(),
            "scripted/test".into(),
            vec![],
            "system".into(),
        ));
        (dir, session)
    }

    fn text_turn(text: &str) -> AssistantTurn {
        AssistantTurn {
            text: text.into(),
            tool_calls: vec![],
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        }
    }

    fn tool_turn(name: &str, input: Value) -> AssistantTurn {
        AssistantTurn {
            text: String::new(),
            tool_calls: vec![ToolCall::new("c1", name, input)],
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        }
    }

    #[test]
    fn executes_tools_and_finishes() {
        let (dir, session) = session();
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        let provider = ScriptedProvider::new(vec![
            tool_turn("read", json!({"path": "a.txt"})),
            text_turn("read it"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        let outcome = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "read a.txt",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        assert_eq!(outcome.tool_calls, 1);
        assert_eq!(outcome.turns, 2);
        assert!(outcome.text.contains("read it"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stops_repeated_identical_calls() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![
            tool_turn("ls", json!({})),
            tool_turn("ls", json!({})),
            tool_turn("ls", json!({})),
            tool_turn("ls", json!({})),
        ]);
        let config = Config {
            max_repeated_calls: 2,
            verify: crate::config::VerifySettings {
                auto: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let err = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "loop",
            &mut AgentHooks::noop(),
        )
        .unwrap_err();
        assert!(err.contains("identical arguments"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_tool_results_include_recovery_guidance() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![
            tool_turn("read", json!({"path": "missing.txt"})),
            text_turn("could not read it"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        run_turn(
            &session,
            &provider,
            &config,
            &[],
            "read missing.txt",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        let result = session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .find_map(|b| match b {
                ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .unwrap();
        assert!(result.contains("[failure: missing_file]"), "{result}");
        assert!(result.contains("Recovery:"), "{result}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stops_repeating_tool_call_cycles() {
        let (dir, session) = session();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("b.txt"), "b").unwrap();
        let mut turns = Vec::new();
        for _ in 0..3 {
            turns.push(tool_turn("read", json!({"path": "a.txt"})));
            turns.push(tool_turn("read", json!({"path": "b.txt"})));
        }
        let provider = ScriptedProvider::new(turns);
        let config = Config {
            max_repeated_calls: 10,
            verify: crate::config::VerifySettings {
                auto: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let err = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "loop",
            &mut AgentHooks::noop(),
        )
        .unwrap_err();
        assert!(err.contains("repeating tool-call cycle"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn final_report_reflects_recorded_changes_and_commands() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![
            tool_turn("bash", json!({"command": "echo hello"})),
            tool_turn(
                "write",
                json!({"path": "a.txt", "content": "hello", "force": true}),
            ),
            text_turn("all done"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        let outcome = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "create a.txt",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        let report = outcome.report.unwrap();
        assert!(report.success, "{report:?}");
        assert_eq!(report.goal, "create a.txt");
        assert_eq!(report.commands.len(), 1);
        assert!(report.commands[0].ok);
        assert!(report.files.iter().any(|f| f.path.ends_with("a.txt")));
        assert_eq!(outcome.commands.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn delegate_is_unavailable_when_subagents_are_disabled() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![
            tool_turn(
                "delegate",
                json!({"role": "research", "task": "find the entry point"}),
            ),
            text_turn("done"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        run_turn(
            &session,
            &provider,
            &config,
            &[],
            "delegate",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        let result = session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .find_map(|b| match b {
                ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .unwrap();
        assert!(result.contains("subagents are disabled"), "{result}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn malformed_tool_arguments_are_reported_not_executed() {
        let (dir, session) = session();
        let mut call = ToolCall::new("c1", "write", json!({}));
        call.parse_error = Some("not JSON".into());
        let provider = ScriptedProvider::new(vec![
            AssistantTurn {
                text: String::new(),
                tool_calls: vec![call],
                usage: Usage::default(),
            },
            text_turn("fixed"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        let outcome = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "write",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        let history = session.messages();
        let tool_result = history
            .iter()
            .flat_map(|m| m.content.iter())
            .find_map(|b| match b {
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => Some((content.clone(), *is_error)),
                _ => None,
            })
            .unwrap();
        assert_eq!(tool_result.1, Some(true));
        assert!(tool_result.0.contains("not valid JSON"));
        assert!(!dir.join("anything").exists());
        assert_eq!(outcome.turns, 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn auto_verification_marks_failed_changes_as_unverified() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![
            tool_turn(
                "write",
                json!({"path": "a.txt", "content": "hello", "force": true}),
            ),
            text_turn("done"),
            text_turn("still done"),
        ]);
        let config = Config {
            verify: crate::config::VerifySettings {
                auto: true,
                commands: vec!["false".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let outcome = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "write",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        assert_eq!(outcome.verified, Some(false));
        let report = session.verification().unwrap();
        assert!(!report.ok);
        assert!(dir.join("a.txt").is_file());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn auto_verification_passes_when_checks_pass() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![
            tool_turn(
                "write",
                json!({"path": "a.txt", "content": "hello", "force": true}),
            ),
            text_turn("done"),
        ]);
        let config = Config {
            verify: crate::config::VerifySettings {
                auto: true,
                commands: vec!["true".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let outcome = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "write",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        assert_eq!(outcome.verified, Some(true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn approvals_deny_destructive_commands() {
        let (dir, session) = session();
        std::fs::write(dir.join("keep.txt"), "keep").unwrap();
        let provider = ScriptedProvider::new(vec![
            tool_turn("bash", json!({"command": "rm -rf keep.txt"})),
            text_turn("declined"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        let mut hooks = AgentHooks::noop();
        hooks.approve = Some(Box::new(|_| false));
        run_turn(&session, &provider, &config, &[], "delete", &mut hooks).unwrap();
        assert!(dir.join("keep.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn denied_approval_does_not_announce_a_tool_start() {
        let (dir, session) = session();
        std::fs::write(dir.join("keep.txt"), "keep").unwrap();
        let provider = ScriptedProvider::new(vec![
            tool_turn("bash", json!({"command": "rm -rf keep.txt"})),
            text_turn("declined"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        let starts = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = starts.clone();
        let mut hooks = AgentHooks::noop();
        hooks.approve = Some(Box::new(|_| false));
        hooks.emit = Box::new(move |event| {
            if let AgentEvent::ToolStart { .. } = event {
                counted.fetch_add(1, Ordering::Relaxed);
            }
        });
        run_turn(&session, &provider, &config, &[], "delete", &mut hooks).unwrap();
        assert_eq!(starts.load(Ordering::Relaxed), 0);
        assert!(dir.join("keep.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cancelled_approval_reports_cancellation_without_running() {
        let (dir, session) = session();
        std::fs::write(dir.join("keep.txt"), "keep").unwrap();
        let flag = session.cancel.clone();
        let provider = ScriptedProvider::new(vec![tool_turn(
            "bash",
            json!({"command": "rm -rf keep.txt"}),
        )]);
        let mut config = Config::default();
        config.verify.auto = false;
        let mut hooks = AgentHooks::noop();
        hooks.approve = Some(Box::new(move |_| {
            flag.store(true, Ordering::Relaxed);
            false
        }));
        let err = run_turn(&session, &provider, &config, &[], "delete", &mut hooks).unwrap_err();
        assert_eq!(err, "cancelled");
        let history = session.messages();
        let result = history
            .iter()
            .flat_map(|message| message.content.iter())
            .find_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .unwrap();
        assert!(result.contains("approval cancelled by user"), "{result}");
        assert!(dir.join("keep.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cancellation_persists_tool_results() {
        let (dir, session) = session();
        let flag = session.cancel.clone();
        let mut hooks = AgentHooks::noop();
        hooks.emit = Box::new(move |event| {
            if let AgentEvent::ToolStart { .. } = event {
                flag.store(true, Ordering::Relaxed);
            }
        });
        let provider = ScriptedProvider::new(vec![tool_turn("ls", json!({}))]);
        let mut config = Config::default();
        config.verify.auto = false;
        let err = run_turn(&session, &provider, &config, &[], "cancel", &mut hooks).unwrap_err();
        assert_eq!(err, "cancelled");
        let history = session.messages();
        let has_result = history
            .iter()
            .flat_map(|m| m.content.iter())
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        assert!(
            has_result,
            "cancelled turn must leave a tool result for every tool call"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn turn_records_a_completed_task_workspace() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![
            tool_turn(
                "write",
                json!({"path": "note.txt", "content": "hi", "force": true}),
            ),
            text_turn("done"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        run_turn(
            &session,
            &provider,
            &config,
            &[],
            "summarize the repo",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        let tasks = session.task_list();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].title, "summarize the repo");
        assert_eq!(tasks[0].status, "completed");
        assert_eq!(tasks[0].files.len(), 1);
        assert!(tasks[0].files[0].ends_with("note.txt"));
        assert!(session.current_task_id().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cancelled_turn_marks_the_task_failed() {
        let (dir, session) = session();
        let flag = session.cancel.clone();
        let mut hooks = AgentHooks::noop();
        hooks.emit = Box::new(move |event| {
            if let AgentEvent::ToolStart { .. } = event {
                flag.store(true, Ordering::Relaxed);
            }
        });
        let provider = ScriptedProvider::new(vec![tool_turn("ls", json!({}))]);
        let mut config = Config::default();
        config.verify.auto = false;
        let err = run_turn(&session, &provider, &config, &[], "cancel", &mut hooks).unwrap_err();
        assert_eq!(err, "cancelled");
        let tasks = session.task_list();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, "failed");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn planning_mode_sets_a_plan_without_tools() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![text_turn(
            "{\"steps\": [{\"title\": \"read\"}, {\"title\": \"edit\"}]}",
        )]);
        let plan = run_planning_turn(
            &session,
            &provider,
            &Config::default(),
            "do work",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        assert_eq!(plan.steps.len(), 2);
        assert!(session.plan().is_some());
        assert_eq!(session.message_count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn effective_system_includes_plan() {
        let (dir, session) = session();
        session.set_plan(Plan::new(
            "goal",
            vec![crate::plan::PlanStep {
                title: "step".into(),
                status: crate::plan::StepStatus::InProgress,
                note: String::new(),
            }],
        ));
        let system = effective_system(&session);
        assert!(system.contains("Current plan"));
        assert!(system.contains("update_plan"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_old_and_new_exit_markers() {
        assert_eq!(parse_exit_code("out\n(exit 0, 12ms)"), Some(0));
        assert_eq!(parse_exit_code("out\n(exit code Some(1), 12ms)"), Some(1));
        assert_eq!(parse_exit_code("out\n(exit ?, 12ms)"), None);
        assert_eq!(parse_exit_code("out\n(exit code None, 12ms)"), None);
    }
}
