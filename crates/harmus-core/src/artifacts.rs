//! Structured communication between agents.
//!
//! Free-form summaries are useful for humans but unreliable for coordination.
//! Agents therefore emit typed artifacts — research findings, requirements,
//! architecture decisions, file ownership, test results, blockers, and
//! integration requirements — as fenced JSON blocks. The parent posts them to
//! an [`ArtifactBoard`], validates them, and can reject a result that lacks
//! the evidence its own task demanded.
//!
//! Persistence is append-only JSONL under the session directory, so a restart
//! keeps the coordination record. Nothing here executes anything: artifacts are
//! data, and the parent decides whether to act on them.

use crate::subagent::{AgentRole, SubagentOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// The kind of coordination an artifact carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    /// What an agent learned about the codebase.
    Research,
    /// What an implementation must satisfy.
    Requirements,
    /// A design or sequencing decision.
    Decision,
    /// Which task owns which file.
    Ownership,
    /// A command that ran and its outcome.
    TestResult,
    /// Something that stops the work.
    Blocker,
    /// What integration still needs.
    Integration,
    /// A review conclusion.
    Review,
}

impl ArtifactKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ArtifactKind::Research => "research",
            ArtifactKind::Requirements => "requirements",
            ArtifactKind::Decision => "decision",
            ArtifactKind::Ownership => "ownership",
            ArtifactKind::TestResult => "test_result",
            ArtifactKind::Blocker => "blocker",
            ArtifactKind::Integration => "integration",
            ArtifactKind::Review => "review",
        }
    }

    pub fn parse(raw: &str) -> Option<ArtifactKind> {
        match raw.trim().to_lowercase().replace('-', "_").as_str() {
            "research" | "finding" | "findings" => Some(ArtifactKind::Research),
            "requirements" | "requirement" => Some(ArtifactKind::Requirements),
            "decision" | "architecture" | "design" => Some(ArtifactKind::Decision),
            "ownership" | "files" => Some(ArtifactKind::Ownership),
            "test_result" | "test" | "verification" => Some(ArtifactKind::TestResult),
            "blocker" | "blocked" => Some(ArtifactKind::Blocker),
            "integration" | "handoff" => Some(ArtifactKind::Integration),
            "review" => Some(ArtifactKind::Review),
            _ => None,
        }
    }
}

/// One structured message from an agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub id: String,
    pub kind: ArtifactKind,
    /// Task that produced it.
    pub task_id: String,
    /// Role that produced it.
    pub role: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub data: Value,
    pub at: String,
}

impl Artifact {
    pub fn new(
        kind: ArtifactKind,
        task_id: impl Into<String>,
        role: impl Into<String>,
        title: impl Into<String>,
    ) -> Artifact {
        Artifact {
            id: String::new(),
            kind,
            task_id: task_id.into(),
            role: role.into(),
            title: title.into(),
            body: String::new(),
            data: Value::Null,
            at: crate::util::timestamp_iso(),
        }
    }

    /// An artifact must identify itself and say something. An empty artifact is
    /// noise, so it is rejected rather than stored.
    pub fn validate(&self) -> Result<(), String> {
        if self.title.trim().is_empty() && self.body.trim().is_empty() {
            return Err("artifact has neither a title nor a body".into());
        }
        if self.kind == ArtifactKind::TestResult {
            let ok = self.data.get("ok").and_then(Value::as_bool);
            if ok.is_none() {
                return Err(
                    "a test_result artifact needs a boolean `ok` field to be actionable".into(),
                );
            }
        }
        if self.kind == ArtifactKind::Ownership && self.files().is_empty() {
            return Err("an ownership artifact must list `files`".into());
        }
        Ok(())
    }

