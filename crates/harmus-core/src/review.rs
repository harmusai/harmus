//! Code review mode: inspect a diff without modifying anything.
//!
//! Findings come from two sources:
//! 1. deterministic checks over added lines (conflict markers, secrets,
//!    debug output, unchecked errors, unsafe code, missing tests);
//! 2. one bounded model request that sees the diff and repository metadata.
//!
//! Review never offers tools to the model, so it cannot write files. Every
//! finding must name a file and, where possible, a line.

use crate::config::Config;
use crate::providers::{ChatRequest, Provider};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const MAX_DIFF_BYTES: usize = 200 * 1024;
const MAX_MODEL_DIFF_BYTES: usize = 120 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Low,
    Medium,
    High,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Low => "low",
            Severity::Medium => "medium",
            Severity::High => "high",
        }
    }

    pub fn parse(raw: &str) -> Severity {
        match raw.trim().to_lowercase().as_str() {
            "high" | "critical" | "blocker" => Severity::High,
            "medium" | "major" | "warning" => Severity::Medium,
            "low" | "minor" => Severity::Low,
            _ => Severity::Info,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Correctness,
    Regression,
    Security,
    ErrorHandling,
    Performance,
    Maintainability,
    Duplication,
    Testing,
    Requirements,
    Other,
}

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Category::Correctness => "correctness",
            Category::Regression => "regression",
            Category::Security => "security",
            Category::ErrorHandling => "error_handling",
            Category::Performance => "performance",
            Category::Maintainability => "maintainability",
            Category::Duplication => "duplication",
            Category::Testing => "testing",
            Category::Requirements => "requirements",
            Category::Other => "other",
        }
    }

    pub fn parse(raw: &str) -> Category {
        match raw.trim().to_lowercase().replace('-', "_").as_str() {
            "correctness" | "bug" => Category::Correctness,
            "regression" => Category::Regression,
            "security" => Category::Security,
            "error_handling" | "error" => Category::ErrorHandling,
            "performance" | "perf" => Category::Performance,
            "maintainability" | "style" => Category::Maintainability,
            "duplication" | "duplicate" => Category::Duplication,
            "testing" | "tests" => Category::Testing,
            "requirements" | "task" => Category::Requirements,
            _ => Category::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    pub severity: Severity,
    pub category: Category,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    pub description: String,
    pub reasoning: String,
    pub suggestion: String,
}

impl Finding {
    pub fn new(
        severity: Severity,
        category: Category,
        file: impl Into<String>,
        line: Option<u64>,
        description: impl Into<String>,
        reasoning: impl Into<String>,
        suggestion: impl Into<String>,
    ) -> Finding {
        Finding {
            severity,
            category,
            file: file.into(),
            line,
            description: description.into(),
            reasoning: reasoning.into(),
            suggestion: suggestion.into(),
        }
    }

    pub fn location(&self) -> String {
        match self.line {
            Some(line) => format!("{}:{line}", self.file),
            None => self.file.clone(),
        }
    }
}

/// The result of one review.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewReport {
    pub findings: Vec<Finding>,
    pub files: Vec<String>,
    pub model_reviewed: bool,
    pub note: String,
    pub at: String,
}

