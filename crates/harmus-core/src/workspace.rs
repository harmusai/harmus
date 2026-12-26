//! Isolated task workspaces built on git worktrees.
//!
//! A write-capable task can run in its own worktree, so two coding agents
//! never touch the same working tree. The user's checkout — including
//! uncommitted changes — is untouched until an integration step applies a
//! validated patch.
//!
//! Safety properties:
//!
//! - a workspace is a real git worktree registered with the repository; git
//!   owns its lifecycle, so `git worktree remove` cleans the admin files too;
//! - worktree paths are validated to stay under the manager directory inside
//!   the workspace, and task ids are reduced to a safe file name;
//! - no commit is ever created here: changes are collected with
//!   `git diff --cached` after staging inside the worktree only;
//! - a repository without a commit (or without git) reports `available() ==
//!   false`, and callers must fall back to sequential execution instead of
//!   pretending isolation exists.

use crate::git;
use crate::security;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// How write tasks are isolated from the user's working tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IsolationMode {
    /// Always run write tasks in the shared working tree.
    Off,
    /// Use a worktree when the workspace is a git repository with a commit;
    /// otherwise run sequentially in the working tree.
    #[default]
    Auto,
    /// Require a worktree; refuse to run write tasks when unavailable.
    Worktree,
}

impl IsolationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            IsolationMode::Off => "off",
            IsolationMode::Auto => "auto",
            IsolationMode::Worktree => "worktree",
        }
    }

    pub fn parse(raw: &str) -> Option<IsolationMode> {
        match raw.trim().to_lowercase().as_str() {
            "off" | "none" | "shared" | "false" => Some(IsolationMode::Off),
            "auto" => Some(IsolationMode::Auto),
            "worktree" | "on" | "true" | "isolated" => Some(IsolationMode::Worktree),
            _ => None,
        }
    }
}

/// One isolated task workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    pub task_id: String,
    pub path: PathBuf,
    /// Commit the worktree is detached at.
    pub head: String,
}

impl Workspace {
    pub fn display_path(&self) -> String {
        self.path.to_string_lossy().to_string()
    }
}

/// A workspace recorded on disk, including leftovers from an interrupted run.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceMeta {
    pub task_id: String,
    pub path: PathBuf,
    #[serde(default)]
    pub head: String,
    /// Whether git still lists it as a worktree of this repository.
    pub registered: bool,
    /// Whether it contains uncommitted work.
    pub dirty: bool,
    pub files: Vec<String>,
}

/// Changes a task produced inside its workspace, ready to be integrated.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceChange {
    pub task_id: String,
    pub base: String,
    pub files: Vec<String>,
    /// Unified diff (binary-safe) relative to the workspace base commit.
    pub patch: String,
    /// Files touched but not declared in the task scope.
    pub out_of_scope: Vec<String>,
}

impl WorkspaceChange {
    pub fn is_empty(&self) -> bool {
        self.patch.trim().is_empty()
    }

    pub fn render(&self) -> String {
        if self.is_empty() {
            return format!("{}: no changes", self.task_id);
        }
        let mut out = format!(
            "{}: {} file(s) — {}",
            self.task_id,
            self.files.len(),
            self.files.join(", ")
        );
        if !self.out_of_scope.is_empty() {
            out.push_str(&format!(
                "\n  outside declared scope: {}",
                self.out_of_scope.join(", ")
            ));
        }
        out
    }
}

/// Creates, inspects, and removes task worktrees.
#[derive(Debug, Clone)]
pub struct WorkspaceManager {
    root: PathBuf,
    dir: PathBuf,
    keep: bool,
}

