//! Task orchestration: execute a plan's task graph with specialized
//! subagents.
//!
//! The orchestrator owns scheduling, dependency handling, budgets, retries,
//! cancellation, and conflict detection. The parent agent remains responsible
//! for the overall objective; the orchestrator only reports what happened.
//!
//! Safety model:
//!
//! - read-only roles may run in parallel, bounded by `max_parallel`;
//! - roles that write files always run sequentially, so two agents never
//!   write the same workspace at the same time;
//! - two independent tasks that change the same file are reported as a
//!   conflict instead of being silently integrated;
//! - every task has a deadline, step cap, tool-call cap, and token cap;
//! - cancellation propagates to running subagents and cancels the rest of
//!   the graph.

use crate::config::Config;
use crate::plan::{Plan, StepStatus};
use crate::providers::Provider;
use crate::security::ApprovalRequest;
use crate::session::Session;
use crate::subagent::{self, AgentRole, SubagentBudget, SubagentLimits, SubagentOutcome};
use crate::types::Usage;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How the orchestrator schedules work.
#[derive(Debug, Clone, Copy)]
pub struct OrchestratorSettings {
    pub max_parallel: usize,
    pub allow_writes: bool,
    pub timeout_secs: u64,
    pub max_steps: u32,
    pub max_tool_calls: u32,
    pub token_budget: u64,
    /// Hard cap on tasks executed in one run.
    pub max_tasks: usize,
    /// Whether completed write tasks get an independent review pass.
    pub review_writes: bool,
}

impl Default for OrchestratorSettings {
    fn default() -> Self {
        OrchestratorSettings {
            max_parallel: 2,
            allow_writes: false,
            timeout_secs: 300,
            max_steps: 12,
            max_tool_calls: 40,
            token_budget: 200_000,
            max_tasks: 12,
            review_writes: false,
        }
    }
}

impl OrchestratorSettings {
    pub fn from_config(config: &Config) -> OrchestratorSettings {
        OrchestratorSettings {
            max_parallel: config.subagents.max_parallel.clamp(1, 8) as usize,
            allow_writes: config.subagents.allow_implementation,
            timeout_secs: config.subagents.timeout_secs,
            max_steps: config.subagents.max_steps,
            max_tool_calls: config.subagents.max_tool_calls,
            token_budget: config.subagents.token_budget,
            max_tasks: config.subagents.max_delegations.max(1) as usize,
            review_writes: false,
        }
    }
}

/// One orchestration event, mapped by callers onto their own event stream.
#[derive(Debug, Clone)]
pub enum TaskEvent {
    Started {
        task_id: String,
        title: String,
        agent: String,
    },
    Finished {
        task_id: String,
        title: String,
        agent: String,
        status: String,
        summary: String,
        files: Vec<String>,
        duration_ms: u64,
    },
    Blocked {
        task_id: String,
        title: String,
        reason: String,
    },
    Conflict {
        path: String,
        tasks: Vec<String>,
    },
}

impl TaskEvent {
    /// Map an orchestration event onto the agent event stream.
    pub fn to_agent_event(&self) -> crate::agent::AgentEvent {
        match self {
            TaskEvent::Started {
                task_id,
                title,
                agent,
            } => crate::agent::AgentEvent::Task {
                id: task_id.clone(),
                title: title.clone(),
                agent: agent.clone(),
                status: "started".into(),
                summary: String::new(),
            },
            TaskEvent::Finished {
                task_id,
                title,
                agent,
                status,
                summary,
                ..
            } => crate::agent::AgentEvent::Task {
                id: task_id.clone(),
                title: title.clone(),
                agent: agent.clone(),
                status: status.clone(),
                summary: summary.clone(),
            },
            TaskEvent::Blocked {
                task_id,
                title,
                reason,
            } => crate::agent::AgentEvent::Task {
                id: task_id.clone(),
                title: title.clone(),
                agent: String::new(),
                status: "blocked".into(),
                summary: reason.clone(),
            },
            TaskEvent::Conflict { path, tasks } => crate::agent::AgentEvent::Task {
                id: tasks.join(","),
                title: "conflicting modifications".into(),
                agent: String::new(),
                status: "conflict".into(),
                summary: path.clone(),
            },
        }
    }
}

