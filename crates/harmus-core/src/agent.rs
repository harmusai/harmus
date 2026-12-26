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
use crate::types::{AssistantTurn, ContentBlock, Message, Role, ToolCall, ToolSpec, Usage};
use crate::verify::VerificationReport;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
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
    /// A task in the orchestrated task graph changed state.
    Task {
        id: String,
        title: String,
        agent: String,
        status: String,
        summary: String,
    },
    /// A workflow started, progressed, or finished.
    Workflow {
        name: String,
        status: String,
        summary: String,
    },
    /// A running task reported progress (turns, tool calls, tokens, time).
    TaskProgress {
        id: String,
        agent: String,
        turns: u32,
        tool_calls: u32,
        tokens: u64,
        elapsed_ms: u64,
    },
    /// An agent posted a structured artifact.
    Artifact {
        task_id: String,
        kind: String,
        title: String,
    },
    /// Integration produced a result for one task.
    Integration {
        task_id: String,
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
            AgentEvent::Task {
                id,
                title,
                agent,
                status,
                summary,
            } => json!({
                "type": "task",
                "id": id,
                "title": title,
                "agent": agent,
                "status": status,
                "summary": summary,
            }),
            AgentEvent::Workflow {
                name,
                status,
                summary,
            } => json!({ "type": "workflow", "name": name, "status": status, "summary": summary }),
            AgentEvent::TaskProgress {
                id,
                agent,
                turns,
                tool_calls,
                tokens,
                elapsed_ms,
            } => json!({
                "type": "task_progress",
                "id": id,
                "agent": agent,
                "turns": turns,
                "toolCalls": tool_calls,
                "tokens": tokens,
                "elapsedMs": elapsed_ms,
            }),
            AgentEvent::Artifact {
                task_id,
                kind,
                title,
            } => json!({ "type": "artifact", "taskId": task_id, "kind": kind, "title": title }),
            AgentEvent::Integration {
                task_id,
                status,
                summary,
            } => json!({
                "type": "integration",
                "taskId": task_id,
                "status": status,
                "summary": summary,
            }),
            AgentEvent::Notice { text } => json!({ "type": "notice", "text": text }),
        }
    }
}

fn truncate_for_event(s: &str) -> String {
    crate::util::truncate_str(s, 4000)
}

