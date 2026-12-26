//! The write tool: create or overwrite files atomically.

use super::*;

pub struct WriteTool;

impl Tool for WriteTool {
    fn name(&self) -> &'static str {
        "write"
    }
    fn description(&self) -> &'static str {
        "Create or overwrite a file with the given content. Parent directories are created as needed. Writes are atomic. Prefer edit or apply_patch for changes to existing files."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": prop("Path of the file to write (relative to the cwd or absolute inside the workspace)"),
                "content": prop("Full file content to write"),
                "force": { "type": "boolean", "description": "Overwrite a file with uncommitted git changes that was not read in this session" }
            },
            "required": ["path", "content"]
        })
    }

    fn execute(&self, input: &Value, ctx: &ToolCtx) -> ToolResult {
        let Some(raw_path) = str_field(input, "path") else {
            return ToolResult::err("write: missing required field `path`");
        };
        let Some(content) = str_field(input, "content") else {
            return ToolResult::err("write: missing required field `content`");
        };
        let path = match ctx.resolve(&raw_path) {
            Ok(path) => path,
            Err(e) => return ToolResult::err(format!("write: {e}")),
        };
        if let Err(e) = ctx.ensure_in_scope(&workspace_relative(&ctx.root, &path)) {
            return ToolResult::err(format!("write: {e}"));
        }
        if path.is_dir() {
            return ToolResult::err(format!("write: {} is a directory", path.display()));
        }
        let force = bool_field(input, "force");
        if let Err(e) = ctx.ensure_write_allowed(&path, force) {
            return ToolResult::err(format!("write: {e}"));
        }
        let before = std::fs::read_to_string(&path).ok();
        let existed = before.is_some();
        if let Err(e) = validate_new_content(before.as_deref(), &content) {
            return ToolResult::err(format!("write: {e}"));
        }
        if before.as_deref() == Some(content.as_str()) {
            return ToolResult::ok(format!(
                "{} is already up to date ({} lines)",
                path.display(),
                content.lines().count()
            ));
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && std::fs::create_dir_all(parent).is_err() {
                return ToolResult::err(format!(
                    "write: cannot create parent dir for {}",
                    path.display()
                ));
            }
        }
        match write_text_verified(&path, &content) {
            Ok(()) => {
                ctx.record_change(
                    &path,
                    if existed { "modified" } else { "created" },
                    "write",
                    before.as_deref(),
                    Some(&content),
                );
                ToolResult::ok(format!(
                    "Wrote {} to {} ({} lines)",
                    crate::util::format_size(content.len() as u64),
                    path.display(),
                    content.lines().count()
                ))
            }
            Err(e) => ToolResult::err(format!("write: failed to write {}: {e}", path.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_creates_parents_and_records_change() {
        let dir = std::env::temp_dir().join(format!("harmus-write-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = ToolCtx::new(dir.clone(), dir.clone());
        let r = WriteTool.execute(
            &json!({ "path": "nested/deep/file.txt", "content": "hello" }),
            &ctx,
        );
        assert!(!r.error, "{}", r.output);
        assert_eq!(
            std::fs::read_to_string(dir.join("nested/deep/file.txt")).unwrap(),
            "hello"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn identical_content_is_reported_as_unchanged() {
        let dir = std::env::temp_dir().join(format!("harmus-write-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "hello\n").unwrap();
        let ctx = ToolCtx::new(dir.clone(), dir.clone());
        let r = WriteTool.execute(&json!({ "path": "f.txt", "content": "hello\n" }), &ctx);
        assert!(!r.error, "{}", r.output);
        assert!(r.output.contains("already up to date"), "{}", r.output);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_to_write_conflict_markers() {
        let dir = std::env::temp_dir().join(format!("harmus-write-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = ToolCtx::new(dir.clone(), dir.clone());
        let r = WriteTool.execute(
            &json!({ "path": "f.txt", "content": "<<<<<<< HEAD\nx\n=======\ny\n>>>>>>> branch\n" }),
            &ctx,
        );
        assert!(r.error);
        assert!(r.output.contains("conflict markers"), "{}", r.output);
        assert!(!dir.join("f.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn blocks_writes_outside_the_workspace() {
        let dir = std::env::temp_dir().join(format!("harmus-write-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = ToolCtx::new(dir.clone(), dir.clone());
        let r = WriteTool.execute(&json!({ "path": "../escape.txt", "content": "x" }), &ctx);
        assert!(r.error);
        assert!(r.output.contains("outside the workspace"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
