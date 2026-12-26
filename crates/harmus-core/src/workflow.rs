//! Reusable engineering workflows: multi-step procedures expressed as data.
//!
//! A workflow is a list of steps, each assigned to a specialized agent role,
//! with dependencies and verification requirements. Workflows are not
//! hard-coded into the agent loop: the built-ins are data, and projects can
//! add their own under `.harmus/workflows/*.json`.
//!
//! Running a workflow converts it into the same task graph the orchestrator
//! executes, so dependency handling, budgets, retries, cancellation, and
//! recovery are shared with delegated work. The plan (including the workflow
//! name and each step's status) is persisted in the session transcript, so an
//! interrupted workflow can be inspected and resumed.

use crate::config::Config;
use crate::orchestrator::{self, OrchestrationReport, OrchestratorSettings, TaskEvent};
use crate::plan::{Plan, PlanDependency, PlanStep};
use crate::providers::Provider;
use crate::security::ApprovalRequest;
use crate::session::Session;
use crate::subagent::AgentRole;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One step of a workflow.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStep {
    pub id: String,
    pub title: String,
    /// Agent role (`research`, `planning`, `coding`, `testing`, `review`,
    /// `debugging`).
    pub agent: String,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub verification: Vec<String>,
}

/// A workflow definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Workflow {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub steps: Vec<WorkflowStep>,
    /// Ask before the workflow starts.
    #[serde(default)]
    pub require_approval: bool,
    #[serde(default)]
    pub builtin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl Workflow {
    /// Whether any step modifies files.
    pub fn writes_files(&self) -> bool {
        self.steps.iter().any(|step| {
            AgentRole::parse(&step.agent)
                .map(|role| role.writes_files())
                .unwrap_or(false)
        })
    }

    pub fn summary_line(&self) -> String {
        format!(
            "{:<20} {:<6} {}",
            self.name,
            format!("{} steps", self.steps.len()),
            crate::util::truncate_str(&self.description, 70)
        )
    }

    pub fn render(&self) -> String {
        let mut out = format!("Workflow: {}\n{}\n", self.name, self.description);
        if !self.version.is_empty() {
            out.push_str(&format!("version: {}\n", self.version));
        }
        out.push_str(&format!(
            "writes files: {}\nrequires approval: {}\n\n",
            self.writes_files(),
            self.require_approval
        ));
        for (index, step) in self.steps.iter().enumerate() {
            out.push_str(&format!(
                "  {}. [{}] {} — {}\n",
                index + 1,
                step.agent,
                step.title,
                step.id
            ));
            if !step.depends_on.is_empty() {
                out.push_str(&format!(
                    "     depends on: {}\n",
                    step.depends_on.join(", ")
                ));
            }
            if !step.verification.is_empty() {
                out.push_str(&format!(
                    "     verification: {}\n",
                    step.verification.join(", ")
                ));
            }
        }
        out
    }

    /// Convert the workflow into the task graph the orchestrator runs.
    pub fn to_plan(&self, goal: &str) -> Plan {
        let mut steps = Vec::new();
        let mut dependencies = Vec::new();
        for (index, step) in self.steps.iter().enumerate() {
            let mut plan_step = PlanStep::new(&step.title);
            plan_step.id = step.id.clone();
            plan_step.description = if step.objective.is_empty() {
                step.title.clone()
            } else {
                step.objective.clone()
            };
            plan_step.agent = step.agent.clone();
            plan_step.files = step.files.clone();
            plan_step.verification = step.verification.clone();
            plan_step.priority = 2;
            steps.push(plan_step);
            for dependency in &step.depends_on {
                if let Some(target) = self.steps.iter().position(|s| &s.id == dependency) {
                    dependencies.push(PlanDependency {
                        from: index,
                        to: target,
                    });
                }
            }
        }
        let mut plan = Plan::new(goal, steps);
        plan.dependencies = dependencies;
        plan.workflow = self.name.clone();
        plan
    }
}