/// How many times an empty model response or an unfinished plan may be
/// retried before the turn is reported as incomplete.
const MAX_EMPTY_RESPONSES: u32 = 2;
const MAX_PLAN_NUDGES: u32 = 2;
/// A response cut off by the output token limit is not a completion. Nudge a
/// bounded number of times, then fail with an actionable error.
const MAX_TRUNCATED_RESPONSES: u32 = 2;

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
    /// Tool calls that returned an error, even when the turn recovered.
    pub failed_tool_calls: u32,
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
    let mut messages = normalize_history(&session.messages());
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
        scope: None,
        external: None,
    };

    let changes_at_start = session.changes().len();
    let mut outcome = TurnOutcome::default();
    let mut turn: u32 = 0;
    let mut call_counts: HashMap<String, u32> = HashMap::new();
    let mut error_counts: HashMap<String, u32> = HashMap::new();
    let mut verification_rounds: u32 = 0;
    let mut empty_responses: u32 = 0;
    let mut plan_nudges: u32 = 0;
    let mut review_nudges: u32 = 0;
    let mut truncated_responses: u32 = 0;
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
        let history = normalize_history(&session.messages());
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

        // A truncated response is not a completion: the text or the tool
        // arguments may stop mid-token. Record it, tell the user, and ask the
        // model to continue from where it stopped.
        if reply.truncated {
            if truncated_responses >= MAX_TRUNCATED_RESPONSES {
                return Err(
                    "the model repeatedly hit the output token limit; increase maxOutputTokens or narrow the task"
                        .into(),
                );
            }
            truncated_responses += 1;
            (hooks.emit)(AgentEvent::Notice {
                text: format!(
                    "the model hit its output token limit (response {truncated_responses}/{MAX_TRUNCATED_RESPONSES}); asking it to continue"
                ),
            });
            if reply.tool_calls.is_empty() {
                session.push_message(Message::user_text(
                    "[harmus] Your previous response was cut off because it reached the output token limit. Continue exactly where it stopped. If a file change was cut off, re-issue the complete tool call.",
                ));
                (hooks.emit)(AgentEvent::TurnEnd { turn });
                continue;
            }
        } else {
            // Only consecutive truncations indicate a model or limit problem.
            // A successful turn between them resets the budget.
            truncated_responses = 0;
        }

        if reply.tool_calls.is_empty() {
            // A turn that claims to be done with no text and no tool call is
            // not a completion. Ask once or twice, then fail honestly.
            if reply.text.trim().is_empty() {
                if empty_responses < MAX_EMPTY_RESPONSES {
                    empty_responses += 1;
                    session.push_message(Message::user_text(
                        "[harmus] Your previous response was empty. Continue the task: either take the next concrete step with a tool, or explain the result. Do not stop silently.",
                    ));
                    (hooks.emit)(AgentEvent::Notice {
                        text: "empty model response — asking it to continue".into(),
                    });
                    (hooks.emit)(AgentEvent::TurnEnd { turn });
                    continue;
                }
                return Err(
                    "the model returned an empty response twice; check the provider, model, and max_output_tokens"
                        .into(),
                );
            }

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

            // Review the actual diff once before finishing. Only high-severity
            // deterministic findings interrupt; lower ones are advisory.
            if review_nudges == 0 {
                let findings = high_severity_findings(session);
                if !findings.is_empty() {
                    review_nudges += 1;
                    let detail = findings
                        .iter()
                        .take(8)
                        .map(|finding| format!("- {}: {}", finding.location(), finding.description))
                        .collect::<Vec<_>>()
                        .join("\n");
                    session.push_message(Message::user_text(format!(
                        "[harmus] Self-review of the current diff found {} high-severity issue(s):\n{detail}\nFix them before finishing.",
                        findings.len()
                    )));
                    (hooks.emit)(AgentEvent::Notice {
                        text: "self-review found high-severity issues in the diff".into(),
                    });
                    (hooks.emit)(AgentEvent::TurnEnd { turn });
                    continue;
                }
            }

            // A plan with unfinished work means the task is not done. Nudge a
            // bounded number of times; if the model still stops, the final
            // report lists the unfinished steps instead of claiming success.
            if let Some(plan) = session.plan() {
                if !plan.steps.is_empty()
                    && !plan.is_complete()
                    && !plan.has_failures()
                    && plan_nudges < MAX_PLAN_NUDGES
                {
                    plan_nudges += 1;
                    let (done, _, _, pending) = plan.counts();
                    let next = plan
                        .next_step()
                        .map(|index| format!("{}. {}", index + 1, plan.steps[index].title))
                        .unwrap_or_else(|| "review the remaining steps".into());
                    session.push_message(Message::user_text(format!(
                        "[harmus] The plan is not finished: {done} of {} steps complete, {pending} pending. Continue with the next step ({next}). If the task is actually complete, call update_plan so every step is `completed`; mark abandoned steps `failed` with a note.",
                        plan.steps.len()
                    )));
                    (hooks.emit)(AgentEvent::Notice {
                        text: "plan has unfinished steps — asking the model to continue".into(),
                    });
                    (hooks.emit)(AgentEvent::TurnEnd { turn });
                    continue;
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
        let mut batch_failed: u32 = 0;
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
            let mut result = if let Some(request) = crate::security::tool_approval(config, call) {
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
                batch_failed += 1;
                outcome.failed_tool_calls += 1;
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

        if batch_failed > 0 {
            let total = reply.tool_calls.len() as u32;
            let text = if batch_failed == total {
                format!("all {total} tool call(s) in this step failed; the model is being asked to recover")
            } else {
                format!("{batch_failed} of {total} tool call(s) failed; continuing with recovery guidance")
            };
            (hooks.emit)(AgentEvent::Notice { text });
        }

        if reply.truncated {
            // Keep the nudge in the same user turn as the tool results so
            // providers never see two consecutive user messages.
            results.push(ContentBlock::text(
                "[harmus] Your previous response was cut off at the output token limit after these tool calls. Continue the task from the current state; do not repeat a tool call whose result you already have.",
            ));
        }
        session.push_message(Message::user_blocks(results));
        (hooks.emit)(AgentEvent::TurnEnd { turn });
    }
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
                    "enum": ["research", "planning", "coding", "testing", "review", "debugging"],
                    "description": "Subagent role. research/planning/review are read-only; coding/testing/debugging modify files and require subagents.allowImplementation."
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
    let Some(role) = crate::subagent::AgentRole::parse(role_raw) else {
        return ToolResult::err(format!(
            "delegate: unknown role `{role_raw}` (research, planning, coding, testing, review, debugging)"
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
    if role == crate::subagent::AgentRole::Coding && !config.subagents.allow_implementation {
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
        max_tool_calls: config.subagents.max_tool_calls,
        timeout_secs: config.subagents.timeout_secs,
        max_output_tokens: config.subagents.token_budget,
        tools: None,
        requires_verification: Vec::new(),
        max_repeats: config.max_repeated_calls,
    };
    let routed_provider = match crate::routing::explicit_route(config, role, None) {
        Ok(Some(route)) => Some(route.provider()),
        Ok(None) => None,
        Err(error) => {
            (hooks.emit)(AgentEvent::Subagent {
                role: role.as_str().into(),
                status: "failed".into(),
                summary: error,
            });
            return ToolResult::err("the delegated role has no compatible model configured");
        }
    };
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
    if let Some(external) = &ctx.external {
        if external.specs.iter().any(|t| t.spec.name == call.name) {
            return (external.execute)(call);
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

/// Put a history into the shape every provider accepts: no empty messages,
/// no consecutive same-role messages, a leading user message, and one tool
/// result for every tool call. Anthropic rejects a history that violates the
/// last two rules; OpenAI-shaped endpoints and Gemini are less strict but
/// behave better with a canonical shape. The persisted transcript is left
/// untouched.
pub fn normalize_history(messages: &[Message]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::new();
    for message in messages {
        let mut message = message.clone();
        message.content.retain(
            |block| !matches!(block, ContentBlock::Text { text } if text.trim().is_empty()),
        );
        if message.content.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(previous) if previous.role == message.role => {
                previous.content.extend(message.content);
            }
            _ => out.push(message),
        }
    }
    if out.first().map(|m| m.role) == Some(Role::Assistant) {
        out.insert(0, Message::user_text("[continuing an earlier session]"));
    }

    let mut index = 0;
    while index < out.len() {
        if out[index].role != Role::Assistant {
            index += 1;
            continue;
        }
        let pending: Vec<(String, String)> = out[index]
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, name, .. } => Some((id.clone(), name.clone())),
                _ => None,
            })
            .collect();
        if pending.is_empty() {
            index += 1;
            continue;
        }
        let next_is_user = out.get(index + 1).map(|m| m.role) == Some(Role::User);
        let answered: HashSet<String> = if next_is_user {
            out[index + 1]
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                    _ => None,
                })
                .collect()
        } else {
            HashSet::new()
        };
        let missing: Vec<ContentBlock> = pending
            .iter()
            .filter(|(id, _)| !answered.contains(id))
            .map(|(id, name)| ContentBlock::ToolResult {
                tool_use_id: id.clone(),
                name: name.clone(),
                content: "tool result missing (the previous run was interrupted)".into(),
                is_error: Some(true),
            })
            .collect();
        if !missing.is_empty() {
            if next_is_user {
                out[index + 1].content.splice(0..0, missing);
            } else {
                out.insert(index + 1, Message::user_blocks(missing));
            }
        }
        index += 2;
    }
    out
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

/// Deterministic high-severity review findings over the workspace diff.
fn high_severity_findings(session: &Session) -> Vec<crate::review::Finding> {
    let paths: Vec<String> = session
        .changes()
        .iter()
        .filter_map(|change| {
            std::path::Path::new(&change.path)
                .strip_prefix(&session.root)
                .ok()
                .map(|path| path.to_string_lossy().to_string())
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if paths.is_empty() {
        return Vec::new();
    }
    let Ok(input) = crate::review::collect_input(&session.root, false, &paths) else {
        return Vec::new();
    };
    crate::review::static_findings_at(Some(&session.root), &input)
        .into_iter()
        .filter(|finding| finding.severity == crate::review::Severity::High)
        .collect()
}

/// Run verification when the session has changes the last verification does
/// not cover. Returns the report when a run happened.
fn verify_if_needed(
    session: &Session,
    config: &Config,
    _changes_at_start: usize,
) -> Option<VerificationReport> {
    if session.changes().is_empty() || session.verification_is_current() {
        return None;
    }
    let profile = crate::verify::detect(&session.root, &config.verify);
    if profile.verify_commands.is_empty() && profile.test_commands.is_empty() {
        return None;
    }
    // Risk-based verification: documentation-only changes do not run the
    // build. Paths are relative to the workspace root for classification.
    let changed: Vec<String> = session
        .changes()
        .into_iter()
        .map(|change| {
            std::path::Path::new(&change.path)
                .strip_prefix(&session.root)
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or(change.path)
        })
        .collect();
    let plan = crate::verify::checks_for_paths(&profile, &changed);
    if plan.is_empty() {
        return None;
    }
    let report = crate::verify::run_check_plan(
        &plan,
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
        outcome.failed_tool_calls,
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
    let findings = high_severity_findings(session);
    if !findings.is_empty() {
        for finding in &findings {
            report.remaining.push(format!(
                "self-review: {} — {}",
                finding.location(),
                finding.description
            ));
        }
        report.success = false;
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
                    truncated: false,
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
            truncated: false,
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
            truncated: false,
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
    fn normalize_history_merges_roles_and_fills_missing_tool_results() {
        let messages = vec![
            Message::assistant(vec![ContentBlock::ToolUse {
                id: "call-1".into(),
                name: "read".into(),
                input: json!({ "path": "a.txt" }),
            }]),
            Message::user_text("what next?"),
            Message::user_text(""),
        ];
        let fixed = normalize_history(&messages);
        assert_eq!(fixed[0].role, Role::User);
        assert_eq!(fixed.len(), 3, "{fixed:?}");
        assert_eq!(fixed[1].role, Role::Assistant);
        assert!(fixed[2].content.iter().any(|block| matches!(
            block,
            ContentBlock::ToolResult { tool_use_id, is_error: Some(true), .. } if tool_use_id == "call-1"
        )));
        assert!(fixed[2]
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Text { text } if text == "what next?")));
    }

    #[test]
    fn empty_responses_are_retried_then_reported() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![text_turn(""), text_turn(""), text_turn("")]);
        let mut config = Config::default();
        config.verify.auto = false;
        let err = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "do work",
            &mut AgentHooks::noop(),
        )
        .unwrap_err();
        assert!(err.contains("empty response"), "{err}");
        let nudges = session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .filter(|block| matches!(block, ContentBlock::Text { text } if text.contains("response was empty")))
            .count();
        assert_eq!(nudges, MAX_EMPTY_RESPONSES as usize);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_empty_response_can_be_recovered() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![text_turn(""), text_turn("finished")]);
        let mut config = Config::default();
        config.verify.auto = false;
        let outcome = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "do work",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        assert!(outcome.text.contains("finished"));
        assert_eq!(outcome.turns, 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unfinished_plan_blocks_a_success_claim() {
        let (dir, session) = session();
        session.set_plan(Plan::new(
            "goal",
            vec![crate::plan::PlanStep {
                title: "write the code".into(),
                status: crate::plan::StepStatus::Pending,
                note: String::new(),
                ..Default::default()
            }],
        ));
        let provider = ScriptedProvider::new(vec![text_turn("done"), text_turn("done")]);
        let mut config = Config::default();
        config.verify.auto = false;
        let outcome = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "do work",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        let report = outcome.report.unwrap();
        assert!(!report.success, "{}", report.render());
        assert!(report.render().contains("plan has 1 unfinished step(s)"));
        assert!(session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .any(|block| matches!(block, ContentBlock::Text { text } if text.contains("plan is not finished"))));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_recovered_tool_failure_is_reported_as_partial() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![
            tool_turn("read", json!({"path": "missing.txt"})),
            text_turn("recovered"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        let outcome = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "read a missing file",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        assert_eq!(outcome.failed_tool_calls, 1);
        let report = outcome.report.unwrap();
        assert!(report.partial);
        assert!(report.render().contains("recovered tool failures"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn self_review_blocks_completion_on_a_high_severity_finding() {
        let (dir, session) = session();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(status.success());
        let provider = ScriptedProvider::new(vec![
            tool_turn(
                "write",
                json!({
                    "path": "secret.rs",
                    "content": "const KEY: &str = \"sk-abcdefghijklmnopqrstuvwxyz\";\n",
                }),
            ),
            text_turn("done"),
            text_turn("done"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        let outcome = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "add a key",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        assert!(session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .any(
                |block| matches!(block, ContentBlock::Text { text } if text.contains("Self-review"))
            ));
        let report = outcome.report.unwrap();
        assert!(!report.success, "{}", report.render());
        assert!(report
            .remaining
            .iter()
            .any(|issue| issue.contains("self-review")));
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
                truncated: false,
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
                ..Default::default()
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

    fn truncated_turn(text: &str) -> AssistantTurn {
        AssistantTurn {
            truncated: true,
            ..text_turn(text)
        }
    }

    #[test]
    fn a_truncated_response_is_continued_not_accepted() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![
            truncated_turn("the answer is"),
            text_turn("the answer is 42"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        let outcome = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "answer",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        assert_eq!(outcome.turns, 2);
        assert!(outcome.text.contains("42"), "{}", outcome.text);
        let nudges = session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .filter(|block| matches!(block, ContentBlock::Text { text } if text.contains("output token limit")))
            .count();
        assert_eq!(nudges, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn isolated_truncations_do_not_exhaust_the_retry_budget() {
        let (dir, session) = session();
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        let provider = ScriptedProvider::new(vec![
            truncated_turn("partial one"),
            tool_turn("read", json!({"path": "a.txt"})),
            truncated_turn("partial two"),
            tool_turn("read", json!({"path": "a.txt"})),
            truncated_turn("partial three"),
            text_turn("done"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        let outcome = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "read twice",
            &mut AgentHooks::noop(),
        )
        .unwrap();
        assert_eq!(outcome.turns, 6);
        assert!(outcome.text.contains("done"), "{}", outcome.text);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn repeated_truncation_fails_with_actionable_error() {
        let (dir, session) = session();
        let provider = ScriptedProvider::new(vec![
            truncated_turn("one"),
            truncated_turn("two"),
            truncated_turn("three"),
        ]);
        let mut config = Config::default();
        config.verify.auto = false;
        let err = run_turn(
            &session,
            &provider,
            &config,
            &[],
            "answer",
            &mut AgentHooks::noop(),
        )
        .unwrap_err();
        assert!(err.contains("output token limit"), "{err}");
        assert!(err.contains("maxOutputTokens"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_truncated_turn_with_tool_calls_executes_then_continues() {
        let (dir, session) = session();
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        let provider = ScriptedProvider::new(vec![
            AssistantTurn {
                truncated: true,
                ..tool_turn("read", json!({"path": "a.txt"}))
            },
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
        assert!(outcome.text.contains("read it"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