type Emit<'a> = dyn FnMut(TaskEvent) + 'a;
type Approve<'a> = dyn Fn(&ApprovalRequest) -> bool + 'a;

/// The result of one task.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskExecution {
    pub task_id: String,
    pub title: String,
    pub agent: String,
    pub status: String,
    pub summary: String,
    #[serde(default)]
    pub files: Vec<String>,
    pub turns: u32,
    pub tool_calls: u32,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<String>,
}

/// Two independent tasks changed the same file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Conflict {
    pub path: String,
    pub tasks: Vec<String>,
}

/// The full result of one orchestration run.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct OrchestrationReport {
    pub goal: String,
    pub tasks: Vec<TaskExecution>,
    pub conflicts: Vec<Conflict>,
    pub cancelled: bool,
    pub budget_exhausted: bool,
    #[serde(default)]
    pub usage: Usage,
    pub duration_ms: u64,
    #[serde(default)]
    pub isolated: Vec<String>,
}

impl OrchestrationReport {
    pub fn succeeded(&self) -> usize {
        self.tasks
            .iter()
            .filter(|task| task.status == StepStatus::Completed.as_str())
            .count()
    }

    pub fn failed(&self) -> usize {
        self.tasks
            .iter()
            .filter(|task| task.status == StepStatus::Failed.as_str())
            .count()
    }

    pub fn summary_line(&self) -> String {
        let mut parts = vec![format!(
            "{} of {} task(s) completed",
            self.succeeded(),
            self.tasks.len()
        )];
        if self.failed() > 0 {
            parts.push(format!("{} failed", self.failed()));
        }
        if !self.conflicts.is_empty() {
            parts.push(format!("{} conflict(s)", self.conflicts.len()));
        }
        if self.cancelled {
            parts.push("cancelled".into());
        }
        if self.budget_exhausted {
            parts.push("budget exhausted".into());
        }
        parts.join(", ")
    }

    pub fn render(&self) -> String {
        let mut out = format!("Orchestration: {}\n", self.goal);
        for task in &self.tasks {
            out.push_str(&format!(
                "  [{}] {} ({}) — {}",
                task.status,
                task.task_id,
                if task.agent.is_empty() {
                    "unassigned"
                } else {
                    &task.agent
                },
                crate::util::truncate_str(&task.summary.replace('\n', " "), 240)
            ));
            if !task.files.is_empty() {
                out.push_str(&format!(" · files: {}", task.files.join(", ")));
            }
            out.push('\n');
        }
        for conflict in &self.conflicts {
            out.push_str(&format!(
                "  conflict: {} changed by {}\n",
                conflict.path,
                conflict.tasks.join(", ")
            ));
        }
        out.push_str(&format!("Result: {}\n", self.summary_line()));
        out
    }
}