impl ReviewReport {
    pub fn ok(&self) -> bool {
        !self.findings.iter().any(|f| f.severity == Severity::High)
    }

    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let mut high = 0;
        let mut medium = 0;
        let mut low = 0;
        let mut info = 0;
        for finding in &self.findings {
            match finding.severity {
                Severity::High => high += 1,
                Severity::Medium => medium += 1,
                Severity::Low => low += 1,
                Severity::Info => info += 1,
            }
        }
        (high, medium, low, info)
    }

    pub fn summary_line(&self) -> String {
        let (high, medium, low, info) = self.counts();
        if self.findings.is_empty() {
            return "review: no findings".into();
        }
        format!(
            "review: {high} high, {medium} medium, {low} low, {info} info ({} file(s))",
            self.files.len()
        )
    }

    pub fn render(&self) -> String {
        let mut out = format!("{}\n", self.summary_line());
        if !self.note.is_empty() {
            out.push_str(&format!("note: {}\n", self.note));
        }
        if self.findings.is_empty() {
            out.push_str("  no issues found in the reviewed changes\n");
            return out;
        }
        let mut findings = self.findings.clone();
        findings.sort_by_key(|a| std::cmp::Reverse(a.severity));
        for finding in findings {
            out.push_str(&format!(
                "  [{}] {} ({})\n",
                finding.severity.as_str(),
                finding.location(),
                finding.category.as_str()
            ));
            out.push_str(&format!("    {}\n", finding.description));
            if !finding.reasoning.is_empty() {
                out.push_str(&format!("    why: {}\n", finding.reasoning));
            }
            if !finding.suggestion.is_empty() {
                out.push_str(&format!("    fix: {}\n", finding.suggestion));
            }
        }
        out
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

/// The reviewed diff and the files it touches.
#[derive(Debug, Clone)]
pub struct ReviewInput {
    pub diff: String,
    pub files: Vec<String>,
    pub truncated: bool,
}

/// Collect a unified diff for review. Untracked files are included as
/// additions. When the workspace is not a git repository, explicitly named
/// paths are read as additions.
pub fn collect_input(root: &Path, staged: bool, paths: &[String]) -> Result<ReviewInput, String> {
    let mut diff = String::new();
    let mut files: Vec<String> = Vec::new();

    if crate::git::repo_root(root).is_some() {
        let mut args: Vec<&str> = vec!["diff", "--no-color"];
        if staged {
            args.push("--cached");
        }
        if !paths.is_empty() {
            args.push("--");
            for path in paths {
                args.push(path);
            }
        }
        diff.push_str(&crate::git::git(root, &args).unwrap_or_default());

        let status = crate::git::status(root).unwrap_or_default();
        for entry in status {
            if !entry.untracked {
                continue;
            }
            if !paths.is_empty() && !paths.iter().any(|p| p == &entry.path) {
                continue;
            }
            let path = root.join(&entry.path);
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            diff.push_str(&format!(
                "\ndiff --git a/{0} b/{0}\nnew file mode 100644\n--- /dev/null\n+++ b/{0}\n",
                entry.path
            ));
            for line in text.lines() {
                diff.push('+');
                diff.push_str(line);
                diff.push('\n');
            }
            files.push(entry.path.clone());
        }
        for line in diff.lines() {
            if let Some(path) = line.strip_prefix("+++ b/") {
                if !files.contains(&path.to_string()) {
                    files.push(path.to_string());
                }
            }
        }
    } else if !paths.is_empty() {
        for path in paths {
            let abs = if Path::new(path).is_absolute() {
                PathBuf::from(path)
            } else {
                root.join(path)
            };
            let Ok(text) = std::fs::read_to_string(&abs) else {
                continue;
            };
            diff.push_str(&format!(
                "diff --git a/{0} b/{0}\n--- /dev/null\n+++ b/{0}\n",
                path
            ));
            for line in text.lines() {
                diff.push('+');
                diff.push_str(line);
                diff.push('\n');
            }
            files.push(path.clone());
        }
    }

    let truncated = diff.len() > MAX_DIFF_BYTES;
    if truncated {
        diff = crate::util::truncate_str(&diff, MAX_DIFF_BYTES);
    }
    Ok(ReviewInput {
        diff,
        files,
        truncated,
    })
}

/// Deterministic checks over the added lines of a diff.
pub fn static_findings(input: &ReviewInput) -> Vec<Finding> {
    static_findings_at(None, input)
}

/// Static findings with access to the workspace, so test modules and
/// non-source paths can be excluded from line-level rules.
pub fn static_findings_at(root: Option<&Path>, input: &ReviewInput) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut file = String::new();
    let mut new_line = 0u64;
    for line in input.diff.lines() {
        if let Some(path) = line.strip_prefix("+++ b/") {
            file = path.to_string();
            new_line = 0;
            continue;
        }
        if line.starts_with("@@") {
            new_line = parse_hunk_start(line).unwrap_or(new_line);
            continue;
        }
        if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff --git") {
            continue;
        }
        if let Some(added) = line.strip_prefix('+') {
            let current = new_line;
            new_line += 1;
            if file.is_empty() || file == "/dev/null" {
                continue;
            }
            check_added_line(root, &file, current, added, &mut findings);
        } else if !line.starts_with('-') {
            new_line += 1;
        }
    }

    // Changes without tests are worth flagging, but only when source code
    // changed and no test file changed.
    let first_source = input.files.iter().find(|f| {
        let p = Path::new(f);
        !crate::repo::is_test_file(p) && is_source_code(p)
    });
    let test_changed = input
        .files
        .iter()
        .any(|f| crate::repo::is_test_file(Path::new(f)))
        || input.diff.lines().any(|line| {
            line.starts_with('+') && (line.contains("#[test]") || line.contains("#[cfg(test)]"))
        });
    if let (Some(first_source), false) = (first_source, test_changed) {
        findings.push(Finding::new(
            Severity::Low,
            Category::Testing,
            first_source.clone(),
            None,
            "Source files changed without a corresponding test change",
            "Reviewing a change without updated tests makes regressions harder to catch.",
            "Add or update a test that exercises the changed behavior, or state why no test applies.",
        ));
    }

    dedupe(findings)
}

