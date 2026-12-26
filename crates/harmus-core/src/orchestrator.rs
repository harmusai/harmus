//! Task orchestration: execute a plan's task graph with specialized agents.
//!
//! The orchestrator owns scheduling, dependency handling, budgets, retries,
//! cancellation, supervision, workspace isolation, integration, and reporting.
//! The parent agent remains responsible for the overall objective; the
//! orchestrator only reports what happened.
//!
//! Safety model:
//!
//! - read-only roles may run in parallel, bounded by `max_parallel`;
//! - write roles run one at a time in the shared tree unless isolated
//!   workspaces *and* parallel writes are both enabled;
//! - a write task in an isolated workspace cannot touch the user's checkout;
//!   its change is collected as a patch and integrated explicitly;
//! - integration refuses overlaps between independent tasks, refuses paths
//!   with uncommitted user changes, and rolls back a patch that produces
//!   content the tools would not write;
//! - a result the parent cannot validate (blocker, no evidence, empty output,
//!   stalled agent) is not accepted as success;
//! - every task has a deadline, step cap, tool-call cap, and token cap, and
//!   cancellation propagates to running agents.
//!
//! Parallel execution with an interactive approval gate is not allowed:
//! approval closures are not shareable across threads, so a run with an
//! approval gate executes its batch serially instead of dropping the gate.

use crate::artifacts::{Artifact, ArtifactBoard};
use crate::config::Config;
use crate::integration::{self, IntegrationOptions, IntegrationReport, IntegrationStatus};
use crate::plan::{Plan, StepStatus};
use crate::providers::Provider;
use crate::review::{GateDecision, GatePolicy};
use crate::security::ApprovalRequest;
use crate::session::Session;
use crate::subagent::{
    self, AgentRole, SubagentBudget, SubagentLimits, SubagentOutcome, SubagentProgress,
};
use crate::types::Usage;
use crate::workspace::{self, IsolationMode, WorkspaceChange, WorkspaceManager};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How the orchestrator schedules work.
#[derive(Debug, Clone)]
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
    /// Isolation mode for write tasks.
    pub isolation: IsolationMode,
    /// Allow several write tasks to run at once in separate workspaces.
    pub parallel_writes: bool,
    /// Collect and apply isolated changes after the run.
    pub integrate: bool,
    /// Run the project checks over integrated paths.
    pub integration_verify: bool,
    /// Maximum write tasks in one batch.
    pub max_parallel_writes: usize,
    /// Keep worktrees after the run instead of removing them.
    pub keep_workspaces: bool,
    /// Review policy: off, advisory, or blocking.
    pub review_gate: GatePolicy,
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
            isolation: IsolationMode::Auto,
            parallel_writes: false,
            integrate: true,
            integration_verify: false,
            max_parallel_writes: 3,
            keep_workspaces: false,
            review_gate: GatePolicy::Advisory,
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
            isolation: config.workspaces.isolation,
            parallel_writes: config.workspaces.parallel_writes,
            integrate: true,
            integration_verify: false,
            max_parallel_writes: config.workspaces.max_parallel_writes,
            keep_workspaces: config.workspaces.keep,
            review_gate: config.review_gate,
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
    Progress {
        task_id: String,
        agent: String,
        turns: u32,
        tool_calls: u32,
        tokens: u64,
        elapsed_ms: u64,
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
        reason: String,
    },
    Integrated {
        task_id: String,
        status: String,
        summary: String,
    },
    Artifact {
        task_id: String,
        kind: String,
        title: String,
    },
    Notice {
        text: String,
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
            TaskEvent::Progress {
                task_id,
                agent,
                turns,
                tool_calls,
                tokens,
                elapsed_ms,
            } => crate::agent::AgentEvent::TaskProgress {
                id: task_id.clone(),
                agent: agent.clone(),
                turns: *turns,
                tool_calls: *tool_calls,
                tokens: *tokens,
                elapsed_ms: *elapsed_ms,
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
            TaskEvent::Conflict {
                path,
                tasks,
                reason,
            } => crate::agent::AgentEvent::Task {
                id: tasks.join(","),
                title: "conflicting modifications".into(),
                agent: String::new(),
                status: "conflict".into(),
                summary: if reason.is_empty() {
                    path.clone()
                } else {
                    format!("{path}: {reason}")
                },
            },
            TaskEvent::Integrated {
                task_id,
                status,
                summary,
            } => crate::agent::AgentEvent::Integration {
                task_id: task_id.clone(),
                status: status.clone(),
                summary: summary.clone(),
            },
            TaskEvent::Artifact {
                task_id,
                kind,
                title,
            } => crate::agent::AgentEvent::Artifact {
                task_id: task_id.clone(),
                kind: kind.clone(),
                title: title.clone(),
            },
            TaskEvent::Notice { text } => crate::agent::AgentEvent::Notice { text: text.clone() },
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
    #[serde(default)]
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<String>,
    /// Integration status for an isolated write task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope_violations: Vec<String>,
}

/// Execution metrics for one run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestrationMetrics {
    pub scheduler_ms: u64,
    pub subagent_ms: u64,
    pub integration_ms: u64,
    pub tasks: usize,
    pub parallel_batches: usize,
    pub max_parallel_observed: usize,
}

/// The full result of one orchestration run.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct OrchestrationReport {
    pub goal: String,
    pub tasks: Vec<TaskExecution>,
    pub conflicts: Vec<integration::Conflict>,
    pub cancelled: bool,
    pub budget_exhausted: bool,
    #[serde(default)]
    pub usage: Usage,
    pub duration_ms: u64,
    #[serde(default)]
    pub isolated: Vec<String>,
    /// Integration result, when isolated changes were collected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<IntegrationReport>,
    /// Artifacts posted by agents during the run.
    #[serde(default)]
    pub artifacts: Vec<Artifact>,
    /// Workspace paths left behind for inspection.
    #[serde(default)]
    pub workspaces: Vec<String>,
    /// Problems the parent could not resolve (rejected results, gate hits).
    #[serde(default)]
    pub validation: Vec<String>,
    #[serde(default)]
    pub paused_ms: u64,
    #[serde(default)]
    pub metrics: OrchestrationMetrics,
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
        if let Some(integration) = &self.integration {
            parts.push(integration.summary_line());
        }
        if self.cancelled {
            parts.push("cancelled".into());
        }
        if self.budget_exhausted {
            parts.push("budget exhausted".into());
        }
        if self.paused_ms > 0 {
            parts.push(format!("paused {}ms", self.paused_ms));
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
            if let Some(integration) = &task.integration {
                out.push_str(&format!(" · integration: {integration}"));
            }
            out.push('\n');
        }
        for conflict in &self.conflicts {
            out.push_str(&format!(
                "  conflict: {} changed by {} — {}\n",
                conflict.path,
                conflict.tasks.join(", "),
                conflict.reason
            ));
        }
        for problem in &self.validation {
            out.push_str(&format!("  rejected: {problem}\n"));
        }
        if let Some(integration) = &self.integration {
            out.push_str(&integration.render());
        }
        if !self.workspaces.is_empty() {
            out.push_str(&format!(
                "  workspaces kept: {}\n",
                self.workspaces.join(", ")
            ));
        }
        let metrics = self.render_metrics();
        if !metrics.is_empty() {
            out.push_str(&metrics);
        }
        out.push_str(&format!("Result: {}\n", self.summary_line()));
        out
    }

    /// Timing and parallelism for the run, so a long plan can be judged
    /// without external monitoring. Empty when nothing was measured.
    pub fn render_metrics(&self) -> String {
        let m = &self.metrics;
        if m.tasks == 0 && self.duration_ms == 0 {
            return String::new();
        }
        format!(
            "  metrics: {}ms total, scheduler {}ms, agents {}ms, integration {}ms, {} task(s) in {} batch(es), max parallel {}\n",
            self.duration_ms,
            m.scheduler_ms,
            m.subagent_ms,
            m.integration_ms,
            m.tasks,
            m.parallel_batches.max(1),
            m.max_parallel_observed.max(1)
        )
    }
}

/// Everything one run needs beyond the plan.
pub struct OrchestrationInput<'a> {
    pub session: &'a Arc<Session>,
    pub config: &'a Config,
    pub provider: &'a dyn Provider,
    /// External tools (MCP) offered to every agent.
    pub external: Option<Arc<crate::tools::ExternalTools>>,
}