impl WorkspaceManager {
    /// `root` is the project root; worktrees live under `.harmus/worktrees`.
    pub fn new(root: &Path, keep: bool) -> WorkspaceManager {
        WorkspaceManager {
            root: root.to_path_buf(),
            dir: root.join(crate::AGENT_DIR).join("worktrees"),
            keep,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn keep(&self) -> bool {
        self.keep
    }

    /// Whether worktree isolation can be used at all.
    pub fn available(&self) -> bool {
        let Some(top) = git::repo_root(&self.root) else {
            return false;
        };
        if security::canonicalish(&top) != security::canonicalish(&self.root) {
            return false;
        }
        git::git(&self.root, &["rev-parse", "--verify", "HEAD"]).is_ok()
    }

    /// A filesystem-safe directory name for a task.
    fn safe_name(task_id: &str) -> String {
        let cleaned: String = task_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let cleaned = cleaned.trim_matches('-').to_string();
        if cleaned.is_empty() {
            "task".to_string()
        } else {
            cleaned
        }
    }

    fn path_for(&self, task_id: &str) -> PathBuf {
        self.dir.join(WorkspaceManager::safe_name(task_id))
    }

    /// Create a fresh worktree detached at `HEAD`.
    pub fn create(&self, task_id: &str) -> Result<Workspace, String> {
        if !self.available() {
            return Err(format!(
                "workspace isolation is unavailable: {} is not a git repository with a commit",
                self.root.display()
            ));
        }
        let path = self.path_for(task_id);
        if path.exists() {
            return Err(format!(
                "workspace for {} already exists at {}; remove it with `harmus-core workspaces clean` or resume it",
                task_id,
                path.display()
            ));
        }
        self.ensure_ignored()?;
        let head = git::git(&self.root, &["rev-parse", "HEAD"])
            .map_err(|e| format!("cannot resolve HEAD: {e}"))?
            .trim()
            .to_string();
        let path_str = path.to_string_lossy().to_string();
        git::git(
            &self.root,
            &["worktree", "add", "--detach", &path_str, &head],
        )
        .map_err(|e| format!("cannot create worktree for {task_id}: {e}"))?;
        if security::symlink_escape(&self.root, &path).is_some() {
            let _ = git::git(&self.root, &["worktree", "remove", "--force", &path_str]);
            return Err(format!(
                "refusing worktree outside the workspace: {}",
                path.display()
            ));
        }
        Ok(Workspace {
            task_id: task_id.to_string(),
            path,
            head,
        })
    }

    /// Keep agent state out of `git status`. A `.gitignore` inside the agent
    /// directory ignores everything below it, itself included, so worktrees
    /// and sessions never look like uncommitted user changes.
    fn ensure_ignored(&self) -> Result<(), String> {
        let agent_dir = self.root.join(crate::AGENT_DIR);
        std::fs::create_dir_all(&agent_dir)
            .map_err(|e| format!("cannot create {}: {e}", agent_dir.display()))?;
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("cannot create {}: {e}", self.dir.display()))?;
        let ignore = agent_dir.join(".gitignore");
        if !ignore.exists() {
            std::fs::write(&ignore, "# Harmus agent state is never user work\n*\n")
                .map_err(|e| format!("cannot write {}: {e}", ignore.display()))?;
        }
        Ok(())
    }

    /// Reuse an existing worktree for a task, or create one.
    pub fn open_or_create(&self, task_id: &str) -> Result<Workspace, String> {
        let path = self.path_for(task_id);
        if path.join(".git").exists() {
            let head = git::git(&path, &["rev-parse", "HEAD"])
                .map_err(|e| format!("cannot read worktree HEAD: {e}"))?
                .trim()
                .to_string();
            return Ok(Workspace {
                task_id: task_id.to_string(),
                path,
                head,
            });
        }
        self.create(task_id)
    }

    /// Remove a worktree. Kept worktrees are left in place on request.
    pub fn remove(&self, workspace: &Workspace) -> Result<(), String> {
        if self.keep {
            return Ok(());
        }
        let path = workspace.path.to_string_lossy().to_string();
        git::git(&self.root, &["worktree", "remove", "--force", &path])
            .map_err(|e| format!("cannot remove worktree {}: {e}", workspace.path.display()))?;
        Ok(())
    }

    /// Remove the manager directory when it is empty and prune stale records.
    pub fn prune(&self) -> Result<Vec<PathBuf>, String> {
        git::git(&self.root, &["worktree", "prune"])?;
        let registered: BTreeSet<PathBuf> = self
            .list()
            .into_iter()
            .filter(|meta| meta.registered)
            .map(|meta| security::canonicalish(&meta.path))
            .collect();
        let mut removed = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Ok(removed);
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if registered.contains(&security::canonicalish(&path)) {
                // A live worktree: remove it through git so admin files go too.
                let path_str = path.to_string_lossy().to_string();
                if git::git(&self.root, &["worktree", "remove", "--force", &path_str]).is_ok() {
                    removed.push(path);
                }
                continue;
            }
            if std::fs::remove_dir_all(&path).is_ok() {
                removed.push(path);
            }
        }
        let _ = git::git(&self.root, &["worktree", "prune"]);
        Ok(removed)
    }

