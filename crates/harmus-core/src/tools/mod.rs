//! Built-in tools: the coding-agent toolset.
//!
//! Filesystem tools resolve paths through the workspace guard, record
//! changes on the session, and write atomically. Tool errors are returned
//! as `error: true` results so the model can recover.

use crate::config::Config;
use crate::session::Session;
use crate::types::ToolSpec;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// The files a task declared it owns.
///
/// A scope is a guard rail, not a sandbox: the filesystem tools refuse a path
/// outside it, and `bash` is contained by the isolated workspace instead. An
/// empty scope means "no declaration", which permits everything (the normal
/// single-agent case).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileScope {
    pub task_id: String,
    pub allowed: Vec<String>,
}

impl FileScope {
    pub fn new(task_id: impl Into<String>, allowed: Vec<String>) -> FileScope {
        let mut allowed: Vec<String> = allowed
            .into_iter()
            .map(|path| path.trim().trim_start_matches("./").replace('\\', "/"))
            .filter(|path| !path.is_empty())
            .collect();
        allowed.sort();
        allowed.dedup();
        FileScope {
            task_id: task_id.into(),
            allowed,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.allowed.is_empty()
    }

    pub fn permits(&self, path: &str) -> bool {
        if self.allowed.is_empty() {
            return true;
        }
        path_in_scope(&self.allowed, path)
    }

    pub fn describe(&self) -> String {
        if self.allowed.is_empty() {
            return "the whole workspace".into();
        }
        self.allowed.join(", ")
    }
}

/// Whether `path` is listed in, or below, any declared scope path. A declared
/// directory (`src/auth`) permits files under it; a declared file permits
/// itself exactly.
pub fn path_in_scope(scope: &[String], path: &str) -> bool {
    if scope.is_empty() {
        return true;
    }
    let path = path.trim().trim_start_matches("./").replace('\\', "/");
    scope.iter().any(|entry| {
        let entry = entry.trim().trim_start_matches("./").replace('\\', "/");
        if entry.is_empty() {
            return true;
        }
        path == entry
            || path
                .strip_prefix(&entry)
                .map(|rest| rest.starts_with('/'))
                .unwrap_or(false)
    })
}

/// External tools (MCP servers) available to this call, if any.
pub type ExternalExecutor = dyn Fn(&crate::types::ToolCall) -> ToolResult + Send + Sync;

/// Shared execution context passed to every tool call.
pub struct ToolCtx {
    /// Working directory of the session.
    pub cwd: PathBuf,
    /// Workspace root (where `.harmus`/`.harmusignore` live).
    pub root: PathBuf,
    /// Cancellation flag for the running turn.
    pub cancel: Arc<AtomicBool>,
    /// Values exposed to tools that want session identity (e.g. HARMUS_* env).
    pub env: Vec<(String, String)>,
    /// Merged configuration.
    pub config: Arc<Config>,
    /// Live session, when the tool runs inside the agent loop.
    pub session: Option<Arc<Session>>,
    /// Files the task declared it owns; write tools refuse anything else.
    pub scope: Option<Arc<FileScope>>,
    /// Specs and executor for external (MCP) tools, when configured.
    pub external: Option<Arc<ExternalTools>>,
}

/// External tool specs plus a way to execute them by name.
pub struct ExternalTools {
    pub specs: Vec<crate::agent::ExternalTool>,
    pub execute: Box<ExternalExecutor>,
}

impl std::fmt::Debug for ExternalTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalTools")
            .field("specs", &self.specs.len())
            .finish()
    }
}

impl ToolCtx {
    pub fn new(cwd: PathBuf, root: PathBuf) -> ToolCtx {
        ToolCtx {
            cwd,
            root,
            cancel: Arc::new(AtomicBool::new(false)),
            env: Vec::new(),
            config: Arc::new(Config::default()),
            session: None,
            scope: None,
            external: None,
        }
    }

    pub fn with_session(mut self, session: Arc<Session>) -> ToolCtx {
        self.session = Some(session);
        self
    }

    pub fn with_scope(mut self, scope: Arc<FileScope>) -> ToolCtx {
        self.scope = Some(scope);
        self
    }

    pub fn with_external(mut self, external: Arc<ExternalTools>) -> ToolCtx {
        self.external = Some(external);
        self
    }

    /// Refuse a path the task did not declare. `rel` is workspace-relative.
    pub fn ensure_in_scope(&self, rel: &str) -> Result<(), String> {
        let Some(scope) = &self.scope else {
            return Ok(());
        };
        if scope.permits(rel) {
            return Ok(());
        }
        Err(format!(
            "`{rel}` is outside the files this task owns ({}); stay in scope or ask the parent to widen it",
            scope.describe()
        ))
    }

    /// Resolve a tool path and enforce the workspace boundary.
    pub fn resolve(&self, input: &str) -> Result<PathBuf, String> {
        crate::security::resolve_workspace_path(
            input,
            &self.cwd,
            &self.root,
            self.config.allow_outside_workspace,
        )
    }

