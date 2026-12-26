//! Git awareness: repository detection, status, diffs, and change snapshots.
//!
//! Every operation here is read-only. Commits and pushes are never performed
//! by the engine; the CLI asks the user explicitly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Run `git` with arguments, never through a shell, with prompts disabled.
pub fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(["-c", "core.quotepath=false", "--no-pager"])
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .output()
        .map_err(|e| format!("git: cannot run git: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!(
                "git {} failed (exit {:?})",
                args.join(" "),
                out.status.code()
            )
        } else {
            stderr
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Run `git` with arguments and a patch on stdin. Used to validate and apply
/// collected changes without a temporary file.
pub fn git_stdin(cwd: &Path, args: &[&str], input: &str) -> Result<String, String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new("git")
        .args(["-c", "core.quotepath=false", "--no-pager"])
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git: cannot run git: {e}"))?;
    if let Some(stdin) = child.stdin.as_mut() {
        stdin
            .write_all(input.as_bytes())
            .map_err(|e| format!("git: cannot write patch: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("git: cannot read git output: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(if detail.is_empty() {
            format!(
                "git {} failed (exit {:?})",
                args.join(" "),
                out.status.code()
            )
        } else {
            detail
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// The repository root for `cwd`, when it is inside a git work tree.
pub fn repo_root(cwd: &Path) -> Option<PathBuf> {
    let out = git(cwd, &["rev-parse", "--show-toplevel"]).ok()?;
    let root = out.trim();
    (!root.is_empty()).then(|| PathBuf::from(root))
}

/// Current branch name, or `None` for a detached HEAD.
pub fn branch(cwd: &Path) -> Option<String> {
    let out = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    let name = out.trim().to_string();
    (name != "HEAD" && !name.is_empty()).then_some(name)
}

/// One entry of `git status --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    /// Two-character status code (`M `, ` M`, `??`, `A `, ...).
    pub code: String,
    pub path: String,
    pub staged: bool,
    pub untracked: bool,
    pub deleted: bool,
}

impl StatusEntry {
    pub fn describe(&self) -> &'static str {
        if self.untracked {
            "untracked"
        } else if self.deleted {
            "deleted"
        } else if self.staged {
            "staged"
        } else {
            "modified"
        }
    }
}

/// Parse `git status --porcelain=v1 -uall` output.
pub fn parse_status(text: &str) -> Vec<StatusEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.len() < 4 {
            continue;
        }
        let code = line[..2].to_string();
        let path = line[3..].trim().to_string();
        if path.is_empty() {
            continue;
        }
        let x = code.chars().next().unwrap_or(' ');
        let y = code.chars().nth(1).unwrap_or(' ');
        out.push(StatusEntry {
            staged: x != ' ' && x != '?',
            untracked: code == "??",
            deleted: x == 'D' || y == 'D',
            path,
            code,
        });
    }
    out
}

/// Working-tree status for `cwd`.
pub fn status(cwd: &Path) -> Result<Vec<StatusEntry>, String> {
    let out = git(cwd, &["status", "--porcelain=v1", "-uall"])?;
    let mut entries = parse_status(&out);
    // Session transcripts are Harmus state, not user changes.
    entries.retain(|e| !e.path.starts_with(".harmus/sessions/"));
    Ok(entries)
}

/// A point-in-time view of the repository used to summarize what a session
/// changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub root: PathBuf,
    pub branch: Option<String>,
    /// Path (relative to the repo root) → status code.
    pub files: BTreeMap<String, String>,
}

impl Snapshot {
    /// Files whose status appeared or changed since `self`.
    pub fn changed_since(&self, earlier: &Snapshot) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (path, code) in &self.files {
            if earlier.files.get(path) != Some(code) {
                out.push((path.clone(), code.clone()));
            }
        }
        out
    }
}

/// Take a snapshot, or `None` when `cwd` is not in a repository.
pub fn snapshot(cwd: &Path) -> Option<Snapshot> {
    let root = repo_root(cwd)?;
    let entries = status(cwd).ok()?;
    let files = entries.into_iter().map(|e| (e.path, e.code)).collect();
    Some(Snapshot {
        root,
        branch: branch(cwd),
        files,
    })
}

/// Paths with uncommitted changes, made absolute against the repository root.
pub fn dirty_paths(cwd: &Path) -> Vec<PathBuf> {
    let Some(root) = repo_root(cwd) else {
        return Vec::new();
    };
    status(cwd)
        .unwrap_or_default()
        .into_iter()
        .map(|e| root.join(e.path))
        .collect()
}

/// Whether `path` has uncommitted changes in its repository.
pub fn is_dirty(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let Some(root) = repo_root(parent) else {
        return false;
    };
    let Ok(rel) = path.strip_prefix(&root) else {
        return false;
    };
    let rel = rel.to_string_lossy().to_string();
    status(parent)
        .map(|entries| entries.iter().any(|e| e.path == rel))
        .unwrap_or(false)
}