    /// Worktrees this manager owns, plus stale directories it created.
    pub fn list(&self) -> Vec<WorkspaceMeta> {
        let mut out = Vec::new();
        let registered =
            git::git(&self.root, &["worktree", "list", "--porcelain"]).unwrap_or_default();
        let mut paths: Vec<(PathBuf, String, bool)> = Vec::new();
        let mut current: Option<PathBuf> = None;
        let mut head = String::new();
        for line in registered.lines() {
            if let Some(rest) = line.strip_prefix("worktree ") {
                if let Some(path) = current.take() {
                    paths.push((path, head.clone(), true));
                }
                current = Some(PathBuf::from(rest));
                head.clear();
            } else if let Some(rest) = line.strip_prefix("HEAD ") {
                head = rest.trim().to_string();
            }
        }
        if let Some(path) = current {
            paths.push((path, head, true));
        }
        let dir_key = security::canonicalish(&self.dir);
        for (path, head, is_registered) in &paths {
            if !security::canonicalish(path).starts_with(&dir_key) {
                continue;
            }
            let task_id = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let files = uncommitted_files(path);
            out.push(WorkspaceMeta {
                task_id,
                path: path.clone(),
                head: head.clone(),
                registered: *is_registered,
                dirty: !files.is_empty(),
                files,
            });
        }
        // Leftover directories git no longer tracks.
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                if out.iter().any(|meta| meta.path == path) {
                    continue;
                }
                out.push(WorkspaceMeta {
                    task_id: path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    files: uncommitted_files(&path),
                    dirty: !uncommitted_files(&path).is_empty(),
                    path,
                    head: String::new(),
                    registered: false,
                });
            }
        }
        out.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        out
    }
}

