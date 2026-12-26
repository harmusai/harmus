//! The apply_patch tool: apply a unified diff to one or more files, with
//! workspace checks, validation before any write, atomic writes, and change
//! tracking.

use super::*;
use crate::patch::{apply_hunks, parse};

pub struct ApplyPatchTool;

impl Tool for ApplyPatchTool {
    fn name(&self) -> &'static str {
        "apply_patch"
    }
    fn description(&self) -> &'static str {
        "Apply a unified diff (---/+++/@@) to one or more files in one call. Supports creating files (--- /dev/null), deleting them (+++ /dev/null), and multiple hunks. All hunks are validated before anything is written. Use read first so line numbers and context are exact."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "patch": prop("Unified diff text, including ---, +++, and @@ hunk headers"),
                "force": { "type": "boolean", "description": "Overwrite files with uncommitted git changes that were not read in this session" }
            },
            "required": ["patch"]
        })
    }

    fn execute(&self, input: &Value, ctx: &ToolCtx) -> ToolResult {
        let Some(patch_text) = str_field(input, "patch") else {
            return ToolResult::err("apply_patch: missing required field `patch`");
        };
        let force = bool_field(input, "force");
        let files = match parse(&patch_text) {
            Ok(files) => files,
            Err(e) => return ToolResult::err(e),
        };

        let mut pending: Vec<Pending> = Vec::new();
        for file in &files {
            let rel = match file.path() {
                Ok(rel) => rel.to_string(),
                Err(e) => return ToolResult::err(e),
            };
            let path = match ctx.resolve(&rel) {
                Ok(path) => path,
                Err(e) => return ToolResult::err(format!("apply_patch: {e}")),
            };
            if let Err(e) = ctx.ensure_in_scope(&workspace_relative(&ctx.root, &path)) {
                return ToolResult::err(format!("apply_patch: {e}"));
            }
            if let Err(e) = ctx.ensure_write_allowed(&path, force) {
                return ToolResult::err(format!("apply_patch: {e}"));
            }
            let before = std::fs::read_to_string(&path).ok();
            if file.is_new() && before.as_deref().map(|b| !b.is_empty()).unwrap_or(false) {
                return ToolResult::err(format!(
                    "apply_patch: cannot create `{rel}`: it already exists and is not empty"
                ));
            }
            if !file.is_new() && before.is_none() {
                return ToolResult::err(format!("apply_patch: cannot read `{rel}`"));
            }
            let original = before.clone().unwrap_or_default();
            let applied = match apply_hunks(&original, &file.hunks, file.no_final_newline) {
                Ok(applied) => applied,
                Err(e) => return ToolResult::err(format!("apply_patch: `{rel}`: {e}")),
            };
            if file.is_delete() {
                if !applied.text.trim().is_empty() {
                    return ToolResult::err(format!(
                        "apply_patch: refusing to delete `{rel}`: the patch leaves {} byte(s) behind",
                        applied.text.len()
                    ));
                }
                pending.push(Pending {
                    path,
                    before,
                    after: None,
                    action: "deleted",
                    added: 0,
                    removed: applied.removed,
                });
            } else {
                let action = if file.is_new() { "created" } else { "updated" };
                if let Err(e) = validate_new_content(before.as_deref(), &applied.text) {
                    return ToolResult::err(format!("apply_patch: `{rel}`: {e}"));
                }
                pending.push(Pending {
                    path,
                    before,
                    after: Some(applied.text),
                    action,
                    added: applied.added,
                    removed: applied.removed,
                });
            }
        }

        // Apply every file or none. A failure part-way through rolls back the
        // files already written, so a multi-file patch never leaves a partial
        // edit behind.
        let mut written: Vec<usize> = Vec::new();
        let mut lines = Vec::new();
        for (index, item) in pending.iter().enumerate() {
            let result = match &item.after {
                Some(after) => write_text_verified(&item.path, after),
                None => std::fs::remove_file(&item.path)
                    .map_err(|e| format!("cannot delete {}: {e}", item.path.display())),
            };
            if let Err(e) = result {
                let rollback = rollback(&pending, &written);
                let mut out = lines.join("\n");
                out.push_str(&format!("\napply_patch: {e}"));
                if written.is_empty() {
                    out.push_str("\nno files were changed");
                } else if rollback.is_empty() {
                    out.push_str(&format!(
                        "\nrolled back {} previously written file(s)",
                        written.len()
                    ));
                } else {
                    out.push_str(&format!(
                        "\nrollback incomplete; check these files: {}",
                        rollback.join(", ")
                    ));
                }
                return ToolResult::err(out);
            }
            written.push(index);
            lines.push(format!(
                "{} {} (+{} -{})",
                item.action,
                item.path.display(),
                item.added,
                item.removed
            ));
        }
        for item in &pending {
            ctx.record_change(
                &item.path,
                item.action,
                "apply_patch",
                item.before.as_deref(),
                item.after.as_deref(),
            );
        }
        lines.push(format!("{} file(s) changed", pending.len()));
        ToolResult::ok(lines.join("\n"))
    }
}

