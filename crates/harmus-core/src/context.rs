//! Markdown context loading: `harmus.md` (the Harmus context file, like
//! CLAUDE.md for Claude), the other well-known `.md` files (`AGENTS.md`,
//! `SKILLS.md`, `PLUGINS.md`, ...), and everything under `.harmus/`.
//!
//! Resolution order (all deduped by canonical path):
//!  1. `~/.harmus/harmus.md` — global user instructions
//!  2. directory context, walking from the filesystem root down to the cwd
//!     (first match per directory): `harmus.override.md`, `harmus.md`,
//!     `AGENTS.md`, `CLAUDE.md`
//!  3. well-known extra `.md` files at the project root and cwd:
//!     AGENTS, SKILLS, PLUGINS, TEAM, TOOLS, REVIEW, TESTING, SECURITY
//!  4. `harmus.local.md` at the project root (personal, not committed)
//!  5. every `.md` under `.harmus/context/`, `.harmus/agents/`,
//!     `.harmus/skills/` and `.harmus/plugins/*/` (readme/docs)

use crate::util::{absolute, home_dir, path_key, strip_bom};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// One loaded context file.
#[derive(Debug, Clone)]
pub struct ContextFile {
    pub path: PathBuf,
    pub role: String,
    pub content: String,
}

impl ContextFile {
    /// Size of the file on disk, in bytes.
    pub fn bytes(&self) -> usize {
        self.content.len()
    }

    /// Estimated tokens this file contributes to the system prompt.
    pub fn tokens(&self) -> u64 {
        crate::compact::estimate_tokens(&self.content)
    }
}

/// A file that looked like context but was not loaded, with the reason.
#[derive(Debug, Clone)]
pub struct OmittedContext {
    pub path: PathBuf,
    pub role: String,
    pub reason: String,
}

/// Everything `harmus context` needs to explain what was loaded and why.
#[derive(Debug, Clone, Default)]
pub struct ContextReport {
    pub files: Vec<ContextFile>,
    pub omitted: Vec<OmittedContext>,
    pub total_bytes: usize,
    pub total_tokens: u64,
    /// Token budget of the active model's context window, when known.
    pub budget_tokens: u64,
}

impl ContextReport {
    pub fn budget_percent(&self) -> Option<f64> {
        (self.budget_tokens > 0)
            .then(|| (self.total_tokens as f64 / self.budget_tokens as f64 * 100.0).min(999.0))
    }
}

/// Well-known context filenames beyond the primary context file.
pub const WELL_KNOWN_MD: &[&str] = &[
    "agents.md",
    "skills.md",
    "plugins.md",
    "team.md",
    "tools.md",
    "review.md",
    "testing.md",
    "security.md",
    "readme.md",
];

/// Primary context file candidates, in priority order per directory.
const PRIMARY_CANDIDATES: &[&str] = &[
    "harmus.override.md",
    "harmus.md",
    "harmus.MD",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];

/// Load every applicable context file for a working directory.
pub fn load_context_files(cwd: &Path) -> Vec<ContextFile> {
    load_context_report(cwd, 0).files
}

/// Load context files and explain what was loaded, what was skipped, and why.
/// `budget_tokens` is the active model's context window when known (0 when
/// unknown); it is reported, not enforced, so a large context file is never
/// silently dropped.
pub fn load_context_report(cwd: &Path, budget_tokens: u64) -> ContextReport {
    let mut loader = ContextLoader::new(cwd);
    loader.load();
    loader.finish(budget_tokens)
}

struct ContextLoader {
    cwd_abs: PathBuf,
    project_root: PathBuf,
    files: Vec<ContextFile>,
    omitted: Vec<OmittedContext>,
    seen: BTreeSet<String>,
    ignore: Option<Gitignore>,
}

impl ContextLoader {
    fn new(cwd: &Path) -> ContextLoader {
        let project_root = crate::config::find_project_root(cwd);
        let cwd_abs = absolute(cwd);
        let ignore = harmusignore_matcher(&project_root, &cwd_abs);
        ContextLoader {
            cwd_abs,
            project_root,
            files: Vec::new(),
            omitted: Vec::new(),
            seen: BTreeSet::new(),
            ignore,
        }
    }