/// Files with uncommitted changes inside a worktree, relative to its root.
pub fn uncommitted_files(path: &Path) -> Vec<String> {
    let Ok(text) = git::git(path, &["status", "--porcelain=v1", "-uall"]) else {
        return Vec::new();
    };
    let mut out: Vec<String> = git::parse_status(&text)
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Collect the changes a task made in its workspace.
///
/// Staging happens inside the worktree only; the main index and history are
/// untouched. `scope` lists the files the task declared; anything else is
/// reported as out of scope rather than silently integrated.
pub fn collect_change(workspace: &Workspace, scope: &[String]) -> Result<WorkspaceChange, String> {
    if !workspace.path.join(".git").exists() {
        return Err(format!(
            "workspace {} is not a git worktree",
            workspace.path.display()
        ));
    }
    let files = uncommitted_files(&workspace.path);
    if files.is_empty() {
        return Ok(WorkspaceChange {
            task_id: workspace.task_id.clone(),
            base: workspace.head.clone(),
            ..WorkspaceChange::default()
        });
    }
    git::git(&workspace.path, &["add", "-A"])
        .map_err(|e| format!("cannot stage changes for {}: {e}", workspace.task_id))?;
    let patch = git::git(
        &workspace.path,
        &[
            "diff",
            "--cached",
            "--binary",
            "--no-color",
            "--no-ext-diff",
            &workspace.head,
        ],
    )
    .map_err(|e| format!("cannot diff workspace {}: {e}", workspace.task_id))?;
    let out_of_scope: Vec<String> = files
        .iter()
        .filter(|path| !crate::tools::path_in_scope(scope, path))
        .cloned()
        .collect();
    Ok(WorkspaceChange {
        task_id: workspace.task_id.clone(),
        base: workspace.head.clone(),
        files,
        patch,
        out_of_scope,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harmus-ws-{tag}-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn init_repo(dir: &Path) {
        git::git(dir, &["init", "-q"]).unwrap();
        git::git(dir, &["config", "user.email", "test@example.com"]).unwrap();
        git::git(dir, &["config", "user.name", "Test"]).unwrap();
        std::fs::write(dir.join("README.md"), "base\n").unwrap();
        git::git(dir, &["add", "-A"]).unwrap();
        git::git(dir, &["commit", "-qm", "base"]).unwrap();
    }

    #[test]
    fn non_git_workspace_is_unavailable() {
        let dir = temp_dir("nogit");
        let manager = WorkspaceManager::new(&dir, false);
        assert!(!manager.available());
        assert!(manager.create("t1").unwrap_err().contains("unavailable"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn creates_collects_and_removes_a_worktree() {
        let dir = temp_dir("lifecycle");
        init_repo(&dir);
        let manager = WorkspaceManager::new(&dir, false);
        assert!(manager.available());
        let workspace = manager.create("t1").unwrap();
        assert!(workspace.path.join("README.md").exists());

        std::fs::write(workspace.path.join("new.txt"), "hello\n").unwrap();
        std::fs::write(workspace.path.join("README.md"), "changed\n").unwrap();

        let change = collect_change(&workspace, &["new.txt".into()]).unwrap();
        assert_eq!(
            change.files,
            vec!["README.md".to_string(), "new.txt".to_string()]
        );
        assert_eq!(change.out_of_scope, vec!["README.md".to_string()]);
        assert!(change.patch.contains("+hello"));
        assert!(change.patch.contains("+changed"));

        // The main tree is untouched.
        assert_eq!(
            std::fs::read_to_string(dir.join("README.md")).unwrap(),
            "base\n"
        );
        assert!(!dir.join("new.txt").exists());

        let listed = manager.list();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].registered);
        assert!(listed[0].dirty);

        manager.remove(&workspace).unwrap();
        assert!(!workspace.path.exists());
        assert!(manager.list().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keeps_uncommitted_user_changes_out_of_the_worktree() {
        let dir = temp_dir("userdirty");
        init_repo(&dir);
        std::fs::write(dir.join("README.md"), "user edit\n").unwrap();
        let manager = WorkspaceManager::new(&dir, false);
        let workspace = manager.create("t2").unwrap();
        // Worktree starts at the last commit, not the user's edit.
        assert_eq!(
            std::fs::read_to_string(workspace.path.join("README.md")).unwrap(),
            "base\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("README.md")).unwrap(),
            "user edit\n"
        );
        manager.remove(&workspace).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_duplicate_workspace_and_reopens_existing() {
        let dir = temp_dir("dupe");
        init_repo(&dir);
        let manager = WorkspaceManager::new(&dir, false);
        let first = manager.create("t1").unwrap();
        assert!(manager.create("t1").is_err());
        let reopened = manager.open_or_create("t1").unwrap();
        assert_eq!(reopened.path, first.path);
        manager.remove(&first).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sanitizes_task_ids() {
        assert_eq!(WorkspaceManager::safe_name("t1"), "t1");
        assert_eq!(WorkspaceManager::safe_name("../../escape"), "escape");
        assert_eq!(WorkspaceManager::safe_name("a b/c"), "a-b-c");
        assert_eq!(WorkspaceManager::safe_name("///"), "task");
    }

    #[test]
    fn prune_removes_leftover_worktrees() {
        let dir = temp_dir("prune");
        init_repo(&dir);
        let manager = WorkspaceManager::new(&dir, false);
        let workspace = manager.create("t1").unwrap();
        std::fs::write(workspace.path.join("x.txt"), "x").unwrap();
        let pruned = manager.prune().unwrap();
        assert_eq!(pruned.len(), 1, "{pruned:?}");
        assert!(!workspace.path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn isolation_mode_parses() {
        assert_eq!(
            IsolationMode::parse("worktree"),
            Some(IsolationMode::Worktree)
        );
        assert_eq!(IsolationMode::parse("off"), Some(IsolationMode::Off));
        assert_eq!(IsolationMode::parse("auto"), Some(IsolationMode::Auto));
        assert_eq!(IsolationMode::parse("sometimes"), None);
    }
}