/// Execute the plan's task graph in place, recording status and results on
/// each step. `plan` is persisted to the session after every transition so a
/// restart can recover it.
pub fn run_plan(
    session: &Arc<Session>,
    config: &Config,
    plan: &mut Plan,
    provider: &dyn Provider,
    settings: OrchestratorSettings,
    approve: Option<&Approve<'_>>,
    emit: &mut Emit<'_>,
) -> OrchestrationReport {
    let started = Instant::now();
    plan.ensure_ids();
    persist(session, plan);

    let mut report = OrchestrationReport {
        goal: plan.goal.clone(),
        ..OrchestrationReport::default()
    };
    let mut executed = 0usize;
    let mut changed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    loop {
        if session.cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            for index in 0..plan.steps.len() {
                if !plan.steps[index].status.is_terminal() {
                    let _ = plan.cancel(index);
                }
            }
            persist(session, plan);
            break;
        }
        if executed >= settings.max_tasks {
            break;
        }
        if settings.token_budget > 0
            && (report.usage.input_tokens + report.usage.output_tokens) > settings.token_budget
        {
            report.budget_exhausted = true;
            for index in 0..plan.steps.len() {
                if !plan.steps[index].status.is_terminal() {
                    let _ = plan.cancel(index);
                }
            }
            persist(session, plan);
            break;
        }

        let ready = plan.ready_steps();
        if ready.is_empty() {
            // Nothing can start. Anything still pending depends on a failed
            // or cancelled task; report it and stop.
            let isolated = plan.isolate_failures();
            for index in isolated {
                report.isolated.push(plan.steps[index].id.clone());
                (emit)(TaskEvent::Blocked {
                    task_id: plan.steps[index].id.clone(),
                    title: plan.steps[index].title.clone(),
                    reason: "a dependency failed or was cancelled".into(),
                });
            }
            persist(session, plan);
            break;
        }

        let batch = choose_batch(plan, &ready, settings);
        let roles: Vec<AgentRole> = batch
            .iter()
            .map(|index| role_for(&plan.steps[*index]))
            .collect();
        let parallel = batch.len() > 1
            && roles.iter().all(|role| role.read_only())
            && settings.max_parallel > 1;

        for (index, role) in batch.iter().zip(roles.iter()) {
            if let Err(error) = plan.start(*index, role.as_str()) {
                (emit)(TaskEvent::Blocked {
                    task_id: plan.steps[*index].id.clone(),
                    title: plan.steps[*index].title.clone(),
                    reason: error,
                });
            }
            (emit)(TaskEvent::Started {
                task_id: plan.steps[*index].id.clone(),
                title: plan.steps[*index].title.clone(),
                agent: role.as_str().to_string(),
            });
        }
        persist(session, plan);

        let limits = SubagentLimits {
            max_steps: settings.max_steps,
            allow_implementation: settings.allow_writes,
            max_tool_calls: settings.max_tool_calls,
            timeout_secs: settings.timeout_secs,
            max_output_tokens: settings.token_budget,
        };
        let deadline = (settings.timeout_secs > 0)
            .then(|| Instant::now() + Duration::from_secs(settings.timeout_secs));

        let results: Vec<(usize, Result<SubagentOutcome, String>)> = if parallel {
            let task_ctx = session_task_ctx(session, config);
            std::thread::scope(|scope| {
                let mut handles = Vec::new();
                for (index, role) in batch.iter().zip(roles.iter()) {
                    let step = plan.steps[*index].clone();
                    let role = *role;
                    let ctx = &task_ctx;
                    handles.push(scope.spawn(move || {
                        let prompt = task_prompt(&step);
                        (
                            *index,
                            subagent::run_with_budget(
                                role,
                                &prompt,
                                ctx,
                                provider,
                                limits,
                                None,
                                SubagentBudget { deadline },
                            ),
                        )
                    }));
                }
                handles
                    .into_iter()
                    .map(|handle| match handle.join() {
                        Ok(result) => result,
                        Err(_) => (usize::MAX, Err("subagent panicked".into())),
                    })
                    .filter(|(index, _)| *index != usize::MAX)
                    .collect()
            })
        } else {
            let index = batch[0];
            let role = roles[0];
            let step = plan.steps[index].clone();
            let ctx = session_task_ctx(session, config);
            let routed = routed_provider(config, role);
            let active: &dyn Provider = routed.as_deref().unwrap_or(provider);
            let result = subagent::run_with_budget(
                role,
                &task_prompt(&step),
                &ctx,
                active,
                limits,
                approve,
                SubagentBudget { deadline },
            );
            vec![(index, result)]
        };

        for (index, result) in results {
            executed += 1;
            let step = plan.steps[index].clone();
            let role = role_for(&step);
            let duration_ms = started.elapsed().as_millis() as u64;
            match result {
                Ok(outcome) => {
                    report.usage.add(outcome.usage);
                    for path in &outcome.files_changed {
                        changed
                            .entry(path.clone())
                            .or_default()
                            .insert(step.id.clone());
                    }
                    let review = if settings.review_writes && role.writes_files() {
                        review_writes(session, config, provider, &outcome)
                    } else {
                        None
                    };
                    if outcome.success {
                        let mut summary = outcome.summary.clone();
                        if let Some(review) = &review {
                            summary.push_str(&format!("\nreview: {review}"));
                        }
                        let _ = plan.complete(index, &summary);
                        (emit)(TaskEvent::Finished {
                            task_id: step.id.clone(),
                            title: step.title.clone(),
                            agent: outcome.role.clone(),
                            status: StepStatus::Completed.as_str().into(),
                            summary: crate::util::truncate_str(&outcome.summary, 400),
                            files: outcome.files_changed.clone(),
                            duration_ms,
                        });
                        report.tasks.push(execution(
                            &step,
                            &outcome,
                            StepStatus::Completed,
                            review,
                        ));
                    } else if outcome.cancelled {
                        let _ = plan.cancel(index);
                        report.cancelled = true;
                        (emit)(TaskEvent::Finished {
                            task_id: step.id.clone(),
                            title: step.title.clone(),
                            agent: outcome.role.clone(),
                            status: StepStatus::Cancelled.as_str().into(),
                            summary: "cancelled".into(),
                            files: outcome.files_changed.clone(),
                            duration_ms,
                        });
                        report.tasks.push(execution(
                            &step,
                            &outcome,
                            StepStatus::Cancelled,
                            review,
                        ));
                    } else {
                        let retry = plan.fail(index, &outcome.summary).unwrap_or(false);
                        let status = if retry {
                            StepStatus::Pending
                        } else {
                            StepStatus::Failed
                        };
                        (emit)(TaskEvent::Finished {
                            task_id: step.id.clone(),
                            title: step.title.clone(),
                            agent: outcome.role.clone(),
                            status: status.as_str().into(),
                            summary: crate::util::truncate_str(&outcome.summary, 400),
                            files: outcome.files_changed.clone(),
                            duration_ms,
                        });
                        report
                            .tasks
                            .push(execution(&step, &outcome, status, review));
                        if !retry {
                            let isolated = plan.isolate_failures();
                            for index in isolated {
                                report.isolated.push(plan.steps[index].id.clone());
                                (emit)(TaskEvent::Blocked {
                                    task_id: plan.steps[index].id.clone(),
                                    title: plan.steps[index].title.clone(),
                                    reason: format!("depends on failed task {}", step.id),
                                });
                            }
                        }
                    }
                }
                Err(error) => {
                    let retry = plan.fail(index, &error).unwrap_or(false);
                    let status = if retry {
                        StepStatus::Pending
                    } else {
                        StepStatus::Failed
                    };
                    (emit)(TaskEvent::Finished {
                        task_id: step.id.clone(),
                        title: step.title.clone(),
                        agent: role.as_str().into(),
                        status: status.as_str().into(),
                        summary: crate::util::truncate_str(&error, 400),
                        files: Vec::new(),
                        duration_ms,
                    });
                    report.tasks.push(TaskExecution {
                        task_id: step.id.clone(),
                        title: step.title.clone(),
                        agent: role.as_str().into(),
                        status: status.as_str().into(),
                        summary: error.clone(),
                        files: Vec::new(),
                        turns: 0,
                        tool_calls: 0,
                        duration_ms,
                        error: Some(error),
                        review: None,
                    });
                    if !retry {
                        let isolated = plan.isolate_failures();
                        for index in isolated {
                            report.isolated.push(plan.steps[index].id.clone());
                            (emit)(TaskEvent::Blocked {
                                task_id: plan.steps[index].id.clone(),
                                title: plan.steps[index].title.clone(),
                                reason: format!("depends on failed task {}", step.id),
                            });
                        }
                    }
                }
            }
            persist(session, plan);
        }
    }

    // Two independent tasks that changed the same file may have overwritten
    // each other. Report it; never hide it.
    report.conflicts = detect_conflicts(plan, &changed, &session.root);
    for conflict in &report.conflicts {
        (emit)(TaskEvent::Conflict {
            path: conflict.path.clone(),
            tasks: conflict.tasks.clone(),
        });
    }
    report.duration_ms = started.elapsed().as_millis() as u64;
    report
}