/// One scheduled task, ready to execute.
struct Job<'a> {
    index: usize,
    role: AgentRole,
    prompt: String,
    ctx: crate::tools::ToolCtx,
    limits: SubagentLimits,
    provider: Box<dyn Provider + 'a>,
    workspace: Option<workspace::Workspace>,
    cancel: Arc<AtomicBool>,
    deadline: Option<Instant>,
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
    run_plan_with(
        OrchestrationInput {
            session,
            config,
            provider,
            external: None,
        },
        plan,
        settings,
        approve,
        emit,
    )
}

/// Execute the plan with external tools (MCP) available to every agent.
pub fn run_plan_with(
    input: OrchestrationInput<'_>,
    plan: &mut Plan,
    settings: OrchestratorSettings,
    approve: Option<&Approve<'_>>,
    emit: &mut Emit<'_>,
) -> OrchestrationReport {
    let OrchestrationInput {
        session,
        config,
        provider,
        external,
    } = input;
    let started = Instant::now();
    plan.ensure_ids();
    if let Err(problems) = plan.validate() {
        for problem in &problems {
            (emit)(TaskEvent::Notice {
                text: format!("plan problem: {problem}"),
            });
        }
        if problems.iter().any(|problem| problem.contains("cycle")) {
            let mut report = OrchestrationReport {
                goal: plan.goal.clone(),
                ..OrchestrationReport::default()
            };
            report.validation = problems;
            (emit)(TaskEvent::Notice {
                text: "the plan has a dependency cycle; nothing was executed".into(),
            });
            return report;
        }
    }
    session.clear_task_cancels();
    persist(session, plan);

    let mut report = OrchestrationReport {
        goal: plan.goal.clone(),
        ..OrchestrationReport::default()
    };
    let board = ArtifactBoard::for_session(&session.root, &session.id);
    let manager = WorkspaceManager::new(&session.root, settings.keep_workspaces);

    // Decide isolation up front and report the decision, so a caller never
    // believes parallel writes are isolated when the workspace cannot support
    // it.
    let worktree_ready = manager.available();
    let isolation = match settings.isolation {
        IsolationMode::Off => IsolationMode::Off,
        IsolationMode::Worktree | IsolationMode::Auto => {
            if worktree_ready {
                IsolationMode::Worktree
            } else {
                IsolationMode::Off
            }
        }
    };
    let refuse_writes = (settings.isolation == IsolationMode::Worktree && !worktree_ready).then(|| {
        format!(
            "workspace isolation is required (workspaces.isolation = worktree) but {} is not a git repository with a commit",
            session.root.display()
        )
    });
    if let Some(reason) = &refuse_writes {
        (emit)(TaskEvent::Notice {
            text: reason.clone(),
        });
        report.validation.push(reason.clone());
    } else if settings.parallel_writes && isolation == IsolationMode::Off {
        (emit)(TaskEvent::Notice {
            text: "parallel writes need isolated workspaces; the run stays sequential".into(),
        });
    }

    let mut executed = 0usize;
    let mut changed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut changes: Vec<WorkspaceChange> = Vec::new();
    let mut live_workspaces: Vec<workspace::Workspace> = Vec::new();
    let mut scheduler_ms = 0u64;
    let mut subagent_ms = 0u64;

    loop {
        let sched_start = Instant::now();
        if !wait_for_resume(session, &mut report, emit) {
            report.cancelled = true;
            cancel_unfinished(plan, emit, &mut report);
            persist(session, plan);
            break;
        }
        if session.cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            cancel_unfinished(plan, emit, &mut report);
            persist(session, plan);
            break;
        }
        if settings.token_budget > 0
            && (report.usage.input_tokens + report.usage.output_tokens) > settings.token_budget
        {
            report.budget_exhausted = true;
            cancel_unfinished(plan, emit, &mut report);
            persist(session, plan);
            break;
        }

        let ready = plan.ready_steps();
        if ready.is_empty() {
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

        // Checked after readiness, so finishing the last allowed task does not
        // warn about a cap when nothing is left to run.
        if executed >= settings.max_tasks {
            (emit)(TaskEvent::Notice {
                text: format!(
                    "the run reached its task cap ({}); remaining tasks stay pending",
                    settings.max_tasks
                ),
            });
            break;
        }

        let batch = choose_batch(
            plan,
            &ready,
            &settings,
            isolation == IsolationMode::Worktree,
        );
        report.metrics.parallel_batches += usize::from(batch.len() > 1);
        report.metrics.max_parallel_observed =
            report.metrics.max_parallel_observed.max(batch.len());

        // Build every job first, so a workspace or routing failure is reported
        // before any agent starts and the plan stays consistent.
        let mut jobs: Vec<Job<'_>> = Vec::new();
        for index in &batch {
            let step = plan.steps[*index].clone();
            let role = role_for(&step);
            if let Err(error) = plan.start(*index, role.as_str()) {
                (emit)(TaskEvent::Blocked {
                    task_id: step.id.clone(),
                    title: step.title.clone(),
                    reason: error,
                });
                continue;
            }
            if role.writes_files() && !settings.allow_writes {
                let error = format!(
                    "the {} role writes files; set subagents.allowImplementation to enable it",
                    role.as_str()
                );
                reject_job(plan, &mut report, &step, role, &error, emit);
                continue;
            }
            if role.writes_files() {
                if let Some(reason) = &refuse_writes {
                    let reason = reason.clone();
                    reject_job(plan, &mut report, &step, role, &reason, emit);
                    continue;
                }
            }

            let isolate_task = role.writes_files() && isolation == IsolationMode::Worktree;
            let workspace = if isolate_task {
                match manager.open_or_create(&step.id) {
                    Ok(workspace) => Some(workspace),
                    Err(error) => {
                        reject_job(plan, &mut report, &step, role, &error, emit);
                        continue;
                    }
                }
            } else {
                None
            };

            let cancel = session.task_cancel_flag(&step.id);
            let ctx = match &workspace {
                Some(workspace) => isolated_task_ctx(config, workspace, &step, &external, &cancel),
                None => shared_task_ctx(session, config, &step, &external, &cancel),
            };
            let profile = subagent::RoleProfile::for_config(config, role);
            let limits = SubagentLimits {
                max_steps: settings.max_steps.min(profile.max_steps.max(1)),
                allow_implementation: settings.allow_writes,
                max_tool_calls: settings.max_tool_calls.min(profile.max_tool_calls.max(1)),
                timeout_secs: settings.timeout_secs.min(profile.timeout_secs),
                max_output_tokens: match (settings.token_budget, profile.token_budget) {
                    (0, budget) => budget,
                    (budget, 0) => budget,
                    (a, b) => a.min(b),
                },
                tools: Some(profile.tools.clone()),
                requires_verification: step.verification.clone(),
                max_repeats: config.max_repeated_calls,
            };
            let mut step_timeout = limits.timeout_secs;
            if let Some(deadline) = step.deadline_secs {
                step_timeout = if step_timeout == 0 {
                    deadline
                } else {
                    step_timeout.min(deadline)
                };
            }
            let deadline =
                (step_timeout > 0).then(|| Instant::now() + Duration::from_secs(step_timeout));

            let active: Box<dyn Provider + '_> =
                match crate::routing::explicit_route(config, role, Some(&session.model_id())) {
                    Ok(Some(route)) => {
                        (emit)(TaskEvent::Notice {
                            text: format!(
                                "{} runs on {} (fallbacks: {})",
                                role.as_str(),
                                route.model_id(),
                                if route.fallbacks.is_empty() {
                                    "none".to_string()
                                } else {
                                    route.fallback_ids().join(", ")
                                }
                            ),
                        });
                        route.provider()
                    }
                    Ok(None) => Box::new(ForwardProvider(provider)),
                    Err(error) => {
                        reject_job(plan, &mut report, &step, role, &error, emit);
                        continue;
                    }
                };

            (emit)(TaskEvent::Started {
                task_id: step.id.clone(),
                title: step.title.clone(),
                agent: role.as_str().into(),
            });
            if let Some(workspace) = &workspace {
                (emit)(TaskEvent::Notice {
                    text: format!(
                        "{} runs in an isolated workspace: {}",
                        step.id,
                        workspace.path.display()
                    ),
                });
            }
            jobs.push(Job {
                index: *index,
                role,
                prompt: task_prompt(&step),
                ctx,
                limits,
                provider: active,
                workspace,
                cancel,
                deadline,
            });
        }
        persist(session, plan);
        scheduler_ms += sched_start.elapsed().as_millis() as u64;

        if jobs.is_empty() {
            // Every ready task was rejected before running. Each rejection
            // made its step terminal, so the next iteration makes progress.
            continue;
        }
        report.metrics.tasks += jobs.len();

        let subagent_start = Instant::now();
        // Approval closures are not shareable across threads, so a run with an
        // interactive gate executes its batch serially rather than dropping the
        // gate.
        let can_parallelize = jobs.len() > 1 && approve.is_none();
        let mut results: Vec<(usize, Result<SubagentOutcome, String>)> = Vec::new();
        if can_parallelize {
            std::thread::scope(|scope| {
                let mut handles = Vec::new();
                let mut receivers = Vec::new();
                for job in &jobs {
                    let (progress_tx, progress_rx) = std::sync::mpsc::channel::<TaskEvent>();
                    let task_id = job
                        .ctx
                        .scope
                        .as_ref()
                        .map(|scope| scope.task_id.clone())
                        .unwrap_or_default();
                    let role_name = job.role.as_str().to_string();
                    let progress: Arc<dyn Fn(SubagentProgress) + Send + Sync> =
                        Arc::new(move |progress: SubagentProgress| {
                            let _ = progress_tx.send(TaskEvent::Progress {
                                task_id: task_id.clone(),
                                agent: role_name.clone(),
                                turns: progress.turns,
                                tool_calls: progress.tool_calls,
                                tokens: progress.usage.input_tokens + progress.usage.output_tokens,
                                elapsed_ms: progress.elapsed_ms,
                            });
                        });
                    let budget = SubagentBudget {
                        deadline: job.deadline,
                        cancel: Some(Arc::clone(&job.cancel)),
                        scope: job.ctx.scope.clone(),
                        progress: Some(progress),
                    };
                    handles.push(scope.spawn(move || {
                        (
                            job.index,
                            subagent::run_with_budget(
                                job.role,
                                &job.prompt,
                                &job.ctx,
                                job.provider.as_ref(),
                                job.limits.clone(),
                                None,
                                budget,
                            ),
                        )
                    }));
                    receivers.push((job.index, progress_rx));
                }
                loop {
                    for (_, rx) in &receivers {
                        while let Ok(event) = rx.try_recv() {
                            (emit)(event);
                        }
                    }
                    if handles.iter().all(|handle| handle.is_finished()) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                for handle in handles {
                    match handle.join() {
                        Ok(result) => results.push(result),
                        Err(_) => results.push((usize::MAX, Err("subagent panicked".into()))),
                    }
                }
                for (_, rx) in &receivers {
                    while let Ok(event) = rx.try_recv() {
                        (emit)(event);
                    }
                }
            });
        } else {
            for job in &jobs {
                let (progress_tx, progress_rx) = std::sync::mpsc::channel::<TaskEvent>();
                let task_id = job
                    .ctx
                    .scope
                    .as_ref()
                    .map(|scope| scope.task_id.clone())
                    .unwrap_or_default();
                let role_name = job.role.as_str().to_string();
                let progress: Arc<dyn Fn(SubagentProgress) + Send + Sync> =
                    Arc::new(move |progress: SubagentProgress| {
                        let _ = progress_tx.send(TaskEvent::Progress {
                            task_id: task_id.clone(),
                            agent: role_name.clone(),
                            turns: progress.turns,
                            tool_calls: progress.tool_calls,
                            tokens: progress.usage.input_tokens + progress.usage.output_tokens,
                            elapsed_ms: progress.elapsed_ms,
                        });
                    });
                let result = {
                    let budget = SubagentBudget {
                        deadline: job.deadline,
                        cancel: Some(Arc::clone(&job.cancel)),
                        scope: job.ctx.scope.clone(),
                        progress: Some(progress),
                    };
                    let result = subagent::run_with_budget(
                        job.role,
                        &job.prompt,
                        &job.ctx,
                        job.provider.as_ref(),
                        job.limits.clone(),
                        approve,
                        budget,
                    );
                    while let Ok(event) = progress_rx.try_recv() {
                        (emit)(event);
                    }
                    result
                };
                results.push((job.index, result));
            }
        }
        subagent_ms += subagent_start.elapsed().as_millis() as u64;
        results.retain(|(index, _)| *index != usize::MAX);
        results.sort_by_key(|(index, _)| *index);

        for (index, result) in results {
            executed += 1;
            let step = plan.steps[index].clone();
            let role = role_for(&step);
            let duration_ms = subagent_ms;
            let workspace = jobs
                .iter()
                .find(|job| job.index == index)
                .and_then(|job| job.workspace.clone());

            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    finish_failure(plan, &mut report, &step, role, &error, duration_ms, emit);
                    persist(session, plan);
                    continue;
                }
            };
            report.usage.add(outcome.usage);

            // Structured communication: publish what the agent reported and
            // validate the result before accepting it.
            for artifact in &outcome.artifacts {
                if board.post(artifact.clone()).is_ok() {
                    (emit)(TaskEvent::Artifact {
                        task_id: artifact.task_id.clone(),
                        kind: artifact.kind.as_str().into(),
                        title: artifact.title.clone(),
                    });
                }
            }
            let validation = crate::artifacts::validate_outcome(role, &step.verification, &outcome);
            if !validation.accepted {
                let reason = if outcome.cancelled {
                    "cancelled".to_string()
                } else if let Some(error) = &outcome.error {
                    error.clone()
                } else {
                    format!("result rejected: {}", validation.problems.join("; "))
                };
                if outcome.cancelled {
                    let _ = plan.cancel(index);
                    if session.cancel.load(Ordering::Relaxed) {
                        report.cancelled = true;
                    }
                    (emit)(TaskEvent::Finished {
                        task_id: step.id.clone(),
                        title: step.title.clone(),
                        agent: outcome.role.clone(),
                        status: StepStatus::Cancelled.as_str().into(),
                        summary: "cancelled".into(),
                        files: outcome.files_changed.clone(),
                        duration_ms,
                    });
                    let mut execution =
                        execution(&step, &outcome, StepStatus::Cancelled, None, None);
                    execution.duration_ms = duration_ms;
                    report.tasks.push(execution);
                } else {
                    report.validation.push(format!("{}: {reason}", step.id));
                    finish_failure(plan, &mut report, &step, role, &reason, duration_ms, emit);
                }
                if let Some(workspace) = &workspace {
                    live_workspaces.push(workspace.clone());
                }
                persist(session, plan);
                continue;
            }

            // Collect the isolated change before integration.
            let mut change: Option<WorkspaceChange> = None;
            if let Some(workspace) = &workspace {
                match workspace::collect_change(workspace, &step.files) {
                    Ok(collected) => {
                        if !collected.out_of_scope.is_empty() {
                            report.validation.push(format!(
                                "{} changed files outside its scope: {}",
                                step.id,
                                collected.out_of_scope.join(", ")
                            ));
                        }
                        for path in &collected.files {
                            changed
                                .entry(path.clone())
                                .or_default()
                                .insert(step.id.clone());
                        }
                        if !collected.is_empty() {
                            changes.push(collected.clone());
                        }
                        change = Some(collected);
                    }
                    Err(error) => {
                        report
                            .validation
                            .push(format!("{}: cannot collect changes: {error}", step.id));
                    }
                }
            } else {
                for path in &outcome.files_changed {
                    changed
                        .entry(path.clone())
                        .or_default()
                        .insert(step.id.clone());
                }
            }

            // A write task that produced no diff did not do the work: the
            // tools were refused (scope, ignore rules) or the agent wrote
            // nothing. Either way it is not a completed implementation.
            let produced_nothing = role.writes_files()
                && if let Some(collected) = change.as_ref() {
                    collected.is_empty()
                } else {
                    outcome.files_changed.is_empty()
                };
            if produced_nothing {
                let reason = "the write task changed no files: no diff was produced, \
                              so there is nothing to integrate"
                    .to_string();
                report.validation.push(format!("{}: {reason}", step.id));
                finish_failure(plan, &mut report, &step, role, &reason, duration_ms, emit);
                if let Some(workspace) = &workspace {
                    live_workspaces.push(workspace.clone());
                }
                persist(session, plan);
                continue;
            }

            // Independent review with the actual diff. A review agent never
            // reviews its own implementation.
            let mut review_summary: Option<String> = None;
            let mut gate: Option<GateDecision> = None;
            if settings.review_writes && role.writes_files() && role != AgentRole::Review {
                match review_change(
                    session,
                    config,
                    provider,
                    &step,
                    change.as_ref(),
                    &outcome.files_changed,
                    settings.review_gate,
                ) {
                    Ok((summary, decision)) => {
                        review_summary = Some(summary);
                        gate = Some(decision);
                    }
                    Err(error) => {
                        report
                            .validation
                            .push(format!("{}: review unavailable: {error}", step.id));
                    }
                }
            }

            let mut summary = outcome.summary.clone();
            if let Some(review) = &review_summary {
                summary.push_str(&format!("\nreview: {review}"));
            }
            let blocked = gate.as_ref().map(|gate| gate.blocked).unwrap_or(false);
            let integration_note = if blocked {
                if let Some(decision) = &gate {
                    report
                        .validation
                        .push(format!("{}: {}", step.id, decision.summary));
                }
                // Never integrate work the gate rejected.
                changes.retain(|collected| collected.task_id != step.id);
                Some("blocked by review".to_string())
            } else if change
                .as_ref()
                .map(|change| !change.is_empty())
                .unwrap_or(false)
            {
                Some("pending".to_string())
            } else {
                None
            };
            let status = if blocked {
                StepStatus::Failed
            } else {
                StepStatus::Completed
            };
            if status == StepStatus::Completed {
                let _ = plan.complete(index, &summary);
            } else {
                fail_step(plan, index, &summary);
            }
            (emit)(TaskEvent::Finished {
                task_id: step.id.clone(),
                title: step.title.clone(),
                agent: outcome.role.clone(),
                status: status.as_str().into(),
                summary: crate::util::truncate_str(&summary, 400),
                files: outcome.files_changed.clone(),
                duration_ms,
            });
            let mut execution =
                execution(&step, &outcome, status, review_summary, integration_note);
            execution.summary = summary;
            execution.duration_ms = duration_ms;
            execution.scope_violations = outcome.scope_violations.clone();
            report.tasks.push(execution);
            if let Some(workspace) = &workspace {
                live_workspaces.push(workspace.clone());
            }
            persist(session, plan);
        }
    }

    // Integration: apply collected isolated changes, or report why not.
    let integration_start = Instant::now();
    if settings.integrate && !changes.is_empty() && !report.cancelled {
        let options = IntegrationOptions {
            allow_out_of_scope: false,
            verify: settings.integration_verify,
            verify_timeout_secs: config.verify.timeout_secs,
            resolve_with: None,
        };
        let integrated =
            integration::integrate(&session.root, plan, &changes, &options, &session.cancel);
        for outcome in &integrated.outcomes {
            (emit)(TaskEvent::Integrated {
                task_id: outcome.task_id.clone(),
                status: outcome.status.as_str().into(),
                summary: outcome.reason.clone(),
            });
            if let Some(index) = plan.find_task(&outcome.task_id) {
                if outcome.status.needs_attention() {
                    // The task ran, but the workspace does not contain its
                    // work: mark it failed so the objective is never reported
                    // as delivered when it is not.
                    let note = format!(
                        "integration {}: {}",
                        outcome.status.as_str(),
                        if outcome.reason.is_empty() {
                            "no reason recorded"
                        } else {
                            &outcome.reason
                        }
                    );
                    fail_step(plan, index, &note);
                    report
                        .validation
                        .push(format!("{}: {note}", outcome.task_id));
                } else if let Some(step) = plan.steps.get_mut(index) {
                    step.note = format!("integration: {}", outcome.status.as_str());
                }
            }
            if let Some(task) = report
                .tasks
                .iter_mut()
                .find(|task| task.task_id == outcome.task_id)
            {
                task.integration = Some(outcome.status.as_str().to_string());
                if outcome.status.needs_attention() {
                    task.status = StepStatus::Failed.as_str().to_string();
                    if !outcome.reason.is_empty() {
                        task.summary.push_str(&format!(
                            "\nintegration {}: {}",
                            outcome.status.as_str(),
                            outcome.reason
                        ));
                    }
                }
            }
        }
        for conflict in &integrated.conflicts {
            (emit)(TaskEvent::Conflict {
                path: conflict.path.clone(),
                tasks: conflict.tasks.clone(),
                reason: conflict.reason.clone(),
            });
            report.conflicts.push(conflict.clone());
        }
        report.integration = Some(integrated);
        persist(session, plan);
    }
    report.metrics.integration_ms = integration_start.elapsed().as_millis() as u64;

    // Two independent tasks that changed the same file in the shared tree may
    // have overwritten each other. Report it; never hide it.
    if report.integration.is_none() {
        for conflict in detect_conflicts(plan, &changed, &session.root) {
            (emit)(TaskEvent::Conflict {
                path: conflict.path.clone(),
                tasks: conflict.tasks.clone(),
                reason: conflict.reason.clone(),
            });
            report.conflicts.push(conflict);
        }
    }

    // Clean up workspaces: an integrated or empty change needs no worktree,
    // but a change the user must inspect is kept.
    let keep: BTreeSet<String> = report
        .integration
        .as_ref()
        .map(|integration| {
            integration
                .outcomes
                .iter()
                .filter(|outcome| outcome.status.needs_attention())
                .map(|outcome| outcome.task_id.clone())
                .collect()
        })
        .unwrap_or_default();
    let mut seen = BTreeSet::new();
    for workspace in &live_workspaces {
        if !seen.insert(workspace.task_id.clone()) {
            continue;
        }
        if keep.contains(&workspace.task_id) {
            report.workspaces.push(workspace.display_path());
            continue;
        }
        if let Err(error) = manager.remove(workspace) {
            report.workspaces.push(workspace.display_path());
            report.validation.push(format!(
                "cannot remove workspace {}: {error}",
                workspace.task_id
            ));
        }
    }

    report.artifacts = board.all();
    if let Some(error) = board.write_error() {
        report
            .validation
            .push(format!("cannot persist artifacts: {error}"));
    }
    report.metrics.scheduler_ms = scheduler_ms;
    report.metrics.subagent_ms = subagent_ms;
    report.duration_ms = started.elapsed().as_millis() as u64;
    let phase = if report.cancelled {
        "cancelled"
    } else if report
        .tasks
        .iter()
        .all(|task| task.status != StepStatus::Failed.as_str())
        && !report.tasks.is_empty()
    {
        "finished"
    } else {
        "incomplete"
    };
    session.set_orchestration_state(crate::session::OrchestrationState {
        phase: phase.into(),
        tasks_completed: report
            .tasks
            .iter()
            .filter(|task| task.status == StepStatus::Completed.as_str())
            .map(|task| task.task_id.clone())
            .collect(),
        pending_integration: report
            .tasks
            .iter()
            .filter(|task| task.integration.as_deref() == Some("pending"))
            .map(|task| task.task_id.clone())
            .collect(),
        conflicts: report
            .conflicts
            .iter()
            .map(|conflict| conflict.path.clone())
            .collect(),
        updated_at: crate::util::timestamp_iso(),
    });
    report
}

