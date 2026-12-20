//! Failure classification and recovery guidance.
//!
//! A failed tool call is not just an error string: the agent needs to know
//! what kind of failure it is, whether retrying can help, and what to do
//! differently. This module classifies tool and provider failures and
//! produces concise, actionable recovery guidance for the model.

use serde::{Deserialize, Serialize};

/// The category of a failed operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    ShellCommand,
    Compile,
    Test,
    InvalidPatch,
    Provider,
    Interrupted,
    MissingDependency,
    MissingFile,
    InvalidArguments,
    Permission,
    Timeout,
    Cancelled,
    Unknown,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureKind::ShellCommand => "shell_command",
            FailureKind::Compile => "compile",
            FailureKind::Test => "test",
            FailureKind::InvalidPatch => "invalid_patch",
            FailureKind::Provider => "provider",
            FailureKind::Interrupted => "interrupted",
            FailureKind::MissingDependency => "missing_dependency",
            FailureKind::MissingFile => "missing_file",
            FailureKind::InvalidArguments => "invalid_arguments",
            FailureKind::Permission => "permission",
            FailureKind::Timeout => "timeout",
            FailureKind::Cancelled => "cancelled",
            FailureKind::Unknown => "unknown",
        }
    }

    /// Whether repeating the same call could plausibly succeed.
    pub fn retryable(self) -> bool {
        matches!(
            self,
            FailureKind::Provider | FailureKind::Interrupted | FailureKind::Timeout
        )
    }

    /// Actionable next step for the model. This is guidance, not a claim
    /// that the failure is resolved.
    pub fn hint(self) -> &'static str {
        match self {
            FailureKind::ShellCommand => {
                "Read the command output. Check the command syntax, the working directory, and the exit code before retrying. Do not repeat the same command unchanged."
            }
            FailureKind::Compile => {
                "Read the compiler errors, fix the reported file and line, then run the check again. If the error names a missing symbol, inspect the definition first."
            }
            FailureKind::Test => {
                "Read the failing test names and assertions. Fix the implementation or the test, then rerun only the failing tests before running the full suite."
            }
            FailureKind::InvalidPatch => {
                "Read the target file and rebuild the patch with exact context and line numbers. A hunk that does not match writes nothing."
            }
            FailureKind::Provider => {
                "The model provider failed. Check the API key, base URL, rate limit, and network. Retry once if the error is transient; otherwise report it instead of looping."
            }
            FailureKind::Interrupted => {
                "The response was interrupted. Retry once; if it fails again, reduce the request size or switch models."
            }
            FailureKind::MissingDependency => {
                "A command, package, or tool is missing. Install it only if the user asked for dependency changes, or use an available alternative."
            }
            FailureKind::MissingFile => {
                "The path does not exist. Use glob or ls to find the real path before reading or editing it."
            }
            FailureKind::InvalidArguments => {
                "The tool arguments were invalid. Re-issue the call with a valid JSON object and the required fields."
            }
            FailureKind::Permission => {
                "Permission was denied. Do not try to bypass it. Report the permission problem and ask the user, or choose a path inside the workspace."
            }
            FailureKind::Timeout => {
                "The operation timed out. Narrow the command or test selection, increase the timeout only when justified, and avoid repeating the same long-running call."
            }
            FailureKind::Cancelled => {
                "The operation was cancelled. Do not retry unless the user asks."
            }
            FailureKind::Unknown => {
                "Inspect the output before retrying. If the cause is unclear, gather more information instead of repeating the same call."
            }
        }
    }
}

/// A classified failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Failure {
    pub kind: FailureKind,
    pub tool: String,
    pub summary: String,
}

impl Failure {
    pub fn hint(&self) -> &'static str {
        self.kind.hint()
    }

    /// Guidance appended to the model-facing tool result.
    pub fn guidance(&self) -> String {
        format!(
            "\n\n[failure: {}] {}\nRecovery: {}",
            self.kind.as_str(),
            self.summary,
            self.kind.hint()
        )
    }
}

/// Classify a failed tool result. Returns `None` for successful results.
pub fn classify_tool(tool: &str, output: &str, error: bool) -> Option<Failure> {
    if !error {
        return None;
    }
    let kind = classify_kind(tool, output);
    let summary = first_meaningful_line(output);
    Some(Failure {
        kind,
        tool: tool.to_string(),
        summary,
    })
}