fn execution(
    step: &crate::plan::PlanStep,
    outcome: &SubagentOutcome,
    status: StepStatus,
    review: Option<String>,
) -> TaskExecution {
    TaskExecution {
        task_id: step.id.clone(),
        title: step.title.clone(),
        agent: outcome.role.clone(),
        status: status.as_str().into(),
        summary: outcome.summary.clone(),
        files: outcome.files_changed.clone(),
        turns: outcome.turns,
        tool_calls: outcome.tool_calls,
        duration_ms: 0,
        error: outcome.error.clone(),
        review,
    }
}

/// Choose which ready tasks to run next.
///
/// Write roles run alone. Read-only roles may share a batch when they do not
/// name overlapping files.
fn choose_batch(plan: &Plan, ready: &[usize], settings: OrchestratorSettings) -> Vec<usize> {
    let mut batch = vec![ready[0]];
    if settings.max_parallel <= 1 {
        return batch;
    }
    let first_role = role_for(&plan.steps[ready[0]]);
    if !first_role.read_only() {
        return batch;
    }
    let mut files: BTreeSet<String> = plan.steps[ready[0]].files.iter().cloned().collect();
    for index in ready.iter().skip(1) {
        if batch.len() >= settings.max_parallel {
            break;
        }
        let step = &plan.steps[*index];
        if !role_for(step).read_only() {
            continue;
        }
        if step.files.iter().any(|path| files.contains(path)) {
            continue;
        }
        files.extend(step.files.iter().cloned());
        batch.push(*index);
    }
    batch
}

