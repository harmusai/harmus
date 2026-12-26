//! Planning mode: structured task plans the agent creates before acting,
//! tracks during execution, and revises when the work changes.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Status of one plan step (task).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    /// Known but not started; may still be waiting on a dependency.
    Pending,
    /// Dependencies are satisfied and the step can start now.
    Ready,
    InProgress,
    /// A dependency did not complete, so this step cannot start.
    Blocked,
    /// Waiting for the user to approve an action the step needs.
    AwaitingApproval,
    Completed,
    Failed,
    Cancelled,
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            StepStatus::Pending => "pending",
            StepStatus::Ready => "ready",
            StepStatus::InProgress => "in_progress",
            StepStatus::Blocked => "blocked",
            StepStatus::AwaitingApproval => "awaiting_approval",
            StepStatus::Completed => "completed",
            StepStatus::Failed => "failed",
            StepStatus::Cancelled => "cancelled",
        }
    }

    pub fn checkbox(self) -> &'static str {
        match self {
            StepStatus::Pending | StepStatus::Ready => "[ ]",
            StepStatus::InProgress => "[~]",
            StepStatus::Blocked => "[–]",
            StepStatus::AwaitingApproval => "[?]",
            StepStatus::Completed => "[x]",
            StepStatus::Failed => "[!]",
            StepStatus::Cancelled => "[-]",
        }
    }

    /// Whether no further work will happen for this step.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            StepStatus::Completed | StepStatus::Failed | StepStatus::Cancelled
        )
    }

    /// Whether the step is occupying an agent right now.
    pub fn is_active(self) -> bool {
        matches!(self, StepStatus::InProgress | StepStatus::AwaitingApproval)
    }

    pub fn parse(raw: &str) -> Option<StepStatus> {
        match raw.trim().to_lowercase().replace('-', "_").as_str() {
            "pending" | "todo" | "not_started" => Some(StepStatus::Pending),
            "ready" | "runnable" => Some(StepStatus::Ready),
            "in_progress" | "active" | "running" | "doing" => Some(StepStatus::InProgress),
            "blocked" | "waiting" => Some(StepStatus::Blocked),
            "awaiting_approval" | "approval" | "needs_approval" => {
                Some(StepStatus::AwaitingApproval)
            }
            "completed" | "complete" | "done" | "finished" => Some(StepStatus::Completed),
            "failed" | "error" => Some(StepStatus::Failed),
            "cancelled" | "canceled" | "aborted" => Some(StepStatus::Cancelled),
            _ => None,
        }
    }
}

fn default_status() -> StepStatus {
    StepStatus::Pending
}

fn default_priority() -> u8 {
    2
}

fn default_max_attempts() -> u32 {
    2
}

fn is_default_priority(value: &u8) -> bool {
    *value == default_priority()
}

fn is_default_max_attempts(value: &u32) -> bool {
    *value == default_max_attempts()
}

/// One step of a plan: a task in the execution graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub title: String,
    #[serde(default = "default_status")]
    pub status: StepStatus,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// Stable task id (`t1`, `t2`, …). Assigned on demand.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// Longer description of what the step must accomplish.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// 1 (highest) to 3 (lowest). Drives scheduling order among ready steps.
    #[serde(
        default = "default_priority",
        skip_serializing_if = "is_default_priority"
    )]
    pub priority: u8,
    /// Subagent role assigned to the step, when orchestrated.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent: String,
    /// Files the step is expected to touch, for conflict detection.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// Checks that must pass before the step counts as complete.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verification: Vec<String>,
    /// Short result summary recorded when the step ends.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempts: u32,
    #[serde(
        default = "default_max_attempts",
        skip_serializing_if = "is_default_max_attempts"
    )]
    pub max_attempts: u32,
    /// Wall-clock budget for this task in seconds, when the plan set one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl Default for PlanStep {
    fn default() -> Self {
        PlanStep {
            title: String::new(),
            status: StepStatus::Pending,
            note: String::new(),
            id: String::new(),
            description: String::new(),
            priority: default_priority(),
            agent: String::new(),
            files: Vec::new(),
            verification: Vec::new(),
            result: String::new(),
            attempts: 0,
            max_attempts: default_max_attempts(),
            deadline_secs: None,
            started_at: None,
            ended_at: None,
        }
    }
}

impl PlanStep {
    pub fn new(title: impl Into<String>) -> PlanStep {
        PlanStep {
            title: title.into(),
            ..PlanStep::default()
        }
    }
}

/// A dependency between plan steps: `from` depends on `to` (both zero-based).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanDependency {
    pub from: usize,
    pub to: usize,
}

/// A task plan for one user request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub goal: String,
    pub steps: Vec<PlanStep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<PlanDependency>,
    pub updated_at: String,
    /// Workflow this plan came from, when it was generated by one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workflow: String,
}

impl Plan {
    pub fn new(goal: impl Into<String>, steps: Vec<PlanStep>) -> Plan {
        let mut plan = Plan {
            goal: goal.into(),
            steps,
            dependencies: Vec::new(),
            updated_at: crate::util::timestamp_iso(),
            workflow: String::new(),
        };
        plan.ensure_ids();
        plan
    }

    /// Whether a step is blocked: not started, with an unmet dependency.
    pub fn is_blocked(&self, index: usize) -> bool {
        if !matches!(
            self.steps.get(index).map(|s| s.status),
            Some(StepStatus::Pending) | Some(StepStatus::Ready) | Some(StepStatus::Blocked)
        ) {
            return false;
        }
        if self.steps.get(index).map(|s| s.status) == Some(StepStatus::Blocked) {
            return true;
        }
        self.dependencies
            .iter()
            .filter(|dep| dep.from == index)
            .any(|dep| {
                self.steps
                    .get(dep.to)
                    .map(|step| step.status != StepStatus::Completed)
                    .unwrap_or(true)
            })
    }

    /// Whether a step can start now: pending, dependencies completed, and not
    /// explicitly cancelled or awaiting approval.
    pub fn is_ready(&self, index: usize) -> bool {
        matches!(
            self.steps.get(index).map(|s| s.status),
            Some(StepStatus::Pending) | Some(StepStatus::Ready)
        ) && !self.is_blocked(index)
    }

    /// The effective status: `blocked` is derived from dependencies unless the
    /// step was explicitly marked blocked.
    pub fn effective_status(&self, index: usize) -> StepStatus {
        let Some(step) = self.steps.get(index) else {
            return StepStatus::Pending;
        };
        if self.is_blocked(index) {
            return StepStatus::Blocked;
        }
        if step.status == StepStatus::Pending && self.is_ready(index) {
            return StepStatus::Ready;
        }
        step.status
    }

