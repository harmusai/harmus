//! Self-verification: detect the project's checks, run them, and report
//! structured results so the agent can fix failures instead of claiming
//! success.

use crate::config::VerifySettings;
use crate::process::{run_shell, ShellOutcome};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// The kind of project detected at the workspace root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectKind {
    Rust,
    Node,
    Go,
    Python,
    Unknown,
}

impl ProjectKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ProjectKind::Rust => "rust",
            ProjectKind::Node => "node",
            ProjectKind::Go => "go",
            ProjectKind::Python => "python",
            ProjectKind::Unknown => "unknown",
        }
    }
}

/// Detected project commands.
#[derive(Debug, Clone)]
pub struct ProjectProfile {
    pub kind: ProjectKind,
    pub root: PathBuf,
    /// Compile/lint checks used by `verify` and automatic verification.
    pub verify_commands: Vec<String>,
    /// Test commands used by the `test` tool.
    pub test_commands: Vec<String>,
}

/// Detect the project type and its commands. Explicit settings override
/// detection.
pub fn detect(root: &Path, settings: &VerifySettings) -> ProjectProfile {
    let kind = if root.join("Cargo.toml").is_file() {
        ProjectKind::Rust
    } else if root.join("package.json").is_file() {
        ProjectKind::Node
    } else if root.join("go.mod").is_file() {
        ProjectKind::Go
    } else if root.join("pyproject.toml").is_file()
        || root.join("setup.py").is_file()
        || root.join("requirements.txt").is_file()
    {
        ProjectKind::Python
    } else {
        ProjectKind::Unknown
    };

    let (mut verify_commands, mut test_commands) = match kind {
        ProjectKind::Rust => (
            vec!["cargo check --all-targets --quiet".to_string()],
            vec!["cargo test --quiet".to_string()],
        ),
        ProjectKind::Node => node_commands(root),
        ProjectKind::Go => (
            vec!["go vet ./...".to_string()],
            vec!["go test ./...".to_string()],
        ),
        ProjectKind::Python => python_commands(root),
        ProjectKind::Unknown => make_commands(root),
    };

    if !settings.commands.is_empty() {
        verify_commands = settings.commands.clone();
    }
    if !settings.test_commands.is_empty() {
        test_commands = settings.test_commands.clone();
    }

    ProjectProfile {
        kind,
        root: root.to_path_buf(),
        verify_commands,
        test_commands,
    }
}

pub fn uses_bun(root: &Path) -> bool {
    if root.join("bun.lock").is_file()
        || root.join("bun.lockb").is_file()
        || root.join("bunfig.toml").is_file()
    {
        return true;
    }
    let pkg = std::fs::read_to_string(root.join("package.json")).unwrap_or_default();
    pkg.contains("\"packageManager\": \"bun") || pkg.contains("\"packageManager\":\"bun")
}

pub fn package_scripts(root: &Path) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(root.join("package.json")) else {
        return out;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return out;
    };
    if let Some(scripts) = value.get("scripts").and_then(serde_json::Value::as_object) {
        for (name, cmd) in scripts {
            if let Some(cmd) = cmd.as_str() {
                out.insert(name.clone(), cmd.to_string());
            }
        }
    }
    out
}

fn node_commands(root: &Path) -> (Vec<String>, Vec<String>) {
    let scripts = package_scripts(root);
    let runner = if uses_bun(root) {
        "bun run"
    } else {
        "npm run --silent"
    };
    let mut verify = Vec::new();
    for name in ["typecheck", "lint", "check", "build"] {
        if scripts.contains_key(name) {
            verify.push(format!("{runner} {name}"));
        }
    }
    if verify.is_empty() && root.join("tsconfig.json").is_file() {
        let tsc = root.join("node_modules/.bin/tsc");
        if tsc.is_file() {
            verify.push("node_modules/.bin/tsc --noEmit".to_string());
        }
    }

    let mut test = Vec::new();
    if scripts.contains_key("test") {
        test.push(format!("{runner} test"));
    } else if uses_bun(root) {
        test.push("bun test".to_string());
    } else if root.join("node_modules/.bin/vitest").is_file() {
        test.push("node_modules/.bin/vitest run".to_string());
    } else if root.join("node_modules/.bin/jest").is_file() {
        test.push("node_modules/.bin/jest".to_string());
    }
    (verify, test)
}