fn role_for(step: &crate::plan::PlanStep) -> AgentRole {
    AgentRole::parse(&step.agent).unwrap_or(AgentRole::Research)
}

fn task_prompt(step: &crate::plan::PlanStep) -> String {
    let mut out = format!("{}\n", step.title);
    if !step.description.is_empty() {
        out.push_str(&format!("\n{}\n", step.description));
    }
    if !step.files.is_empty() {
        out.push_str(&format!("\nFiles in scope: {}\n", step.files.join(", ")));
    }
    if !step.verification.is_empty() {
        out.push_str(&format!(
            "\nRequired checks before reporting success: {}\n",
            step.verification.join(", ")
        ));
    }
    out
}

fn detect_conflicts(
    plan: &Plan,
    changed: &BTreeMap<String, BTreeSet<String>>,
    root: &std::path::Path,
) -> Vec<Conflict> {
    let mut conflicts = Vec::new();
    for (path, tasks) in changed {
        if tasks.len() < 2 {
            continue;
        }
        let ids: Vec<&String> = tasks.iter().collect();
        let independent = ids.iter().enumerate().any(|(i, a)| {
            ids.iter().skip(i + 1).any(|b| {
                let a_index = plan.find_task(a);
                let b_index = plan.find_task(b);
                match (a_index, b_index) {
                    (Some(a), Some(b)) => !depends_on(plan, a, b) && !depends_on(plan, b, a),
                    _ => true,
                }
            })
        });
        if independent {
            let relative = std::path::Path::new(path)
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| path.clone());
            conflicts.push(Conflict {
                path: relative,
                tasks: tasks.iter().cloned().collect(),
            });
        }
    }
    conflicts
}

fn depends_on(plan: &Plan, from: usize, on: usize) -> bool {
    let mut stack = vec![from];
    let mut seen = BTreeSet::new();
    while let Some(node) = stack.pop() {
        if !seen.insert(node) {
            continue;
        }
        for dep in plan.dependencies.iter().filter(|dep| dep.from == node) {
            if dep.to == on {
                return true;
            }
            stack.push(dep.to);
        }
    }
    false
}

