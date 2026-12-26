//! Specialized subagents: bounded delegation to a role.
//!
//! A subagent is a role configuration over the existing agent
//! infrastructure, not a separate agent implementation. Each role decides
//! which tools are available, whether it may modify files, and which model
//! task kind it routes to.
//!
//! Safety properties:
//!
//! - read-only roles (research, planning, review) get read-only tools;
//! - write roles (coding, testing, debugging) are opt-in and share the
//!   parent's approval gate;
//! - a subagent can never delegate again, so delegation cannot recurse;
//! - step, tool-call, token, and wall-clock budgets are enforced here, and
//!   cancellation propagates from the parent turn.

use crate::config::Config;
use crate::providers::{ChatRequest, Provider};
use crate::security::ApprovalRequest;
use crate::tools::{builtin_tools, Tool, ToolCtx, ToolResult};
use crate::types::{AssistantTurn, ContentBlock, Message, StreamEvent, ToolCall, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The role a subagent plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentRole {
    Research,
    Planning,
    Architecture,
    Coding,
    Frontend,
    Backend,
    Testing,
    Review,
    Debugging,
    Security,
    Documentation,
}

/// Backwards-compatible name for the role enum.
pub type SubagentRole = AgentRole;

impl AgentRole {
    pub const ALL: &'static [AgentRole] = &[
        AgentRole::Research,
        AgentRole::Planning,
        AgentRole::Architecture,
        AgentRole::Coding,
        AgentRole::Frontend,
        AgentRole::Backend,
        AgentRole::Testing,
        AgentRole::Debugging,
        AgentRole::Security,
        AgentRole::Review,
        AgentRole::Documentation,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AgentRole::Research => "research",
            AgentRole::Planning => "planning",
            AgentRole::Architecture => "architecture",
            AgentRole::Coding => "coding",
            AgentRole::Frontend => "frontend",
            AgentRole::Backend => "backend",
            AgentRole::Testing => "testing",
            AgentRole::Review => "review",
            AgentRole::Debugging => "debugging",
            AgentRole::Security => "security",
            AgentRole::Documentation => "documentation",
        }
    }

    pub fn parse(raw: &str) -> Option<AgentRole> {
        match raw.trim().to_lowercase().replace('_', "-").as_str() {
            "research" | "explore" | "investigator" => Some(AgentRole::Research),
            "planning" | "plan" | "planner" => Some(AgentRole::Planning),
            "architecture" | "architect" | "design" => Some(AgentRole::Architecture),
            "coding" | "implementation" | "implement" | "code" | "developer" => {
                Some(AgentRole::Coding)
            }
            "frontend" | "front-end" | "ui" => Some(AgentRole::Frontend),
            "backend" | "back-end" | "server" | "api" => Some(AgentRole::Backend),
            "testing" | "test" | "tests" | "qa" => Some(AgentRole::Testing),
            "review" | "reviewer" | "code-review" => Some(AgentRole::Review),
            "debugging" | "debug" | "debugger" => Some(AgentRole::Debugging),
            "security" | "sec" | "audit" => Some(AgentRole::Security),
            "documentation" | "docs" | "doc" | "writer" => Some(AgentRole::Documentation),
            _ => None,
        }
    }

    /// Read-only roles never receive write tools and never touch a session.
    pub fn read_only(self) -> bool {
        matches!(
            self,
            AgentRole::Research
                | AgentRole::Planning
                | AgentRole::Architecture
                | AgentRole::Review
                | AgentRole::Security
        )
    }

    /// Roles that modify the workspace.
    pub fn writes_files(self) -> bool {
        !self.read_only()
    }

    pub fn allowed_tools(self) -> &'static [&'static str] {
        match self {
            AgentRole::Research
            | AgentRole::Planning
            | AgentRole::Architecture
            | AgentRole::Review
            | AgentRole::Security => &[
                "read",
                "glob",
                "grep",
                "ls",
                "find_symbol",
                "git",
                "project",
            ],
            AgentRole::Documentation => &[
                "read",
                "write",
                "edit",
                "apply_patch",
                "glob",
                "grep",
                "ls",
                "git",
                "project",
            ],
            AgentRole::Coding | AgentRole::Frontend | AgentRole::Backend => &[
                "read",
                "write",
                "edit",
                "apply_patch",
                "bash",
                "glob",
                "grep",
                "ls",
                "git",
                "diagnostics",
                "find_symbol",
                "project",
                "test",
                "verify",
            ],
            AgentRole::Testing => &[
                "read",
                "write",
                "edit",
                "apply_patch",
                "bash",
                "glob",
                "grep",
                "ls",
                "git",
                "diagnostics",
                "find_symbol",
                "project",
                "test",
                "verify",
            ],
            AgentRole::Debugging => &[
                "read",
                "write",
                "edit",
                "apply_patch",
                "bash",
                "glob",
                "grep",
                "ls",
                "git",
                "diagnostics",
                "find_symbol",
                "project",
                "test",
                "verify",
            ],
        }
    }

    /// One-line description used by `harmus agents` and the delegate tool.
    pub fn description(self) -> &'static str {
        match self {
            AgentRole::Research => {
                "Investigates repositories, dependencies, and existing implementations. Read-only."
            }
            AgentRole::Planning => {
                "Turns an objective into an ordered, dependency-aware implementation plan. Read-only."
            }
            AgentRole::Architecture => {
                "Designs module boundaries, data flow, and integration contracts. Read-only."
            }
            AgentRole::Coding => {
                "Implements assigned changes and verifies them. Modifies files; requires opt-in."
            }
            AgentRole::Frontend => {
                "Implements user-interface, styling, and client-side behavior. Modifies files; requires opt-in."
            }
            AgentRole::Backend => {
                "Implements services, persistence, and API behavior. Modifies files; requires opt-in."
            }
            AgentRole::Testing => {
                "Writes and runs tests for assigned behavior. Modifies files; requires opt-in."
            }
            AgentRole::Review => {
                "Independently reviews changes for defects, regressions, and missing tests. Read-only."
            }
            AgentRole::Debugging => {
                "Reproduces failures, finds the root cause, and applies or proposes a fix. Modifies files; requires opt-in."
            }
            AgentRole::Security => {
                "Audits changes for trust boundaries, injection, secrets, and unsafe input. Read-only."
            }
            AgentRole::Documentation => {
                "Writes and updates documentation for the delivered change. Modifies files; requires opt-in."
            }
        }
    }

    fn role_prompt(self) -> &'static str {
        match self {
            AgentRole::Research => {
                "Research the codebase and report what you find. Do not modify files. Prefer read, grep, glob, ls, find_symbol, and project. Report concrete findings with file paths and line numbers, and post them as `research` artifacts."
            }
            AgentRole::Planning => {
                "Produce an implementation plan. Do not modify files. Inspect the code first, then return ordered steps with dependencies, affected files, and the checks that should pass. Declare file ownership as `ownership` artifacts. Do not claim to run tools you do not have."
            }
            AgentRole::Architecture => {
                "Design the solution. Do not modify files. State module boundaries, data flow, integration contracts, and the trade-offs you rejected. Record each decision as a `decision` artifact with its rationale."
            }
            AgentRole::Coding => {
                "Implement the task. Read before changing, stay inside the files you own, keep the change minimal and consistent with the surrounding code. Run the relevant checks and post a `test_result` artifact. Do not claim success unless the checks passed."
            }
            AgentRole::Frontend => {
                "Implement the interface part of the task: components, state, styling, and accessibility. Stay inside the files you own, run the relevant checks, and post a `test_result` artifact."
            }
            AgentRole::Backend => {
                "Implement the service part of the task: handlers, persistence, validation, and error paths. Stay inside the files you own, run the relevant checks, and post a `test_result` artifact."
            }
            AgentRole::Testing => {
                "Write and run tests for the assigned behavior. Read the source first, follow the project's existing test patterns, and post the exact commands and results as a `test_result` artifact. Never claim a test passed when it did not."
            }
            AgentRole::Review => {
                "Review the assigned diff for concrete defects, regressions, security issues, and missing tests. Do not modify files. Only report issues you can justify from the code, as JSON findings with severity, category, file, line, and suggestion."
            }
            AgentRole::Debugging => {
                "Investigate the failure, identify the root cause, and apply the smallest corrective change. Reproduce first when possible, then verify the fix and post the result as a `test_result` artifact."
            }
            AgentRole::Security => {
                "Audit the assigned change for security defects: trust boundaries, injection, path traversal, secret exposure, unsafe deserialization, and missing authorization. Do not modify files. Justify every finding from the code."
            }
            AgentRole::Documentation => {
                "Update the documentation for the delivered change: reference pages, CLI help, configuration tables, and changelog entries. Match the existing documentation style. Do not document behavior you cannot verify in the code."
            }
        }
    }
}

