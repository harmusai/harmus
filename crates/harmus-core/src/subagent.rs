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

use crate::providers::{ChatRequest, Provider};
use crate::security::ApprovalRequest;
use crate::tools::{builtin_tools, Tool, ToolCtx, ToolResult};
use crate::types::{AssistantTurn, ContentBlock, Message, StreamEvent, ToolCall, Usage};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The role a subagent plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentRole {
    Research,
    Planning,
    Coding,
    Testing,
    Review,
    Debugging,
}

/// Backwards-compatible name for the role enum.
pub type SubagentRole = AgentRole;

impl AgentRole {
    pub const ALL: &'static [AgentRole] = &[
        AgentRole::Research,
        AgentRole::Planning,
        AgentRole::Coding,
        AgentRole::Testing,
        AgentRole::Review,
        AgentRole::Debugging,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AgentRole::Research => "research",
            AgentRole::Planning => "planning",
            AgentRole::Coding => "coding",
            AgentRole::Testing => "testing",
            AgentRole::Review => "review",
            AgentRole::Debugging => "debugging",
        }
    }

    pub fn parse(raw: &str) -> Option<AgentRole> {
        match raw.trim().to_lowercase().as_str() {
            "research" | "explore" => Some(AgentRole::Research),
            "planning" | "plan" | "planner" => Some(AgentRole::Planning),
            "coding" | "implementation" | "implement" | "code" => Some(AgentRole::Coding),
            "testing" | "test" | "tests" => Some(AgentRole::Testing),
            "review" | "reviewer" => Some(AgentRole::Review),
            "debugging" | "debug" | "debugger" => Some(AgentRole::Debugging),
            _ => None,
        }
    }

    /// Read-only roles never receive write tools and never touch a session.
    pub fn read_only(self) -> bool {
        matches!(
            self,
            AgentRole::Research | AgentRole::Planning | AgentRole::Review
        )
    }

    /// Roles that modify the workspace.
    pub fn writes_files(self) -> bool {
        !self.read_only()
    }

    pub fn allowed_tools(self) -> &'static [&'static str] {
        match self {
            AgentRole::Research | AgentRole::Planning | AgentRole::Review => &[
                "read",
                "glob",
                "grep",
                "ls",
                "find_symbol",
                "git",
                "project",
            ],
            AgentRole::Coding | AgentRole::Testing | AgentRole::Debugging => &[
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
            AgentRole::Coding => {
                "Implements assigned changes and verifies them. Modifies files; requires opt-in."
            }
            AgentRole::Testing => {
                "Writes and runs tests for assigned behavior. Modifies files; requires opt-in."
            }
            AgentRole::Review => {
                "Independently reviews changes for defects, regressions, and missing tests. Read-only."
            }
            AgentRole::Debugging => {
                "Reproduces failures, finds the root cause, and proposes or applies a fix. Modifies files; requires opt-in."
            }
        }
    }

    fn role_prompt(self) -> &'static str {
        match self {
            AgentRole::Research => {
                "Research the codebase and report what you find. Do not modify files. Prefer read, grep, glob, ls, find_symbol, and project. Report concrete findings with file paths and line numbers."
            }
            AgentRole::Planning => {
                "Produce an implementation plan. Do not modify files. Inspect the code first, then return ordered steps with dependencies, affected files, and the checks that should pass. Do not claim to run tools you do not have."
            }
            AgentRole::Coding => {
                "Implement the task. Read before changing. Keep the change minimal and consistent with the surrounding code. Run the relevant checks and do not claim success unless they passed."
            }
            AgentRole::Testing => {
                "Write and run tests for the assigned behavior. Read the source first, follow the project's existing test patterns, and report the exact commands and results. Never claim a test passed when it did not."
            }
            AgentRole::Review => {
                "Review the assigned changes for concrete defects, regressions, security issues, and missing tests. Do not modify files. Only report issues you can justify from the code, with file paths and line numbers."
            }
            AgentRole::Debugging => {
                "Investigate the failure, identify the root cause, and apply the smallest corrective change. Reproduce first when possible, then verify the fix with the relevant checks."
            }
        }
    }
}

/// Limits enforced for one delegation.
#[derive(Debug, Clone, Copy)]
pub struct SubagentLimits {
    pub max_steps: u32,
    /// Whether write roles are permitted at all.
    pub allow_implementation: bool,
    pub max_tool_calls: u32,
    /// Wall-clock cap for one subagent, when positive.
    pub timeout_secs: u64,
    /// Approximate token cap for one subagent, when positive.
    pub max_output_tokens: u64,
}

impl Default for SubagentLimits {
    fn default() -> Self {
        SubagentLimits {
            max_steps: 12,
            allow_implementation: false,
            max_tool_calls: 40,
            timeout_secs: 300,
            max_output_tokens: 200_000,
        }
    }
}

/// Runtime budget handed to one subagent run.
#[derive(Debug, Clone, Copy, Default)]
pub struct SubagentBudget {
    pub deadline: Option<Instant>,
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
            error: Some(reason.to_string()),
        }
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

    let allowed = role.allowed_tools();
    let tools: Vec<Box<dyn Tool>> = builtin_tools()
        .into_iter()
        .filter(|tool| allowed.contains(&tool.name()))
        .collect();
    let specs = tools.iter().map(|tool| tool.spec()).collect::<Vec<_>>();

    // Cancellation propagates from the parent turn; the deadline is enforced
    // by a watchdog so a blocked provider request still stops promptly.
    let child_cancel = Arc::new(AtomicBool::new(false));
    let watchdog = start_watchdog(
        Arc::clone(&ctx.cancel),
        Arc::clone(&child_cancel),
        budget.deadline,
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
            return Ok(SubagentOutcome {
                role: role.as_str().to_string(),
                summary: last_text,
                turns,
                tool_calls,
                tools_used,
                success: true,
                cancelled: false,
                timed_out: false,
                usage,
                files_changed: new_changes(ctx, files_before),
                error: None,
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
            let result = execute(role, &tools, call, &tool_ctx, approve);
            results.push(ContentBlock::ToolResult {
                tool_use_id: call.id.clone(),
                name: call.name.clone(),
                content: crate::util::truncate_str(&result.output, 60 * 1024),
                is_error: Some(result.error),
            });
        }
        messages.push(Message::user_blocks(results));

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
        error: None,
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
) -> Option<Watchdog> {
    deadline?;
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
        return Vec::new();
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