fn routed_provider(config: &Config, role: AgentRole) -> Option<Box<dyn Provider>> {
    let kind = match role {
        AgentRole::Planning => crate::config::TaskKind::Planning,
        AgentRole::Review => crate::config::TaskKind::Review,
        AgentRole::Coding | AgentRole::Testing | AgentRole::Debugging => {
            crate::config::TaskKind::Implementation
        }
        AgentRole::Research => return None,
    };
    let resolved = config.resolve_task_model(kind, None).ok()?;
    Some(crate::agent::provider_for(&resolved))
}

fn session_task_ctx(session: &Arc<Session>, config: &Config) -> crate::tools::ToolCtx {
    crate::tools::ToolCtx {
        cwd: session.cwd.clone(),
        root: session.root.clone(),
        cancel: Arc::clone(&session.cancel),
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
    }
}

/// Run an independent review over the files a write task changed.
fn review_writes(
    session: &Arc<Session>,
    config: &Config,
    provider: &dyn Provider,
    outcome: &SubagentOutcome,
) -> Option<String> {
    if outcome.files_changed.is_empty() {
        return None;
    }
    let ctx = session_task_ctx(session, config);
    let mut task = String::from(
        "Review these changes for defects, regressions, security issues, and missing tests. Report only issues you can justify.\n",
    );
    for path in &outcome.files_changed {
        task.push_str(&format!("- {path}\n"));
    }
    let limits = SubagentLimits {
        max_steps: 6,
        allow_implementation: false,
        max_tool_calls: 20,
        timeout_secs: config.subagents.timeout_secs.min(120),
        max_output_tokens: config.subagents.token_budget,
    };
    match subagent::run(AgentRole::Review, &task, &ctx, provider, limits, None) {
        Ok(review) => Some(crate::util::truncate_str(&review.summary, 1200)),
        Err(error) => Some(format!("review unavailable: {error}")),
    }
}