    /// Indices of blocked steps.
    pub fn blocked_steps(&self) -> Vec<usize> {
        (0..self.steps.len())
            .filter(|index| self.is_blocked(*index))
            .collect()
    }

    pub fn blocked_count(&self) -> usize {
        self.blocked_steps().len()
    }

    /// Ready steps in scheduling order: highest priority first, then plan
    /// order. `None` when nothing can start.
    pub fn next_step(&self) -> Option<usize> {
        self.steps
            .iter()
            .position(|s| s.status == StepStatus::InProgress)
            .or_else(|| {
                self.steps
                    .iter()
                    .position(|s| s.status == StepStatus::AwaitingApproval)
            })
            .or_else(|| self.next_ready())
    }

    /// The highest-priority step that can start now.
    pub fn next_ready(&self) -> Option<usize> {
        let mut best: Option<(u8, usize)> = None;
        for index in 0..self.steps.len() {
            if !self.is_ready(index) {
                continue;
            }
            let priority = self.steps[index].priority.clamp(1, 3);
            if best.map(|(p, _)| priority < p).unwrap_or(true) {
                best = Some((priority, index));
            }
        }
        best.map(|(_, index)| index)
    }

    /// Every step that can start now, in scheduling order.
    pub fn ready_steps(&self) -> Vec<usize> {
        let mut ready: Vec<usize> = (0..self.steps.len())
            .filter(|index| self.is_ready(*index))
            .collect();
        ready.sort_by_key(|index| (self.steps[*index].priority.clamp(1, 3), *index));
        ready
    }

    /// Assign stable ids to steps that do not have one yet.
    pub fn ensure_ids(&mut self) {
        for (index, step) in self.steps.iter_mut().enumerate() {
            if step.id.trim().is_empty() {
                step.id = format!("t{}", index + 1);
            }
        }
    }

    /// The step with the given id, `t<n>` alias, or 1-based position.
    pub fn find_task(&self, id: &str) -> Option<usize> {
        let id = id.trim();
        if let Some(index) = self.steps.iter().position(|step| step.id == id) {
            return Some(index);
        }
        if let Some(rest) = id.strip_prefix('t') {
            if let Ok(n) = rest.parse::<usize>() {
                if n >= 1 && n <= self.steps.len() {
                    return Some(n - 1);
                }
            }
        }
        None
    }

    /// Mark a step as running under `agent` and count the attempt.
    pub fn start(&mut self, index: usize, agent: &str) -> Result<(), String> {
        let Some(step) = self.steps.get_mut(index) else {
            return Err(format!("task {index} does not exist"));
        };
        if step.status == StepStatus::Cancelled {
            return Err(format!("task {} was cancelled", step.id));
        }
        step.status = StepStatus::InProgress;
        step.attempts += 1;
        if !agent.is_empty() {
            step.agent = agent.to_string();
        }
        step.started_at = Some(crate::util::timestamp_iso());
        step.ended_at = None;
        self.touch();
        Ok(())
    }

    pub fn complete(&mut self, index: usize, result: &str) -> Result<(), String> {
        let Some(step) = self.steps.get_mut(index) else {
            return Err(format!("task {index} does not exist"));
        };
        step.status = StepStatus::Completed;
        step.result = result.to_string();
        step.ended_at = Some(crate::util::timestamp_iso());
        self.touch();
        Ok(())
    }

    /// Record a failure. A step with attempts left returns to `pending` so the
    /// orchestrator can retry it; otherwise it becomes `failed`.
    pub fn fail(&mut self, index: usize, result: &str) -> Result<bool, String> {
        let Some(step) = self.steps.get_mut(index) else {
            return Err(format!("task {index} does not exist"));
        };
        step.result = result.to_string();
        step.ended_at = Some(crate::util::timestamp_iso());
        let retry = step.attempts < step.max_attempts;
        step.status = if retry {
            StepStatus::Pending
        } else {
            StepStatus::Failed
        };
        if retry {
            step.note = format!("attempt {} failed; retrying", step.attempts);
        }
        self.touch();
        Ok(retry)
    }

    pub fn cancel(&mut self, index: usize) -> Result<(), String> {
        let Some(step) = self.steps.get_mut(index) else {
            return Err(format!("task {index} does not exist"));
        };
        if step.status == StepStatus::Completed {
            return Err(format!("task {} already completed", step.id));
        }
        step.status = StepStatus::Cancelled;
        step.ended_at = Some(crate::util::timestamp_iso());
        self.touch();
        Ok(())
    }

    /// Reset a step so it runs again. An explicit user retry grants one more
    /// attempt even when the retry budget is exhausted.
    pub fn retry(&mut self, index: usize) -> Result<(), String> {
        let Some(step) = self.steps.get_mut(index) else {
            return Err(format!("task {index} does not exist"));
        };
        if step.status == StepStatus::InProgress {
            return Err(format!("task {} is running", step.id));
        }
        if step.attempts >= step.max_attempts {
            step.max_attempts = step.attempts + 1;
        }
        step.status = StepStatus::Pending;
        step.note = "retry requested".into();
        step.ended_at = None;
        self.touch();
        Ok(())
    }

    /// Cancel every unfinished step.
    pub fn cancel_all(&mut self) {
        for step in self.steps.iter_mut() {
            if !step.status.is_terminal() {
                step.status = StepStatus::Cancelled;
                step.ended_at = Some(crate::util::timestamp_iso());
            }
        }
        self.touch();
    }

