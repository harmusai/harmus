//! Integration engine: turn isolated task changes into a verified workspace
//! state.
//!
//! The engine is deliberately conservative. It never assumes that a patch
//! applies cleanly just because git accepted it, and it never overwrites a
//! path the user has uncommitted changes on. The order of decisions per task:
//!
//! 1. reject an empty change and a change outside the task's declared scope;
//! 2. reject a path with uncommitted user changes (preserve the user's work);
//! 3. reject an overlap with an *independent* task (a real conflict) while
//!    allowing a dependent task to stack on its dependency;
//! 4. dry-run the patch with `git apply --check`, then apply it;
//! 5. re-read every applied file and refuse text with merge markers;
//! 6. optionally run the project checks for the changed paths.
//!
//! A failure at step 4 or 5 rolls the task's patch back, so a partially
//! integrated result is never left behind.

use crate::git;
use crate::plan::Plan;
use crate::verify;
use crate::workspace::WorkspaceChange;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// Why two tasks could not be integrated together.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Conflict {
    pub path: String,
    pub tasks: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resolution: String,
}

/// What happened to one task's change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationStatus {
    /// The patch is in the working tree.
    Integrated,
    /// Nothing to integrate (the task made no changes).
    Empty,
    /// A real overlap with an independent task.
    Conflict,
    /// The patch could not be validated or applied.
    Invalid,
    /// A path has uncommitted user changes; the user's work was preserved.
    UserChange,
    /// The change touched files outside its declared scope.
    OutOfScope,
    /// The task produced no integrable change because it failed.
    Skipped,
}

impl IntegrationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            IntegrationStatus::Integrated => "integrated",
            IntegrationStatus::Empty => "empty",
            IntegrationStatus::Conflict => "conflict",
            IntegrationStatus::Invalid => "invalid",
            IntegrationStatus::UserChange => "user_change",
            IntegrationStatus::OutOfScope => "out_of_scope",
            IntegrationStatus::Skipped => "skipped",
        }
    }

    /// Whether the workspace now contains this task's change.
    pub fn integrated(self) -> bool {
        self == IntegrationStatus::Integrated
    }

    /// Whether a human has to decide what to do.
    pub fn needs_attention(self) -> bool {
        matches!(
            self,
            IntegrationStatus::Conflict
                | IntegrationStatus::Invalid
                | IntegrationStatus::UserChange
                | IntegrationStatus::OutOfScope
        )
    }
}

/// One task's integration result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrationOutcome {
    pub task_id: String,
    pub status: IntegrationStatus,
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default)]
    pub reverted: bool,
}

/// The result of one integration run.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct IntegrationReport {
    pub outcomes: Vec<IntegrationOutcome>,
    pub conflicts: Vec<Conflict>,
    #[serde(default)]
    pub applied_files: Vec<String>,
    /// Paths that already had uncommitted user changes when integration began.
    #[serde(default)]
    pub user_dirty: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<verify::VerificationReport>,
    pub duration_ms: u64,
}

impl IntegrationReport {
    pub fn integrated(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|outcome| outcome.status.integrated())
            .count()
    }

    pub fn attention(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|outcome| outcome.status.needs_attention())
            .count()
    }

    pub fn ok(&self) -> bool {
        self.attention() == 0
    }

    pub fn status_for(&self, task_id: &str) -> Option<IntegrationStatus> {
        self.outcomes
            .iter()
            .find(|outcome| outcome.task_id == task_id)
            .map(|outcome| outcome.status)
    }

    pub fn summary_line(&self) -> String {
        let mut parts = vec![format!(
            "{} of {} change(s) integrated",
            self.integrated(),
            self.outcomes.len()
        )];
        if self.attention() > 0 {
            parts.push(format!("{} need attention", self.attention()));
        }
        if let Some(verification) = &self.verification {
            parts.push(verification.summary_line());
        }
        parts.join(", ")
    }

    pub fn render(&self) -> String {
        let mut out = format!("Integration: {}\n", self.summary_line());
        for outcome in &self.outcomes {
            out.push_str(&format!(
                "  [{}] {}{}",
                outcome.status.as_str(),
                outcome.task_id,
                if outcome.files.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", outcome.files.join(", "))
                }
            ));
            if outcome.reverted {
                out.push_str(" (reverted)");
            }
            if !outcome.reason.is_empty() {
                out.push_str(&format!(": {}", outcome.reason));
            }
            out.push('\n');
        }
        for conflict in &self.conflicts {
            out.push_str(&format!(
                "  conflict: {} changed by {}{}\n",
                conflict.path,
                conflict.tasks.join(", "),
                if conflict.reason.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", conflict.reason)
                }
            ));
            if !conflict.resolution.is_empty() {
                out.push_str(&format!("    next: {}\n", conflict.resolution));
            }
        }
        if !self.user_dirty.is_empty() {
            out.push_str(&format!(
                "  protected uncommitted user changes: {}\n",
                self.user_dirty.join(", ")
            ));
        }
        if let Some(verification) = &self.verification {
            out.push_str(&verification.render());
        }
        out
    }
}