fn python_commands(root: &Path) -> (Vec<String>, Vec<String>) {
    let mut verify = Vec::new();
    if command_exists("ruff") {
        verify.push("ruff check .".to_string());
    }
    let has_tests = root.join("tests").is_dir()
        || root.join("test").is_dir()
        || root.join("pytest.ini").is_file()
        || root.join("conftest.py").is_file();
    let mut test = Vec::new();
    if has_tests {
        if command_exists("pytest") {
            test.push("pytest -q".to_string());
        } else if command_exists("python3") {
            test.push("python3 -m pytest -q".to_string());
        } else if command_exists("python") {
            test.push("python -m pytest -q".to_string());
        }
    }
    (verify, test)
}

/// Fall back to a Makefile when no language manifest is present. Only the
/// conventional `check`/`lint` and `test` targets are used.
fn make_commands(root: &Path) -> (Vec<String>, Vec<String>) {
    let Ok(text) = std::fs::read_to_string(root.join("Makefile")) else {
        return (Vec::new(), Vec::new());
    };
    let has_target = |name: &str| {
        text.lines().any(|line| {
            line.strip_prefix(name)
                .and_then(|rest| rest.strip_prefix(':'))
                .is_some()
        })
    };
    let verify = if has_target("check") {
        vec!["make check".to_string()]
    } else if has_target("lint") {
        vec!["make lint".to_string()]
    } else {
        Vec::new()
    };
    let test = if has_target("test") {
        vec!["make test".to_string()]
    } else {
        Vec::new()
    };
    (verify, test)
}

/// Whether an executable is on PATH.
pub fn command_exists(name: &str) -> bool {
    std::process::Command::new(name)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// One verification command and its result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandOutcome {
    pub command: String,
    pub ok: bool,
    pub exit: Option<i32>,
    pub output: String,
    pub duration_ms: u64,
    pub timed_out: bool,
}

impl CommandOutcome {
    fn from_shell(command: &str, outcome: ShellOutcome) -> CommandOutcome {
        CommandOutcome {
            command: command.to_string(),
            ok: outcome.success(),
            exit: outcome.exit,
            output: outcome.output,
            duration_ms: outcome.duration_ms,
            timed_out: outcome.timed_out,
        }
    }
}

/// Structured verification result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationReport {
    pub ok: bool,
    /// True when no check commands apply to this project.
    pub skipped: bool,
    pub commands: Vec<CommandOutcome>,
    pub at: String,
}

impl VerificationReport {
    pub fn not_run() -> VerificationReport {
        VerificationReport {
            ok: true,
            skipped: true,
            commands: Vec::new(),
            at: crate::util::timestamp_iso(),
        }
    }

    pub fn summary_line(&self) -> String {
        if self.skipped {
            return "verification: not run (no checks detected)".into();
        }
        let failed = self.commands.iter().filter(|c| !c.ok).count();
        if failed == 0 {
            format!("verification: passed ({} check(s))", self.commands.len())
        } else {
            format!(
                "verification: FAILED ({failed} of {} check(s))",
                self.commands.len()
            )
        }
    }

    pub fn render(&self) -> String {
        let mut out = format!("{}\n", self.summary_line());
        for command in &self.commands {
            let mark = if command.ok { "ok" } else { "FAIL" };
            out.push_str(&format!(
                "  [{mark}] {} (exit {:?}, {})\n",
                command.command,
                command.exit,
                crate::util::format_duration_ms(command.duration_ms)
            ));
            if !command.ok {
                for line in command.output.lines().take(40) {
                    out.push_str(&format!("      {line}\n"));
                }
                if command.output.lines().count() > 40 {
                    out.push_str("      …\n");
                }
            }
        }
        out
    }
}

/// Which checks apply to a set of changed files.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckPlan {
    pub commands: Vec<String>,
    /// Checks deliberately not run, with the reason.
    pub skipped: Vec<String>,
    /// One-line explanation of why this plan applies.
    pub reason: String,
}

impl CheckPlan {
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }
}