fn parse_hunk_start(line: &str) -> Option<u64> {
    let plus = line.split('+').nth(1)?;
    let start = plus.split([',', ' ']).next()?;
    start.parse::<u64>().ok()
}

fn check_added_line(
    root: Option<&Path>,
    file: &str,
    line: u64,
    text: &str,
    out: &mut Vec<Finding>,
) {
    let trimmed = text.trim();
    let lower = trimmed.to_lowercase();
    let is_test = crate::repo::is_test_file(Path::new(file))
        || root
            .map(|root| line_is_in_test_module(root, file, line))
            .unwrap_or(false);

    if trimmed.starts_with("<<<<<<<")
        || trimmed.starts_with("=======")
        || trimmed.starts_with(">>>>>>>")
    {
        out.push(Finding::new(
            Severity::High,
            Category::Correctness,
            file,
            Some(line),
            "Unresolved merge conflict marker",
            "Conflict markers in committed source break parsing and usually indicate an incomplete merge.",
            "Resolve the conflict and remove the markers.",
        ));
    }
    if contains_secret(trimmed) {
        out.push(Finding::new(
            Severity::High,
            Category::Security,
            file,
            Some(line),
            "Possible hard-coded credential",
            "A credential-shaped literal is being added to source control.",
            "Remove the value, load it from the environment or a secret store, and rotate it if it was real.",
        ));
    }
    if lower.contains("eval(") || lower.contains("new function(") {
        out.push(Finding::new(
            Severity::High,
            Category::Security,
            file,
            Some(line),
            "Dynamic code evaluation",
            "eval and Function execute arbitrary code and are a common injection path.",
            "Replace dynamic evaluation with explicit parsing or a fixed dispatch table.",
        ));
    }
    if lower.contains("unsafe {") {
        out.push(Finding::new(
            Severity::Medium,
            Category::Security,
            file,
            Some(line),
            "Unsafe block added",
            "Unsafe code requires a documented invariant to be sound.",
            "Add a safety comment explaining why the block is sound, or avoid unsafe.",
        ));
    }
    if !is_test
        && (lower.contains(".unwrap()") || lower.contains(".expect("))
        && matches!(crate::repo::language_name(Path::new(file)), "rust")
    {
        out.push(Finding::new(
            Severity::Medium,
            Category::ErrorHandling,
            file,
            Some(line),
            "Unchecked panic in non-test code",
            "unwrap/expect turns a recoverable error into a panic.",
            "Handle the error with `?`, `unwrap_or`, or an explicit match and a clear error.",
        ));
    }
    if lower.contains("panic!(") || lower.contains("todo!(") || lower.contains("unimplemented!(") {
        out.push(Finding::new(
            Severity::Medium,
            Category::Correctness,
            file,
            Some(line),
            "Placeholder or panic path added",
            "panic/todo/unimplemented aborts execution instead of returning an error.",
            "Return an error or implement the path before merging.",
        ));
    }
    if lower.contains("dbg!(") {
        out.push(Finding::new(
            Severity::Low,
            Category::Maintainability,
            file,
            Some(line),
            "Debug output added",
            "Debug prints are usually noise in production paths.",
            "Remove the debug output or route it through the project's logger.",
        ));
    }
    if lower.contains("todo:") || lower.contains("fixme") {
        out.push(Finding::new(
            Severity::Low,
            Category::Maintainability,
            file,
            Some(line),
            "TODO/FIXME added",
            "An unresolved marker was added in this change.",
            "Resolve it now, or link it to a tracked issue with context.",
        ));
    }
    if (lower.contains(": any") || lower.contains("as any"))
        && matches!(
            crate::repo::language_name(Path::new(file)),
            "typescript" | "javascript"
        )
    {
        out.push(Finding::new(
            Severity::Medium,
            Category::Correctness,
            file,
            Some(line),
            "Untyped `any` added",
            "`any` disables type checking at this boundary and hides mistakes.",
            "Use a concrete type, a generic, or `unknown` with validation.",
        ));
    }
    if lower == "except:" || lower == "except exception:" || lower == "catch {" {
        out.push(Finding::new(
            Severity::Medium,
            Category::ErrorHandling,
            file,
            Some(line),
            "Broad or empty exception handler",
            "Catching everything without handling it hides failures.",
            "Catch the specific error, handle it, or re-raise with context.",
        ));
    }
}