/// Integration policy.
#[derive(Debug, Clone, Default)]
pub struct IntegrationOptions {
    /// Allow files outside the task's declared scope.
    pub allow_out_of_scope: bool,
    /// Run the project checks for the changed paths after applying.
    pub verify: bool,
    /// Timeout for verification commands.
    pub verify_timeout_secs: u64,
    /// Resolve conflicts with these tasks instead of reporting them.
    pub resolve_with: Option<String>,
}

/// Integrate collected changes into `root`.
///
/// `changes` may be empty; then the report is empty and verification is not
/// run. The order is the plan's dependency order, so a dependent task stacks on
/// its dependency instead of conflicting with it.
/// Whether a workspace-relative path belongs to Harmus rather than the user.
pub fn is_agent_owned(path: &str) -> bool {
    let prefix = format!("{}/", crate::AGENT_DIR);
    path == crate::AGENT_DIR || path.starts_with(&prefix)
}

pub fn integrate(
    root: &Path,
    plan: &Plan,
    changes: &[WorkspaceChange],
    options: &IntegrationOptions,
    cancel: &AtomicBool,
) -> IntegrationReport {
    let started = Instant::now();
    let mut report = IntegrationReport {
        user_dirty: git::dirty_paths(root)
            .iter()
            .map(|path| relative(root, path))
            // Agent-owned state (sessions, worktrees, artifacts) is not the
            // user's work, so it must never block or be reported as such.
            .filter(|path| !is_agent_owned(path))
            .collect(),
        ..IntegrationReport::default()
    };
    if changes.is_empty() {
        report.duration_ms = started.elapsed().as_millis() as u64;
        return report;
    }

    let ordered = order_changes(plan, changes);
    let mut owners: BTreeMap<String, String> = BTreeMap::new();
    let mut applied_paths: BTreeSet<String> = BTreeSet::new();

    for change in ordered {
        let mut outcome = IntegrationOutcome {
            task_id: change.task_id.clone(),
            status: IntegrationStatus::Skipped,
            files: change.files.clone(),
            reason: String::new(),
            reverted: false,
        };
        if change.is_empty() {
            outcome.status = IntegrationStatus::Empty;
            report.outcomes.push(outcome);
            continue;
        }
        if !change.out_of_scope.is_empty() && !options.allow_out_of_scope {
            outcome.status = IntegrationStatus::OutOfScope;
            outcome.reason = format!(
                "changed outside the task scope: {}",
                change.out_of_scope.join(", ")
            );
            report.conflicts.push(Conflict {
                path: change.out_of_scope[0].clone(),
                tasks: vec![change.task_id.clone()],
                reason: "the task wrote files it did not declare".into(),
                resolution:
                    "assign the file to this task, split the task, or review the change manually"
                        .into(),
            });
            report.outcomes.push(outcome);
            continue;
        }

        let dirty_overlap: Vec<String> = change
            .files
            .iter()
            .filter(|path| report.user_dirty.contains(path))
            .cloned()
            .collect();
        if !dirty_overlap.is_empty() {
            outcome.status = IntegrationStatus::UserChange;
            outcome.reason = format!(
                "uncommitted user changes in {}; the user's work was kept",
                dirty_overlap.join(", ")
            );
            report.conflicts.push(Conflict {
                path: dirty_overlap[0].clone(),
                tasks: vec![change.task_id.clone()],
                reason: "the path has uncommitted user changes".into(),
                resolution: "commit or stash the change, then retry integration".into(),
            });
            report.outcomes.push(outcome);
            continue;
        }

        let overlap: Vec<(String, String)> = change
            .files
            .iter()
            .filter_map(|path| owners.get(path).map(|owner| (path.clone(), owner.clone())))
            .filter(|(_, owner)| !plan.is_ancestor_of(owner, &change.task_id))
            .collect();
        if !overlap.is_empty() {
            for (path, owner) in &overlap {
                report.conflicts.push(Conflict {
                    path: path.clone(),
                    tasks: vec![owner.clone(), change.task_id.clone()],
                    reason: "two independent tasks changed the same file".into(),
                    resolution:
                        "run a debugging agent on the conflict or merge the tasks by dependency"
                            .into(),
                });
            }
            outcome.status = IntegrationStatus::Conflict;
            outcome.reason = format!(
                "overlaps with {} on {}",
                overlap[0].1,
                overlap
                    .iter()
                    .map(|(path, _)| path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            report.outcomes.push(outcome);
            continue;
        }

        match git::git_stdin(
            root,
            &["apply", "--check", "--binary", "--whitespace=nowarn", "-"],
            &change.patch,
        ) {
            Ok(_) => {}
            Err(error) => {
                outcome.status = IntegrationStatus::Conflict;
                outcome.reason = format!("the patch does not apply: {error}");
                report.conflicts.push(Conflict {
                    path: change.files.first().cloned().unwrap_or_default(),
                    tasks: vec![change.task_id.clone()],
                    reason: format!("patch rejected: {error}"),
                    resolution: "rebase the task on the current tree and re-run it".into(),
                });
                report.outcomes.push(outcome);
                continue;
            }
        }
        if let Err(error) = git::git_stdin(
            root,
            &["apply", "--binary", "--whitespace=nowarn", "-"],
            &change.patch,
        ) {
            outcome.status = IntegrationStatus::Invalid;
            outcome.reason = format!("the patch failed to apply: {error}");
            report.outcomes.push(outcome);
            continue;
        }

        // A clean apply is not proof the code is correct: check every written
        // file for content the tools refuse to write.
        let mut bad: Vec<String> = Vec::new();
        for path in &change.files {
            let full = root.join(path);
            if !full.is_file() {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&full) else {
                continue;
            };
            if let Err(reason) = crate::tools::validate_new_content(None, &text) {
                bad.push(format!("{path}: {reason}"));
            }
        }
        if !bad.is_empty() {
            let reverted = git::git_stdin(
                root,
                &["apply", "-R", "--binary", "--whitespace=nowarn", "-"],
                &change.patch,
            )
            .is_ok();
            outcome.status = IntegrationStatus::Invalid;
            outcome.reason = bad.join("; ");
            outcome.reverted = reverted;
            report.outcomes.push(outcome);
            continue;
        }

        for path in &change.files {
            owners.insert(path.clone(), change.task_id.clone());
            applied_paths.insert(path.clone());
        }
        outcome.status = IntegrationStatus::Integrated;
        report.outcomes.push(outcome);
    }

    report.applied_files = applied_paths.into_iter().collect();

    if options.verify && !report.applied_files.is_empty() {
        let settings = crate::config::VerifySettings::default();
        let profile = verify::detect(root, &settings);
        let plan_checks = verify::checks_for_paths(&profile, &report.applied_files);
        let timeout = Duration::from_secs(options.verify_timeout_secs.clamp(10, 86_400));
        report.verification = Some(verify::run_check_plan(&plan_checks, root, cancel, timeout));
    }
    report.duration_ms = started.elapsed().as_millis() as u64;
    report
}

/// Order changes by the plan's dependency order; unknown tasks keep their
/// input order after the known ones.
fn order_changes<'a>(plan: &Plan, changes: &'a [WorkspaceChange]) -> Vec<&'a WorkspaceChange> {
    let mut order: Vec<&WorkspaceChange> = Vec::new();
    for index in plan.execution_order() {
        let id = &plan.steps[index].id;
        if let Some(change) = changes.iter().find(|change| &change.task_id == id) {
            order.push(change);
        }
    }
    for change in changes {
        if !order.iter().any(|seen| seen.task_id == change.task_id) {
            order.push(change);
        }
    }
    order
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| path.to_string_lossy().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{PlanDependency, PlanStep};
    use crate::workspace::{collect_change, WorkspaceManager};
    use std::path::PathBuf;

    fn temp_repo(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("harmus-int-{tag}-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        git::git(&dir, &["init", "-q"]).unwrap();
        git::git(&dir, &["config", "user.email", "test@example.com"]).unwrap();
        git::git(&dir, &["config", "user.name", "Test"]).unwrap();
        std::fs::write(dir.join("base.txt"), "base\n").unwrap();
        git::git(&dir, &["add", "-A"]).unwrap();
        git::git(&dir, &["commit", "-qm", "base"]).unwrap();
        dir
    }

    fn cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    fn change(dir: &Path, task: &str, file: &str, body: &str) -> WorkspaceChange {
        let manager = WorkspaceManager::new(dir, false);
        let workspace = manager.create(task).unwrap();
        std::fs::write(workspace.path.join(file), body).unwrap();
        let change = collect_change(&workspace, &[file.to_string()]).unwrap();
        manager.remove(&workspace).unwrap();
        change
    }

    #[test]
    fn integrates_non_overlapping_changes() {
        let dir = temp_repo("ok");
        let plan = Plan::new("g", vec![PlanStep::new("a"), PlanStep::new("b")]);
        let changes = vec![
            change(&dir, "t1", "one.txt", "one\n"),
            change(&dir, "t2", "two.txt", "two\n"),
        ];
        let report = integrate(
            &dir,
            &plan,
            &changes,
            &IntegrationOptions::default(),
            &cancel(),
        );
        assert_eq!(report.integrated(), 2, "{}", report.render());
        assert!(report.ok());
        assert_eq!(
            std::fs::read_to_string(dir.join("one.txt")).unwrap(),
            "one\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("two.txt")).unwrap(),
            "two\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn independent_overlap_is_a_conflict_and_is_not_applied() {
        let dir = temp_repo("conflict");
        let plan = Plan::new("g", vec![PlanStep::new("a"), PlanStep::new("b")]);
        let mut first = change(&dir, "t1", "shared.txt", "one\n");
        let mut second = change(&dir, "t2", "shared.txt", "two\n");
        // Same base, so both patches are valid on their own.
        first.files = vec!["shared.txt".into()];
        second.files = vec!["shared.txt".into()];
        let report = integrate(
            &dir,
            &plan,
            &[first, second],
            &IntegrationOptions::default(),
            &cancel(),
        );
        assert_eq!(report.integrated(), 1, "{}", report.render());
        assert_eq!(report.conflicts.len(), 1);
        assert_eq!(report.conflicts[0].path, "shared.txt");
        assert_eq!(
            std::fs::read_to_string(dir.join("shared.txt")).unwrap(),
            "one\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_dependent_task_may_stack_on_its_dependency() {
        let dir = temp_repo("stack");
        let mut plan = Plan::new("g", vec![PlanStep::new("a"), PlanStep::new("b")]);
        plan.dependencies = vec![PlanDependency { from: 1, to: 0 }];
        let first = change(&dir, "t1", "shared.txt", "one\n");
        // Build the second change on top of the first by applying it first in
        // a throwaway clone of the tree state.
        let manager = WorkspaceManager::new(&dir, false);
        git::git_stdin(&dir, &["apply", "--binary", "-"], &first.patch).unwrap();
        git::git(&dir, &["add", "-A"]).unwrap();
        git::git(&dir, &["commit", "-qm", "one"]).unwrap();
        let workspace = manager.create("t2").unwrap();
        std::fs::write(workspace.path.join("shared.txt"), "two\n").unwrap();
        let second = collect_change(&workspace, &["shared.txt".into()]).unwrap();
        manager.remove(&workspace).unwrap();
        // Rewind the commit so both patches are integrated by the engine.
        git::git(&dir, &["reset", "--hard", "HEAD~1"]).unwrap();
        let report = integrate(
            &dir,
            &plan,
            &[first, second],
            &IntegrationOptions::default(),
            &cancel(),
        );
        assert_eq!(report.integrated(), 2, "{}", report.render());
        assert_eq!(
            std::fs::read_to_string(dir.join("shared.txt")).unwrap(),
            "two\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn uncommitted_user_changes_are_preserved() {
        let dir = temp_repo("user");
        std::fs::write(dir.join("user.txt"), "user content\n").unwrap();
        let plan = Plan::new("g", vec![PlanStep::new("a")]);
        let mut change = change(&dir, "t1", "user.txt", "agent content\n");
        change.files = vec!["user.txt".into()];
        change.out_of_scope.clear();
        let report = integrate(
            &dir,
            &plan,
            &[change],
            &IntegrationOptions::default(),
            &cancel(),
        );
        assert_eq!(report.attention(), 1, "{}", report.render());
        assert_eq!(report.outcomes[0].status, IntegrationStatus::UserChange);
        assert_eq!(
            std::fs::read_to_string(dir.join("user.txt")).unwrap(),
            "user content\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn out_of_scope_changes_are_refused_by_default() {
        let dir = temp_repo("scope");
        let manager = WorkspaceManager::new(&dir, false);
        let workspace = manager.create("t1").unwrap();
        std::fs::write(workspace.path.join("declared.txt"), "a\n").unwrap();
        std::fs::write(workspace.path.join("sneaky.txt"), "b\n").unwrap();
        let change = collect_change(&workspace, &["declared.txt".into()]).unwrap();
        manager.remove(&workspace).unwrap();
        assert_eq!(change.out_of_scope, vec!["sneaky.txt".to_string()]);
        let plan = Plan::new("g", vec![PlanStep::new("a")]);
        let report = integrate(
            &dir,
            &plan,
            std::slice::from_ref(&change),
            &IntegrationOptions::default(),
            &cancel(),
        );
        assert_eq!(report.outcomes[0].status, IntegrationStatus::OutOfScope);
        assert!(!dir.join("declared.txt").exists());
        let allowed = integrate(
            &dir,
            &plan,
            &[change],
            &IntegrationOptions {
                allow_out_of_scope: true,
                ..IntegrationOptions::default()
            },
            &cancel(),
        );
        assert_eq!(allowed.integrated(), 1, "{}", allowed.render());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_change_is_reported_not_failed() {
        let dir = temp_repo("empty");
        let plan = Plan::new("g", vec![PlanStep::new("a")]);
        let empty = WorkspaceChange {
            task_id: "t1".into(),
            ..WorkspaceChange::default()
        };
        let report = integrate(
            &dir,
            &plan,
            &[empty],
            &IntegrationOptions::default(),
            &cancel(),
        );
        assert_eq!(report.outcomes[0].status, IntegrationStatus::Empty);
        assert!(report.ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn conflict_markers_are_refused_and_rolled_back() {
        let dir = temp_repo("markers");
        let plan = Plan::new("g", vec![PlanStep::new("a")]);
        let mut change = change(&dir, "t1", "bad.txt", "x\n");
        change.patch = change.patch.replace("+x", "+<<<<<<< HEAD\n+x");
        let report = integrate(
            &dir,
            &plan,
            &[change],
            &IntegrationOptions::default(),
            &cancel(),
        );
        assert_eq!(report.attention(), 1, "{}", report.render());
        assert!(
            !dir.join("bad.txt").exists(),
            "the patch must be rolled back"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn verification_runs_for_applied_paths() {
        let dir = temp_repo("verify");
        std::fs::write(dir.join("Makefile"), "test:\n\t@echo ok\n").unwrap();
        git::git(&dir, &["add", "-A"]).unwrap();
        git::git(&dir, &["commit", "-qm", "make"]).unwrap();
        let plan = Plan::new("g", vec![PlanStep::new("a")]);
        let change = change(&dir, "t1", "src.rs", "fn main() {}\n");
        let report = integrate(
            &dir,
            &plan,
            &[change],
            &IntegrationOptions {
                verify: true,
                verify_timeout_secs: 60,
                ..IntegrationOptions::default()
            },
            &cancel(),
        );
        assert_eq!(report.integrated(), 1, "{}", report.render());
        let verification = report.verification.expect("verification report");
        assert!(verification.ok, "{}", verification.render());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