/// Effective limits and toolset for a role, after configuration overrides.
#[derive(Debug, Clone)]
pub struct RoleProfile {
    pub role: AgentRole,
    pub model: Option<String>,
    pub fallbacks: Vec<String>,
    pub max_steps: u32,
    pub max_tool_calls: u32,
    pub timeout_secs: u64,
    pub token_budget: u64,
    /// Effective tools: the role's own set, narrowed by configuration.
    pub tools: Vec<String>,
}

impl RoleProfile {
    pub fn for_config(config: &Config, role: AgentRole) -> RoleProfile {
        let overrides = config
            .agents
            .get(role.as_str())
            .cloned()
            .unwrap_or_default();
        let base = role.allowed_tools();
        let tools: Vec<String> = match &overrides.tools {
            Some(requested) => base
                .iter()
                .filter(|tool| requested.iter().any(|name| name == *tool))
                .map(|tool| tool.to_string())
                .collect(),
            None => base.iter().map(|tool| tool.to_string()).collect(),
        };
        RoleProfile {
            role,
            model: overrides.model.clone(),
            fallbacks: overrides.fallbacks.clone(),
            max_steps: overrides.max_steps.unwrap_or(config.subagents.max_steps),
            max_tool_calls: overrides
                .max_tool_calls
                .unwrap_or(config.subagents.max_tool_calls),
            timeout_secs: overrides
                .timeout_secs
                .unwrap_or(config.subagents.timeout_secs),
            token_budget: overrides
                .token_budget
                .unwrap_or(config.subagents.token_budget),
            tools,
        }
    }
}