    fn load(&mut self) {
        // 1. Global.
        self.push(home_dir().join(".harmus").join("harmus.md"), "global");

        // 2. Directory context, root → cwd.
        let mut ancestors: Vec<PathBuf> = Vec::new();
        let mut cur = Some(self.cwd_abs.as_path());
        while let Some(d) = cur {
            ancestors.push(d.to_path_buf());
            cur = d.parent();
        }
        for dir in ancestors.iter().rev() {
            for name in PRIMARY_CANDIDATES {
                let p = dir.join(name);
                if p.is_file() {
                    self.push(p, "directory");
                    break;
                }
            }
        }

        // 3. Well-known extras at project root and cwd (once, not per
        // directory). Case-insensitive: AGENTS.md, agents.md, Agents.md all
        // match.
        let bases = [self.project_root.clone(), self.cwd_abs.clone()];
        for base in bases {
            for (actual_name, path) in well_known_in_dir(&base) {
                self.push(path, format!("file:{actual_name}"));
            }
        }

        // 4. Local personal context at the project root.
        self.push(self.project_root.join("harmus.local.md"), "local");

        // 5. `.harmus/` markdown.
        let harmus_dir = self.project_root.join(".harmus");
        for sub in ["context", "agents", "skills"] {
            self.collect_md_dir(&harmus_dir.join(sub), format!(".harmus/{sub}"), usize::MAX);
        }
        // Plugin docs under .harmus/plugins/<name>/*.md (max 2 each).
        if let Ok(entries) = std::fs::read_dir(harmus_dir.join("plugins")) {
            let mut plugin_dirs: Vec<PathBuf> = entries
                .flatten()
                .filter(|e| e.path().is_dir())
                .map(|e| e.path())
                .collect();
            plugin_dirs.sort();
            for pd in plugin_dirs {
                let name = pd
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                self.collect_md_dir(&pd, format!(".harmus/plugins/{name}"), 2);
            }
        }
    }

    fn finish(self, budget_tokens: u64) -> ContextReport {
        let total_bytes = self.files.iter().map(ContextFile::bytes).sum();
        let total_tokens = self.files.iter().map(ContextFile::tokens).sum();
        ContextReport {
            files: self.files,
            omitted: self.omitted,
            total_bytes,
            total_tokens,
            budget_tokens,
        }
    }

    /// A project-local context path that resolves outside the project root.
    /// Global and ancestor context files are outside by design and are not
    /// subject to this check.
    fn escapes_project(&self, path: &Path) -> Option<PathBuf> {
        if !path.starts_with(&self.project_root) {
            return None;
        }
        let root = crate::security::canonicalish(&self.project_root);
        let target = crate::security::canonicalish(path);
        (!target.starts_with(&root)).then_some(target)
    }

    fn push(&mut self, path: PathBuf, role: impl Into<String>) {
        let role = role.into();
        if !path.is_file() {
            return;
        }
        if let Some(target) = self.escapes_project(&path) {
            self.omitted.push(OmittedContext {
                path,
                role,
                reason: format!("symlink escapes the workspace to {}", target.display()),
            });
            return;
        }
        if let Some(ignore) = &self.ignore {
            if ignore.matched(&path, false).is_ignore() {
                self.omitted.push(OmittedContext {
                    path,
                    role,
                    reason: "ignored by .harmusignore".into(),
                });
                return;
            }
        }
        let key = path_key(&path);
        if !self.seen.insert(key) {
            return;
        }
        let content = match std::fs::read_to_string(&path) {
            Ok(text) => strip_bom(&text).to_string(),
            Err(error) => {
                self.omitted.push(OmittedContext {
                    path,
                    role,
                    reason: format!("cannot read: {error}"),
                });
                return;
            }
        };
        if content.trim().is_empty() {
            self.omitted.push(OmittedContext {
                path,
                role,
                reason: "empty".into(),
            });
            return;
        }
        self.files.push(ContextFile {
            path,
            role,
            content,
        });
    }

    fn collect_md_dir(&mut self, dir: &Path, role: String, limit: usize) {
        let mut paths = match walk_md(dir) {
            Some(v) => v,
            None => return,
        };
        paths.sort();
        let mut added = 0;
        for p in paths {
            if added >= limit {
                break;
            }
            let before = self.files.len();
            self.push(p, role.clone());
            if self.files.len() > before {
                added += 1;
            }
        }
    }
}

/// Build a matcher from every `.harmusignore` between the project root and
/// the working directory. Context files the user explicitly ignored are not
/// injected into the prompt, and the report says why.
fn harmusignore_matcher(project_root: &Path, cwd: &Path) -> Option<Gitignore> {
    let mut builder = GitignoreBuilder::new(project_root);
    let mut dirs = vec![project_root.to_path_buf()];
    let mut between: Vec<PathBuf> = Vec::new();
    let mut cur = Some(cwd);
    while let Some(dir) = cur {
        if dir == project_root {
            break;
        }
        between.push(dir.to_path_buf());
        cur = dir.parent();
    }
    dirs.extend(between.into_iter().rev());
    let mut any = false;
    for dir in dirs {
        let path = dir.join(crate::ignore::HARMUS_IGNORE);
        if path.is_file() && builder.add(&path).is_none() {
            any = true;
        }
    }
    any.then(|| builder.build().ok()).flatten()
}

/// Build the context section of the system prompt.
pub fn render_context(files: &[ContextFile]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let mut out = String::from("## Project context\n\nLoaded from your markdown context files. Later entries are more specific to this directory.\n\n");
    for f in files {
        out.push_str(&format!(
            "### {} ({})\n\n{}\n\n",
            f.path.display(),
            f.role,
            f.content.trim()
        ));
    }
    out
}