/// True when `line` falls inside a `#[cfg(test)]` module in the working
/// copy. Diff-only reviews cannot see that context, so this check is
/// best-effort and silently returns false when the file cannot be read.
fn line_is_in_test_module(root: &Path, file: &str, line: u64) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join(file)) else {
        return false;
    };
    let mut in_tests = false;
    for (index, current) in text.lines().enumerate() {
        if current.trim() == "#[cfg(test)]" {
            in_tests = true;
        }
        if in_tests && index as u64 + 1 >= line {
            return true;
        }
    }
    false
}

fn is_source_code(path: &Path) -> bool {
    matches!(
        crate::repo::language_name(path),
        "rust"
            | "typescript"
            | "javascript"
            | "python"
            | "go"
            | "java"
            | "kotlin"
            | "swift"
            | "c"
            | "cpp"
            | "csharp"
            | "ruby"
            | "php"
    )
}

fn contains_secret(text: &str) -> bool {
    let t = text.trim();
    if t.contains("sk-") && t.len() > 24 {
        return true;
    }
    if t.contains("AKIA") && t.len() > 16 {
        return true;
    }
    if (t.contains("ghp_") || t.contains("github_pat_")) && t.len() > 24 {
        return true;
    }
    if t.contains("-----BEGIN") && t.contains("PRIVATE KEY-----") {
        return true;
    }
    false
}

fn dedupe(findings: Vec<Finding>) -> Vec<Finding> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for finding in findings {
        let key = (
            finding.file.clone(),
            finding.line,
            finding.category,
            finding.description.clone(),
        );
        if seen.insert(key) {
            out.push(finding);
        }
    }
    out
}

