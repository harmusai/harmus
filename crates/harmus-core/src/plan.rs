//! Planning mode: structured task plans the agent creates before acting,
//! tracks during execution, and revises when the work changes.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Status of one plan step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            StepStatus::Pending => "pending",
            StepStatus::InProgress => "in_progress",
            StepStatus::Completed => "completed",
            StepStatus::Failed => "failed",
        }
    }

    pub fn checkbox(self) -> &'static str {
        match self {
            StepStatus::Pending => "[ ]",
            StepStatus::InProgress => "[~]",
            StepStatus::Completed => "[x]",
            StepStatus::Failed => "[!]",
        }
    }

    pub fn parse(raw: &str) -> Option<StepStatus> {
        match raw.trim().to_lowercase().replace('-', "_").as_str() {
            "pending" | "todo" | "not_started" => Some(StepStatus::Pending),
            "in_progress" | "active" | "running" | "doing" => Some(StepStatus::InProgress),
            "completed" | "complete" | "done" | "finished" => Some(StepStatus::Completed),
            "failed" | "error" | "blocked" => Some(StepStatus::Failed),
            _ => None,
        }
    }
}

/// One step of a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub title: String,
    #[serde(default = "default_status")]
    pub status: StepStatus,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

fn default_status() -> StepStatus {
    StepStatus::Pending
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
}

impl Plan {
    pub fn new(goal: impl Into<String>, steps: Vec<PlanStep>) -> Plan {
        Plan {
            goal: goal.into(),
            steps,
            dependencies: Vec::new(),
            updated_at: crate::util::timestamp_iso(),
        }
    }

    /// Whether a step is blocked: pending with an unmet dependency.
    pub fn is_blocked(&self, index: usize) -> bool {
        if self.steps.get(index).map(|s| s.status) != Some(StepStatus::Pending) {
            return false;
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

    /// Indices of blocked steps.
    pub fn blocked_steps(&self) -> Vec<usize> {
        (0..self.steps.len())
            .filter(|index| self.is_blocked(*index))
            .collect()
    }

    pub fn blocked_count(&self) -> usize {
        self.blocked_steps().len()
    }

    /// The next step to work on: first in-progress, then first unblocked
    /// pending step. `None` when the plan is finished or fully blocked.
    pub fn next_step(&self) -> Option<usize> {
        self.steps
            .iter()
            .position(|s| s.status == StepStatus::InProgress)
            .or_else(|| {
                (0..self.steps.len()).find(|index| {
                    self.steps[*index].status == StepStatus::Pending && !self.is_blocked(*index)
                })
            })
    }

    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let mut done = 0;
        let mut active = 0;
        let mut failed = 0;
        let mut pending = 0;
        for step in &self.steps {
            match step.status {
                StepStatus::Completed => done += 1,
                StepStatus::InProgress => active += 1,
                StepStatus::Failed => failed += 1,
                StepStatus::Pending => pending += 1,
            }
        }
        (done, active, failed, pending)
    }

    pub fn is_complete(&self) -> bool {
        !self.steps.is_empty() && self.steps.iter().all(|s| s.status == StepStatus::Completed)
    }

    pub fn has_failures(&self) -> bool {
        self.steps.iter().any(|s| s.status == StepStatus::Failed)
    }

    /// One-line progress summary for status bars.
    pub fn summary_line(&self) -> String {
        let (done, active, failed, pending) = self.counts();
        let mut parts = vec![format!("{done}/{} done", self.steps.len())];
        if active > 0 {
            parts.push(format!("{active} in progress"));
        }
        if failed > 0 {
            parts.push(format!("{failed} failed"));
        }
        if pending > 0 {
            parts.push(format!("{pending} pending"));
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
            let blocked = self.is_blocked(i);
            let checkbox = if blocked {
                "[–]"
            } else {
                step.status.checkbox()
            };
            out.push_str(&format!("  {} {}. {}", checkbox, i + 1, step.title));
            if !step.note.is_empty() {
                out.push_str(&format!(" — {}", step.note));
            }
            if step.status == StepStatus::InProgress {
                out.push_str(" (in progress)");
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
        let Some(steps) = input.get("steps").and_then(Value::as_array) else {
            return Err("update_plan: `steps` must be an array".into());
        };
        if steps.is_empty() {
            return Err("update_plan: a plan needs at least one step".into());
        }
        let mut parsed = Vec::new();
        let mut dependencies = Vec::new();
        for (i, step) in steps.iter().enumerate() {
            let (title, status_raw, note) = match step {
                Value::String(s) => (s.clone(), None, String::new()),
                Value::Object(obj) => {
                    let title = obj
                        .get("title")
                        .or_else(|| obj.get("step"))
                        .or_else(|| obj.get("description"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let status = obj
                        .get("status")
                        .and_then(Value::as_str)
                        .map(|s| s.to_string());
                    let note = obj
                        .get("note")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    for dep in parse_depends_on(obj.get("depends_on")) {
                        if dep == 0 {
                            return Err(format!(
                                "update_plan: depends_on for step {} is 1-based; got 0",
                                i + 1
                            ));
                        }
                        if dep > steps.len() {
                            return Err(format!(
                                "update_plan: step {} depends on step {dep}, but there are only {} steps",
                                i + 1,
                                steps.len()
                            ));
                        }
                        if dep - 1 == i {
                            return Err(format!("update_plan: step {} depends on itself", i + 1));
                        }
                        dependencies.push(PlanDependency {
                            from: i,
                            to: dep - 1,
                        });
                    }
                    (title, status, note)
                }
                _ => (String::new(), None, String::new()),
            };
            if title.trim().is_empty() {
                return Err(format!("update_plan: step {} has no title", i + 1));
            }
            let status = match status_raw {
                Some(raw) => StepStatus::parse(&raw).ok_or_else(|| {
                    format!("update_plan: unknown status `{raw}` for step {}", i + 1)
                })?,
                None => StepStatus::Pending,
            };
            parsed.push(PlanStep {
                title: title.trim().to_string(),
                status,
                note,
            });
        }
        validate_dependencies(parsed.len(), &dependencies)?;
        self.steps = parsed;
        self.dependencies = dependencies;
        self.updated_at = crate::util::timestamp_iso();
        Ok(())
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
        Value::String(s) => Some(PlanStep {
            title: s.trim().to_string(),
            status: StepStatus::Pending,
            note: String::new(),
        }),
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
            Some(PlanStep {
                title,
                status,
                note,
            })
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
        steps.push(PlanStep {
            title: title.trim().to_string(),
            status,
            note: String::new(),
        });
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
        "Valid statuses: pending, in_progress, completed, failed. Use pending for new plans.\n",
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
                },
                PlanStep {
                    title: "implement".into(),
                    status: StepStatus::InProgress,
                    note: String::new(),
                },
                PlanStep {
                    title: "verify".into(),
                    status: StepStatus::Pending,
                    note: String::new(),
                },
                PlanStep {
                    title: "report".into(),
                    status: StepStatus::Pending,
                    note: String::new(),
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
            }],
        );
        let parsed = Plan::from_json(&plan.to_json()).unwrap();
        assert_eq!(parsed, plan);
    }
}
