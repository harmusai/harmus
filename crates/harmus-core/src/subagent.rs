//! Controlled subagents: bounded, sequential delegation to a specialized
//! role. This is experimental and deliberately conservative:
//!
//! - research and review subagents get read-only tools;
//! - implementation subagents are opt-in and share the parent's approval
//!   gate for shell commands;
//! - a subagent can never delegate again, so delegation cannot recurse;
//! - step and delegation limits are enforced by the caller.

use crate::providers::{ChatRequest, Provider};
use crate::security::ApprovalRequest;
use crate::tools::{builtin_tools, Tool, ToolCtx, ToolResult};
use crate::types::{AssistantTurn, ContentBlock, Message, StreamEvent, ToolCall};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;

/// The role a subagent plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentRole {
    Research,
    Review,
    Implementation,
}

impl SubagentRole {
    pub fn as_str(self) -> &'static str {
        match self {
            SubagentRole::Research => "research",
            SubagentRole::Review => "review",
            SubagentRole::Implementation => "implementation",
        }
    }

    pub fn parse(raw: &str) -> Option<SubagentRole> {
        match raw.trim().to_lowercase().as_str() {
            "research" | "explore" => Some(SubagentRole::Research),
            "review" => Some(SubagentRole::Review),
            "implementation" | "implement" | "coding" => Some(SubagentRole::Implementation),
            _ => None,
        }
    }

    fn read_only(self) -> bool {
        matches!(self, SubagentRole::Research | SubagentRole::Review)
    }

    fn allowed_tools(self) -> &'static [&'static str] {
        match self {
            SubagentRole::Research | SubagentRole::Review => {
                &["read", "glob", "grep", "ls", "find_symbol", "git"]
            }
            SubagentRole::Implementation => &[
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
                "test",
                "verify",
            ],
        }
    }
}

/// Limits enforced for one delegation.
#[derive(Debug, Clone, Copy)]
pub struct SubagentLimits {
    pub max_steps: u32,
    pub allow_implementation: bool,
}

impl Default for SubagentLimits {
    fn default() -> Self {
        SubagentLimits {
            max_steps: 12,
            allow_implementation: false,
        }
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
            } else {
                "incomplete"
            }
        );
        if !self.tools_used.is_empty() {
            out.push_str(&format!("tools: {}\n", self.tools_used.join(", ")));
        }
        out.push_str(&self.summary);
        out
    }
}

type ApprovalFn<'a> = dyn Fn(&ApprovalRequest) -> bool + 'a;

/// Run one subagent to completion.
pub fn run(
    role: SubagentRole,
    task: &str,
    ctx: &ToolCtx,
    provider: &dyn Provider,
    limits: SubagentLimits,
    approve: Option<&ApprovalFn<'_>>,
) -> Result<SubagentOutcome, String> {
    if task.trim().is_empty() {
        return Err("subagent: the task must not be empty".into());
    }
    if role == SubagentRole::Implementation && !limits.allow_implementation {
        return Err(
            "subagent: implementation delegation is disabled (set subagents.allowImplementation to enable it)"
                .into(),
        );
    }

    let allowed = role.allowed_tools();
    let tools: Vec<Box<dyn Tool>> = builtin_tools()
        .into_iter()
        .filter(|tool| allowed.contains(&tool.name()))
        .collect();
    let specs = tools.iter().map(|tool| tool.spec()).collect::<Vec<_>>();
    let tool_ctx = ToolCtx {
        cwd: ctx.cwd.clone(),
        root: ctx.root.clone(),
        cancel: ctx.cancel.clone(),
        env: ctx.env.clone(),
        config: ctx.config.clone(),
        session: if role.read_only() {
            None
        } else {
            ctx.session.clone()
        },
    };

    let overview = crate::repo::overview(&ctx.root);
    let system = format!(
        "{}\n\nYou are a {} subagent working under the main Harmus agent. \
You cannot delegate to another agent. Stay strictly within the task below. \
Use only the tools provided. Report concrete findings with file paths and line numbers. \
If you cannot complete the task, say exactly what blocked you.\n\nWorkspace: {}\n{}\n\nTask:\n{task}",
        role_prompt(role),
        role.as_str(),
        ctx.root.display(),
        overview.summary_line()
    );
    let mut messages = vec![Message::user_text(task)];

    let mut turns = 0u32;
    let mut tool_calls = 0u32;
    let mut tools_used: Vec<String> = Vec::new();
    let mut last_text = String::new();

    while turns < limits.max_steps.max(1) {
        if ctx.cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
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
            provider
                .chat(&request, &mut emit, &ctx.cancel)
                .map_err(|error| {
                    format!(
                        "{error}\n\nRecovery: {}",
                        crate::failure::provider_failure(&error).hint()
                    )
                })?
        };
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
            return Ok(SubagentOutcome {
                role: role.as_str().to_string(),
                summary: last_text,
                turns,
                tool_calls,
                tools_used,
                success: true,
            });
        }

        let mut results = Vec::new();
        for call in &reply.tool_calls {
            if ctx.cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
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
    }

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
    })
}