/// Choose checks based on what changed.
///
/// Documentation-only changes run no build checks. Source changes run the
/// project's compile/lint and test commands. Manifest and configuration
/// changes are treated as code because they can break the build. When the
/// changed files do not match the detected project, the project's checks run
/// anyway: a wrong guess is safer than skipping verification.
pub fn checks_for_paths(profile: &ProjectProfile, paths: &[String]) -> CheckPlan {
    let mut kinds: std::collections::BTreeSet<&'static str> = std::collections::BTreeSet::new();
    for path in paths {
        kinds.insert(classify_change(path));
    }
    // Only a documentation-only change skips checks. Unknown file types are
    // treated as code: skipping verification is the expensive mistake.
    let code_changed = kinds.iter().any(|kind| *kind != "docs");
    if !code_changed {
        let reason = if kinds.is_empty() {
            "no files changed"
        } else {
            "documentation-only change"
        };
        return CheckPlan {
            commands: Vec::new(),
            skipped: profile
                .verify_commands
                .iter()
                .chain(profile.test_commands.iter())
                .map(|command| format!("{command} — {reason}"))
                .collect(),
            reason: reason.to_string(),
        };
    }
    let mut commands = profile.verify_commands.clone();
    for command in &profile.test_commands {
        if !commands.contains(command) {
            commands.push(command.clone());
        }
    }
    let reason = format!(
        "changed: {}",
        kinds.into_iter().collect::<Vec<_>>().join(", ")
    );
    CheckPlan {
        commands,
        skipped: Vec::new(),
        reason,
    }
}

fn classify_change(path: &str) -> &'static str {
    let lower = path.to_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    if matches!(
        file,
        "cargo.toml" | "cargo.lock" | "package.json" | "bun.lock" | "bun.lockb"
    ) {
        return "manifest";
    }
    if matches!(
        file,
        "pyproject.toml" | "requirements.txt" | "setup.py" | "go.mod" | "go.sum"
    ) {
        return "manifest";
    }
    match lower.rsplit('.').next().unwrap_or("") {
        "rs" => "rust",
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => "node",
        "py" | "pyi" => "python",
        "go" => "go",
        "md" | "mdx" | "rst" => "docs",
        "toml" | "yaml" | "yml" | "json" | "ini" | "cfg" => "config",
        _ => {
            if lower.starts_with("docs/") {
                "docs"
            } else {
                "other"
            }
        }
    }
}

/// Run the commands selected by a check plan.
pub fn run_check_plan(
    plan: &CheckPlan,
    cwd: &Path,
    cancel: &AtomicBool,
    timeout: Duration,
) -> VerificationReport {
    run_commands(&plan.commands, cwd, cancel, timeout)
}

/// Run every verify command in order. A command that times out or is
/// cancelled stops the run.
pub fn run_verification(
    profile: &ProjectProfile,
    cwd: &Path,
    cancel: &AtomicBool,
    timeout: Duration,
) -> VerificationReport {
    let mut commands = profile.verify_commands.clone();
    for command in &profile.test_commands {
        if !commands.contains(command) {
            commands.push(command.clone());
        }
    }
    run_commands(&commands, cwd, cancel, timeout)
}

/// Run test commands.
pub fn run_tests(
    profile: &ProjectProfile,
    cwd: &Path,
    cancel: &AtomicBool,
    timeout: Duration,
) -> VerificationReport {
    run_commands(&profile.test_commands, cwd, cancel, timeout)
}