/// Validate a workflow definition.
pub fn validate(workflow: &Workflow) -> Vec<String> {
    let mut issues = Vec::new();
    if workflow.name.trim().is_empty() {
        issues.push("workflow has no name".into());
    }
    if workflow.steps.is_empty() {
        issues.push("workflow has no steps".into());
    }
    let mut ids: Vec<&str> = Vec::new();
    for (index, step) in workflow.steps.iter().enumerate() {
        if step.id.trim().is_empty() {
            issues.push(format!("step {} has no id", index + 1));
        } else if ids.contains(&step.id.as_str()) {
            issues.push(format!("duplicate step id `{}`", step.id));
        }
        ids.push(&step.id);
        if step.title.trim().is_empty() {
            issues.push(format!("step {} has no title", index + 1));
        }
        if AgentRole::parse(&step.agent).is_none() {
            issues.push(format!(
                "step {} has unknown agent `{}` (research, planning, coding, testing, review, debugging)",
                index + 1,
                step.agent
            ));
        }
    }
    for step in &workflow.steps {
        for dependency in &step.depends_on {
            if !ids.contains(&dependency.as_str()) {
                issues.push(format!(
                    "step `{}` depends on unknown step `{dependency}`",
                    step.id
                ));
            }
            if dependency == &step.id {
                issues.push(format!("step `{}` depends on itself", step.id));
            }
        }
    }
    issues
}

/// The built-in workflows.
pub fn builtins() -> Vec<Workflow> {
    vec![
        feature_development(),
        bug_investigation(),
        refactoring(),
        code_review(),
        test_generation(),
        documentation(),
    ]
}

fn step(
    id: &str,
    title: &str,
    agent: AgentRole,
    objective: &str,
    depends_on: &[&str],
    verification: &[&str],
) -> WorkflowStep {
    WorkflowStep {
        id: id.into(),
        title: title.into(),
        agent: agent.as_str().into(),
        objective: objective.into(),
        depends_on: depends_on.iter().map(|s| s.to_string()).collect(),
        files: Vec::new(),
        verification: verification.iter().map(|s| s.to_string()).collect(),
    }
}

fn workflow(name: &str, description: &str, steps: Vec<WorkflowStep>) -> Workflow {
    Workflow {
        name: name.into(),
        description: description.into(),
        version: "1.0.0".into(),
        steps,
        require_approval: true,
        builtin: true,
        source: None,
    }
}

fn feature_development() -> Workflow {
    workflow(
        "feature-development",
        "Research, plan, implement, test, review, and report a feature",
        vec![
            step(
                "research",
                "Research the codebase",
                AgentRole::Research,
                "Find the modules, entry points, and existing patterns the feature must fit into. Report file paths and line numbers.",
                &[],
                &[],
            ),
            step(
                "plan",
                "Write the implementation plan",
                AgentRole::Planning,
                "Turn the research into ordered steps with affected files and the checks that must pass.",
                &["research"],
                &[],
            ),
            step(
                "implement",
                "Implement the change",
                AgentRole::Coding,
                "Apply the plan. Keep the change minimal and consistent with the surrounding code.",
                &["plan"],
                &["build"],
            ),
            step(
                "test",
                "Add and run tests",
                AgentRole::Testing,
                "Add tests for the new behavior and run the project's test command.",
                &["implement"],
                &["tests"],
            ),
            step(
                "review",
                "Review the change",
                AgentRole::Review,
                "Independently review the diff for defects, regressions, and missing tests.",
                &["test"],
                &[],
            ),
            step(
                "report",
                "Report the result",
                AgentRole::Research,
                "Summarize what changed, which checks passed, and what remains open. Do not claim unverified success.",
                &["review"],
                &[],
            ),
        ],
    )
}