/// A `git diff` for the working tree or the index.
pub fn diff(
    cwd: &Path,
    staged: bool,
    path: Option<&str>,
    stat_only: bool,
) -> Result<String, String> {
    let mut args: Vec<&str> = vec!["diff"];
    if staged {
        args.push("--cached");
    }
    if stat_only {
        args.push("--stat");
    } else {
        args.push("--no-color");
    }
    if let Some(p) = path {
        args.push("--");
        args.push(p);
    }
    git(cwd, &args)
}

/// `git log --oneline` for the current branch.
pub fn log(cwd: &Path, limit: usize, path: Option<&str>) -> Result<String, String> {
    let n = format!("-{}", limit.clamp(1, 200));
    let mut args = vec!["log", "--oneline", "--decorate", n.as_str()];
    if let Some(p) = path {
        args.push("--");
        args.push(p);
    }
    git(cwd, &args)
}

/// `git show --stat` for a revision.
pub fn show(cwd: &Path, rev: &str) -> Result<String, String> {
    git(cwd, &["show", "--stat", "--no-color", rev])
}

/// Branches, marking the current one.
pub fn branches(cwd: &Path) -> Result<Vec<String>, String> {
    let out = git(
        cwd,
        &["branch", "--no-color", "--format=%(HEAD) %(refname:short)"],
    )?;
    Ok(out
        .lines()
        .map(|l| {
            let l = l.trim();
            if let Some(name) = l.strip_prefix("* ") {
                format!("* {name}")
            } else {
                l.trim_start_matches("  ").to_string()
            }
        })
        .filter(|l| !l.is_empty())
        .collect())
}

/// A compact human summary of the working tree.
pub fn summary(cwd: &Path) -> Option<String> {
    let snap = snapshot(cwd)?;
    let mut out = String::new();
    out.push_str(&format!(
        "repository {} on {}\n",
        snap.root.display(),
        snap.branch.as_deref().unwrap_or("(detached HEAD)")
    ));
    if snap.files.is_empty() {
        out.push_str("working tree clean");
        return Some(out);
    }
    let mut added = 0;
    let mut modified = 0;
    let mut deleted = 0;
    let mut untracked = 0;
    for code in snap.files.values() {
        match code.as_str() {
            "??" => untracked += 1,
            "A " | "AM" | " A" => added += 1,
            c if c.contains('D') => deleted += 1,
            _ => modified += 1,
        }
    }
    out.push_str(&format!(
        "{} changed: {} modified, {} added, {} deleted, {} untracked\n",
        snap.files.len(),
        modified,
        added,
        deleted,
        untracked
    ));
    for (path, code) in snap.files.iter().take(50) {
        out.push_str(&format!("  {code} {path}\n"));
    }
    if snap.files.len() > 50 {
        out.push_str(&format!("  … {} more\n", snap.files.len() - 50));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harmus-git-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]).unwrap();
        git(&dir, &["config", "user.email", "test@example.com"]).unwrap();
        git(&dir, &["config", "user.name", "Test"]).unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "."]).unwrap();
        git(&dir, &["commit", "-q", "-m", "initial"]).unwrap();
        dir
    }

    #[test]
    fn detects_repo_branch_and_status() {
        let dir = init_repo();
        assert_eq!(repo_root(&dir).unwrap(), dir.canonicalize().unwrap());
        assert!(branch(&dir).is_some());
        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        std::fs::write(dir.join("new.txt"), "new\n").unwrap();
        let entries = status(&dir).unwrap();
        assert!(entries
            .iter()
            .any(|e| e.path == "a.txt" && e.describe() == "modified"));
        assert!(entries.iter().any(|e| e.path == "new.txt" && e.untracked));
        assert!(is_dirty(&dir.join("a.txt")));
        assert!(!is_dirty(&dir.join("missing.txt")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn snapshot_change_tracking() {
        let dir = init_repo();
        let before = snapshot(&dir).unwrap();
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        let after = snapshot(&dir).unwrap();
        let changed = after.changed_since(&before);
        assert_eq!(changed, vec![("b.txt".to_string(), "??".to_string())]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn diff_and_summary() {
        let dir = init_repo();
        std::fs::write(dir.join("a.txt"), "changed\n").unwrap();
        let d = diff(&dir, false, None, false).unwrap();
        assert!(d.contains("-one") && d.contains("+changed"));
        let s = summary(&dir).unwrap();
        assert!(s.contains("a.txt"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hides_session_transcripts_from_status() {
        let dir = init_repo();
        std::fs::create_dir_all(dir.join(".harmus/sessions")).unwrap();
        std::fs::write(dir.join(".harmus/sessions/s.jsonl"), "{}\n").unwrap();
        let entries = status(&dir).unwrap();
        assert!(!entries
            .iter()
            .any(|e| e.path.starts_with(".harmus/sessions/")));
        assert!(summary(&dir).unwrap().contains("working tree clean"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn status_parser_handles_codes() {
        let parsed = parse_status(" M a.txt\n?? b.txt\nA  c.txt\n D d.txt\n");
        assert_eq!(parsed.len(), 4);
        assert!(!parsed[0].staged);
        assert!(parsed[1].untracked);
        assert!(parsed[2].staged);
        assert!(parsed[3].deleted);
    }
}