fn run_commands(
    commands: &[String],
    cwd: &Path,
    cancel: &AtomicBool,
    timeout: Duration,
) -> VerificationReport {
    if commands.is_empty() {
        return VerificationReport::not_run();
    }
    let mut outcomes = Vec::new();
    for command in commands {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            outcomes.push(CommandOutcome {
                command: command.clone(),
                ok: false,
                exit: None,
                output: "cancelled".into(),
                duration_ms: 0,
                timed_out: false,
            });
            break;
        }
        match run_shell(command, cwd, Some(timeout), cancel, &[], 40 * 1024) {
            Ok(outcome) => {
                let stop = outcome.timed_out || outcome.cancelled;
                outcomes.push(CommandOutcome::from_shell(command, outcome));
                if stop {
                    break;
                }
            }
            Err(e) => {
                outcomes.push(CommandOutcome {
                    command: command.clone(),
                    ok: false,
                    exit: None,
                    output: e,
                    duration_ms: 0,
                    timed_out: false,
                });
                break;
            }
        }
    }
    let ok = outcomes.iter().all(|c| c.ok);
    VerificationReport {
        ok,
        skipped: false,
        commands: outcomes,
        at: crate::util::timestamp_iso(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VerifySettings;

    fn profile() -> ProjectProfile {
        ProjectProfile {
            kind: ProjectKind::Rust,
            root: ".".into(),
            verify_commands: vec!["cargo check".into(), "cargo clippy".into()],
            test_commands: vec!["cargo test".into()],
        }
    }

    #[test]
    fn documentation_only_changes_skip_checks() {
        let plan = checks_for_paths(
            &profile(),
            &["docs/architecture.md".into(), "README.md".into()],
        );
        assert!(plan.is_empty());
        assert_eq!(plan.reason, "documentation-only change");
        assert!(!plan.skipped.is_empty());
    }

    #[test]
    fn source_changes_run_build_and_tests() {
        let plan = checks_for_paths(&profile(), &["crates/core/src/plan.rs".into()]);
        assert_eq!(
            plan.commands,
            vec!["cargo check", "cargo clippy", "cargo test"]
        );
        assert!(plan.reason.contains("rust"), "{}", plan.reason);
    }

    #[test]
    fn manifests_and_unknown_files_are_treated_as_code() {
        for path in ["Cargo.toml", "scripts/deploy.sh", "data.txt"] {
            let plan = checks_for_paths(&profile(), &[path.to_string()]);
            assert!(!plan.is_empty(), "{path} should run checks");
        }
    }

    #[test]
    fn mixed_documentation_and_code_runs_checks() {
        let plan = checks_for_paths(&profile(), &["README.md".into(), "src/lib.rs".into()]);
        assert!(!plan.is_empty());
    }

    #[test]
    fn detects_projects() {
        let dir = std::env::temp_dir().join(format!("harmus-verify-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            detect(&dir, &VerifySettings::default()).kind,
            ProjectKind::Unknown
        );

        std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        let profile = detect(&dir, &VerifySettings::default());
        assert_eq!(profile.kind, ProjectKind::Rust);
        assert!(profile
            .verify_commands
            .iter()
            .any(|c| c.contains("cargo check")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_override_commands() {
        let dir = std::env::temp_dir().join(format!("harmus-verify-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        let settings = VerifySettings {
            auto: true,
            commands: vec!["true".into()],
            test_commands: vec!["true --test".into()],
            timeout_secs: 30,
        };
        let profile = detect(&dir, &settings);
        assert_eq!(profile.verify_commands, vec!["true".to_string()]);
        assert_eq!(profile.test_commands, vec!["true --test".to_string()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn runs_and_reports_failures() {
        let dir = std::env::temp_dir();
        let cancel = AtomicBool::new(false);
        let profile = ProjectProfile {
            kind: ProjectKind::Unknown,
            root: dir.clone(),
            verify_commands: vec!["true".into(), "false".into()],
            test_commands: vec![],
        };
        let report = run_verification(&profile, &dir, &cancel, Duration::from_secs(10));
        assert!(!report.ok);
        assert!(!report.skipped);
        assert_eq!(report.commands.len(), 2);
        assert!(report.commands[0].ok);
        assert!(!report.commands[1].ok);
        assert!(report.render().contains("FAIL"));
    }

    #[test]
    fn verification_includes_test_commands() {
        let dir = std::env::temp_dir();
        let profile = ProjectProfile {
            kind: ProjectKind::Unknown,
            root: dir.clone(),
            verify_commands: vec!["true".into()],
            test_commands: vec!["false".into()],
        };
        let report = run_verification(
            &profile,
            &dir,
            &AtomicBool::new(false),
            Duration::from_secs(10),
        );
        assert_eq!(report.commands.len(), 2);
        assert!(!report.ok);
    }

    #[test]
    fn detects_node_build_scripts_and_the_bun_runner() {
        let dir = std::env::temp_dir().join(format!("harmus-node-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            r#"{"packageManager":"bun@1.2.0","scripts":{"build":"tsc --noEmit","test":"bun test"}}"#,
        )
        .unwrap();
        let profile = detect(&dir, &VerifySettings::default());
        assert_eq!(profile.kind, ProjectKind::Node);
        assert_eq!(profile.verify_commands, vec!["bun run build"]);
        assert_eq!(profile.test_commands, vec!["bun run test"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn detects_make_targets_when_no_language_manifest_exists() {
        let dir = std::env::temp_dir().join(format!("harmus-make-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Makefile"), "check:\n\ttrue\n\ntest:\n\ttrue\n").unwrap();
        let profile = detect(&dir, &VerifySettings::default());
        assert_eq!(profile.kind, ProjectKind::Unknown);
        assert_eq!(profile.verify_commands, vec!["make check"]);
        assert_eq!(profile.test_commands, vec!["make test"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_commands_are_skipped() {
        let report = run_commands(
            &[],
            Path::new("."),
            &AtomicBool::new(false),
            Duration::from_secs(1),
        );
        assert!(report.skipped && report.ok);
        assert!(report.summary_line().contains("not run"));
    }
}