fn bug_investigation() -> Workflow {
    workflow(
        "bug-investigation",
        "Reproduce, investigate, fix, and regression-test a bug",
        vec![
            step(
                "reproduce",
                "Reproduce the failure",
                AgentRole::Debugging,
                "Find or write the smallest reproduction and record the exact command and output.",
                &[],
                &[],
            ),
            step(
                "investigate",
                "Investigate the root cause",
                AgentRole::Research,
                "Trace the failing behavior to its cause. Report the files and lines involved.",
                &["reproduce"],
                &[],
            ),
            step(
                "fix",
                "Apply the fix",
                AgentRole::Coding,
                "Make the smallest corrective change that addresses the root cause.",
                &["investigate"],
                &["build"],
            ),
            step(
                "regression",
                "Add a regression test",
                AgentRole::Testing,
                "Add a test that fails without the fix and passes with it, then run the suite.",
                &["fix"],
                &["tests"],
            ),
            step(
                "review",
                "Review the fix",
                AgentRole::Review,
                "Check the fix for regressions, edge cases, and missing tests.",
                &["regression"],
                &[],
            ),
        ],
    )
}

fn refactoring() -> Workflow {
    workflow(
        "refactoring",
        "Analyze, plan, refactor, and verify without changing behavior",
        vec![
            step(
                "analyze",
                "Analyze the current architecture",
                AgentRole::Research,
                "Map the components involved, their callers, and the tests that cover them.",
                &[],
                &[],
            ),
            step(
                "plan",
                "Plan the refactor",
                AgentRole::Planning,
                "List the affected components and the order of changes that keeps behavior stable.",
                &["analyze"],
                &[],
            ),
            step(
                "refactor",
                "Apply the refactor",
                AgentRole::Coding,
                "Make the planned changes without altering behavior.",
                &["plan"],
                &["build"],
            ),
            step(
                "test",
                "Verify behavior is unchanged",
                AgentRole::Testing,
                "Run the existing tests and add coverage for the refactored paths where it is missing.",
                &["refactor"],
                &["tests"],
            ),
            step(
                "review",
                "Review the refactor",
                AgentRole::Review,
                "Compare behavior before and after; report anything that changed unintentionally.",
                &["test"],
                &[],
            ),
        ],
    )
}

fn code_review() -> Workflow {
    workflow(
        "code-review",
        "Inspect changes, find defects, check security, and report prioritized findings",
        vec![
            step(
                "inspect",
                "Inspect the changes",
                AgentRole::Research,
                "Read the working-tree diff and the surrounding code. Report the changed surface.",
                &[],
                &[],
            ),
            step(
                "defects",
                "Find defects",
                AgentRole::Review,
                "Look for correctness bugs, regressions, and missing tests. Cite file and line.",
                &["inspect"],
                &[],
            ),
            step(
                "security",
                "Check security",
                AgentRole::Review,
                "Look for injection, unsafe input handling, secret exposure, and unsafe defaults.",
                &["inspect"],
                &[],
            ),
            step(
                "report",
                "Produce prioritized findings",
                AgentRole::Review,
                "Merge the findings into one prioritized list with severity, location, reasoning, and a suggested fix.",
                &["defects", "security"],
                &[],
            ),
        ],
    )
}

fn test_generation() -> Workflow {
    workflow(
        "test-generation",
        "Find coverage gaps, generate tests, run them, and report",
        vec![
            step(
                "inspect",
                "Inspect the source",
                AgentRole::Research,
                "Identify the public behavior and the existing tests that cover it.",
                &[],
                &[],
            ),
            step(
                "gaps",
                "Identify coverage gaps",
                AgentRole::Testing,
                "List the behaviors without tests, ordered by risk.",
                &["inspect"],
                &[],
            ),
            step(
                "generate",
                "Generate tests",
                AgentRole::Testing,
                "Add tests for the highest-risk gaps, following the project's test patterns.",
                &["gaps"],
                &[],
            ),
            step(
                "run",
                "Run the tests",
                AgentRole::Testing,
                "Run the test command and report the exact result.",
                &["generate"],
                &["tests"],
            ),
            step(
                "report",
                "Report remaining gaps",
                AgentRole::Review,
                "Summarize what is now covered and what still is not.",
                &["run"],
                &[],
            ),
        ],
    )
}