/// Parse findings from a model response. Accepts a JSON object with a
/// `findings` array, inside or outside a code fence.
pub fn parse_findings(text: &str) -> Vec<Finding> {
    for candidate in json_candidates(text) {
        let Ok(value) = serde_json::from_str::<Value>(&candidate) else {
            continue;
        };
        let array = value
            .get("findings")
            .and_then(Value::as_array)
            .or_else(|| value.as_array());
        let Some(array) = array else { continue };
        let mut out = Vec::new();
        for item in array {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let file = obj
                .get("file")
                .or_else(|| obj.get("path"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if file.is_empty() {
                continue;
            }
            let description = obj
                .get("description")
                .or_else(|| obj.get("message"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if description.is_empty() {
                continue;
            }
            let severity = obj
                .get("severity")
                .and_then(Value::as_str)
                .map(Severity::parse)
                .unwrap_or(Severity::Info);
            let category = obj
                .get("category")
                .and_then(Value::as_str)
                .map(Category::parse)
                .unwrap_or(Category::Other);
            let line = obj.get("line").and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            });
            let reasoning = obj
                .get("reasoning")
                .or_else(|| obj.get("why"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let suggestion = obj
                .get("suggestion")
                .or_else(|| obj.get("fix"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            out.push(Finding {
                severity,
                category,
                file,
                line,
                description,
                reasoning,
                suggestion,
            });
        }
        if !out.is_empty() {
            return out;
        }
    }
    Vec::new()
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

/// How strictly review findings gate integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GatePolicy {
    /// Findings are reported but never block.
    #[default]
    Advisory,
    /// Any high-severity finding, or a medium finding in a correctness,
    /// security, regression, or requirement category, blocks integration.
    Blocking,
    /// Review is not run.
    Off,
}

impl GatePolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            GatePolicy::Advisory => "advisory",
            GatePolicy::Blocking => "blocking",
            GatePolicy::Off => "off",
        }
    }

    pub fn parse(raw: &str) -> Option<GatePolicy> {
        match raw.trim().to_lowercase().as_str() {
            "off" | "none" => Some(GatePolicy::Off),
            "advisory" | "report" => Some(GatePolicy::Advisory),
            "blocking" | "block" | "strict" => Some(GatePolicy::Blocking),
            _ => None,
        }
    }
}

/// The gate's verdict over a set of findings.
#[derive(Debug, Clone, Default)]
pub struct GateDecision {
    pub blocked: bool,
    pub blocking: Vec<Finding>,
    pub summary: String,
}

/// Apply a gate policy to findings. A finding blocks only when the policy is
/// blocking and the finding is severe enough; speculation is not treated as a
/// defect, so an empty finding list always passes.
pub fn gate(policy: GatePolicy, findings: &[Finding]) -> GateDecision {
    if policy != GatePolicy::Blocking {
        return GateDecision {
            blocked: false,
            blocking: Vec::new(),
            summary: match policy {
                GatePolicy::Off => "review gate off".into(),
                _ => format!("{} finding(s), advisory only", findings.len()),
            },
        };
    }
    let blocking: Vec<Finding> = findings
        .iter()
        .filter(|finding| match finding.severity {
            Severity::High => true,
            Severity::Medium => matches!(
                finding.category,
                Category::Correctness
                    | Category::Security
                    | Category::Regression
                    | Category::Requirements
            ),
            _ => false,
        })
        .cloned()
        .collect();
    let blocked = !blocking.is_empty();
    let summary = if blocked {
        format!(
            "review gate blocked integration on {} finding(s): {}",
            blocking.len(),
            blocking
                .iter()
                .take(3)
                .map(|finding| format!(
                    "{}({}) {}",
                    finding.severity.as_str(),
                    finding.category.as_str(),
                    finding.description
                ))
                .collect::<Vec<_>>()
                .join("; ")
        )
    } else {
        format!(
            "review gate passed ({} finding(s), none blocking)",
            findings.len()
        )
    };
    GateDecision {
        blocked,
        blocking,
        summary,
    }
}

/// Run a review: deterministic checks first, then one model pass with no
/// tools. A provider failure is reported in `note`; it never aborts the
/// deterministic findings.
#[allow(clippy::too_many_arguments)]
pub fn review(
    root: &Path,
    config: &Config,
    provider: &dyn Provider,
    staged: bool,
    paths: &[String],
    focus: &str,
    cancel: &AtomicBool,
) -> Result<ReviewReport, String> {
    let input = collect_input(root, staged, paths)?;
    let mut findings = static_findings_at(Some(root), &input);
    let overview = crate::repo::overview(root);
    let impact = crate::repo::impact(root, &input.files, 2);
    for dependent in impact
        .dependents
        .iter()
        .filter(|path| !crate::repo::is_test_file(Path::new(path)))
        .take(10)
    {
        findings.push(Finding::new(
            Severity::Info,
            Category::Regression,
            dependent,
            None,
            "Dependent module may be affected",
            "This file imports a module changed in the reviewed diff.",
            "Run or add tests covering this dependent module.",
        ));
    }
    findings = dedupe(findings);

    let mut note = String::new();
    let mut model_reviewed = false;
    if input.diff.trim().is_empty() {
        note = "no changes to review".to_string();
    } else if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        note = "cancelled before model review".to_string();
    } else {
        let prompt = review_prompt(&input, &overview, focus);
        let messages = vec![crate::types::Message::user_text(prompt)];
        let request = ChatRequest {
            messages: &messages,
            system: review_system(),
            tools: &[],
            max_tokens: config.max_output_tokens.min(6000),
        };
        let mut emit = |_event: crate::types::StreamEvent| {};
        match provider.chat(&request, &mut emit, cancel) {
            Ok(turn) => {
                let parsed = parse_findings(&turn.text);
                if parsed.is_empty() {
                    note = "model review returned no structured findings".to_string();
                } else {
                    model_reviewed = true;
                    findings.extend(parsed);
                }
            }
            Err(e) => {
                note = format!(
                    "model review unavailable: {}",
                    crate::security::redact_secrets(&e)
                );
            }
        }
    }

    Ok(ReviewReport {
        findings: dedupe(findings),
        files: input.files,
        model_reviewed,
        note,
        at: crate::util::timestamp_iso(),
    })
}

fn review_system() -> &'static str {
    "You are Harmus in code review mode. You review a diff without modifying files. \
Report only concrete, technically justified problems in the changed lines. Do not invent issues, \
do not comment on unrelated code, and do not speculate about behavior you cannot see. \
If the diff looks correct, return an empty findings array. \
Respond with a single JSON object and no prose outside it."
}

fn review_prompt(input: &ReviewInput, overview: &crate::repo::RepoOverview, focus: &str) -> String {
    let focus = if focus.trim().is_empty() {
        "general correctness, regressions, security, error handling, performance, and missing tests"
    } else {
        focus.trim()
    };
    format!(
        "Review this change.\n\nFocus: {focus}\n\nRepository: {}\n\nChanged files:\n{}\n\nDiff:\n{}\n\n\
Return JSON exactly in this shape:\n\
{{\"findings\":[{{\"severity\":\"high|medium|low|info\",\"category\":\"correctness|regression|security|error_handling|performance|maintainability|duplication|testing|requirements|other\",\"file\":\"path\",\"line\":123,\"description\":\"one sentence\",\"reasoning\":\"technical reason\",\"suggestion\":\"concrete fix\"}}]}}\n\
Omit `line` when unknown. Return an empty findings array when there is nothing concrete to report.",
        overview.summary_line(),
        input
            .files
            .iter()
            .take(40)
            .map(|f| format!("- {f}"))
            .collect::<Vec<_>>()
            .join("\n"),
        crate::util::truncate_str(&input.diff, MAX_MODEL_DIFF_BYTES)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff_input() -> ReviewInput {
        ReviewInput {
            diff: "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,2 +1,3 @@\n fn main() {\n+    let x = do_thing().unwrap();\n+    dbg!(x);\n }\n".into(),
            files: vec!["src/a.rs".into()],
            truncated: false,
        }
    }

    #[test]
    fn static_checks_find_concrete_added_lines() {
        let findings = static_findings(&diff_input());
        assert!(findings
            .iter()
            .any(|f| f.description.contains("Unchecked panic") && f.line == Some(2)));
        assert!(findings
            .iter()
            .any(|f| f.description.contains("Debug output") && f.line == Some(3)));
        assert!(findings.iter().any(|f| f.category == Category::Testing));
    }

    #[test]
    fn inline_test_modules_count_as_test_changes() {
        let input = ReviewInput {
            diff: "+++ b/src/a.rs\n@@ -1,2 +1,5 @@\n+fn helper() {}\n+#[cfg(test)]\n+mod tests { #[test] fn works() {} }\n".into(),
            files: vec!["src/a.rs".into()],
            truncated: false,
        };
        let findings = static_findings(&input);
        assert!(!findings.iter().any(|f| f.category == Category::Testing));
    }

    #[test]
    fn static_checks_flag_conflicts_and_secrets() {
        let input = ReviewInput {
            diff: "+++ b/src/a.ts\n@@ -1,1 +1,2 @@\n+const key = \"sk-abcdefghijklmnopqrstuvwx\";\n+<<<<<<< HEAD\n".into(),
            files: vec!["src/a.ts".into()],
            truncated: false,
        };
        let findings = static_findings(&input);
        assert!(findings
            .iter()
            .any(|f| f.severity == Severity::High && f.category == Category::Security));
        assert!(findings
            .iter()
            .any(|f| f.severity == Severity::High && f.description.contains("conflict")));
    }

    #[test]
    fn parses_model_findings_from_fenced_json() {
        let text = "```json\n{\"findings\":[{\"severity\":\"high\",\"category\":\"security\",\"file\":\"a.ts\",\"line\":4,\"description\":\"Injection\",\"reasoning\":\"untrusted input\",\"suggestion\":\"validate\"}]}\n```";
        let findings = parse_findings(text);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, Severity::High);
        assert_eq!(findings[0].category, Category::Security);
        assert_eq!(findings[0].line, Some(4));
    }

    #[test]
    fn ignores_findings_without_file_or_description() {
        let findings = parse_findings("{\"findings\":[{\"severity\":\"high\"},{\"file\":\"a\"}]}");
        assert!(findings.is_empty());
    }

    #[test]
    fn report_renders_and_gates_on_high_severity() {
        let finding = Finding::new(
            Severity::High,
            Category::Security,
            "a.rs",
            Some(1),
            "bad",
            "why",
            "fix",
        );
        let report = ReviewReport {
            findings: vec![finding],
            files: vec!["a.rs".into()],
            model_reviewed: false,
            note: String::new(),
            at: String::new(),
        };
        assert!(!report.ok());
        assert!(report.render().contains("[high] a.rs:1"));
        assert!(report.summary_line().contains("1 high"));
    }
}