    /// Steps that can never run because a dependency failed or was cancelled.
    /// They are isolated from the failure rather than marked failed.
    pub fn isolate_failures(&mut self) -> Vec<usize> {
        let mut isolated = Vec::new();
        loop {
            let mut changed = false;
            for index in 0..self.steps.len() {
                if !matches!(
                    self.steps[index].status,
                    StepStatus::Pending | StepStatus::Ready
                ) {
                    continue;
                }
                let blocked_by_terminal_failure = self
                    .dependencies
                    .iter()
                    .filter(|dep| dep.from == index)
                    .any(|dep| {
                        self.steps
                            .get(dep.to)
                            .map(|s| s.status)
                            .is_some_and(|status| {
                                status == StepStatus::Failed || status == StepStatus::Cancelled
                            })
                    });
                if blocked_by_terminal_failure {
                    self.steps[index].status = StepStatus::Blocked;
                    isolated.push(index);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        if !isolated.is_empty() {
            self.touch();
        }
        isolated
    }

    /// Recover a plan loaded after an interrupted run. Steps that were running
    /// or waiting for approval go back to `pending` with a note, so they are
    /// retried once and never left silently active. Returns the number of
    /// steps that were interrupted.
    pub fn recover_after_restart(&mut self) -> usize {
        let mut recovered = 0;
        for step in self.steps.iter_mut() {
            if !step.status.is_active() {
                continue;
            }
            let previous = step.status;
            step.status = StepStatus::Pending;
            step.note = format!(
                "interrupted while {}; state restored after restart",
                previous.as_str()
            );
            step.ended_at = None;
            recovered += 1;
        }
        if recovered > 0 {
            self.touch();
        }
        recovered
    }

    fn touch(&mut self) {
        self.updated_at = crate::util::timestamp_iso();
    }

    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let mut done = 0;
        let mut active = 0;
        let mut failed = 0;
        let mut pending = 0;
        for step in &self.steps {
            match step.status {
                StepStatus::Completed => done += 1,
                StepStatus::InProgress | StepStatus::AwaitingApproval => active += 1,
                StepStatus::Failed | StepStatus::Cancelled => failed += 1,
                StepStatus::Pending | StepStatus::Ready | StepStatus::Blocked => pending += 1,
            }
        }
        (done, active, failed, pending)
    }

    pub fn is_complete(&self) -> bool {
        !self.steps.is_empty() && self.steps.iter().all(|s| s.status == StepStatus::Completed)
    }

    pub fn has_failures(&self) -> bool {
        self.steps
            .iter()
            .any(|s| matches!(s.status, StepStatus::Failed | StepStatus::Cancelled))
    }

    /// One-line progress summary for status bars.
    pub fn summary_line(&self) -> String {
        let (done, active, failed, pending) = self.counts();
        let cancelled = self
            .steps
            .iter()
            .filter(|step| step.status == StepStatus::Cancelled)
            .count();
        let failed = failed.saturating_sub(cancelled);
        let mut parts = vec![format!("{done}/{} done", self.steps.len())];
        if active > 0 {
            parts.push(format!("{active} running"));
        }
        if failed > 0 {
            parts.push(format!("{failed} failed"));
        }
        if cancelled > 0 {
            parts.push(format!("{cancelled} cancelled"));
        }
        if pending > 0 {
            parts.push(format!("{pending} pending"));
        }
        let ready = self.ready_steps().len();
        if ready > 0 {
            parts.push(format!("{ready} ready"));
        }
        let blocked = self.blocked_count();
        if blocked > 0 {
            parts.push(format!("{blocked} blocked"));
        }
        parts.join(", ")
    }

    /// Multi-line rendering for the model and the user.
    pub fn render(&self) -> String {
        let mut out = format!("Plan: {}\n", self.goal);
        for (i, step) in self.steps.iter().enumerate() {
            let status = self.effective_status(i);
            let blocked = status == StepStatus::Blocked;
            let checkbox = status.checkbox();
            let default_id = format!("t{}", i + 1);
            let id = if step.id.is_empty() || step.id == default_id {
                String::new()
            } else {
                format!("{} ", step.id)
            };
            out.push_str(&format!("  {} {}{}. {}", checkbox, id, i + 1, step.title));
            if !step.agent.is_empty() {
                out.push_str(&format!(" [{}]", step.agent));
            }
            if !step.note.is_empty() {
                out.push_str(&format!(" — {}", step.note));
            }
            if step.status == StepStatus::InProgress {
                out.push_str(" (in progress)");
            }
            if status == StepStatus::Ready {
                out.push_str(" (ready)");
            }
            if !step.files.is_empty() {
                out.push_str(&format!(" — files: {}", step.files.join(", ")));
            }
            if blocked {
                let deps = self
                    .dependencies
                    .iter()
                    .filter(|d| d.from == i)
                    .map(|d| (d.to + 1).to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                out.push_str(&format!(" (blocked by step {deps})"));
            }
            out.push('\n');
        }
        if let Some(next) = self.next_step() {
            out.push_str(&format!("Next: {}. {}\n", next + 1, self.steps[next].title));
        }
        out.push_str(&format!("Progress: {}", self.summary_line()));
        out
    }

    // ---- dynamic task-graph operations -------------------------------------

    /// Whether `ancestor` is a transitive dependency of `descendant`.
    /// Unknown ids are not ancestors of anything.
    pub fn is_ancestor_of(&self, ancestor: &str, descendant: &str) -> bool {
        let (Some(ancestor), Some(descendant)) =
            (self.find_task(ancestor), self.find_task(descendant))
        else {
            return false;
        };
        let mut stack = vec![descendant];
        let mut seen = std::collections::BTreeSet::new();
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            for dep in self.dependencies.iter().filter(|dep| dep.from == node) {
                if dep.to == ancestor {
                    return true;
                }
                stack.push(dep.to);
            }
        }
        false
    }

    /// A dependency-safe order: every task appears after its dependencies,
    /// ties broken by priority then plan order. Tasks in a cycle are appended
    /// in plan order (validation reports them separately).
    pub fn execution_order(&self) -> Vec<usize> {
        let mut done: Vec<usize> = Vec::new();
        let mut remaining: Vec<usize> = (0..self.steps.len()).collect();
        while !remaining.is_empty() {
            let mut candidates: Vec<usize> = remaining
                .iter()
                .copied()
                .filter(|index| {
                    self.dependencies
                        .iter()
                        .filter(|dep| dep.from == *index)
                        .all(|dep| done.contains(&dep.to))
                })
                .collect();
            if candidates.is_empty() {
                // Cycle: keep going in plan order so the caller still gets a
                // deterministic order; `validate` reports the cycle.
                candidates = remaining.clone();
            }
            candidates.sort_by_key(|index| (self.steps[*index].priority.clamp(1, 3), *index));
            let next = candidates[0];
            done.push(next);
            remaining.retain(|index| *index != next);
        }
        done
    }

    /// Every structural problem in the graph, not just the first.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut problems = Vec::new();
        if self.steps.is_empty() {
            problems.push("the plan has no steps".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for step in &self.steps {
            if step.id.trim().is_empty() {
                problems.push(format!("step `{}` has no id", step.title));
            } else if !seen.insert(step.id.clone()) {
                problems.push(format!("duplicate step id `{}`", step.id));
            }
            if step.title.trim().is_empty() {
                problems.push(format!("step `{}` has no title", step.id));
            }
        }
        for dep in &self.dependencies {
            if dep.from >= self.steps.len() || dep.to >= self.steps.len() {
                problems.push(format!(
                    "dependency {} -> {} refers to a missing step",
                    dep.from, dep.to
                ));
                continue;
            }
            if dep.from == dep.to {
                problems.push(format!(
                    "step `{}` depends on itself",
                    self.steps[dep.from].id
                ));
            }
        }
        if validate_dependencies(self.steps.len(), &self.dependencies).is_err() {
            problems.push("dependency cycle detected".into());
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    }

    /// The next free `t<n>` id.
    fn next_id(&self) -> String {
        let mut n = self.steps.len() + 1;
        loop {
            let candidate = format!("t{n}");
            if !self.steps.iter().any(|step| step.id == candidate) {
                return candidate;
            }
            n += 1;
        }
    }

    /// Add a task without replacing the graph. Dependencies may be ids or
    /// 1-based positions; a cycle or an unknown reference is rejected and the
    /// plan is left untouched.
    pub fn add_step(
        &mut self,
        mut step: PlanStep,
        depends_on: &[String],
    ) -> Result<String, String> {
        if step.title.trim().is_empty() {
            return Err("the task needs a title".into());
        }
        step.title = step.title.trim().to_string();
        if step.id.trim().is_empty() {
            step.id = self.next_id();
        }
        if self.steps.iter().any(|existing| existing.id == step.id) {
            return Err(format!("a task with id `{}` already exists", step.id));
        }
        let mut resolved = Vec::new();
        for reference in depends_on {
            let Some(index) = self.find_task(reference) else {
                return Err(format!(
                    "unknown dependency `{reference}`; known tasks: {}",
                    self.steps
                        .iter()
                        .map(|step| step.id.clone())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            };
            resolved.push(index);
        }
        let index = self.steps.len();
        let mut dependencies = self.dependencies.clone();
        for dep in resolved {
            dependencies.push(PlanDependency {
                from: index,
                to: dep,
            });
        }
        validate_dependencies(index + 1, &dependencies)?;
        self.steps.push(step.clone());
        self.dependencies = dependencies;
        self.touch();
        Ok(step.id)
    }

    /// Remove a task. Refuses while other tasks depend on it, so the graph
    /// never gains a dangling reference; the caller must re-target first.
    pub fn remove_step(&mut self, id: &str) -> Result<(), String> {
        let Some(index) = self.find_task(id) else {
            return Err(format!("no task `{id}`"));
        };
        if self.steps[index].status.is_active() {
            return Err(format!("task `{id}` is running; cancel it first"));
        }
        let dependents: Vec<String> = self
            .dependencies
            .iter()
            .filter(|dep| dep.to == index)
            .map(|dep| self.steps[dep.from].id.clone())
            .collect();
        if !dependents.is_empty() {
            return Err(format!(
                "task `{id}` is required by {}; re-target or remove those tasks first",
                dependents.join(", ")
            ));
        }
        self.steps.remove(index);
        self.dependencies.retain(|dep| dep.from != index);
        for dep in self.dependencies.iter_mut() {
            if dep.to > index {
                dep.to -= 1;
            }
        }
        self.touch();
        Ok(())
    }

    /// Replace a task's dependencies.
    pub fn set_dependencies(&mut self, id: &str, depends_on: &[String]) -> Result<(), String> {
        let Some(index) = self.find_task(id) else {
            return Err(format!("no task `{id}`"));
        };
        let mut resolved = Vec::new();
        for reference in depends_on {
            let Some(target) = self.find_task(reference) else {
                return Err(format!("unknown dependency `{reference}`"));
            };
            if target == index {
                return Err(format!("task `{id}` cannot depend on itself"));
            }
            resolved.push(target);
        }
        let mut dependencies: Vec<PlanDependency> = self
            .dependencies
            .iter()
            .copied()
            .filter(|dep| dep.from != index)
            .collect();
        for target in resolved {
            dependencies.push(PlanDependency {
                from: index,
                to: target,
            });
        }
        validate_dependencies(self.steps.len(), &dependencies)?;
        self.dependencies = dependencies;
        self.touch();
        Ok(())
    }

    /// Patch one task's fields. Unknown fields are ignored; an invalid status
    /// or a dependency change that creates a cycle is rejected untouched.
    pub fn update_step(&mut self, id: &str, patch: &Value) -> Result<(), String> {
        let Some(index) = self.find_task(id) else {
            return Err(format!("no task `{id}`"));
        };
        let Some(obj) = patch.as_object() else {
            return Err("the update must be a JSON object".into());
        };
        if let Some(depends) = obj.get("depends_on") {
            let refs: Vec<String> = dep_refs(depends)
                .into_iter()
                .map(|dep| match dep {
                    DepRef::Id(id) => id,
                    DepRef::Position(n) => n.to_string(),
                })
                .collect();
            self.set_dependencies(id, &refs)?;
        }
        let status = match obj.get("status").and_then(Value::as_str) {
            Some(raw) => {
                Some(StepStatus::parse(raw).ok_or_else(|| format!("unknown status `{raw}`"))?)
            }
            None => None,
        };
        let step = &mut self.steps[index];
        if let Some(title) = obj.get("title").and_then(Value::as_str) {
            if !title.trim().is_empty() {
                step.title = title.trim().to_string();
            }
        }
        if let Some(description) = obj.get("description").and_then(Value::as_str) {
            step.description = description.trim().to_string();
        }
        if let Some(note) = obj.get("note").and_then(Value::as_str) {
            step.note = note.trim().to_string();
        }
        if let Some(agent) = obj
            .get("agent")
            .or_else(|| obj.get("role"))
            .and_then(Value::as_str)
        {
            if crate::subagent::AgentRole::parse(agent).is_none() {
                return Err(format!("unknown agent role `{agent}`"));
            }
            step.agent = agent.trim().to_lowercase();
        }
        if obj.contains_key("files") {
            step.files = string_list(obj.get("files"));
        }
        if obj.contains_key("verification") {
            step.verification = string_list(obj.get("verification"));
        }
        if let Some(priority) = obj.get("priority").and_then(Value::as_u64) {
            step.priority = priority.clamp(1, 3) as u8;
        }
        if let Some(n) = obj.get("max_attempts").and_then(Value::as_u64) {
            step.max_attempts = (n as u32).clamp(1, 10);
        }
        if let Some(n) = obj
            .get("deadlineSecs")
            .or_else(|| obj.get("deadline_secs"))
            .and_then(Value::as_u64)
        {
            step.deadline_secs = Some(n.clamp(5, 86_400));
        }
        if let Some(status) = status {
            step.status = status;
        }
        self.touch();
        Ok(())
    }

    /// Apply a structured graph operation.
    pub fn apply_op(&mut self, op: &str, input: &Value) -> Result<String, String> {
        match op.trim().to_lowercase().replace('-', "_").as_str() {
            "add" | "add_task" | "create" => {
                let raw = input
                    .get("task")
                    .or_else(|| input.get("step"))
                    .cloned()
                    .unwrap_or_else(|| input.clone());
                let mut step = step_from_value(&raw)
                    .ok_or_else(|| "add: the task needs a title".to_string())?;
                if let Some(id) = raw.get("id").and_then(Value::as_str) {
                    step.id = id.trim().to_string();
                }
                let refs: Vec<String> = dep_refs(
                    raw.get("depends_on")
                        .or_else(|| input.get("depends_on"))
                        .unwrap_or(&Value::Null),
                )
                .into_iter()
                .map(|dep| match dep {
                    DepRef::Id(id) => id,
                    DepRef::Position(n) => n.to_string(),
                })
                .collect();
                self.add_step(step, &refs)
            }
            "remove" | "remove_task" | "delete" => {
                let id = input
                    .get("id")
                    .or_else(|| input.get("task"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "remove: `id` is required".to_string())?;
                self.remove_step(id)?;
                Ok(format!("removed {id}"))
            }
            "update" | "update_task" => {
                let id = input
                    .get("id")
                    .or_else(|| input.get("task"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "update: `id` is required".to_string())?;
                let patch = input
                    .get("patch")
                    .cloned()
                    .unwrap_or_else(|| input.clone());
                self.update_step(id, &patch)?;
                Ok(format!("updated {id}"))
            }
            "set_dependencies" | "depends_on" => {
                let id = input
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "set_dependencies: `id` is required".to_string())?;
                let refs: Vec<String> = dep_refs(input.get("depends_on").unwrap_or(&Value::Null))
                    .into_iter()
                    .map(|dep| match dep {
                        DepRef::Id(id) => id,
                        DepRef::Position(n) => n.to_string(),
                    })
                    .collect();
                self.set_dependencies(id, &refs)?;
                Ok(format!("{id} now depends on {}", refs.join(", ")))
            }
            other => Err(format!(
                "update_plan: unknown op `{other}` (add, remove, update, set_dependencies, or omit `op` with a full `steps` array)"
            )),
        }
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    pub fn from_json(v: &Value) -> Option<Plan> {
        serde_json::from_value(v.clone()).ok()
    }

    /// Parse a plan from a model response. Accepts a JSON object with a
    /// `steps` array (inside or outside a code fence) and, as a fallback,
    /// a markdown list or numbered list with optional checkboxes.
    pub fn from_model_text(goal: &str, text: &str) -> Option<Plan> {
        if let Some((steps, dependencies)) = parse_json_steps(text) {
            if !steps.is_empty() {
                let mut plan = Plan::new(goal, steps);
                plan.dependencies = dependencies;
                return Some(plan);
            }
        }
        let steps = parse_list_steps(text);
        (!steps.is_empty()).then(|| Plan::new(goal, steps))
    }

    /// Apply a `update_plan` tool input. The full step list is replaced so
    /// the agent can add, remove, reorder, and re-status steps.
    pub fn update_from_input(&mut self, input: &Value) -> Result<(), String> {
        if let Some(goal) = input.get("goal").and_then(Value::as_str) {
            if !goal.trim().is_empty() {
                self.goal = goal.trim().to_string();
            }
        }
        if let Some(op) = input.get("op").and_then(Value::as_str) {
            self.apply_op(op, input)?;
            return Ok(());
        }
        let Some(steps) = input.get("steps").and_then(Value::as_array) else {
            return Err(
                "update_plan: `steps` must be an array (or pass `op` for a single change)".into(),
            );
        };
        if steps.is_empty() {
            return Err("update_plan: a plan needs at least one step".into());
        }
        let mut parsed: Vec<PlanStep> = Vec::new();
        let mut dependencies = Vec::new();
        let mut raw_dependencies: Vec<(usize, DepRef)> = Vec::new();
        for (i, step) in steps.iter().enumerate() {
            let mut parsed_step = match step {
                Value::String(s) => PlanStep::new(s.clone()),
                Value::Object(obj) => {
                    let title = obj
                        .get("title")
                        .or_else(|| obj.get("step"))
                        .or_else(|| obj.get("objective"))
                        .or_else(|| obj.get("description"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let mut step = PlanStep::new(title);
                    step.description = obj
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    step.note = obj
                        .get("note")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    step.id = obj
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if let Some(priority) = obj
                        .get("priority")
                        .and_then(Value::as_u64)
                        .map(|p| p.clamp(1, 3) as u8)
                    {
                        step.priority = priority;
                    } else if let Some(priority) = obj.get("priority").and_then(Value::as_str) {
                        step.priority = match priority.trim().to_lowercase().as_str() {
                            "high" | "p1" | "critical" => 1,
                            "low" | "p3" => 3,
                            _ => 2,
                        };
                    }
                    step.agent = obj
                        .get("agent")
                        .or_else(|| obj.get("role"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    step.files = string_list(obj.get("files"));
                    step.verification = string_list(obj.get("verification"));
                    step.result = obj
                        .get("result")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if let Some(n) = obj.get("max_attempts").and_then(Value::as_u64) {
                        step.max_attempts = (n as u32).clamp(1, 10);
                    }
                    if let Some(n) = obj
                        .get("deadlineSecs")
                        .or_else(|| obj.get("deadline_secs"))
                        .and_then(Value::as_u64)
                    {
                        step.deadline_secs = Some(n.clamp(5, 86_400));
                    }
                    if let Some(raw) = obj.get("status").and_then(Value::as_str) {
                        step.status = StepStatus::parse(raw).ok_or_else(|| {
                            format!("update_plan: unknown status `{raw}` for step {}", i + 1)
                        })?;
                    }
                    for reference in dep_refs(obj.get("depends_on").unwrap_or(&Value::Null)) {
                        raw_dependencies.push((i, reference));
                    }
                    step
                }
                _ => PlanStep::default(),
            };
            if parsed_step.title.trim().is_empty() {
                return Err(format!("update_plan: step {} has no title", i + 1));
            }
            parsed_step.title = parsed_step.title.trim().to_string();
            parsed.push(parsed_step);
        }
        // Resolve references only after every step is known, so a step can
        // depend on a later id.
        for (index, step) in parsed.iter_mut().enumerate() {
            if step.id.trim().is_empty() {
                step.id = format!("t{}", index + 1);
            }
        }
        for (from, reference) in raw_dependencies {
            let to = match resolve_dep_ref(&parsed, &reference) {
                Ok(to) => to,
                Err(problem) => {
                    return Err(format!("update_plan: step {} {problem}", from + 1));
                }
            };
            if to == from {
                return Err(format!("update_plan: step {} depends on itself", from + 1));
            }
            dependencies.push(PlanDependency { from, to });
        }
        validate_dependencies(parsed.len(), &dependencies)?;
        self.steps = parsed;
        self.ensure_ids();
        self.dependencies = dependencies;
        self.updated_at = crate::util::timestamp_iso();
        Ok(())
    }
}

/// Read a string array field, accepting a single string too.
fn string_list(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Value::String(s) => s
            .split(',')
            .map(|part| part.trim().to_string())
            .filter(|part| !part.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// Resolve a dependency reference against the parsed steps.
fn resolve_dep_ref(steps: &[PlanStep], reference: &DepRef) -> Result<usize, String> {
    match reference {
        DepRef::Position(n) => {
            if *n == 0 {
                return Err("has a dependency at position 0; depends_on is 1-based".into());
            }
            if *n > steps.len() {
                return Err(format!(
                    "depends on step {n}, but there are only {} steps",
                    steps.len()
                ));
            }
            Ok(n - 1)
        }
        DepRef::Id(id) => {
            if let Some(index) = steps.iter().position(|step| step.id == *id) {
                return Ok(index);
            }
            if let Some(rest) = id.strip_prefix('t') {
                if let Ok(n) = rest.parse::<usize>() {
                    if n >= 1 && n <= steps.len() {
                        return Ok(n - 1);
                    }
                }
            }
            Err(format!(
                "depends on unknown task `{id}`; known tasks: {}",
                steps
                    .iter()
                    .map(|step| step.id.clone())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
    }
}

fn parse_depends_on(value: Option<&Value>) -> Vec<usize> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                    .map(|n| n as usize)
            })
            .collect(),
        Value::Number(n) => n.as_u64().map(|n| vec![n as usize]).unwrap_or_default(),
        Value::String(s) => s
            .split(',')
            .filter_map(|part| part.trim().parse::<usize>().ok())
            .collect(),
        _ => Vec::new(),
    }
}

/// A dependency reference: a 1-based position or a task id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepRef {
    Position(usize),
    Id(String),
}

/// Read a `depends_on` value: a number, a string, or an array of either. A
/// string that parses as a number is treated as a 1-based position, otherwise
/// it names a task id.
pub fn dep_refs(value: &Value) -> Vec<DepRef> {
    let mut out = Vec::new();
    let mut push = |item: &Value| match item {
        Value::Number(n) => {
            if let Some(n) = n.as_u64() {
                if n >= 1 {
                    out.push(DepRef::Position(n as usize));
                }
            }
        }
        Value::String(raw) => {
            for part in raw.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                match part.parse::<usize>() {
                    Ok(n) if n >= 1 => out.push(DepRef::Position(n)),
                    _ => out.push(DepRef::Id(part.to_string())),
                }
            }
        }
        _ => {}
    };
    match value {
        Value::Array(items) => {
            for item in items {
                push(item);
            }
        }
        Value::Null => {}
        other => push(other),
    }
    out
}

fn validate_dependencies(count: usize, dependencies: &[PlanDependency]) -> Result<(), String> {
    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); count];
    for dep in dependencies {
        if dep.from >= count || dep.to >= count {
            return Err("update_plan: dependency refers to a missing step".into());
        }
        if dep.from == dep.to {
            return Err("update_plan: a step cannot depend on itself".into());
        }
        adjacency[dep.from].push(dep.to);
    }
    // 0 = unvisited, 1 = in progress, 2 = done.
    fn visit(node: usize, adjacency: &[Vec<usize>], state: &mut [u8]) -> bool {
        if state[node] == 1 {
            return false;
        }
        if state[node] == 2 {
            return true;
        }
        state[node] = 1;
        for next in &adjacency[node] {
            if !visit(*next, adjacency, state) {
                return false;
            }
        }
        state[node] = 2;
        true
    }
    let mut state = vec![0u8; count];
    for node in 0..count {
        if !visit(node, &adjacency, &mut state) {
            return Err("update_plan: dependency cycle detected".into());
        }
    }
    Ok(())
}

fn parse_json_steps(text: &str) -> Option<(Vec<PlanStep>, Vec<PlanDependency>)> {
    for candidate in json_candidates(text) {
        let Ok(value) = serde_json::from_str::<Value>(&candidate) else {
            continue;
        };
        let array = value
            .get("steps")
            .and_then(Value::as_array)
            .or_else(|| value.as_array());
        if let Some(array) = array {
            let steps: Vec<PlanStep> = array.iter().filter_map(step_from_value).collect();
            if steps.is_empty() {
                continue;
            }
            let mut dependencies = Vec::new();
            for (index, item) in array.iter().enumerate() {
                if index >= steps.len() {
                    break;
                }
                if let Some(obj) = item.as_object() {
                    for dep in parse_depends_on(obj.get("depends_on")) {
                        if dep > 0 && dep <= steps.len() && dep - 1 != index {
                            dependencies.push(PlanDependency {
                                from: index,
                                to: dep - 1,
                            });
                        }
                    }
                }
            }
            if validate_dependencies(steps.len(), &dependencies).is_err() {
                dependencies.clear();
            }
            return Some((steps, dependencies));
        }
    }
    None
}

fn json_candidates(text: &str) -> Vec<String> {
    let mut out = vec![text.trim().to_string()];
    let mut in_fence = false;
    let mut buf = String::new();
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            if in_fence {
                out.push(buf.trim().to_string());
                buf.clear();
            }
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) {
        if start < end {
            out.push(text[start..=end].to_string());
        }
    }
    out
}

fn step_from_value(value: &Value) -> Option<PlanStep> {
    match value {
        Value::String(s) => Some(PlanStep::new(s.trim())),
        Value::Object(obj) => {
            let title = obj
                .get("title")
                .or_else(|| obj.get("step"))
                .or_else(|| obj.get("description"))
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            if title.is_empty() {
                return None;
            }
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .and_then(StepStatus::parse)
                .unwrap_or(StepStatus::Pending);
            let note = obj
                .get("note")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut step = PlanStep::new(title);
            step.status = status;
            step.note = note;
            step.description = obj
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            step.agent = obj
                .get("agent")
                .or_else(|| obj.get("role"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            step.files = string_list(obj.get("files"));
            step.verification = string_list(obj.get("verification"));
            Some(step)
        }
        _ => None,
    }
}

fn parse_list_steps(text: &str) -> Vec<PlanStep> {
    let mut steps = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") {
            continue;
        }
        let Some(rest) = strip_list_marker(trimmed) else {
            continue;
        };
        let (status, title) = strip_checkbox(rest);
        if title.trim().is_empty() {
            continue;
        }
        let mut step = PlanStep::new(title.trim());
        step.status = status;
        steps.push(step);
    }
    steps
}

fn strip_list_marker(line: &str) -> Option<&str> {
    for prefix in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return Some(rest);
        }
    }
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 {
        let rest = &line[digits..];
        if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some(rest);
        }
    }
    None
}

fn strip_checkbox(text: &str) -> (StepStatus, &str) {
    for (prefix, status) in [
        ("[x] ", StepStatus::Completed),
        ("[X] ", StepStatus::Completed),
        ("[~] ", StepStatus::InProgress),
        ("[!] ", StepStatus::Failed),
        ("[ ] ", StepStatus::Pending),
    ] {
        if let Some(rest) = text.strip_prefix(prefix) {
            return (status, rest);
        }
    }
    (StepStatus::Pending, text)
}

/// System prompt for planning mode. No tools are offered, so planning can
/// never modify files.
pub fn planning_system() -> String {
    let mut out = String::new();
    out.push_str("You are Harmus in planning mode. Analyze the request and produce a concrete implementation plan.\n\n");
    out.push_str("Rules:\n");
    out.push_str("- Do not claim to run tools or change files: planning is read-only.\n");
    out.push_str("- Read the request carefully; state assumptions briefly if needed.\n");
    out.push_str("- Produce 3-10 ordered steps. Each step names concrete files or components when possible.\n");
    out.push_str("- Add `depends_on` with 1-based step numbers when a step cannot start before another finishes.\n");
    out.push_str("- Include a verification step (tests, build, or manual check) when the task changes code.\n");
    out.push_str("- Respond with a single JSON object and no prose outside it:\n\n");
    out.push_str(
        "{\"steps\": [{\"title\": \"...\", \"status\": \"pending\", \"depends_on\": [1]}], \"notes\": \"optional\"}\n\n",
    );
    out.push_str(
        "Valid statuses: pending, ready, in_progress, blocked, awaiting_approval, completed, failed, cancelled. Use pending for new plans.\n",
    );
    out
}

/// User prompt for planning mode.
pub fn planning_prompt(goal: &str) -> String {
    format!("Plan this task:\n\n{goal}\n\nRespond with the JSON plan only.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn three_steps() -> Plan {
        Plan::new(
            "goal",
            vec![
                PlanStep::new("first"),
                PlanStep::new("second"),
                PlanStep::new("third"),
            ],
        )
    }

    #[test]
    fn dynamic_task_creation_keeps_dependencies_valid() {
        let mut plan = three_steps();
        plan.dependencies = vec![PlanDependency { from: 1, to: 0 }];
        let id = plan
            .add_step(PlanStep::new("discovered work"), &["t2".into()])
            .unwrap();
        assert_eq!(id, "t4");
        assert_eq!(plan.steps.len(), 4);
        assert!(plan.is_ancestor_of("t1", "t4"));
        assert!(plan.is_ancestor_of("t2", "t4"));
        assert!(!plan.is_ancestor_of("t4", "second"));

        // Unknown references and duplicate ids are refused without mutation.
        assert!(plan
            .add_step(PlanStep::new("x"), &["ghost".into()])
            .is_err());
        assert!(plan
            .add_step(
                PlanStep {
                    id: "t1".into(),
                    ..PlanStep::new("dup")
                },
                &[],
            )
            .is_err());
        assert_eq!(plan.steps.len(), 4);
    }

    #[test]
    fn dependency_updates_reject_cycles() {
        let mut plan = three_steps();
        plan.dependencies = vec![PlanDependency { from: 1, to: 0 }];
        // second -> third is fine.
        plan.set_dependencies("t3", &["t2".into()]).unwrap();
        assert!(plan.is_ancestor_of("t1", "t3"));
        // first -> third would close a cycle.
        let error = plan
            .set_dependencies("t1", &["t3".into()])
            .expect_err("cycle");
        assert!(error.to_lowercase().contains("cycle"), "{error}");
        assert!(!plan.is_ancestor_of("t3", "t1"));

        let mut update = serde_json::json!({ "depends_on": ["t3"] });
        assert!(plan.update_step("t1", &update).is_err());
        update = serde_json::json!({ "depends_on": "-not-a-ref" });
        assert!(plan.update_step("t3", &update).is_err());
        assert!(plan
            .update_step("t3", &serde_json::json!({ "status": "nonsense" }))
            .is_err());
    }

    #[test]
    fn flexible_dependency_forms_are_parsed() {
        let json = serde_json::json!({
            "steps": [
                {"id": "a", "title": "A"},
                {"id": "b", "title": "B", "depends_on": "a"},
                {"id": "c", "title": "C", "depends_on": ["a", "b"]},
                {"id": "d", "title": "D", "depends_on": 3},
            ]
        });
        let mut plan = Plan::new("g", vec![PlanStep::new("seed")]);
        plan.update_from_input(&json).unwrap();
        assert_eq!(plan.steps.len(), 4);
        assert!(plan.is_ancestor_of("a", "b"));
        assert!(plan.is_ancestor_of("a", "c"));
        assert!(plan.is_ancestor_of("b", "c"));
        assert!(plan.is_ancestor_of("c", "d"));
    }

    #[test]
    fn deadlines_and_priorities_drive_execution_order() {
        let mut plan = three_steps();
        plan.steps[0].deadline_secs = Some(30);
        plan.steps[1].priority = 1;
        assert!(plan
            .update_step("t3", &serde_json::json!({ "deadline_secs": 1 }))
            .is_ok());
        // A deadline below the floor is clamped, not accepted as-is.
        assert_eq!(plan.steps[2].deadline_secs, Some(5));
        assert!(plan
            .update_step("t3", &serde_json::json!({ "deadline_secs": 60 }))
            .is_ok());
        assert_eq!(plan.steps[2].deadline_secs, Some(60));
        let order = plan.execution_order();
        assert_eq!(order.len(), 3);
        // High priority runs first, everything else keeps plan order.
        assert_eq!(order[0], 1, "{order:?}");
        // A dependency overrides priority.
        plan.dependencies = vec![PlanDependency { from: 1, to: 0 }];
        let order = plan.execution_order();
        let first = order.iter().position(|index| *index == 0).unwrap();
        let second = order.iter().position(|index| *index == 1).unwrap();
        assert!(first < second, "{order:?}");
    }

    #[test]
    fn removing_a_task_that_others_need_is_refused() {
        let mut plan = three_steps();
        plan.dependencies = vec![PlanDependency { from: 2, to: 1 }];
        assert!(plan.remove_step("t2").is_err());
        plan.set_dependencies("t3", &[]).unwrap();
        plan.remove_step("t2").unwrap();
        assert_eq!(plan.steps.len(), 2);
        // Indexes shift consistently for the remaining dependency.
        assert!(plan.find_task("t3").is_some());
        assert!(plan.steps.iter().all(|step| step.title != "second"));
    }

    #[test]
    fn parses_json_plan_and_fenced_json() {
        let text = "```json\n{\"steps\": [{\"title\": \"Read code\", \"status\": \"completed\"}, {\"title\": \"Patch it\"}]}\n```";
        let plan = Plan::from_model_text("goal", text).unwrap();
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].status, StepStatus::Completed);
        assert_eq!(plan.steps[1].status, StepStatus::Pending);
        assert_eq!(plan.goal, "goal");
    }

    #[test]
    fn falls_back_to_markdown_lists() {
        let text = "Here is the plan:\n1. Inspect files\n2. [x] Write tests\n- [!] Fix build\n";
        let plan = Plan::from_model_text("g", text).unwrap();
        assert_eq!(plan.steps.len(), 3);
        assert_eq!(plan.steps[1].status, StepStatus::Completed);
        assert_eq!(plan.steps[2].status, StepStatus::Failed);
    }

    #[test]
    fn rejects_empty_or_invalid_output() {
        assert!(Plan::from_model_text("g", "I will do the thing.").is_none());
        assert!(Plan::from_model_text("g", "{\"steps\": []}").is_none());
    }

    #[test]
    fn updates_and_renders_plan() {
        let mut plan = Plan::new(
            "ship",
            vec![PlanStep {
                title: "step one".into(),
                status: StepStatus::Pending,
                note: String::new(),
                ..Default::default()
            }],
        );
        plan.update_from_input(&json!({
            "steps": [
                {"title": "step one", "status": "completed"},
                {"title": "step two", "status": "in-progress", "note": "now"},
                {"title": "step three", "status": "failed"}
            ]
        }))
        .unwrap();
        assert_eq!(plan.counts(), (1, 1, 1, 0));
        assert!(plan.has_failures());
        assert!(!plan.is_complete());
        let rendered = plan.render();
        assert!(rendered.contains("[x] 1. step one"));
        assert!(rendered.contains("[~] 2. step two — now (in progress)"));
        assert!(rendered.contains("1/3 done"));
    }

    #[test]
    fn update_validates_statuses() {
        let mut plan = Plan::new("g", vec![]);
        let err = plan
            .update_from_input(&json!({"steps": [{"title": "x", "status": "bogus"}]}))
            .unwrap_err();
        assert!(err.contains("unknown status"));
        let err = plan
            .update_from_input(&json!({"steps": [{"status": "pending"}]}))
            .unwrap_err();
        assert!(err.contains("no title"));
    }

    #[test]
    fn tracks_dependencies_and_blocked_steps() {
        let mut plan = Plan::new(
            "ship",
            vec![
                PlanStep {
                    title: "inspect".into(),
                    status: StepStatus::Completed,
                    note: String::new(),
                    ..Default::default()
                },
                PlanStep {
                    title: "implement".into(),
                    status: StepStatus::InProgress,
                    note: String::new(),
                    ..Default::default()
                },
                PlanStep {
                    title: "verify".into(),
                    status: StepStatus::Pending,
                    note: String::new(),
                    ..Default::default()
                },
                PlanStep {
                    title: "report".into(),
                    status: StepStatus::Pending,
                    note: String::new(),
                    ..Default::default()
                },
            ],
        );
        plan.update_from_input(&json!({
            "steps": [
                {"title": "inspect", "status": "completed"},
                {"title": "implement", "status": "in_progress"},
                {"title": "verify", "status": "pending", "depends_on": [2]},
                {"title": "report", "status": "pending", "depends_on": [3]}
            ]
        }))
        .unwrap();
        assert_eq!(plan.blocked_steps(), vec![2, 3]);
        assert_eq!(plan.next_step(), Some(1));
        let rendered = plan.render();
        assert!(rendered.contains("[–] 3. verify"));
        assert!(rendered.contains("blocked by step 2"));
        assert!(rendered.contains("2 blocked"));
        assert!(rendered.contains("Next: 2. implement"));
    }

    #[test]
    fn rejects_cyclic_dependencies() {
        let mut plan = Plan::new("g", vec![]);
        let err = plan
            .update_from_input(&json!({
                "steps": [
                    {"title": "a", "depends_on": [2]},
                    {"title": "b", "depends_on": [1]}
                ]
            }))
            .unwrap_err();
        assert!(err.contains("cycle"), "{err}");
    }

    #[test]
    fn parses_dependencies_from_model_json() {
        let plan = Plan::from_model_text(
            "g",
            "{\"steps\":[{\"title\":\"a\"},{\"title\":\"b\",\"depends_on\":[1]}]}",
        )
        .unwrap();
        assert_eq!(plan.dependencies.len(), 1);
        assert_eq!(plan.dependencies[0], PlanDependency { from: 1, to: 0 });
        assert!(plan.is_blocked(1));
    }

    #[test]
    fn plan_json_roundtrip() {
        let plan = Plan::new(
            "g",
            vec![PlanStep {
                title: "a".into(),
                status: StepStatus::InProgress,
                note: "n".into(),
                ..Default::default()
            }],
        );
        let parsed = Plan::from_json(&plan.to_json()).unwrap();
        assert_eq!(parsed, plan);
    }
}