fn documentation() -> Workflow {
    workflow(
        "documentation",
        "Inspect implementation, find undocumented behavior, write docs, and validate them",
        vec![
            step(
                "inspect",
                "Inspect the implementation",
                AgentRole::Research,
                "Find the behavior that users or developers need documented, with file references.",
                &[],
                &[],
            ),
            step(
                "plan",
                "Plan the documentation",
                AgentRole::Planning,
                "Decide which documents change and what each must say. Do not invent behavior.",
                &["inspect"],
                &[],
            ),
            step(
                "write",
                "Write the documentation",
                AgentRole::Coding,
                "Update the documentation to match the implementation exactly.",
                &["plan"],
                &[],
            ),
            step(
                "validate",
                "Validate the documentation",
                AgentRole::Review,
                "Check every documented claim against the code. Report anything unsupported.",
                &["write"],
                &[],
            ),
        ],
    )
}

/// Discover built-in and project workflows. A project workflow with the same
/// name replaces the built-in.
pub fn discover(root: &Path) -> Vec<Workflow> {
    let mut workflows = builtins();
    for dir in [
        root.join(crate::AGENT_DIR).join("workflows"),
        crate::util::global_agent_dir().join("workflows"),
    ] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect();
        paths.sort();
        for path in paths {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(mut workflow) = serde_json::from_str::<Workflow>(&text) else {
                continue;
            };
            workflow.builtin = false;
            workflow.source = Some(path.to_string_lossy().to_string());
            if workflow.version.is_empty() {
                workflow.version = "1.0.0".into();
            }
            workflows.retain(|existing| existing.name != workflow.name);
            workflows.push(workflow);
        }
    }
    workflows.sort_by(|a, b| a.name.cmp(&b.name));
    workflows
}

/// Find a workflow by name.
pub fn find(root: &Path, name: &str) -> Option<Workflow> {
    discover(root)
        .into_iter()
        .find(|workflow| workflow.name == name.trim())
}