/// Limits enforced for one delegation.
#[derive(Debug, Clone)]
pub struct SubagentLimits {
    pub max_steps: u32,
    /// Whether write roles are permitted at all.
    pub allow_implementation: bool,
    pub max_tool_calls: u32,
    /// Wall-clock cap for one subagent, when positive.
    pub timeout_secs: u64,
    /// Approximate token cap for one subagent, when positive.
    pub max_output_tokens: u64,
    /// Narrow the role's tool set (from `agents.<role>.tools`).
    pub tools: Option<Vec<String>>,
    /// Checks the task demanded. A write role that runs none of `test`,
    /// `verify`, or `bash` has produced no evidence of success.
    pub requires_verification: Vec<String>,
    /// Consecutive identical tool calls that count as a stall.
    pub max_repeats: u32,
}

impl Default for SubagentLimits {
    fn default() -> Self {
        SubagentLimits {
            max_steps: 12,
            allow_implementation: false,
            max_tool_calls: 40,
            timeout_secs: 300,
            max_output_tokens: 200_000,
            tools: None,
            requires_verification: Vec::new(),
            max_repeats: 3,
        }
    }
}

/// Progress reported by a running subagent, for a parent dashboard.
#[derive(Debug, Clone)]
pub struct SubagentProgress {
    pub role: String,
    pub turns: u32,
    pub tool_calls: u32,
    pub usage: Usage,
    pub last_tool: Option<String>,
    pub elapsed_ms: u64,
}

/// Runtime budget handed to one subagent run.
#[derive(Clone, Default)]
pub struct SubagentBudget {
    pub deadline: Option<Instant>,
    /// Extra cancellation flag polled by the watchdog (per-task cancel).
    pub cancel: Option<Arc<AtomicBool>>,
    /// Files this task owns.
    pub scope: Option<Arc<crate::tools::FileScope>>,
    /// Progress sink for the parent.
    pub progress: Option<Arc<dyn Fn(SubagentProgress) + Send + Sync>>,
}

impl std::fmt::Debug for SubagentBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentBudget")
            .field("deadline", &self.deadline)
            .field("cancel", &self.cancel.is_some())
            .field("scope", &self.scope)
            .field("progress", &self.progress.is_some())
            .finish()
    }
}

/// The structured result of a delegation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentOutcome {
    pub role: String,
    pub summary: String,
    pub turns: u32,
    pub tool_calls: u32,
    pub tools_used: Vec<String>,
    pub success: bool,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub files_changed: Vec<String>,
    /// Structured artifacts the agent posted.
    #[serde(default)]
    pub artifacts: Vec<crate::artifacts::Artifact>,
    /// Verification evidence: commands the agent actually ran.
    #[serde(default)]
    pub evidence: Vec<String>,
    /// Files changed outside the task's declared scope.
    #[serde(default)]
    pub scope_violations: Vec<String>,
    /// The agent repeated the same tool call and was stopped.
    #[serde(default)]
    pub stalled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl SubagentOutcome {
    pub fn render(&self) -> String {
        let mut out = format!(
            "subagent {}: {}, {} — {}\n",
            self.role,
            crate::util::plural(self.turns as usize, "turn"),
            crate::util::plural(self.tool_calls as usize, "tool call"),
            if self.success {
                "completed"
            } else if self.cancelled {
                "cancelled"
            } else if self.stalled {
                "stalled"
            } else if self.timed_out {
                "timed out"
            } else {
                "incomplete"
            }
        );
        if !self.tools_used.is_empty() {
            out.push_str(&format!("tools: {}\n", self.tools_used.join(", ")));
        }
        if !self.files_changed.is_empty() {
            out.push_str(&format!("files: {}\n", self.files_changed.join(", ")));
        }
        if !self.scope_violations.is_empty() {
            out.push_str(&format!(
                "outside scope: {}\n",
                self.scope_violations.join(", ")
            ));
        }
        if !self.artifacts.is_empty() {
            out.push_str(&format!("artifacts: {}\n", self.artifacts.len()));
        }
        if let Some(error) = &self.error {
            out.push_str(&format!("error: {error}\n"));
        }
        out.push_str(&self.summary);
        out
    }

    fn stopped(role: AgentRole, reason: &str) -> SubagentOutcome {
        SubagentOutcome {
            role: role.as_str().to_string(),
            summary: reason.to_string(),
            turns: 0,
            tool_calls: 0,
            tools_used: Vec::new(),
            success: false,
            cancelled: reason == "cancelled",
            timed_out: reason.starts_with("timed out"),
            usage: Usage::default(),
            files_changed: Vec::new(),
            artifacts: Vec::new(),
            evidence: Vec::new(),
            scope_violations: Vec::new(),
            stalled: false,
            error: Some(reason.to_string()),
        }
    }

    fn stalled(role: AgentRole, reason: &str) -> SubagentOutcome {
        let mut outcome = SubagentOutcome::stopped(role, reason);
        outcome.stalled = true;
        outcome
    }
}