fn persist(session: &Arc<Session>, plan: &Plan) {
    session.set_plan(plan.clone());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::plan::{PlanDependency, PlanStep};
    use crate::providers::{ChatRequest, Provider};
    use crate::types::{AssistantTurn, ModelInfo, StreamEvent};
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

    fn setup() -> (std::path::PathBuf, Arc<Session>, Config) {
        let dir = std::env::temp_dir().join(format!("harmus-orch-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "one").unwrap();
        std::fs::write(dir.join("b.txt"), "two").unwrap();
        let session = Arc::new(Session::new(
            dir.clone(),
            dir.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        ));
        let mut config = Config::default();
        config.verify.auto = false;
        config.subagents.enabled = true;
        (dir, session, config)
    }

    fn step(title: &str, agent: AgentRole) -> PlanStep {
        let mut step = PlanStep::new(title);
        step.agent = agent.as_str().into();
        step
    }

    #[test]
    fn runs_independent_tasks_and_records_results() {
        let (dir, session, config) = setup();
        let provider = ScriptedProvider::new(vec![]);
        let mut plan = Plan::new(
            "inspect",
            vec![
                step("read a", AgentRole::Research),
                step("read b", AgentRole::Research),
            ],
        );
        let mut events = Vec::new();
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            OrchestratorSettings {
                max_parallel: 2,
                ..OrchestratorSettings::default()
            },
            None,
            &mut |event| events.push(event),
        );
        assert_eq!(report.succeeded(), 2, "{:?}", report);
        assert!(plan.is_complete());
        assert!(events
            .iter()
            .any(|e| matches!(e, TaskEvent::Started { .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, TaskEvent::Finished { .. })));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dependencies_are_respected() {
        let (dir, session, config) = setup();
        let provider = ScriptedProvider::new(vec![]);
        let mut plan = Plan::new(
            "chain",
            vec![
                step("first", AgentRole::Research),
                step("second", AgentRole::Research),
            ],
        );
        plan.dependencies = vec![PlanDependency { from: 1, to: 0 }];
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            OrchestratorSettings::default(),
            None,
            &mut |_| {},
        );
        assert_eq!(report.succeeded(), 2);
        assert!(plan.steps[0].started_at.is_some());
        assert!(plan.steps[1].started_at.is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_task_does_not_invalidate_unrelated_tasks() {
        let (dir, session, config) = setup();
        let provider = ScriptedProvider::new(vec![]);
        let mut plan = Plan::new(
            "mixed",
            vec![
                step("research", AgentRole::Research),
                step("write", AgentRole::Coding),
            ],
        );
        // Write role is disabled, so the coding task fails; the research task
        // must still complete.
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            OrchestratorSettings {
                allow_writes: false,
                ..OrchestratorSettings::default()
            },
            None,
            &mut |_| {},
        );
        assert_eq!(report.succeeded(), 1, "{report:?}");
        assert!(report.failed() >= 1, "{report:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dependent_of_failed_task_is_blocked_not_failed() {
        let (dir, session, config) = setup();
        let provider = ScriptedProvider::new(vec![]);
        let mut plan = Plan::new(
            "chain",
            vec![
                step("write", AgentRole::Coding),
                step("verify", AgentRole::Testing),
            ],
        );
        plan.dependencies = vec![PlanDependency { from: 1, to: 0 }];
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            OrchestratorSettings::default(),
            None,
            &mut |_| {},
        );
        assert_eq!(report.succeeded(), 0);
        assert_eq!(plan.steps[1].status, StepStatus::Blocked);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parallel_read_only_tasks_can_run_together() {
        let (dir, session, config) = setup();
        let provider = ScriptedProvider::new(vec![]);
        let mut plan = Plan::new(
            "inspect",
            vec![
                step("read a", AgentRole::Research),
                step("read b", AgentRole::Research),
            ],
        );
        let mut events = Vec::new();
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            OrchestratorSettings {
                max_parallel: 2,
                ..OrchestratorSettings::default()
            },
            None,
            &mut |event| events.push(event),
        );
        assert_eq!(report.succeeded(), 2);
        let started = events
            .iter()
            .filter(|e| matches!(e, TaskEvent::Started { .. }))
            .count();
        assert_eq!(started, 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cancellation_stops_the_graph() {
        let (dir, session, config) = setup();
        let provider = ScriptedProvider::new(vec![]);
        session.cancel.store(true, Ordering::Relaxed);
        let mut plan = Plan::new("cancel", vec![step("a", AgentRole::Research)]);
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            OrchestratorSettings::default(),
            None,
            &mut |_| {},
        );
        assert!(report.cancelled);
        assert_eq!(plan.steps[0].status, StepStatus::Cancelled);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overlapping_writes_are_reported_as_conflicts() {
        let (dir, session, config) = setup();
        let provider = ScriptedProvider::new(vec![
            AssistantTurn {
                truncated: false,
                text: String::new(),
                tool_calls: vec![crate::types::ToolCall::new(
                    "c1",
                    "write",
                    serde_json::json!({"path": "shared.txt", "content": "one"}),
                )],
                usage: Usage::default(),
            },
            AssistantTurn {
                truncated: false,
                text: "wrote one".into(),
                tool_calls: vec![],
                usage: Usage::default(),
            },
            AssistantTurn {
                truncated: false,
                text: String::new(),
                tool_calls: vec![crate::types::ToolCall::new(
                    "c2",
                    "write",
                    serde_json::json!({"path": "shared.txt", "content": "two", "force": true}),
                )],
                usage: Usage::default(),
            },
            AssistantTurn {
                truncated: false,
                text: "wrote two".into(),
                tool_calls: vec![],
                usage: Usage::default(),
            },
        ]);
        let mut plan = Plan::new(
            "edit",
            vec![
                step("first", AgentRole::Coding),
                step("second", AgentRole::Coding),
            ],
        );
        plan.steps[0].files = vec!["shared.txt".into()];
        plan.steps[1].files = vec!["shared.txt".into()];
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            OrchestratorSettings {
                allow_writes: true,
                ..OrchestratorSettings::default()
            },
            None,
            &mut |_| {},
        );
        assert_eq!(report.conflicts.len(), 1, "{report:?}");
        assert_eq!(report.conflicts[0].path, "shared.txt");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
