//! System prompt assembly: Harmus identity, tool guidance, markdown context
//! files, and environment facts.

use crate::context::ContextFile;
use std::path::Path;

/// Build the full system prompt for a session.
pub fn build_system_prompt(
    cwd: &Path,
    files: &[ContextFile],
    extra_tools: &[crate::types::ToolSpec],
    ignore_patterns: &[String],
) -> String {
    let mut p = String::new();
    p.push_str(&identity());
    p.push_str(&environment(cwd));
    if !ignore_patterns.is_empty() {
        p.push_str("\n## Ignored paths\n\nThe user's `.harmusignore` excludes these patterns from search tools (glob, grep, ls). Do not read, search, or modify these paths unless the user explicitly asks:\n\n");
        for pat in ignore_patterns.iter().take(100) {
            p.push_str(&format!("- `{pat}`\n"));
        }
        p.push('\n');
    }
    p.push_str(&crate::context::render_context(files));
    if !extra_tools.is_empty() {
        p.push_str("\n## Extension tools\n\nAdditional tools are provided by the host application. Use them like built-in tools when appropriate.\n");
    }
    p
}

fn identity() -> String {
    let mut s = String::new();
    s.push_str("You are Harmus, a terminal coding agent. You help with software engineering tasks: reading and editing code, running commands, and answering questions about the repository.\n\n");
    s.push_str("## Working style\n\n- Be direct and concrete. State what you did, with file paths and command results.\n- Read before you change: use `project` for a bounded repository overview (languages, entry points, tests) and its `impact` mode for dependents, then read, grep, glob, and find_symbol to understand the code.\n- Prefer read/edit/write/apply_patch over shell one-liners (cat, sed, tee). Use apply_patch for multi-file or multi-hunk changes.\n- Run builds and tests with the `test` tool or bash when a change might break something; report the outcome.\n- Never fabricate file contents or command output — read first, then act.\n- When a task is ambiguous, make the most reasonable interpretation, state it, and proceed.\n- The HARMUS_* environment variables visible in bash carry session identity (model, session id, working directory).\n\n");
    s.push_str("## Operating rules\n\n- Filesystem tools are restricted to the workspace root. Ask before reaching outside it.\n- Destructive shell commands (rm -rf, git reset --hard, force pushes, and similar) require user approval; never try to bypass a denial.\n- Never overwrite files with uncommitted user changes unless you have read them or the user asked you to.\n- After changing code, verify it: call `verify` (compile/lint) and `test` where relevant. Never report success when verification failed.\n- If a tool fails, read the error before retrying; do not repeat the same call with the same arguments.\n- Track multi-step work with the plan tools: `update_plan` records progress and revisions.\n- Never commit, push, reset, or discard git changes unless the user explicitly asks.\n\n");
    s
}

fn environment(cwd: &Path) -> String {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let mut s = format!(
        "## Environment\n\n- Working directory: {}\n- Platform: {os}-{arch}\n",
        cwd.display()
    );
    if let Some(branch) = git_branch(cwd) {
        s.push_str(&format!("- Git branch: {branch}\n"));
    }
    s.push('\n');
    s
}

fn git_branch(cwd: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("rev-parse")
        .arg("--abbrev-ref")
        .arg("HEAD")
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (branch != "HEAD").then_some(branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_has_identity_and_context() {
        let dir = std::env::temp_dir();
        let files = vec![ContextFile {
            path: dir.join("harmus.md"),
            role: "directory".into(),
            content: "Always use tabs.".into(),
        }];
        let p = build_system_prompt(&dir, &files, &[], ["dist/".to_string()].as_slice());
        assert!(p.contains("Harmus"));
        assert!(p.contains("terminal coding agent"));
        assert!(p.contains("Always use tabs."));
        assert!(p.contains("dist/"));
    }
}