/// Run a workflow against a goal.
///
/// `approved` records whether the user approved the workflow's approval gate;
/// a workflow that requires approval refuses to start without it.
#[allow(clippy::too_many_arguments)]
pub fn run(
    session: &Arc<Session>,
    config: &Config,
    workflow: &Workflow,
    goal: &str,
    provider: &dyn Provider,
    approved: bool,
    approve: Option<&(dyn Fn(&ApprovalRequest) -> bool + '_)>,
    emit: &mut (dyn FnMut(TaskEvent) + '_),
) -> Result<OrchestrationReport, String> {
    if goal.trim().is_empty() {
        return Err("workflow: the goal must not be empty".into());
    }
    if !config.workflows.enabled {
        return Err(
            "workflow: workflows are disabled (set workflows.enabled to enable them)".into(),
        );
    }
    let issues = validate(workflow);
    if !issues.is_empty() {
        return Err(format!(
            "workflow `{}` is invalid: {}",
            workflow.name,
            issues.join("; ")
        ));
    }
    let needs_writes = workflow.writes_files();
    if needs_writes && !config.subagents.allow_implementation {
        return Err(format!(
            "workflow `{}` changes files, so it needs subagents.allowImplementation = true (and subagents.enabled = true)",
            workflow.name
        ));
    }
    if (workflow.require_approval || config.workflows.require_approval) && !approved {
        return Err(format!(
            "workflow `{}` needs approval before it starts; re-run with --yes to approve",
            workflow.name
        ));
    }

    let mut plan = workflow.to_plan(goal);
    plan.ensure_ids();
    session.set_plan(plan.clone());

    let settings = OrchestratorSettings {
        allow_writes: config.subagents.allow_implementation,
        review_writes: !matches!(config.review_gate, crate::review::GatePolicy::Off),
        max_tasks: workflow.steps.len().max(1),
        ..OrchestratorSettings::from_config(config)
    };
    Ok(orchestrator::run_plan(
        session, config, &mut plan, provider, settings, approve, emit,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::providers::{ChatRequest, Provider};
    use crate::types::{AssistantTurn, ModelInfo, StreamEvent, Usage};
    use std::sync::Mutex;

    struct ScriptedProvider {
        turns: Mutex<Vec<AssistantTurn>>,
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
        let dir = std::env::temp_dir().join(format!("harmus-wf-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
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

    #[test]
    fn builtins_are_valid() {
        for workflow in builtins() {
            assert!(
                validate(&workflow).is_empty(),
                "{}: {:?}",
                workflow.name,
                validate(&workflow)
            );
        }
        assert!(builtins().iter().any(|w| w.name == "feature-development"));
        assert!(builtins().iter().any(|w| w.name == "code-review"));
    }

    #[test]
    fn converts_to_a_dependency_aware_plan() {
        let workflow = find(&std::env::temp_dir(), "feature-development").unwrap();
        let plan = workflow.to_plan("add a flag");
        assert_eq!(plan.workflow, "feature-development");
        assert_eq!(plan.steps.len(), workflow.steps.len());
        assert!(plan
            .dependencies
            .iter()
            .any(|dep| dep.from == 1 && dep.to == 0));
        assert_eq!(plan.steps[0].agent, "research");
    }

    #[test]
    fn project_workflows_override_builtins() {
        let root = std::env::temp_dir().join(format!("harmus-wf-{}", crate::util::short_id()));
        std::fs::create_dir_all(root.join(".harmus/workflows")).unwrap();
        std::fs::write(
            root.join(".harmus/workflows/custom.json"),
            r#"{
                "name": "custom",
                "description": "custom flow",
                "steps": [
                    {"id": "a", "title": "look", "agent": "research"},
                    {"id": "b", "title": "check", "agent": "review", "dependsOn": ["a"]}
                ]
            }"#,
        )
        .unwrap();
        let workflows = discover(&root);
        let custom = workflows.iter().find(|w| w.name == "custom").unwrap();
        assert!(!custom.builtin);
        assert_eq!(custom.steps.len(), 2);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn invalid_workflow_is_rejected() {
        let workflow = Workflow {
            name: "bad".into(),
            description: "bad".into(),
            version: String::new(),
            steps: vec![WorkflowStep {
                id: "a".into(),
                title: "step".into(),
                agent: "wizard".into(),
                objective: String::new(),
                depends_on: vec!["missing".into()],
                files: vec![],
                verification: vec![],
            }],
            require_approval: false,
            builtin: false,
            source: None,
        };
        let issues = validate(&workflow);
        assert!(issues.iter().any(|i| i.contains("unknown agent")));
        assert!(issues.iter().any(|i| i.contains("unknown step")));
    }

    #[test]
    fn read_only_workflow_runs() {
        let (dir, session, config) = setup();
        let provider = ScriptedProvider {
            turns: Mutex::new(vec![]),
        };
        let workflow = find(&dir, "code-review").unwrap();
        let report = run(
            &session,
            &config,
            &workflow,
            "review the change",
            &provider,
            true,
            None,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(report.succeeded(), workflow.steps.len(), "{report:?}");
        assert_eq!(session.plan().unwrap().workflow, "code-review");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn approval_is_required() {
        let (dir, session, config) = setup();
        let provider = ScriptedProvider {
            turns: Mutex::new(vec![]),
        };
        let workflow = find(&dir, "code-review").unwrap();
        let error = run(
            &session,
            &config,
            &workflow,
            "review",
            &provider,
            false,
            None,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(error.contains("needs approval"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_workflow_requires_opt_in() {
        let (dir, session, config) = setup();
        let provider = ScriptedProvider {
            turns: Mutex::new(vec![]),
        };
        let workflow = find(&dir, "feature-development").unwrap();
        let error = run(
            &session,
            &config,
            &workflow,
            "add a flag",
            &provider,
            true,
            None,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(error.contains("allowImplementation"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