fn classify_kind(tool: &str, output: &str) -> FailureKind {
    let lower = output.to_lowercase();
    if lower.contains("cancelled by user") || lower == "cancelled" {
        return FailureKind::Cancelled;
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return FailureKind::Timeout;
    }
    if lower.contains("not valid json")
        || lower.contains("missing required field")
        || lower.contains("tool input must be a json object")
        || lower.contains("unknown status")
        || lower.contains("must be an array")
    {
        return FailureKind::InvalidArguments;
    }
    if lower.contains("permission denied")
        || lower.contains("eacces")
        || lower.contains("operation not permitted")
    {
        return FailureKind::Permission;
    }
    if lower.contains("no such file")
        || lower.contains("cannot read")
        || lower.contains("does not exist")
        || lower.contains("not found: ")
    {
        return FailureKind::MissingFile;
    }
    if lower.contains("command not found")
        || lower.contains("not found in path")
        || lower.contains("modulenotfounderror")
        || lower.contains("cannot find module")
        || lower.contains("no such package")
        || lower.contains("is not installed")
    {
        return FailureKind::MissingDependency;
    }
    if tool == "apply_patch" || (lower.contains("patch") && lower.contains("hunk")) {
        return FailureKind::InvalidPatch;
    }
    if lower.contains("rate limit")
        || lower.contains("authentication failed")
        || lower.contains("transport error")
        || lower.contains("stream ended without a response")
        || lower.contains("provider error")
        || lower.contains("api key")
    {
        return FailureKind::Provider;
    }
    if lower.contains("test result: failed")
        || lower.contains("failed tests/")
        || lower.contains("(fail) ")
        || lower.contains("tests failed")
        || lower.contains("failures:")
    {
        return FailureKind::Test;
    }
    if lower.contains("error[e")
        || lower.contains("error ts")
        || lower.contains("compilation failed")
        || lower.contains("syntax error")
        || lower.contains("type error")
        || lower.contains("cannot find value")
        || lower.contains("cannot find type")
        || lower.contains("expected `")
    {
        return FailureKind::Compile;
    }
    if tool == "bash" {
        return FailureKind::ShellCommand;
    }
    FailureKind::Unknown
}

fn first_meaningful_line(output: &str) -> String {
    output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(240).collect())
        .unwrap_or_else(|| "no error output".to_string())
}

/// A provider failure with model-facing guidance.
pub fn provider_failure(message: &str) -> Failure {
    Failure {
        kind: classify_provider(message),
        tool: "provider".into(),
        summary: first_meaningful_line(message),
    }
}

/// Classify a provider error string for reporting.
pub fn classify_provider(message: &str) -> FailureKind {
    let lower = message.to_lowercase();
    if lower.contains("cancelled") {
        FailureKind::Cancelled
    } else if lower.contains("interrupted")
        || lower.contains("stream ended")
        || lower.contains("incomplete")
    {
        FailureKind::Interrupted
    } else if lower.contains("timed out") || lower.contains("timeout") {
        FailureKind::Timeout
    } else {
        FailureKind::Provider
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_errors_are_normalized() {
        let failure = provider_failure("connection reset by peer");
        assert_eq!(failure.kind, FailureKind::Provider);
        assert!(failure.guidance().contains("API key"));
        assert_eq!(
            provider_failure("rate limit reached (429)").kind,
            FailureKind::Provider
        );
    }

    #[test]
    fn classifies_common_failures() {
        assert_eq!(
            classify_tool("bash", "sh: foo: command not found", true)
                .unwrap()
                .kind,
            FailureKind::MissingDependency
        );
        assert_eq!(
            classify_tool("read", "read: no such file: a.rs", true)
                .unwrap()
                .kind,
            FailureKind::MissingFile
        );
        assert_eq!(
            classify_tool("edit", "edit: old_string not found", true)
                .unwrap()
                .kind,
            FailureKind::Unknown
        );
        assert_eq!(
            classify_tool("apply_patch", "apply_patch: hunk failed", true)
                .unwrap()
                .kind,
            FailureKind::InvalidPatch
        );
        assert_eq!(
            classify_tool("test", "test result: FAILED. 1 passed; 1 failed", true)
                .unwrap()
                .kind,
            FailureKind::Test
        );
        assert_eq!(
            classify_tool("bash", "error[E0425]: cannot find value `x`", true)
                .unwrap()
                .kind,
            FailureKind::Compile
        );
        assert_eq!(
            classify_tool("bash", "operation timed out", true)
                .unwrap()
                .kind,
            FailureKind::Timeout
        );
        assert_eq!(
            classify_tool("write", "write: missing required field `content`", true)
                .unwrap()
                .kind,
            FailureKind::InvalidArguments
        );
    }

    #[test]
    fn success_is_not_a_failure() {
        assert!(classify_tool("bash", "exit code 0", false).is_none());
    }

    #[test]
    fn guidance_is_actionable_and_marks_the_kind() {
        let failure = classify_tool("bash", "rm: permission denied", true).unwrap();
        let text = failure.guidance();
        assert!(text.contains("failure: permission"));
        assert!(text.contains("Recovery:"));
        assert!(text.contains("Do not try to bypass"));
    }

    #[test]
    fn provider_errors_are_classified() {
        assert_eq!(
            classify_provider("stream ended without a response"),
            FailureKind::Interrupted
        );
        assert_eq!(classify_provider("cancelled"), FailureKind::Cancelled);
        assert_eq!(
            classify_provider("rate limit reached"),
            FailureKind::Provider
        );
        assert!(FailureKind::Provider.retryable());
        assert!(!FailureKind::Compile.retryable());
    }
}