/// Well-known filenames present in a directory, case-insensitively matched.
fn well_known_in_dir(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let lower = name.to_lowercase();
        if WELL_KNOWN_MD.contains(&lower.as_str()) && entry.path().is_file() {
            out.push((lower, entry.path()));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn walk_md(dir: &Path) -> Option<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let entries = match std::fs::read_dir(&d) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_lowercase();
            // Do not walk through a symlinked directory: a repository could
            // point one at a directory outside the workspace and have its
            // markdown injected into the prompt.
            if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                if p.is_file() {
                    out.push(p);
                }
                continue;
            }
            if p.is_dir() {
                if name == ".git" || name == "node_modules" || name == "target" {
                    continue;
                }
                stack.push(p);
            } else if name.ends_with(".md") {
                out.push(p);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_harmus_md_and_well_known() {
        let dir = std::env::temp_dir().join(format!("harmus-ctx-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join(".harmus/context")).unwrap();
        std::fs::write(dir.join("harmus.md"), "# Project\nUse tabs.").unwrap();
        std::fs::write(dir.join("AGENTS.md"), "# Agents\nTwo reviewers.").unwrap();
        std::fs::write(dir.join("SKILLS.md"), "# Skills\nSee docs/.").unwrap();
        std::fs::write(dir.join(".harmus/context/extra.md"), "Extra rules.").unwrap();

        let files = load_context_files(&dir);
        let roles: Vec<String> = files.iter().map(|f| f.role.clone()).collect();
        assert!(roles.contains(&"directory".to_string()));
        assert!(roles.contains(&"file:agents.md".to_string()));
        assert!(roles.contains(&"file:skills.md".to_string()));
        assert!(roles.iter().any(|r| r.starts_with(".harmus/")));

        let rendered = render_context(&files);
        assert!(rendered.contains("Use tabs."));
        assert!(rendered.contains("Extra rules."));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn primary_priority_prefers_override() {
        let dir = std::env::temp_dir().join(format!("harmus-ctx-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("harmus.md"), "base").unwrap();
        std::fs::write(dir.join("harmus.override.md"), "override").unwrap();
        let files = load_context_files(&dir);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].content, "override");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn child_dir_inherits_parent_harmus_md_once() {
        let root = std::env::temp_dir().join(format!("harmus-ctx-{}", crate::util::short_id()));
        let child = root.join("pkg/src");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(root.join("harmus.md"), "parent instructions").unwrap();
        let files = load_context_files(&child);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].content, "parent instructions");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn report_explains_sizes_tokens_and_budget() {
        let dir = std::env::temp_dir().join(format!("harmus-ctx-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join(".harmus")).unwrap();
        std::fs::write(dir.join("harmus.md"), "Use tabs.\n").unwrap();
        let report = load_context_report(&dir, 1000);
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.total_bytes, report.files[0].bytes());
        assert!(report.total_tokens > 0);
        assert_eq!(report.budget_tokens, 1000);
        let percent = report.budget_percent().unwrap();
        assert!(percent > 0.0 && percent < 100.0, "{percent}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ignored_context_files_are_omitted_with_a_reason() {
        let dir = std::env::temp_dir().join(format!("harmus-ctx-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join(".harmus/context")).unwrap();
        std::fs::write(dir.join(".harmusignore"), ".harmus/context/private.md\n").unwrap();
        std::fs::write(dir.join("harmus.md"), "public rules").unwrap();
        std::fs::write(dir.join(".harmus/context/private.md"), "secret rules").unwrap();
        std::fs::write(dir.join(".harmus/context/empty.md"), "   \n").unwrap();

        let report = load_context_report(&dir, 0);
        assert!(report.files.iter().any(|f| f.content == "public rules"));
        assert!(
            !report.files.iter().any(|f| f.content == "secret rules"),
            "an ignored context file must not be injected"
        );
        let ignored = report
            .omitted
            .iter()
            .find(|o| o.path.ends_with("private.md"))
            .expect("ignored file should be reported");
        assert!(
            ignored.reason.contains(".harmusignore"),
            "{}",
            ignored.reason
        );
        let empty = report
            .omitted
            .iter()
            .find(|o| o.path.ends_with("empty.md"))
            .expect("empty file should be reported");
        assert_eq!(empty.reason, "empty");
        assert_eq!(report.budget_percent(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn context_loading_does_not_follow_symlinks_outside_the_workspace() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("harmus-ctx-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join(".harmus/context")).unwrap();
        let outside =
            std::env::temp_dir().join(format!("harmus-ctx-out-{}", crate::util::short_id()));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.md"), "TOP SECRET RULES").unwrap();

        symlink(&outside, dir.join(".harmus/context/linked-dir")).unwrap();
        symlink(outside.join("secret.md"), dir.join("harmus.md")).unwrap();

        let report = load_context_report(&dir, 0);
        assert!(
            !report
                .files
                .iter()
                .any(|f| f.content.contains("TOP SECRET")),
            "context outside the workspace must not be loaded"
        );
        let omitted = report
            .omitted
            .iter()
            .find(|o| o.path.ends_with("harmus.md"))
            .expect("escaping symlink should be reported");
        assert!(omitted.reason.contains("symlink"), "{}", omitted.reason);

        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }
}