/// A provider borrowed from the caller, used when no role model is configured.
struct ForwardProvider<'a>(&'a dyn Provider);

impl Provider for ForwardProvider<'_> {
    fn id(&self) -> &str {
        self.0.id()
    }
    fn api_base(&self) -> &str {
        self.0.api_base()
    }
    fn kind(&self) -> crate::types::ProviderKind {
        self.0.kind()
    }
    fn capabilities(&self) -> crate::types::ModelCapabilities {
        self.0.capabilities()
    }
    fn list_models(&self) -> Result<Vec<crate::types::ModelInfo>, String> {
        self.0.list_models()
    }
    fn chat(
        &self,
        req: &crate::providers::ChatRequest<'_>,
        emit: &mut dyn FnMut(crate::types::StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<crate::types::AssistantTurn, String> {
        self.0.chat(req, emit, cancel)
    }
}

/// Block while the session is paused. Returns false when the run was
/// cancelled while paused.
fn wait_for_resume(
    session: &Arc<Session>,
    report: &mut OrchestrationReport,
    emit: &mut Emit<'_>,
) -> bool {
    if !session.is_paused() {
        return !session.cancel.load(Ordering::Relaxed);
    }
    let started = Instant::now();
    (emit)(TaskEvent::Notice {
        text: "orchestration paused".into(),
    });
    loop {
        if session.cancel.load(Ordering::Relaxed) {
            report.paused_ms += started.elapsed().as_millis() as u64;
            return false;
        }
        if !session.is_paused() {
            report.paused_ms += started.elapsed().as_millis() as u64;
            (emit)(TaskEvent::Notice {
                text: "orchestration resumed".into(),
            });
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn cancel_unfinished(plan: &mut Plan, emit: &mut Emit<'_>, report: &mut OrchestrationReport) {
    for index in 0..plan.steps.len() {
        if !plan.steps[index].status.is_terminal() {
            let _ = plan.cancel(index);
            report.isolated.push(plan.steps[index].id.clone());
            (emit)(TaskEvent::Finished {
                task_id: plan.steps[index].id.clone(),
                title: plan.steps[index].title.clone(),
                agent: plan.steps[index].agent.clone(),
                status: StepStatus::Cancelled.as_str().into(),
                summary: "cancelled".into(),
                files: Vec::new(),
                duration_ms: 0,
            });
        }
    }
}

fn fail_step(plan: &mut Plan, index: usize, reason: &str) {
    // `fail` applies the retry policy; a caller using this helper has already
    // decided the task cannot continue, so the terminal state is forced.
    let _ = plan.fail(index, reason);
    if let Some(step) = plan.steps.get_mut(index) {
        if !step.status.is_terminal() {
            step.status = StepStatus::Failed;
        }
    }
}

/// A job rejected before it could run (disabled writes, no model, no
/// workspace). The step becomes terminal so the scheduler cannot loop.
fn reject_job(
    plan: &mut Plan,
    report: &mut OrchestrationReport,
    step: &crate::plan::PlanStep,
    role: AgentRole,
    error: &str,
    emit: &mut Emit<'_>,
) {
    fail_step(plan, plan.find_task(&step.id).unwrap_or(0), error);
    report.validation.push(format!("{}: {error}", step.id));
    (emit)(TaskEvent::Finished {
        task_id: step.id.clone(),
        title: step.title.clone(),
        agent: role.as_str().into(),
        status: StepStatus::Failed.as_str().into(),
        summary: error.to_string(),
        files: Vec::new(),
        duration_ms: 0,
    });
    report.tasks.push(TaskExecution {
        task_id: step.id.clone(),
        title: step.title.clone(),
        agent: role.as_str().into(),
        status: StepStatus::Failed.as_str().into(),
        summary: error.to_string(),
        files: Vec::new(),
        turns: 0,
        tool_calls: 0,
        duration_ms: 0,
        usage: Usage::default(),
        error: Some(error.to_string()),
        review: None,
        integration: None,
        scope_violations: Vec::new(),
    });
}

fn finish_failure(
    plan: &mut Plan,
    report: &mut OrchestrationReport,
    step: &crate::plan::PlanStep,
    role: AgentRole,
    error: &str,
    duration_ms: u64,
    emit: &mut Emit<'_>,
) {
    let retry = plan
        .find_task(&step.id)
        .map(|index| plan.fail(index, error).unwrap_or(false))
        .unwrap_or(false);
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
        summary: crate::util::truncate_str(error, 400),
        files: Vec::new(),
        duration_ms,
    });
    report.tasks.push(TaskExecution {
        task_id: step.id.clone(),
        title: step.title.clone(),
        agent: role.as_str().into(),
        status: status.as_str().into(),
        summary: error.to_string(),
        files: Vec::new(),
        turns: 0,
        tool_calls: 0,
        duration_ms,
        usage: Usage::default(),
        error: Some(error.to_string()),
        review: None,
        integration: None,
        scope_violations: Vec::new(),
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

fn execution(
    step: &crate::plan::PlanStep,
    outcome: &SubagentOutcome,
    status: StepStatus,
    review: Option<String>,
    integration: Option<String>,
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
        usage: outcome.usage,
        error: outcome.error.clone(),
        review,
        integration,
        scope_violations: outcome.scope_violations.clone(),
    }
}

/// Choose which ready tasks to run next.
///
/// - read-only roles share a batch up to `max_parallel`, skipping tasks whose
///   declared files overlap;
/// - write roles run alone unless isolated workspaces and parallel writes are
///   both enabled, in which case they share a batch up to
///   `max_parallel_writes`.
fn choose_batch(
    plan: &Plan,
    ready: &[usize],
    settings: &OrchestratorSettings,
    isolated: bool,
) -> Vec<usize> {
    if settings.max_parallel <= 1 {
        return vec![ready[0]];
    }
    let first_role = role_for(&plan.steps[ready[0]]);
    if first_role.writes_files() {
        if !(isolated && settings.parallel_writes) {
            return vec![ready[0]];
        }
        let cap = settings
            .max_parallel_writes
            .clamp(1, settings.max_parallel.max(1));
        let mut batch = Vec::new();
        let mut files: BTreeSet<String> = BTreeSet::new();
        for index in ready {
            if batch.len() >= cap {
                break;
            }
            let step = &plan.steps[*index];
            if !role_for(step).writes_files() {
                continue;
            }
            if step.files.iter().any(|path| files.contains(path)) {
                continue;
            }
            files.extend(step.files.iter().cloned());
            batch.push(*index);
        }
        return if batch.is_empty() {
            vec![ready[0]]
        } else {
            batch
        };
    }
    let mut batch = Vec::new();
    let mut files: BTreeSet<String> = BTreeSet::new();
    for index in ready {
        if batch.len() >= settings.max_parallel {
            break;
        }
        let step = &plan.steps[*index];
        if role_for(step).writes_files() {
            continue;
        }
        if step.files.iter().any(|path| files.contains(path)) {
            continue;
        }
        files.extend(step.files.iter().cloned());
        batch.push(*index);
    }
    if batch.is_empty() {
        vec![ready[0]]
    } else {
        batch
    }
}

fn role_for(step: &crate::plan::PlanStep) -> AgentRole {
    AgentRole::parse(&step.agent).unwrap_or(AgentRole::Research)
}

impl crate::artifacts::ArtifactKind {
    /// A one-line example the prompt can show for this kind.
    fn example(self) -> &'static str {
        match self {
            crate::artifacts::ArtifactKind::Research => {
                r#"{"kind":"research","title":"what I found","data":{"files":["src/x.rs"]}}"#
            }
            crate::artifacts::ArtifactKind::Requirements => {
                r#"{"kind":"requirements","title":"must do","data":{"items":["..."]}}"#
            }
            crate::artifacts::ArtifactKind::Decision => {
                r#"{"kind":"decision","title":"chosen approach","data":{"reason":"..."}}"#
            }
            crate::artifacts::ArtifactKind::Ownership => {
                r#"{"kind":"ownership","title":"files I changed","data":{"files":["src/x.rs"]}}"#
            }
            crate::artifacts::ArtifactKind::TestResult => {
                r#"{"kind":"test_result","title":"cargo test","data":{"ok":true,"command":"cargo test"}}"#
            }
            crate::artifacts::ArtifactKind::Blocker => {
                r#"{"kind":"blocker","title":"what stops me","data":{"needs":"..."}}"#
            }
            crate::artifacts::ArtifactKind::Integration => {
                r#"{"kind":"integration","title":"what still needs wiring","data":{"files":[]}}"#
            }
            crate::artifacts::ArtifactKind::Review => {
                r#"{"kind":"review","title":"verdict","data":{"severity":"none"}}"#
            }
        }
    }

    /// Kinds a role is expected to produce, so the hint stays short.
    fn for_role(role: crate::subagent::AgentRole) -> &'static [crate::artifacts::ArtifactKind] {
        use crate::artifacts::ArtifactKind as K;
        use crate::subagent::AgentRole as R;
        match role {
            R::Research => &[K::Research, K::Blocker],
            R::Planning | R::Architecture => &[K::Requirements, K::Decision],
            R::Security => &[K::Review, K::Blocker],
            R::Review => &[K::Review, K::Blocker],
            _ => &[K::Ownership, K::TestResult, K::Blocker],
        }
    }
}

/// The artifact hint a task prompt carries, exposed so tests can prove that
/// echoing it back reports nothing.
pub(crate) fn prompt_examples(role: crate::subagent::AgentRole) -> String {
    let mut out = String::new();
    for kind in crate::artifacts::ArtifactKind::for_role(role) {
        out.push_str(&format!(
            "```harmus-artifact-example\n{}\n```\n",
            kind.example()
        ));
    }
    out
}

fn task_prompt(step: &crate::plan::PlanStep) -> String {
    let mut out = format!("{}\n", step.title);
    if !step.description.is_empty() {
        out.push_str(&format!("\n{}\n", step.description));
    }
    if !step.files.is_empty() {
        out.push_str(&format!(
            "\nFiles you own (stay inside them): {}\n",
            step.files.join(", ")
        ));
    }
    if !step.verification.is_empty() {
        out.push_str(&format!(
            "\nRequired checks before reporting success: {}\n",
            step.verification.join(", ")
        ));
    }
    out.push_str(
        "\nWhen you have a coordination fact for the parent, post it as a fenced block \
         tagged `harmus-artifact`. The block must be one JSON object. Shapes you may need:\n",
    );
    // Samples use the `harmus-artifact-example` tag, which the parser ignores,
    // so echoing this prompt back cannot fabricate a real artifact.
    out.push_str(&prompt_examples(role_for(step)));
    out
}

fn isolated_task_ctx(
    config: &Config,
    workspace: &workspace::Workspace,
    step: &crate::plan::PlanStep,
    external: &Option<Arc<crate::tools::ExternalTools>>,
    cancel: &Arc<AtomicBool>,
) -> crate::tools::ToolCtx {
    crate::tools::ToolCtx {
        cwd: workspace.path.clone(),
        root: workspace.path.clone(),
        cancel: Arc::clone(cancel),
        env: vec![
            ("HARMUS_TASK_ID".into(), step.id.clone()),
            ("HARMUS_WORKSPACE".into(), workspace.display_path()),
        ],
        config: Arc::new(config.clone()),
        session: None,
        scope: Some(Arc::new(crate::tools::FileScope::new(
            step.id.clone(),
            step.files.clone(),
        ))),
        external: external.clone(),
    }
}

fn shared_task_ctx(
    session: &Arc<Session>,
    config: &Config,
    step: &crate::plan::PlanStep,
    external: &Option<Arc<crate::tools::ExternalTools>>,
    cancel: &Arc<AtomicBool>,
) -> crate::tools::ToolCtx {
    crate::tools::ToolCtx {
        cwd: session.cwd.clone(),
        root: session.root.clone(),
        cancel: Arc::clone(cancel),
        env: vec![
            ("HARMUS_SESSION_ID".into(), session.id.clone()),
            ("HARMUS_TASK_ID".into(), step.id.clone()),
            ("HARMUS_MODEL".into(), session.model_id()),
            (
                "HARMUS_CWD".into(),
                session.cwd.to_string_lossy().to_string(),
            ),
        ],
        config: Arc::new(config.clone()),
        session: Some(Arc::clone(session)),
        scope: Some(Arc::new(crate::tools::FileScope::new(
            step.id.clone(),
            step.files.clone(),
        ))),
        external: external.clone(),
    }
}

/// Review a change with an independent role, then apply the gate policy.
fn review_change(
    session: &Arc<Session>,
    config: &Config,
    provider: &dyn Provider,
    step: &crate::plan::PlanStep,
    change: Option<&WorkspaceChange>,
    files_changed: &[String],
    policy: GatePolicy,
) -> Result<(String, GateDecision), String> {
    if policy == GatePolicy::Off {
        return Ok((
            "review gate off".into(),
            GateDecision {
                blocked: false,
                blocking: Vec::new(),
                summary: "review gate off".into(),
            },
        ));
    }
    let mut patch = match change {
        Some(change) => change.patch.clone(),
        None => crate::review::collect_input(&session.root, false, files_changed)
            .map(|input| input.diff)
            .unwrap_or_default(),
    };
    if patch.trim().is_empty() {
        return Ok((
            "no diff to review".into(),
            GateDecision {
                blocked: false,
                blocking: Vec::new(),
                summary: "review gate: nothing to review".into(),
            },
        ));
    }
    let mut truncated = false;
    if patch.len() > 100 * 1024 {
        patch.truncate(100 * 1024);
        truncated = true;
    }
    let files = if files_changed.is_empty() {
        step.files.clone()
    } else {
        files_changed.to_vec()
    };
    let review_input = crate::review::ReviewInput {
        diff: patch.clone(),
        files: files.clone(),
        truncated,
    };
    let static_findings = crate::review::static_findings_at(Some(&session.root), &review_input);
    let prompt = format!(
        "Review this change for concrete defects, security problems, regressions, and missing tests.\n\
Only report issues you can justify from the diff. Do not modify files.\n\
Respond with one JSON object: {{\"findings\":[{{\"severity\":\"high|medium|low|info\",\"category\":\"correctness|security|performance|maintainability|testing|regression|requirements\",\"file\":\"path\",\"line\":12,\"description\":\"...\",\"reasoning\":\"...\",\"suggestion\":\"...\"}}]}}\n\n\
Files: {}\n\nDiff:\n{}",
        files.join(", "),
        patch
    );
    let review_step = crate::plan::PlanStep {
        id: format!("{}-review", step.id),
        title: format!("review {}", step.title),
        agent: AgentRole::Review.as_str().into(),
        ..crate::plan::PlanStep::default()
    };
    let ctx = shared_task_ctx(
        session,
        config,
        &review_step,
        &None,
        &Arc::new(AtomicBool::new(false)),
    );
    let limits = SubagentLimits {
        max_steps: 2,
        allow_implementation: false,
        max_tool_calls: 0,
        timeout_secs: config.subagents.timeout_secs.min(120),
        max_output_tokens: config.subagents.token_budget,
        tools: Some(Vec::new()),
        requires_verification: Vec::new(),
        max_repeats: config.max_repeated_calls,
    };
    // An explicit review model wins; otherwise the caller's provider reviews.
    let active: Box<dyn Provider> = match crate::routing::explicit_route(
        config,
        AgentRole::Review,
        Some(&session.model_id()),
    ) {
        Ok(Some(route)) => route.provider(),
        Ok(None) => Box::new(ForwardProvider(provider)),
        Err(error) => return Err(error),
    };
    let outcome = subagent::run(
        AgentRole::Review,
        &prompt,
        &ctx,
        active.as_ref(),
        limits,
        None,
    )?;
    let mut findings = crate::review::parse_findings(&outcome.summary);
    for finding in static_findings {
        if !findings.iter().any(|existing| {
            existing.file == finding.file && existing.description == finding.description
        }) {
            findings.push(finding);
        }
    }
    let decision = crate::review::gate(policy, &findings);
    let mut summary = decision.summary.clone();
    if !findings.is_empty() {
        summary.push_str(&format!(
            "\nfindings: {}",
            findings
                .iter()
                .map(|finding| format!(
                    "{} {}({}){}",
                    finding.severity.as_str(),
                    finding.file,
                    finding.category.as_str(),
                    finding
                        .line
                        .map(|line| format!(":{line}"))
                        .unwrap_or_default()
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok((summary, decision))
}

fn detect_conflicts(
    plan: &Plan,
    changed: &BTreeMap<String, BTreeSet<String>>,
    root: &Path,
) -> Vec<integration::Conflict> {
    let mut conflicts = Vec::new();
    for (path, tasks) in changed {
        if tasks.len() < 2 {
            continue;
        }
        let ids: Vec<&String> = tasks.iter().collect();
        let independent = ids.iter().enumerate().any(|(i, a)| {
            ids.iter()
                .skip(i + 1)
                .any(|b| !plan.is_ancestor_of(a, b) && !plan.is_ancestor_of(b, a))
        });
        if independent {
            conflicts.push(integration::Conflict {
                path: relative_path(root, path),
                tasks: tasks.iter().cloned().collect(),
                reason: "two independent tasks changed the same file".into(),
                resolution:
                    "run a debugging agent on the conflict or merge the tasks by dependency".into(),
            });
        }
    }
    conflicts
}

fn relative_path(root: &Path, path: &str) -> String {
    PathBuf::from(path)
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| path.to_string())
}

fn persist(session: &Arc<Session>, plan: &Plan) {
    session.set_plan(plan.clone());
}

/// Whether worktree isolation can be used in this workspace.
pub fn isolation_available(root: &Path) -> bool {
    WorkspaceManager::new(root, false).available()
}

/// Isolated workspaces that exist on disk for a project.
pub fn workspace_status(root: &Path) -> Vec<workspace::WorkspaceMeta> {
    WorkspaceManager::new(root, false).list()
}

/// Integration status label for a task, for reporting.
pub fn integration_label(status: IntegrationStatus) -> &'static str {
    status.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::plan::{PlanDependency, PlanStep};
    use crate::providers::{ChatRequest, Provider};
    use crate::types::{AssistantTurn, ContentBlock, ModelInfo, StreamEvent};
    use std::sync::Mutex;

    /// Returns a fixed sequence of turns.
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

    fn text_of(message: &crate::types::Message) -> String {
        message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Writes the file the task declared, on the first turn, then reports a
    /// result. Review prompts are answered with configurable findings.
    struct ScopeProvider {
        findings: Option<String>,
        seen: Mutex<Vec<String>>,
    }

    impl ScopeProvider {
        fn new(findings: Option<&str>) -> ScopeProvider {
            ScopeProvider {
                findings: findings.map(str::to_string),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn scope_from(prompt: &str) -> String {
            for line in prompt.lines() {
                if let Some(rest) = line
                    .trim()
                    .strip_prefix("Files you own (stay inside them):")
                {
                    return rest
                        .split(',')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                }
            }
            String::new()
        }
    }

    impl Provider for ScopeProvider {
        fn id(&self) -> &str {
            "scope"
        }
        fn api_base(&self) -> &str {
            "mock://scope"
        }
        fn list_models(&self) -> Result<Vec<ModelInfo>, String> {
            Ok(vec![])
        }
        fn chat(
            &self,
            req: &ChatRequest<'_>,
            _emit: &mut dyn FnMut(StreamEvent),
            _cancel: &std::sync::atomic::AtomicBool,
        ) -> Result<AssistantTurn, String> {
            let first = req.messages.first().map(text_of).unwrap_or_default();
            self.seen.lock().unwrap().push(first.clone());
            if first.starts_with("Review this change") {
                let body = self
                    .findings
                    .clone()
                    .unwrap_or_else(|| "{\"findings\":[]}".to_string());
                return Ok(AssistantTurn {
                    truncated: false,
                    text: body,
                    tool_calls: vec![],
                    usage: Usage::default(),
                });
            }
            let assistant_turns = req
                .messages
                .iter()
                .filter(|message| message.role == crate::types::Role::Assistant)
                .count();
            if assistant_turns == 0 {
                let path = ScopeProvider::scope_from(&first);
                if path.is_empty() {
                    return Ok(AssistantTurn {
                        truncated: false,
                        text: "no file to write".into(),
                        tool_calls: vec![],
                        usage: Usage::default(),
                    });
                }
                return Ok(AssistantTurn {
                    truncated: false,
                    text: String::new(),
                    tool_calls: vec![crate::types::ToolCall::new(
                        "c1",
                        "write",
                        serde_json::json!({ "path": path, "content": "written by the agent\n" }),
                    )],
                    usage: Usage {
                        input_tokens: 10,
                        output_tokens: 5,
                    },
                });
            }
            Ok(AssistantTurn {
                truncated: false,
                text: "implemented the task".into(),
                tool_calls: vec![],
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                },
            })
        }
    }

    /// Always repeats the same read call, which must be detected as a stall.
    struct RepeatProvider;

    impl Provider for RepeatProvider {
        fn id(&self) -> &str {
            "repeat"
        }
        fn api_base(&self) -> &str {
            "mock://repeat"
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
            Ok(AssistantTurn {
                truncated: false,
                text: String::new(),
                tool_calls: vec![crate::types::ToolCall::new(
                    "same",
                    "read",
                    serde_json::json!({ "path": "a.txt" }),
                )],
                usage: Usage::default(),
            })
        }
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("harmus-orch-{tag}-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn setup() -> (std::path::PathBuf, Arc<Session>, Config) {
        let dir = temp_dir("plain");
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

    fn setup_repo() -> (std::path::PathBuf, Arc<Session>, Config) {
        let dir = temp_dir("repo");
        crate::git::git(&dir, &["init", "-q"]).unwrap();
        crate::git::git(&dir, &["config", "user.email", "t@example.com"]).unwrap();
        crate::git::git(&dir, &["config", "user.name", "T"]).unwrap();
        std::fs::write(dir.join("README.md"), "base\n").unwrap();
        std::fs::write(dir.join("a.txt"), "one").unwrap();
        crate::git::git(&dir, &["add", "-A"]).unwrap();
        crate::git::git(&dir, &["commit", "-qm", "base"]).unwrap();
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

    fn isolated_settings() -> OrchestratorSettings {
        OrchestratorSettings {
            allow_writes: true,
            isolation: IsolationMode::Worktree,
            parallel_writes: true,
            max_parallel: 4,
            max_parallel_writes: 4,
            ..OrchestratorSettings::default()
        }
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
        assert_eq!(report.succeeded(), 2, "{}", report.render());
        assert!(plan.is_complete());
        assert!(events
            .iter()
            .any(|event| matches!(event, TaskEvent::Started { .. })));
        assert!(events
            .iter()
            .any(|event| matches!(event, TaskEvent::Finished { .. })));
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
        assert_eq!(report.succeeded(), 1, "{}", report.render());
        assert!(report.failed() >= 1, "{}", report.render());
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
    fn isolated_writes_run_in_parallel_and_integrate() {
        let (dir, session, config) = setup_repo();
        let provider = ScopeProvider::new(None);
        let mut first = step("add one", AgentRole::Coding);
        first.files = vec!["one.txt".into()];
        let mut second = step("add two", AgentRole::Coding);
        second.files = vec!["two.txt".into()];
        let mut plan = Plan::new("add files", vec![first, second]);
        let mut events = Vec::new();
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            isolated_settings(),
            None,
            &mut |event| events.push(event),
        );
        assert_eq!(report.succeeded(), 2, "{}", report.render());
        let integration = report.integration.as_ref().expect("integration report");
        assert_eq!(integration.integrated(), 2, "{}", integration.render());
        assert!(integration.ok(), "{}", integration.render());
        assert_eq!(
            std::fs::read_to_string(dir.join("one.txt")).unwrap(),
            "written by the agent\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("two.txt")).unwrap(),
            "written by the agent\n"
        );
        // Workspaces are cleaned up after a successful integration.
        assert!(report.workspaces.is_empty(), "{:?}", report.workspaces);
        assert!(crate::orchestrator::workspace_status(&dir).is_empty());
        assert!(events
            .iter()
            .any(|event| matches!(event, TaskEvent::Integrated { .. })));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn independent_writes_to_the_same_file_conflict_and_keep_user_state_clean() {
        let (dir, session, config) = setup_repo();
        let provider = ScopeProvider::new(None);
        let mut first = step("write shared", AgentRole::Coding);
        first.files = vec!["shared.txt".into()];
        let mut second = step("write shared again", AgentRole::Coding);
        second.files = vec!["shared.txt".into()];
        let mut plan = Plan::new("conflict", vec![first, second]);
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            isolated_settings(),
            None,
            &mut |_| {},
        );
        let integration = report.integration.as_ref().expect("integration report");
        assert_eq!(integration.integrated(), 1, "{}", integration.render());
        assert_eq!(integration.conflicts.len(), 1, "{}", integration.render());
        assert_eq!(integration.conflicts[0].path, "shared.txt");
        assert!(!report.conflicts.is_empty());
        // The conflicting task is not reported as delivered.
        assert!(report.failed() >= 1, "{}", report.render());
        assert!(dir.join("shared.txt").exists());
        // The failed workspace is kept so the change can be inspected.
        assert_eq!(report.workspaces.len(), 1, "{:?}", report.workspaces);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_write_task_that_produces_no_diff_is_not_completed() {
        // A coding task whose tools were all refused (scope, ignore rules) or
        // that simply wrote nothing leaves an empty workspace. It must not be
        // reported as delivered.
        let (dir, session, config) = setup_repo();
        // The only tool call is refused because the path is out of scope, so
        // the task made a tool call and still produced no change.
        let provider = ScriptedProvider::new(vec![
            AssistantTurn {
                truncated: false,
                text: "writing".into(),
                tool_calls: vec![crate::types::ToolCall::new(
                    "m1",
                    "write",
                    serde_json::json!({ "path": "outside.txt", "content": "x\n" }),
                )],
                usage: Usage::default(),
            },
            AssistantTurn {
                truncated: false,
                text: "all done".into(),
                tool_calls: vec![],
                usage: Usage::default(),
            },
        ]);
        let mut task = step("claim the work is done", AgentRole::Coding);
        task.files = vec!["one.txt".into()];
        let mut plan = Plan::new("no diff", vec![task]);
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            isolated_settings(),
            None,
            &mut |_| {},
        );
        assert_eq!(report.succeeded(), 0, "{}", report.render());
        assert_eq!(report.failed(), 1, "{}", report.render());
        assert!(
            report
                .validation
                .iter()
                .any(|line| line.contains("changed no files")),
            "{:?}",
            report.validation
        );
        assert!(!dir.join("one.txt").exists());
        assert!(!dir.join("outside.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn integration_never_overwrites_uncommitted_user_changes() {
        let (dir, session, config) = setup_repo();
        std::fs::write(dir.join("user.txt"), "user work\n").unwrap();
        let provider = ScopeProvider::new(None);
        let mut task = step("touch the user file", AgentRole::Coding);
        task.files = vec!["user.txt".into()];
        let mut plan = Plan::new("preserve", vec![task]);
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            isolated_settings(),
            None,
            &mut |_| {},
        );
        let integration = report.integration.as_ref().expect("integration report");
        assert_eq!(integration.attention(), 1, "{}", integration.render());
        assert_eq!(
            std::fs::read_to_string(dir.join("user.txt")).unwrap(),
            "user work\n"
        );
        assert!(
            report
                .validation
                .iter()
                .any(|problem| problem.contains("user_change")),
            "{}",
            report.render()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_write_task_without_evidence_is_rejected() {
        let (dir, session, config) = setup_repo();
        let provider = ScopeProvider::new(None);
        let mut task = step("implement and test", AgentRole::Coding);
        task.files = vec!["one.txt".into()];
        task.verification = vec!["cargo test".into()];
        let mut plan = Plan::new("evidence", vec![task]);
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            isolated_settings(),
            None,
            &mut |_| {},
        );
        assert!(
            report
                .validation
                .iter()
                .any(|problem| problem.contains("no evidence")),
            "{}",
            report.render()
        );
        assert!(report.failed() >= 1, "{}", report.render());
        assert!(!dir.join("one.txt").exists());
        assert!(!dir.join("outside.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_review_gate_can_block_integration() {
        let (dir, session, config) = setup_repo();
        let findings = "{\"findings\":[{\"severity\":\"high\",\"category\":\"security\",\"file\":\"one.txt\",\"line\":1,\"description\":\"injects untrusted input\",\"reasoning\":\"the value is concatenated into a query\",\"suggestion\":\"parameterize it\"}]}";
        let provider = ScopeProvider::new(Some(findings));
        let mut task = step("risky change", AgentRole::Coding);
        task.files = vec!["one.txt".into()];
        let mut plan = Plan::new("review gate", vec![task]);
        let mut settings = isolated_settings();
        settings.review_writes = true;
        settings.review_gate = GatePolicy::Blocking;
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            settings,
            None,
            &mut |_| {},
        );
        assert!(
            report
                .validation
                .iter()
                .any(|problem| problem.contains("review gate blocked")),
            "{}",
            report.render()
        );
        assert!(report.failed() >= 1, "{}", report.render());
        assert!(
            !dir.join("one.txt").exists(),
            "blocked work must not be integrated"
        );
        assert!(report.tasks.iter().any(|task| task
            .review
            .as_deref()
            .map(|r| r.contains("blocked"))
            .unwrap_or(false)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_advisory_review_does_not_block() {
        let (dir, session, config) = setup_repo();
        let findings = "{\"findings\":[{\"severity\":\"high\",\"category\":\"security\",\"file\":\"one.txt\",\"description\":\"speculative concern\",\"reasoning\":\"maybe\",\"suggestion\":\"check\"}]}";
        let provider = ScopeProvider::new(Some(findings));
        let mut task = step("change with a finding", AgentRole::Coding);
        task.files = vec!["one.txt".into()];
        let mut plan = Plan::new("advisory", vec![task]);
        let mut settings = isolated_settings();
        settings.review_writes = true;
        settings.review_gate = GatePolicy::Advisory;
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            settings,
            None,
            &mut |_| {},
        );
        assert_eq!(report.succeeded(), 1, "{}", report.render());
        assert!(dir.join("one.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stalled_agent_is_stopped_instead_of_looping() {
        let (dir, session, config) = setup();
        let provider = RepeatProvider;
        let mut plan = Plan::new("stall", vec![step("loop", AgentRole::Research)]);
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            OrchestratorSettings::default(),
            None,
            &mut |_| {},
        );
        assert!(report.failed() >= 1, "{}", report.render());
        assert!(
            report
                .tasks
                .iter()
                .any(|task| task.summary.contains("stalled")),
            "{}",
            report.render()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn explicit_parallel_writes_refuse_to_pretend_without_isolation() {
        let (dir, session, config) = setup();
        let provider = ScopeProvider::new(None);
        let mut task = step("write", AgentRole::Coding);
        task.files = vec!["one.txt".into()];
        let mut plan = Plan::new("no isolation", vec![task]);
        let settings = OrchestratorSettings {
            allow_writes: true,
            isolation: IsolationMode::Worktree,
            ..OrchestratorSettings::default()
        };
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            settings,
            None,
            &mut |_| {},
        );
        assert!(report.failed() >= 1, "{}", report.render());
        assert!(
            report
                .validation
                .iter()
                .any(|problem| problem.contains("workspace isolation is required")),
            "{}",
            report.render()
        );
        assert!(!dir.join("one.txt").exists());
        assert!(!dir.join("outside.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn paused_runs_wait_for_resume() {
        let (dir, session, config) = setup();
        let provider = ScriptedProvider::new(vec![]);
        let mut plan = Plan::new("pause", vec![step("a", AgentRole::Research)]);
        session.pause();
        let session_for_resume = Arc::clone(&session);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            session_for_resume.unpause();
        });
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            OrchestratorSettings::default(),
            None,
            &mut |_| {},
        );
        handle.join().unwrap();
        assert!(report.paused_ms >= 50, "paused {}ms", report.paused_ms);
        assert_eq!(report.succeeded(), 1, "{}", report.render());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn artifacts_are_collected_and_reported() {
        let (dir, session, config) = setup();
        let provider = ScriptedProvider::new(vec![AssistantTurn {
            truncated: false,
            text: "Found it.\n```harmus-artifact\n{\"kind\":\"research\",\"title\":\"plan lives in plan.rs\"}\n```\n".into(),
            tool_calls: vec![],
            usage: Usage::default(),
        }]);
        let mut plan = Plan::new("artifacts", vec![step("research", AgentRole::Research)]);
        let mut events = Vec::new();
        let report = run_plan(
            &session,
            &config,
            &mut plan,
            &provider,
            OrchestratorSettings::default(),
            None,
            &mut |event| events.push(event),
        );
        assert_eq!(report.artifacts.len(), 1, "{}", report.render());
        assert_eq!(
            report.artifacts[0].kind,
            crate::artifacts::ArtifactKind::Research
        );
        assert!(events
            .iter()
            .any(|event| matches!(event, TaskEvent::Artifact { .. })));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