/// One validated file update waiting to be written.
struct Pending {
    path: std::path::PathBuf,
    before: Option<String>,
    after: Option<String>,
    action: &'static str,
    added: usize,
    removed: usize,
}

/// Restore already-written files after a later write failed. Returns the
/// paths that could not be restored.
fn rollback(pending: &[Pending], written: &[usize]) -> Vec<String> {
    let mut problems = Vec::new();
    for index in written.iter().rev() {
        let item = &pending[*index];
        let result = match &item.before {
            Some(before) => crate::util::write_atomic(&item.path, before.as_bytes()),
            None => match std::fs::remove_file(&item.path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            },
        };
        if let Err(e) = result {
            problems.push(format!("{} ({e})", item.path.display()));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (std::path::PathBuf, ToolCtx) {
        let dir = std::env::temp_dir().join(format!("harmus-apatch-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        (dir.clone(), ToolCtx::new(dir.clone(), dir))
    }

    #[test]
    fn updates_creates_and_deletes() {
        let (dir, ctx) = setup();
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();

        let patch = "--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n--- /dev/null\n+++ b/b.txt\n@@ -0,0 +1,1 @@\n+new file\n";
        let r = ApplyPatchTool.execute(&json!({ "patch": patch }), &ctx);
        assert!(!r.error, "{}", r.output);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "one\nTWO\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("b.txt")).unwrap(),
            "new file\n"
        );

        let delete = "--- a/b.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-new file\n";
        let r = ApplyPatchTool.execute(&json!({ "patch": delete }), &ctx);
        assert!(!r.error, "{}", r.output);
        assert!(!dir.join("b.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn invalid_hunk_writes_nothing() {
        let (dir, ctx) = setup();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        let patch = "--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-missing\n+new\n--- /dev/null\n+++ b/b.txt\n@@ -0,0 +1,1 @@\n+x\n";
        let r = ApplyPatchTool.execute(&json!({ "patch": patch }), &ctx);
        assert!(r.error);
        assert!(!dir.join("b.txt").exists());
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_write_rolls_back_earlier_files() {
        let (dir, ctx) = setup();
        // Make `blocked` a file so creating `blocked/out.txt` fails.
        std::fs::write(dir.join("blocked"), "not a directory").unwrap();
        let patch = "--- /dev/null\n+++ b/ok.txt\n@@ -0,0 +1,1 @@\n+ok\n--- /dev/null\n+++ b/blocked/out.txt\n@@ -0,0 +1,1 @@\n+x\n";
        let r = ApplyPatchTool.execute(&json!({ "patch": patch }), &ctx);
        assert!(r.error, "{}", r.output);
        assert!(r.output.contains("rolled back"), "{}", r.output);
        assert!(
            !dir.join("ok.txt").exists(),
            "the first file must be restored"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_conflict_markers_introduced_by_a_patch() {
        let (dir, ctx) = setup();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        let patch = "--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,2 @@\n one\n+<<<<<<< HEAD\n";
        let r = ApplyPatchTool.execute(&json!({ "patch": patch }), &ctx);
        assert!(r.error);
        assert!(r.output.contains("conflict markers"), "{}", r.output);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_escaping_paths() {
        let (dir, ctx) = setup();
        let patch = "--- /dev/null\n+++ b/../escape.txt\n@@ -0,0 +1,1 @@\n+x\n";
        let r = ApplyPatchTool.execute(&json!({ "patch": patch }), &ctx);
        assert!(r.error);
        assert!(r.output.contains("outside the workspace") || r.output.contains("escapes"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