    /// Refuse to overwrite a file with uncommitted changes the session has
    /// not read. `force` is the model's explicit override.
    pub fn ensure_write_allowed(&self, path: &Path, force: bool) -> Result<(), String> {
        if force {
            return Ok(());
        }
        let Some(session) = &self.session else {
            return Ok(());
        };
        // The file changed after the session read or wrote it: the model's
        // view is stale, so writing would silently discard the user's edit.
        if let Some(reason) = session.stale_since_read(path) {
            return Err(format!(
                "refusing to overwrite `{}`: {reason}. Read it again before editing, or pass force: true if you intend to replace those changes.",
                path.display()
            ));
        }
        if session.was_read(path) || session.was_changed(path) {
            return Ok(());
        }
        if session.is_pre_dirty(path) || crate::git::is_dirty(path) {
            return Err(format!(
                "refusing to overwrite `{}`: it has uncommitted git changes and was not read in this session. Read it first, or pass force: true if you intend to replace the user's changes.",
                path.display()
            ));
        }
        Ok(())
    }

    pub fn mark_read(&self, path: &Path) {
        if let Some(session) = &self.session {
            session.mark_read(path);
        }
    }

    pub fn record_change(
        &self,
        path: &Path,
        action: &str,
        tool: &str,
        before: Option<&str>,
        after: Option<&str>,
    ) {
        if let Some(session) = &self.session {
            session.record_change(path, action, tool, before, after);
        }
    }
}

/// Result of a tool execution.
pub struct ToolResult {
    /// Model-facing output text.
    pub output: String,
    /// Whether this was an error result.
    pub error: bool,
}

impl ToolResult {
    pub fn ok(output: impl Into<String>) -> Self {
        ToolResult {
            output: output.into(),
            error: false,
        }
    }
    pub fn err(output: impl Into<String>) -> Self {
        ToolResult {
            output: output.into(),
            error: true,
        }
    }
}

/// A built-in tool.
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    /// JSON Schema for the input object.
    fn schema(&self) -> Value;
    fn execute(&self, input: &Value, ctx: &ToolCtx) -> ToolResult;

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: self.description().to_string(),
            input_schema: self.schema(),
        }
    }
}

/// Default caps, mirroring the upstream coding-agent toolset.
pub const DEFAULT_MAX_LINES: usize = 2000;
pub const DEFAULT_MAX_BYTES: usize = 256 * 1024;

/// Names of every built-in tool.
pub const BUILTIN_NAMES: &[&str] = &[
    "read",
    "write",
    "edit",
    "apply_patch",
    "bash",
    "glob",
    "grep",
    "ls",
    "git",
    "diagnostics",
    "find_symbol",
    "project",
    "test",
    "verify",
    "update_plan",
    "skill",
    "memory",
];

/// All built-in tools in registry order.
pub fn builtin_tools() -> Vec<Box<dyn Tool>> {
    vec![
        Box::new(read::ReadTool),
        Box::new(write::WriteTool),
        Box::new(edit::EditTool),
        Box::new(apply_patch::ApplyPatchTool),
        Box::new(bash::BashTool),
        Box::new(glob::GlobTool),
        Box::new(grep::GrepTool),
        Box::new(ls::LsTool),
        Box::new(git::GitTool),
        Box::new(diagnostics::DiagnosticsTool),
        Box::new(find_symbol::FindSymbolTool),
        Box::new(project::ProjectTool),
        Box::new(test::TestTool),
        Box::new(verify::VerifyTool),
        Box::new(update_plan::UpdatePlanTool),
        Box::new(skill::SkillTool),
        Box::new(memory::MemoryTool),
    ]
}

/// A resolved path expressed relative to the workspace root.
pub fn workspace_relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
}

/// Whether a tool name is built in.
pub fn is_builtin(name: &str) -> bool {
    BUILTIN_NAMES.contains(&name)
}

/// Validate text a tool is about to write. Catches the two failure modes
/// that are cheap to detect and expensive to miss: binary content, and merge
/// conflict markers introduced by a bad edit.
pub fn validate_new_content(original: Option<&str>, new: &str) -> Result<(), String> {
    if new.contains('\0') {
        return Err("refusing to write binary content (the text contains a NUL byte)".into());
    }
    let had_markers = original
        .map(|text| text.contains("<<<<<<< ") || text.contains(">>>>>>> "))
        .unwrap_or(false);
    let has_markers = new.contains("<<<<<<< ") || new.contains(">>>>>>> ");
    if has_markers && !had_markers {
        return Err(
            "refusing to write merge conflict markers (`<<<<<<<` / `>>>>>>>`); resolve the conflict first"
                .into(),
        );
    }
    Ok(())
}

/// Write text atomically and read it back to confirm the write landed.
pub fn write_text_verified(path: &Path, content: &str) -> Result<(), String> {
    crate::util::write_atomic(path, content.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    crate::util::verify_written(path, content.as_bytes())
        .map_err(|e| format!("write verification failed for {}: {e}", path.display()))
}

/// `~` expansion for tool inputs.
pub fn expand_home(input: &str) -> String {
    if let Some(rest) = input.strip_prefix("~/").or_else(|| input.strip_prefix('~')) {
        let home = crate::util::home_dir();
        return home.join(rest).to_string_lossy().to_string();
    }
    input.to_string()
}

/// Read a string input field.
pub fn str_field(input: &Value, key: &str) -> Option<String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(|s| s.to_string())
}