    /// Files named by an ownership or integration artifact.
    pub fn files(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for value in [
            self.data.get("files"),
            self.data.get("paths"),
            Some(&self.data),
        ]
        .into_iter()
        .flatten()
        {
            if let Value::Array(items) = value {
                for item in items {
                    if let Some(path) = item.as_str() {
                        if !path.trim().is_empty() {
                            out.push(path.trim().to_string());
                        }
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    pub fn render(&self) -> String {
        let mut out = format!(
            "[{}] {} · {}: {}",
            self.kind.as_str(),
            self.task_id,
            self.role,
            self.title
        );
        if !self.body.is_empty() {
            out.push_str(&format!("\n    {}", self.body.replace('\n', "\n    ")));
        }
        out
    }
}

/// Append-only collection of artifacts for one orchestration run.
#[derive(Debug)]
pub struct ArtifactBoard {
    artifacts: Mutex<Vec<Artifact>>,
    next: AtomicUsize,
    path: Option<PathBuf>,
    write_error: Mutex<Option<String>>,
}

impl ArtifactBoard {
    pub fn new(path: Option<PathBuf>) -> ArtifactBoard {
        let board = ArtifactBoard {
            artifacts: Mutex::new(Vec::new()),
            next: AtomicUsize::new(1),
            path,
            write_error: Mutex::new(None),
        };
        if let Some(path) = &board.path {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        board
    }

    /// Session-scoped board persisted under `.harmus/sessions/<id>/`.
    pub fn for_session(root: &Path, session_id: &str) -> ArtifactBoard {
        let path = root
            .join(crate::AGENT_DIR)
            .join("sessions")
            .join(session_id)
            .join("artifacts.jsonl");
        ArtifactBoard::new(Some(path))
    }

    /// Store an artifact after validation and return its id.
    pub fn post(&self, mut artifact: Artifact) -> Result<String, String> {
        artifact.validate()?;
        artifact.id = format!("a{}", self.next.fetch_add(1, Ordering::Relaxed));
        if let Some(path) = &self.path {
            let line = serde_json::to_string(&artifact).unwrap_or_default();
            let result = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut file| writeln!(file, "{line}"));
            if let Err(error) = result {
                *self.write_error.lock().unwrap() = Some(format!("{error}"));
            }
        }
        self.artifacts.lock().unwrap().push(artifact.clone());
        Ok(artifact.id)
    }

    pub fn all(&self) -> Vec<Artifact> {
        self.artifacts.lock().unwrap().clone()
    }

    pub fn of_kind(&self, kind: ArtifactKind) -> Vec<Artifact> {
        self.artifacts
            .lock()
            .unwrap()
            .iter()
            .filter(|artifact| artifact.kind == kind)
            .cloned()
            .collect()
    }

    pub fn for_task(&self, task_id: &str) -> Vec<Artifact> {
        self.artifacts
            .lock()
            .unwrap()
            .iter()
            .filter(|artifact| artifact.task_id == task_id)
            .cloned()
            .collect()
    }

    pub fn blockers(&self) -> Vec<Artifact> {
        self.of_kind(ArtifactKind::Blocker)
    }

    pub fn len(&self) -> usize {
        self.artifacts.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn write_error(&self) -> Option<String> {
        self.write_error.lock().unwrap().clone()
    }

    /// Ownership map: which task declared each file.
    pub fn ownership(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for artifact in self.of_kind(ArtifactKind::Ownership) {
            for file in artifact.files() {
                out.push((file, artifact.task_id.clone()));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Two independent tasks that claim the same file.
    pub fn ownership_conflicts(
        &self,
        independent: impl Fn(&str, &str) -> bool,
    ) -> Vec<(String, String, String)> {
        let mut by_file: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for (file, task) in self.ownership() {
            by_file.entry(file).or_default().push(task);
        }
        let mut out = Vec::new();
        for (file, tasks) in by_file {
            for (index, a) in tasks.iter().enumerate() {
                for b in tasks.iter().skip(index + 1) {
                    if a != b && independent(a, b) {
                        out.push((file.clone(), a.clone(), b.clone()));
                    }
                }
            }
        }
        out
    }

    pub fn render(&self) -> String {
        let artifacts = self.all();
        if artifacts.is_empty() {
            return "No agent artifacts.".into();
        }
        let mut out = String::new();
        for artifact in &artifacts {
            out.push_str(&artifact.render());
            out.push('\n');
        }
        out
    }

    pub fn to_json(&self) -> Value {
        json!({ "artifacts": self.all() })
    }
}

/// Extract artifacts from an agent's text.
///
/// Accepted shapes: a fenced block tagged `harmus-artifact` or `artifact`
/// containing one object, or a JSON object with an `artifacts` array. Anything
/// else is ignored, so a normal answer is never mistaken for coordination and a
/// task prompt echoed back cannot fabricate one.
pub fn parse_artifacts(text: &str, task_id: &str, role: &str) -> Vec<Artifact> {
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut buf = String::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            let tag = trimmed.trim_start_matches("```").trim().to_lowercase();
            if in_fence {
                collect_block(&buf, task_id, role, &mut out);
                buf.clear();
                in_fence = false;
            } else {
                in_fence = matches!(
                    tag.as_str(),
                    "harmus-artifact" | "artifact" | "harmus-artifacts"
                );
            }
            continue;
        }
        if in_fence {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    if let Some(start) = text.find("\"artifacts\"") {
        if let (Some(begin), Some(end)) = (text[..start].rfind('{'), text[start..].rfind('}')) {
            let end = start + end + 1;
            collect_block(&text[begin..end], task_id, role, &mut out);
        }
    }
    out
}

fn collect_block(block: &str, task_id: &str, role: &str, out: &mut Vec<Artifact>) {
    let Ok(value) = serde_json::from_str::<Value>(block.trim()) else {
        return;
    };
    let items: Vec<&Value> = match &value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(obj) => match obj.get("artifacts").and_then(Value::as_array) {
            Some(items) => items.iter().collect(),
            None => vec![&value],
        },
        _ => return,
    };
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let kind = obj
            .get("kind")
            .or_else(|| obj.get("type"))
            .and_then(Value::as_str)
            .and_then(ArtifactKind::parse);
        let Some(kind) = kind else { continue };
        let title = obj
            .get("title")
            .or_else(|| obj.get("summary"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let body = obj
            .get("body")
            .or_else(|| obj.get("detail"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if title.is_empty() && body.is_empty() {
            continue;
        }
        let mut artifact = Artifact::new(kind, task_id, role, title);
        artifact.body = body;
        artifact.data = obj
            .get("data")
            .cloned()
            .unwrap_or_else(|| Value::Object(obj.clone()));
        out.push(artifact);
    }
}

/// The parent's verdict on a subagent result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutcomeValidation {
    pub accepted: bool,
    pub problems: Vec<String>,
    pub artifacts: Vec<Artifact>,
}

/// Validate a subagent result before the parent accepts it.
///
/// Rules, in order of importance:
///
/// - a blocker artifact means the work is not done;
/// - a write role that was given verification requirements and ran none of
///   `test`, `verify`, or `bash` has no evidence, so success is not accepted;
/// - an empty summary or empty last output is an invalid result;
/// - an explicit outcome error is never accepted as success.
pub fn validate_outcome(
    role: AgentRole,
    requirements: &[String],
    outcome: &SubagentOutcome,
) -> OutcomeValidation {
    let artifacts = outcome.artifacts.clone();
    let mut problems = Vec::new();
    if let Some(error) = &outcome.error {
        if !outcome.success {
            problems.push(format!("agent reported: {error}"));
        }
    }
    if artifacts.iter().any(|a| a.kind == ArtifactKind::Blocker) {
        problems.push("a blocker artifact was posted".into());
    }
    if outcome.success && outcome.summary.trim().is_empty() {
        problems.push("the result summary was empty".into());
    }
    if outcome.success && role.writes_files() && !requirements.is_empty() {
        let verified = outcome
            .tools_used
            .iter()
            .any(|tool| matches!(tool.as_str(), "test" | "verify" | "bash"));
        let reported = artifacts
            .iter()
            .any(|artifact| artifact.kind == ArtifactKind::TestResult);
        if !verified && !reported {
            problems.push(format!(
                "no evidence: the task required {} but no test, verify, or bash call ran",
                requirements.join(", ")
            ));
        }
    }
    if outcome.success && role.writes_files() && outcome.turns > 0 && outcome.tool_calls == 0 {
        problems.push("a write task completed without making a single tool call".into());
    }
    OutcomeValidation {
        accepted: problems.is_empty() && outcome.success,
        problems,
        artifacts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Usage;

    fn artifact(kind: ArtifactKind, title: &str) -> Artifact {
        Artifact::new(kind, "t1", "research", title)
    }

    #[test]
    fn posts_and_validates_artifacts() {
        let board = ArtifactBoard::new(None);
        let id = board
            .post(artifact(ArtifactKind::Research, "plan lives in plan.rs"))
            .unwrap();
        assert_eq!(id, "a1");
        assert_eq!(board.len(), 1);
        assert_eq!(board.of_kind(ArtifactKind::Research).len(), 1);
        assert_eq!(board.for_task("t1").len(), 1);
        assert!(board.render().contains("research"));
    }

    #[test]
    fn rejects_empty_and_incomplete_artifacts() {
        let board = ArtifactBoard::new(None);
        let empty = Artifact::new(ArtifactKind::Research, "t1", "research", "");
        assert!(board.post(empty).is_err());

        let mut result = Artifact::new(ArtifactKind::TestResult, "t1", "testing", "cargo test");
        assert!(board.post(result.clone()).is_err());
        result.data = json!({ "ok": true, "command": "cargo test" });
        assert!(board.post(result).is_ok());

        let mut ownership = Artifact::new(ArtifactKind::Ownership, "t1", "planning", "owns");
        assert!(board.post(ownership.clone()).is_err());
        ownership.data = json!({ "files": ["src/a.rs"] });
        assert!(board.post(ownership).is_ok());
        assert_eq!(board.ownership(), vec![("src/a.rs".into(), "t1".into())]);
    }

    #[test]
    fn parses_fenced_and_inline_artifacts() {
        let text = "Done.\n```harmus-artifact\n{\"kind\":\"research\",\"title\":\"plan is in plan.rs\",\"data\":{\"files\":[\"plan.rs\"]}}\n```\n";
        let artifacts = parse_artifacts(text, "t2", "research");
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].kind, ArtifactKind::Research);
        assert_eq!(artifacts[0].task_id, "t2");
        assert_eq!(artifacts[0].files(), vec!["plan.rs".to_string()]);

        let inline =
            "note\n{\"artifacts\":[{\"kind\":\"blocker\",\"title\":\"missing credentials\"}]}";
        let artifacts = parse_artifacts(inline, "t3", "coding");
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].kind, ArtifactKind::Blocker);
    }

    #[test]
    fn an_echoed_task_prompt_does_not_fabricate_artifacts() {
        // The orchestrator's prompt shows sample artifacts. A model that echoes
        // the prompt must not be credited with coordination facts, and in
        // particular must not post a blocker that fails its own task.
        let prompt = crate::orchestrator::prompt_examples(crate::subagent::AgentRole::Research);
        assert!(prompt.contains("harmus-artifact-example"), "{prompt}");
        assert!(parse_artifacts(&prompt, "t1", "research").is_empty());
        let echoed = format!("here is your prompt again:\n{prompt}");
        assert!(parse_artifacts(&echoed, "t1", "research").is_empty());
    }

    #[test]
    fn plain_text_is_not_an_artifact() {
        assert!(
            parse_artifacts("I reviewed the code and it looks fine.", "t1", "review").is_empty()
        );
    }

    #[test]
    fn ownership_conflicts_only_between_independent_tasks() {
        let board = ArtifactBoard::new(None);
        let mut a = Artifact::new(ArtifactKind::Ownership, "t1", "planning", "t1 files");
        a.data = json!({ "files": ["src/lib.rs"] });
        board.post(a).unwrap();
        let mut b = Artifact::new(ArtifactKind::Ownership, "t2", "planning", "t2 files");
        b.data = json!({ "files": ["src/lib.rs"] });
        board.post(b).unwrap();
        assert_eq!(board.ownership_conflicts(|_, _| true).len(), 1);
        assert!(board.ownership_conflicts(|_, _| false).is_empty());

        // The same task claiming the same file twice is not a conflict.
        let mut again = Artifact::new(ArtifactKind::Ownership, "t1", "planning", "t1 again");
        again.data = json!({ "files": ["src/lib.rs"] });
        board.post(again).unwrap();
        let conflicts = board.ownership_conflicts(|_, _| true);
        assert_eq!(conflicts.len(), 1, "{conflicts:?}");
        assert_eq!(conflicts[0].1, "t1");
        assert_eq!(conflicts[0].2, "t2");
    }

    fn outcome(tools: &[&str], summary: &str) -> SubagentOutcome {
        SubagentOutcome {
            role: "coding".into(),
            summary: summary.into(),
            turns: 2,
            tool_calls: tools.len() as u32,
            tools_used: tools.iter().map(|s| s.to_string()).collect(),
            success: true,
            cancelled: false,
            timed_out: false,
            stalled: false,
            usage: Usage::default(),
            files_changed: vec!["a.rs".into()],
            artifacts: Vec::new(),
            evidence: Vec::new(),
            scope_violations: Vec::new(),
            error: None,
        }
    }

    #[test]
    fn validation_requires_evidence_for_write_roles() {
        let mut result = outcome(&["read", "write"], "implemented it");
        let validation = validate_outcome(AgentRole::Coding, &["cargo test".into()], &result);
        assert!(!validation.accepted);
        assert!(
            validation.problems[0].contains("no evidence"),
            "{validation:?}"
        );

        result = outcome(&["write", "verify"], "implemented it");
        let validation = validate_outcome(AgentRole::Coding, &["cargo test".into()], &result);
        assert!(validation.accepted, "{validation:?}");

        let read_only = outcome(&["read", "grep"], "found it");
        let validation = validate_outcome(AgentRole::Research, &["cargo test".into()], &read_only);
        assert!(validation.accepted, "{validation:?}");
    }

    #[test]
    fn validation_rejects_blockers_and_empty_results() {
        let mut result = outcome(&["write", "verify"], "done");
        let mut blocker = Artifact::new(ArtifactKind::Blocker, "t1", "coding", "no database");
        blocker.body = "the repository has no database layer".into();
        result.artifacts = vec![blocker];
        let validation = validate_outcome(AgentRole::Coding, &[], &result);
        assert!(!validation.accepted);
        assert!(validation.problems.iter().any(|p| p.contains("blocker")));

        let mut empty = outcome(&["write", "verify"], "");
        empty.summary = String::new();
        let validation = validate_outcome(AgentRole::Coding, &[], &empty);
        assert!(!validation.accepted);
        assert!(validation.problems.iter().any(|p| p.contains("empty")));

        let idle = outcome(&[], "nothing");
        let validation = validate_outcome(AgentRole::Coding, &[], &idle);
        assert!(!validation.accepted, "{validation:?}");
    }

    #[test]
    fn persists_artifacts_as_jsonl() {
        let dir = std::env::temp_dir().join(format!("harmus-art-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let board = ArtifactBoard::for_session(&dir, "s1");
        board
            .post(artifact(ArtifactKind::Decision, "use worktrees"))
            .unwrap();
        board
            .post(artifact(ArtifactKind::Blocker, "no network"))
            .unwrap();
        let path = dir
            .join(crate::AGENT_DIR)
            .join("sessions")
            .join("s1")
            .join("artifacts.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("use worktrees"));
        assert!(board.write_error().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