type ApprovalFn<'a> = dyn Fn(&ApprovalRequest) -> bool + 'a;

/// Run one subagent to completion with default limits.
pub fn run(
    role: AgentRole,
    task: &str,
    ctx: &ToolCtx,
    provider: &dyn Provider,
    limits: SubagentLimits,
    approve: Option<&ApprovalFn<'_>>,
) -> Result<SubagentOutcome, String> {
    run_with_budget(
        role,
        task,
        ctx,
        provider,
        limits,
        approve,
        SubagentBudget::default(),
    )
}

/// Run one subagent with an explicit deadline.
pub fn run_with_budget(
    role: AgentRole,
    task: &str,
    ctx: &ToolCtx,
    provider: &dyn Provider,
    limits: SubagentLimits,
    approve: Option<&ApprovalFn<'_>>,
    budget: SubagentBudget,
) -> Result<SubagentOutcome, String> {
    if task.trim().is_empty() {
        return Err("subagent: the task must not be empty".into());
    }
    if role.writes_files() && !limits.allow_implementation {
        return Err(format!(
            "subagent: {} delegation is disabled (set subagents.allowImplementation to enable it)",
            role.as_str()
        ));
    }

    let mut allowed: Vec<&str> = role.allowed_tools().to_vec();
    if let Some(narrowed) = &limits.tools {
        allowed.retain(|tool| narrowed.iter().any(|name| name == tool));
    }
    let tools: Vec<Box<dyn Tool>> = builtin_tools()
        .into_iter()
        .filter(|tool| allowed.iter().any(|name| *name == tool.name()))
        .collect();
    let mut specs = tools.iter().map(|tool| tool.spec()).collect::<Vec<_>>();
    if let Some(external) = &ctx.external {
        specs.extend(external.specs.iter().map(|tool| tool.spec.clone()));
    }

    // Cancellation propagates from the parent turn; the deadline is enforced
    // by a watchdog so a blocked provider request still stops promptly.
    let child_cancel = Arc::new(AtomicBool::new(false));
    let watchdog = start_watchdog(
        Arc::clone(&ctx.cancel),
        Arc::clone(&child_cancel),
        budget.deadline,
        budget.cancel.clone(),
    );

    let tool_ctx = ToolCtx {
        cwd: ctx.cwd.clone(),
        root: ctx.root.clone(),
        cancel: Arc::clone(&child_cancel),
        env: ctx.env.clone(),
        config: ctx.config.clone(),
        session: if role.read_only() {
            None
        } else {
            ctx.session.clone()
        },
        scope: budget.scope.clone().or_else(|| ctx.scope.clone()),
        external: ctx.external.clone(),
    };

    let files_before = changed_paths(ctx);
    let overview = crate::repo::overview(&ctx.root);
    let system = format!(
        "{}\n\nYou are a {} subagent working under the main Harmus agent. \
You cannot delegate to another agent. Stay strictly within the task below. \
Use only the tools provided. Report concrete findings with file paths and line numbers. \
If you cannot complete the task, say exactly what blocked you.\n\nWorkspace: {}\n{}\n\nTask:\n{task}",
        role.role_prompt(),
        role.as_str(),
        ctx.root.display(),
        overview.summary_line()
    );
    let mut messages = vec![Message::user_text(task)];

    let mut turns = 0u32;
    let mut tool_calls = 0u32;
    let mut tools_used: Vec<String> = Vec::new();
    let mut last_text = String::new();
    let mut usage = Usage::default();
    let started = Instant::now();
    let task_id = budget
        .scope
        .as_ref()
        .map(|scope| scope.task_id.clone())
        .unwrap_or_else(|| role.as_str().to_string());
    let mut evidence: Vec<String> = Vec::new();
    let mut recent: Vec<String> = Vec::new();
    let mut stall_reason: Option<String> = None;

    while turns < limits.max_steps.max(1) {
        if child_cancel.load(Ordering::Relaxed) {
            stop_watchdog(watchdog);
            let mut outcome = SubagentOutcome::stopped(role, "cancelled");
            outcome.turns = turns;
            outcome.tool_calls = tool_calls;
            outcome.tools_used = tools_used;
            outcome.usage = usage;
            outcome.files_changed = new_changes(ctx, files_before);
            return Ok(outcome);
        }
        if let Some(deadline) = budget.deadline {
            if Instant::now() >= deadline {
                stop_watchdog(watchdog);
                let mut outcome =
                    SubagentOutcome::stopped(role, "timed out before the next model turn");
                outcome.turns = turns;
                outcome.tool_calls = tool_calls;
                outcome.tools_used = tools_used;
                outcome.usage = usage;
                outcome.files_changed = new_changes(ctx, files_before);
                return Ok(outcome);
            }
        }
        turns += 1;
        let reply: AssistantTurn = {
            let request = ChatRequest {
                messages: &messages,
                system: &system,
                tools: &specs,
                max_tokens: ctx.config.max_output_tokens,
            };
            let mut emit = |_event: StreamEvent| {};
            match provider.chat(&request, &mut emit, &child_cancel) {
                Ok(reply) => reply,
                Err(error) => {
                    stop_watchdog(watchdog);
                    if child_cancel.load(Ordering::Relaxed) {
                        let mut outcome = SubagentOutcome::stopped(role, "cancelled");
                        outcome.turns = turns - 1;
                        outcome.tool_calls = tool_calls;
                        outcome.tools_used = tools_used;
                        outcome.usage = usage;
                        outcome.files_changed = new_changes(ctx, files_before);
                        return Ok(outcome);
                    }
                    return Err(format!(
                        "{error}\n\nRecovery: {}",
                        crate::failure::provider_failure(&error).hint()
                    ));
                }
            }
        };
        usage.add(reply.usage);
        if let Some(progress) = &budget.progress {
            progress(SubagentProgress {
                role: role.as_str().to_string(),
                turns,
                tool_calls,
                usage,
                last_tool: reply.tool_calls.last().map(|call| call.name.clone()),
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
        if limits.max_output_tokens > 0
            && (usage.input_tokens + usage.output_tokens) > limits.max_output_tokens
        {
            stop_watchdog(watchdog);
            let mut outcome = SubagentOutcome::stopped(
                role,
                &format!(
                    "token budget exhausted after {} turns ({} in, {} out)",
                    turns, usage.input_tokens, usage.output_tokens
                ),
            );
            outcome.turns = turns;
            outcome.tool_calls = tool_calls;
            outcome.tools_used = tools_used;
            outcome.usage = usage;
            outcome.files_changed = new_changes(ctx, files_before);
            return Ok(outcome);
        }

        let mut blocks: Vec<ContentBlock> = Vec::new();
        if !reply.text.is_empty() {
            blocks.push(ContentBlock::text(reply.text.clone()));
            last_text = reply.text.clone();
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
        messages.push(Message::assistant(blocks));

        if reply.tool_calls.is_empty() {
            stop_watchdog(watchdog);
            let changed = new_changes(ctx, files_before);
            let artifacts = crate::artifacts::parse_artifacts(&last_text, &task_id, role.as_str());
            let scope_violations: Vec<String> = changed
                .iter()
                .filter(|path| {
                    budget
                        .scope
                        .as_ref()
                        .map(|scope| !scope.permits(path))
                        .unwrap_or(false)
                })
                .cloned()
                .collect();
            let mut success = true;
            let mut error: Option<String> = None;
            if let Some(reason) = &stall_reason {
                success = false;
                error = Some(reason.clone());
            }
            if success && last_text.trim().is_empty() {
                success = false;
                error = Some("the agent returned an empty result".into());
            }
            if success && role.writes_files() && !limits.requires_verification.is_empty() {
                let ran_check = evidence.iter().any(|command| !command.trim().is_empty());
                let reported = artifacts
                    .iter()
                    .any(|artifact| artifact.kind == crate::artifacts::ArtifactKind::TestResult);
                if !ran_check && !reported {
                    success = false;
                    error = Some(format!(
                        "no evidence of success: the task required {} but no test, verify, or build command ran",
                        limits.requires_verification.join(", ")
                    ));
                }
            }
            return Ok(SubagentOutcome {
                role: role.as_str().to_string(),
                summary: last_text,
                turns,
                tool_calls,
                tools_used,
                success,
                cancelled: false,
                timed_out: false,
                usage,
                files_changed: changed,
                artifacts,
                evidence,
                scope_violations,
                stalled: stall_reason.is_some(),
                error,
            });
        }

        let mut results = Vec::new();
        for call in &reply.tool_calls {
            if child_cancel.load(Ordering::Relaxed) {
                stop_watchdog(watchdog);
                let mut outcome = SubagentOutcome::stopped(role, "cancelled");
                outcome.turns = turns;
                outcome.tool_calls = tool_calls;
                outcome.tools_used = tools_used;
                outcome.usage = usage;
                outcome.files_changed = new_changes(ctx, files_before);
                return Ok(outcome);
            }
            if limits.max_tool_calls > 0 && tool_calls >= limits.max_tool_calls {
                results.push(ContentBlock::ToolResult {
                    tool_use_id: call.id.clone(),
                    name: call.name.clone(),
                    content: format!(
                        "subagent tool-call budget exhausted ({} calls)",
                        limits.max_tool_calls
                    ),
                    is_error: Some(true),
                });
                continue;
            }
            tool_calls += 1;
            if !tools_used.contains(&call.name) {
                tools_used.push(call.name.clone());
            }
            let signature = format!(
                "{}:{}",
                call.name,
                serde_json::to_string(&call.input).unwrap_or_default()
            );
            recent.push(signature);
            let repeats = limits.max_repeats.max(1) as usize;
            if recent.len() >= repeats {
                let window = &recent[recent.len() - repeats..];
                if window.windows(2).all(|pair| pair[0] == pair[1])
                    && window.first() == window.last()
                {
                    stall_reason = Some(format!(
                        "stalled: `{}` was called {} times with identical arguments",
                        call.name,
                        window.len()
                    ));
                }
            }
            if call.name == "test" || call.name == "verify" {
                evidence.push(call.name.clone());
            } else if call.name == "bash" {
                if let Some(command) = call.input.get("command").and_then(Value::as_str) {
                    if crate::security::looks_like_check(command) {
                        evidence.push(command.trim().to_string());
                    }
                }
            }
            let result = execute(role, &tools, call, &tool_ctx, approve);
            results.push(ContentBlock::ToolResult {
                tool_use_id: call.id.clone(),
                name: call.name.clone(),
                content: crate::util::truncate_str(&result.output, 60 * 1024),
                is_error: Some(result.error),
            });
        }
        messages.push(Message::user_blocks(results));

        if let Some(reason) = &stall_reason {
            stop_watchdog(watchdog);
            let mut outcome = SubagentOutcome::stalled(role, reason);
            outcome.turns = turns;
            outcome.tool_calls = tool_calls;
            outcome.tools_used = tools_used;
            outcome.usage = usage;
            outcome.files_changed = new_changes(ctx, files_before);
            outcome.evidence = evidence;
            return Ok(outcome);
        }

        if limits.max_tool_calls > 0 && tool_calls >= limits.max_tool_calls {
            stop_watchdog(watchdog);
            let mut outcome = SubagentOutcome::stopped(
                role,
                &format!(
                    "tool-call budget exhausted ({} calls after {}s)",
                    limits.max_tool_calls,
                    started.elapsed().as_secs()
                ),
            );
            outcome.turns = turns;
            outcome.tool_calls = tool_calls;
            outcome.tools_used = tools_used;
            outcome.usage = usage;
            outcome.files_changed = new_changes(ctx, files_before);
            return Ok(outcome);
        }
    }

    stop_watchdog(watchdog);
    Ok(SubagentOutcome {
        role: role.as_str().to_string(),
        summary: format!(
            "Reached the subagent step limit ({}). Last output:\n{}",
            limits.max_steps,
            crate::util::truncate_str(&last_text, 2000)
        ),
        turns,
        tool_calls,
        tools_used,
        success: false,
        cancelled: false,
        timed_out: false,
        usage,
        files_changed: new_changes(ctx, files_before),
        artifacts: crate::artifacts::parse_artifacts(&last_text, &task_id, role.as_str()),
        evidence,
        scope_violations: Vec::new(),
        stalled: false,
        error: Some(format!(
            "the agent used all {} steps without finishing",
            limits.max_steps
        )),
    })
}

struct Watchdog {
    done: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

/// Watch the parent cancellation flag and the deadline; set `child` when
/// either fires. Returns a handle used to stop the watcher.
fn start_watchdog(
    parent: Arc<AtomicBool>,
    child: Arc<AtomicBool>,
    deadline: Option<Instant>,
    extra: Option<Arc<AtomicBool>>,
) -> Option<Watchdog> {
    if deadline.is_none() && extra.is_none() {
        return None;
    }
    let done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&done);
    let handle = std::thread::spawn(move || loop {
        if flag.load(Ordering::Relaxed) {
            return;
        }
        if child.load(Ordering::Relaxed) {
            return;
        }
        if parent.load(Ordering::Relaxed) {
            child.store(true, Ordering::Relaxed);
            return;
        }
        if extra
            .as_ref()
            .map(|flag| flag.load(Ordering::Relaxed))
            .unwrap_or(false)
        {
            child.store(true, Ordering::Relaxed);
            return;
        }
        if deadline.map(|d| Instant::now() >= d).unwrap_or(false) {
            child.store(true, Ordering::Relaxed);
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    });
    Some(Watchdog { done, handle })
}

fn stop_watchdog(watchdog: Option<Watchdog>) {
    if let Some(watchdog) = watchdog {
        watchdog.done.store(true, Ordering::Relaxed);
        let _ = watchdog.handle.join();
    }
}

/// Number of changes recorded by the session before the subagent started.
fn changed_paths(ctx: &ToolCtx) -> usize {
    ctx.session
        .as_ref()
        .map(|session| session.changes().len())
        .unwrap_or(0)
}

/// Paths the subagent added to the session change log. Comparing the change
/// count (not the path set) keeps a second edit of the same file visible.
fn new_changes(ctx: &ToolCtx, before: usize) -> Vec<String> {
    let Some(session) = &ctx.session else {
        // Isolated workspace: the whole worktree belongs to this one task, so
        // its uncommitted files are exactly this run's changes.
        return crate::workspace::uncommitted_files(&ctx.root);
    };
    let changes = session.changes();
    let mut out: Vec<String> = changes
        .iter()
        .skip(before)
        .map(|change| change.path.clone())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn execute(
    role: AgentRole,
    tools: &[Box<dyn Tool>],
    call: &ToolCall,
    ctx: &ToolCtx,
    approve: Option<&ApprovalFn<'_>>,
) -> ToolResult {
    if let Some(parse_error) = &call.parse_error {
        return ToolResult::err(format!(
            "{}: invalid JSON arguments ({parse_error})",
            call.name
        ));
    }
    if let Some(external) = &ctx.external {
        if external
            .specs
            .iter()
            .any(|spec| spec.spec.name == call.name)
        {
            let mut result = (external.execute)(call);
            result.output = crate::security::redact_secrets(&result.output);
            return result;
        }
    }
    let Some(tool) = tools.iter().find(|tool| tool.name() == call.name) else {
        return ToolResult::err(format!(
            "subagent {} cannot use tool `{}`; allowed: {}",
            role.as_str(),
            call.name,
            tools
                .iter()
                .map(|t| t.name())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };
    if let Some(request) = crate::security::tool_approval(&ctx.config, call) {
        let approved = approve.map(|f| f(&request)).unwrap_or(false);
        if !approved {
            return ToolResult::err(format!(
                "subagent: user declined `{}` ({})",
                request.command, request.detail
            ));
        }
    }
    let mut result = tool.execute(&call.input, ctx);
    result.output = crate::security::redact_secrets(&result.output);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::types::{ModelInfo, Usage};
    use std::sync::Mutex;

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
            _emit: &mut dyn FnMut(StreamEvent),
            _cancel: &std::sync::atomic::AtomicBool,
        ) -> Result<AssistantTurn, String> {
            let mut turns = self.turns.lock().unwrap();
            if turns.is_empty() {
                return Ok(AssistantTurn {
                    truncated: false,
                    text: "done".into(),
                    tool_calls: vec![],
                    usage: Usage::default(),
                });
            }
            Ok(turns.remove(0))
        }
    }

    fn ctx() -> (std::path::PathBuf, ToolCtx) {
        let dir = std::env::temp_dir().join(format!("harmus-sub-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        let mut config = Config::default();
        config.verify.auto = false;
        let mut ctx = ToolCtx::new(dir.clone(), dir.clone());
        ctx.config = Arc::new(config);
        (dir, ctx)
    }

    #[test]
    fn research_subagent_reads_and_returns_a_summary() {
        let (dir, ctx) = ctx();
        let provider = ScriptedProvider::new(vec![
            AssistantTurn {
                truncated: false,
                text: String::new(),
                tool_calls: vec![ToolCall::new(
                    "c1",
                    "read",
                    serde_json::json!({"path": "a.txt"}),
                )],
                usage: Usage::default(),
            },
            AssistantTurn {
                truncated: false,
                text: "The file says hello.".into(),
                tool_calls: vec![],
                usage: Usage::default(),
            },
        ]);
        let outcome = run(
            AgentRole::Research,
            "read a.txt",
            &ctx,
            &provider,
            SubagentLimits::default(),
            None,
        )
        .unwrap();
        assert!(outcome.success);
        assert_eq!(outcome.tool_calls, 1);
        assert!(outcome.summary.contains("hello"));
        assert!(outcome.render().contains("subagent research"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_roles_are_opt_in() {
        let (dir, ctx) = ctx();
        let provider = ScriptedProvider::new(vec![]);
        for role in [AgentRole::Coding, AgentRole::Testing, AgentRole::Debugging] {
            let err = run(
                role,
                "write a file",
                &ctx,
                &provider,
                SubagentLimits::default(),
                None,
            )
            .unwrap_err();
            assert!(err.contains("disabled"), "{err}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cannot_call_tools_outside_its_role() {
        let (dir, ctx) = ctx();
        let provider = ScriptedProvider::new(vec![
            AssistantTurn {
                truncated: false,
                text: String::new(),
                tool_calls: vec![ToolCall::new(
                    "c1",
                    "write",
                    serde_json::json!({"path": "b.txt", "content": "x"}),
                )],
                usage: Usage::default(),
            },
            AssistantTurn {
                truncated: false,
                text: "blocked".into(),
                tool_calls: vec![],
                usage: Usage::default(),
            },
        ]);
        let outcome = run(
            AgentRole::Research,
            "write b.txt",
            &ctx,
            &provider,
            SubagentLimits::default(),
            None,
        )
        .unwrap();
        assert!(!dir.join("b.txt").exists());
        assert!(outcome.summary.contains("blocked"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn enforces_step_limit() {
        let (dir, ctx) = ctx();
        let provider = ScriptedProvider::new(vec![
            AssistantTurn {
                truncated: false,
                text: String::new(),
                tool_calls: vec![ToolCall::new("c1", "ls", serde_json::json!({}))],
                usage: Usage::default(),
            };
            5
        ]);
        let outcome = run(
            AgentRole::Research,
            "loop",
            &ctx,
            &provider,
            SubagentLimits {
                max_steps: 2,
                ..SubagentLimits::default()
            },
            None,
        )
        .unwrap();
        assert!(!outcome.success);
        assert_eq!(outcome.turns, 2);
        assert!(outcome.summary.contains("step limit"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn enforces_tool_call_budget() {
        let (dir, ctx) = ctx();
        let provider = ScriptedProvider::new(vec![
            AssistantTurn {
                truncated: false,
                text: String::new(),
                tool_calls: vec![
                    ToolCall::new("c1", "ls", serde_json::json!({})),
                    ToolCall::new("c2", "ls", serde_json::json!({})),
                ],
                usage: Usage::default(),
            };
            4
        ]);
        let outcome = run(
            AgentRole::Research,
            "loop",
            &ctx,
            &provider,
            SubagentLimits {
                max_steps: 10,
                max_tool_calls: 2,
                ..SubagentLimits::default()
            },
            None,
        )
        .unwrap();
        assert!(!outcome.success);
        assert!(outcome.summary.contains("tool-call budget"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deadline_stops_a_subagent() {
        let (dir, ctx) = ctx();
        let provider = ScriptedProvider::new(vec![
            AssistantTurn {
                truncated: false,
                text: String::new(),
                tool_calls: vec![ToolCall::new("c1", "ls", serde_json::json!({}))],
                usage: Usage::default(),
            };
            4
        ]);
        let outcome = run_with_budget(
            AgentRole::Research,
            "loop",
            &ctx,
            &provider,
            SubagentLimits {
                max_steps: 10,
                ..SubagentLimits::default()
            },
            None,
            SubagentBudget {
                deadline: Some(Instant::now() + Duration::from_millis(1)),
                ..SubagentBudget::default()
            },
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        assert!(!outcome.success, "{outcome:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn coding_subagent_reports_changed_files() {
        let (dir, ctx) = ctx();
        let session = Arc::new(crate::session::Session::new(
            dir.clone(),
            dir.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        ));
        let mut ctx = ctx;
        ctx.session = Some(Arc::clone(&session));
        let provider = ScriptedProvider::new(vec![
            AssistantTurn {
                truncated: false,
                text: String::new(),
                tool_calls: vec![ToolCall::new(
                    "c1",
                    "write",
                    serde_json::json!({"path": "new.txt", "content": "hi"}),
                )],
                usage: Usage::default(),
            },
            AssistantTurn {
                truncated: false,
                text: "wrote it".into(),
                tool_calls: vec![],
                usage: Usage::default(),
            },
        ]);
        let outcome = run(
            AgentRole::Coding,
            "write new.txt",
            &ctx,
            &provider,
            SubagentLimits {
                allow_implementation: true,
                ..SubagentLimits::default()
            },
            None,
        )
        .unwrap();
        assert!(outcome.success, "{outcome:?}");
        assert_eq!(outcome.files_changed.len(), 1);
        assert!(outcome.files_changed[0].ends_with("new.txt"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