/// Read a boolean input field.
pub fn bool_field(input: &Value, key: &str) -> bool {
    input.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Small helper to make a JSON string schema property.
pub fn prop(desc: &str) -> Value {
    json!({ "type": "string", "description": desc })
}

/// Pretty one-line preview of a tool input for event display.
pub fn input_preview(name: &str, input: &Value) -> String {
    match name {
        "read" | "write" | "edit" | "diagnostics" => str_field(input, "path").unwrap_or_default(),
        "apply_patch" => {
            let patch = str_field(input, "patch").unwrap_or_default();
            patch
                .lines()
                .find(|l| l.starts_with("+++ ") || l.starts_with("--- "))
                .unwrap_or("patch")
                .to_string()
        }
        "bash" => str_field(input, "command").unwrap_or_default(),
        "glob" => str_field(input, "pattern").unwrap_or_default(),
        "grep" => str_field(input, "pattern").unwrap_or_default(),
        "ls" => str_field(input, "path").unwrap_or_default(),
        "git" => {
            let action = str_field(input, "action").unwrap_or_else(|| "status".into());
            match str_field(input, "path") {
                Some(path) => format!("{action} {path}"),
                None => action,
            }
        }
        "find_symbol" => str_field(input, "query").unwrap_or_default(),
        "test" => str_field(input, "filter").unwrap_or_else(|| "all tests".into()),
        "verify" => "run project checks".into(),
        "update_plan" => {
            let steps = input
                .get("steps")
                .and_then(Value::as_array)
                .map(|s| s.len())
                .unwrap_or(0);
            format!("{steps} step(s)")
        }
        "skill" => match str_field(input, "name") {
            Some(name) => format!(
                "{} {name}",
                str_field(input, "action").unwrap_or_else(|| "list".into())
            ),
            None => str_field(input, "action").unwrap_or_else(|| "list".into()),
        },
        "memory" => match str_field(input, "text").or_else(|| str_field(input, "query")) {
            Some(text) => format!(
                "{} {}",
                str_field(input, "action").unwrap_or_else(|| "search".into()),
                crate::util::truncate_str(&text, 60)
            ),
            None => str_field(input, "action").unwrap_or_else(|| "list".into()),
        },
        _ => serde_json::to_string(input).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_files_require_read_or_force() {
        let root =
            std::env::temp_dir().join(format!("harmus-write-guard-{}", crate::util::short_id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("user.txt");
        std::fs::write(&path, "user data").unwrap();
        let session = Arc::new(Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        ));
        session.set_pre_dirty(vec![path.clone()]);
        let ctx = ToolCtx::new(root.clone(), root.clone()).with_session(session.clone());

        assert!(ctx.ensure_write_allowed(&path, false).is_err());
        session.mark_read(&path);
        assert!(ctx.ensure_write_allowed(&path, false).is_ok());
        assert!(ctx.ensure_write_allowed(&path, true).is_ok());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn refuses_to_overwrite_a_file_changed_after_it_was_read() {
        let root =
            std::env::temp_dir().join(format!("harmus-stale-guard-{}", crate::util::short_id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("user.txt");
        std::fs::write(&path, "one").unwrap();
        let session = Arc::new(Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        ));
        let ctx = ToolCtx::new(root.clone(), root.clone()).with_session(session.clone());

        session.mark_read(&path);
        assert!(ctx.ensure_write_allowed(&path, false).is_ok());

        std::fs::write(&path, "the user edited this").unwrap();
        let error = ctx.ensure_write_allowed(&path, false).unwrap_err();
        assert!(error.contains("changed on disk"), "{error}");
        assert!(ctx.ensure_write_allowed(&path, true).is_ok());

        session.mark_read(&path);
        assert!(ctx.ensure_write_allowed(&path, false).is_ok());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn own_writes_refresh_the_observed_hash() {
        let root =
            std::env::temp_dir().join(format!("harmus-own-write-{}", crate::util::short_id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("file.txt");
        std::fs::write(&path, "one").unwrap();
        let session = Arc::new(Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        ));
        let ctx = ToolCtx::new(root.clone(), root.clone()).with_session(session.clone());

        session.mark_read(&path);
        std::fs::write(&path, "two").unwrap();
        session.record_change(&path, "modified", "edit", Some("one"), Some("two"));
        assert!(ctx.ensure_write_allowed(&path, false).is_ok());

        std::fs::remove_dir_all(&root).unwrap();
    }
}

pub mod apply_patch;
pub mod bash;
pub mod diagnostics;
pub mod edit;
pub mod find_symbol;
pub mod git;
pub mod glob;
pub mod grep;
pub mod ls;
pub mod memory;
pub mod project;
pub mod read;
pub mod skill;
pub mod test;
pub mod update_plan;
pub mod verify;
pub mod write;