fn execute(
    role: SubagentRole,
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
    if call.name == "bash" {
        let command = call
            .input
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if let Some(request) = crate::security::bash_approval(&ctx.config, command) {
            let approved = approve.map(|f| f(&request)).unwrap_or(false);
            if !approved {
                return ToolResult::err(format!(
                    "subagent: user declined to run `{}` ({})",
                    request.command, request.detail
                ));
            }
        }
    }
    let mut result = tool.execute(&call.input, ctx);
    result.output = crate::security::redact_secrets(&result.output);
    result
}

fn role_prompt(role: SubagentRole) -> &'static str {
    match role {
        SubagentRole::Research => {
            "Research the codebase and report what you find. Do not modify files. Prefer read, grep, glob, ls, and find_symbol."
        }
        SubagentRole::Review => {
            "Review code for concrete defects, regressions, security issues, and missing tests. Do not modify files. Only report issues you can justify from the code."
        }
        SubagentRole::Implementation => {
            "Implement the task. Read before changing. Run checks where relevant. Do not claim success unless the checks passed."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::types::{ModelInfo, Usage};
    use std::sync::{Arc, Mutex};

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
                text: String::new(),
                tool_calls: vec![ToolCall::new(
                    "c1",
                    "read",
                    serde_json::json!({"path": "a.txt"}),
                )],
                usage: Usage::default(),
            },
            AssistantTurn {
                text: "The file says hello.".into(),
                tool_calls: vec![],
                usage: Usage::default(),
            },
        ]);
        let outcome = run(
            SubagentRole::Research,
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
    fn implementation_is_opt_in() {
        let (dir, ctx) = ctx();
        let provider = ScriptedProvider::new(vec![]);
        let err = run(
            SubagentRole::Implementation,
            "write a file",
            &ctx,
            &provider,
            SubagentLimits::default(),
            None,
        )
        .unwrap_err();
        assert!(err.contains("disabled"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cannot_call_tools_outside_its_role() {
        let (dir, ctx) = ctx();
        let provider = ScriptedProvider::new(vec![
            AssistantTurn {
                text: String::new(),
                tool_calls: vec![ToolCall::new(
                    "c1",
                    "write",
                    serde_json::json!({"path": "b.txt", "content": "x"}),
                )],
                usage: Usage::default(),
            },
            AssistantTurn {
                text: "blocked".into(),
                tool_calls: vec![],
                usage: Usage::default(),
            },
        ]);
        let outcome = run(
            SubagentRole::Research,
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
                text: String::new(),
                tool_calls: vec![ToolCall::new("c1", "ls", serde_json::json!({}))],
                usage: Usage::default(),
            };
            5
        ]);
        let outcome = run(
            SubagentRole::Research,
            "loop",
            &ctx,
            &provider,
            SubagentLimits {
                max_steps: 2,
                allow_implementation: false,
            },
            None,
        )
        .unwrap();
        assert!(!outcome.success);
        assert_eq!(outcome.turns, 2);
        assert!(outcome.summary.contains("step limit"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
