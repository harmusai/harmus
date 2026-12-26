//! The edit tool: exact-string replacement with occurrence checking,
//! CRLF-aware matching, atomic writes, and change tracking.

use super::*;

pub struct EditTool;

impl Tool for EditTool {
    fn name(&self) -> &'static str {
        "edit"
    }
    fn description(&self) -> &'static str {
        "Edit a file by replacing an exact string. The old_string must match exactly once unless replace_all is true. Read the file first. To create a file use write; for several files at once use apply_patch."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": prop("Path of the file to edit"),
                "old_string": prop("Exact text to replace (must match once, or everywhere with replace_all)"),
                "new_string": prop("Replacement text"),
                "replace_all": { "type": "boolean", "description": "Replace every occurrence instead of requiring a unique match" },
                "force": { "type": "boolean", "description": "Edit a file with uncommitted git changes that was not read in this session" }
            },
            "required": ["path", "old_string", "new_string"]
        })
    }

    fn execute(&self, input: &Value, ctx: &ToolCtx) -> ToolResult {
        let Some(raw_path) = str_field(input, "path") else {
            return ToolResult::err("edit: missing required field `path`");
        };
        let Some(old_string) = str_field(input, "old_string") else {
            return ToolResult::err("edit: missing required field `old_string`");
        };
        let Some(new_string) = str_field(input, "new_string") else {
            return ToolResult::err("edit: missing required field `new_string`");
        };
        if old_string.is_empty() {
            return ToolResult::err("edit: old_string must not be empty (use write for new files)");
        }
        if old_string == new_string {
            return ToolResult::err("edit: old_string and new_string are identical");
        }
        let replace_all = bool_field(input, "replace_all");
        let force = bool_field(input, "force");

        let path = match ctx.resolve(&raw_path) {
            Ok(path) => path,
            Err(e) => return ToolResult::err(format!("edit: {e}")),
        };
        if let Err(e) = ctx.ensure_in_scope(&workspace_relative(&ctx.root, &path)) {
            return ToolResult::err(format!("edit: {e}"));
        }
        if let Err(e) = ctx.ensure_write_allowed(&path, force) {
            return ToolResult::err(format!("edit: {e}"));
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => return ToolResult::err(format!("edit: cannot read {}: {e}", path.display())),
        };

        let crlf = text.contains("\r\n");
        let (old_variant, new_variant) = if crlf && !old_string.contains('\r') {
            (
                old_string.replace('\n', "\r\n"),
                new_string.replace("\r\n", "\n").replace('\n', "\r\n"),
            )
        } else {
            (old_string.clone(), new_string.clone())
        };

        let (needle, replacement) = if text.contains(&old_variant) {
            (old_variant.as_str(), new_variant.as_str())
        } else {
            (old_string.as_str(), new_string.as_str())
        };

        let occurrences = text.matches(needle).count();
        if occurrences == 0 {
            return ToolResult::err(format!(
                "edit: old_string not found in {} — read the file and copy the text exactly, including indentation and line endings",
                path.display()
            ));
        }
        if occurrences > 1 && !replace_all {
            return ToolResult::err(format!(
                "edit: old_string appears {occurrences} times in {} — include surrounding context to make it unique, or pass replace_all: true",
                path.display()
            ));
        }

        let new_text = if replace_all {
            text.replace(needle, replacement)
        } else {
            text.replacen(needle, replacement, 1)
        };
        if let Err(e) = validate_new_content(Some(&text), &new_text) {
            return ToolResult::err(format!("edit: {e}"));
        }
        if let Err(e) = write_text_verified(&path, &new_text) {
            return ToolResult::err(format!("edit: {e}"));
        }
        let replaced = if replace_all { occurrences } else { 1 };
        ctx.record_change(&path, "modified", "edit", Some(&text), Some(&new_text));
        ToolResult::ok(format!(
            "Edited {}: replaced {replaced} occurrence{} of the old string",
            path.display(),
            if replaced == 1 { "" } else { "s" }
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (std::path::PathBuf, ToolCtx) {
        let dir = std::env::temp_dir().join(format!("harmus-edit-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        (dir.clone(), ToolCtx::new(dir.clone(), dir))
    }

    #[test]
    fn replaces_unique_match() {
        let (dir, ctx) = setup();
        std::fs::write(dir.join("f.txt"), "one two three").unwrap();
        let r = EditTool.execute(
            &json!({ "path": "f.txt", "old_string": "two", "new_string": "TWO" }),
            &ctx,
        );
        assert!(!r.error, "{}", r.output);
        assert_eq!(
            std::fs::read_to_string(dir.join("f.txt")).unwrap(),
            "one TWO three"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_ambiguous_match() {
        let (dir, ctx) = setup();
        std::fs::write(dir.join("f.txt"), "na na").unwrap();
        let r = EditTool.execute(
            &json!({ "path": "f.txt", "old_string": "na", "new_string": "x" }),
            &ctx,
        );
        assert!(r.error);
        assert!(r.output.contains("2 times"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replace_all_works() {
        let (dir, ctx) = setup();
        std::fs::write(dir.join("f.txt"), "na na").unwrap();
        let r = EditTool.execute(
            &json!({ "path": "f.txt", "old_string": "na", "new_string": "x", "replace_all": true }),
            &ctx,
        );
        assert!(!r.error, "{}", r.output);
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "x x");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn matches_crlf_files() {
        let (dir, ctx) = setup();
        std::fs::write(dir.join("f.txt"), "one\r\ntwo\r\n").unwrap();
        let r = EditTool.execute(
            &json!({ "path": "f.txt", "old_string": "one\ntwo", "new_string": "one\nTWO" }),
            &ctx,
        );
        assert!(!r.error, "{}", r.output);
        assert_eq!(
            std::fs::read_to_string(dir.join("f.txt")).unwrap(),
            "one\r\nTWO\r\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_identical_strings() {
        let (dir, ctx) = setup();
        std::fs::write(dir.join("f.txt"), "a").unwrap();
        let r = EditTool.execute(
            &json!({ "path": "f.txt", "old_string": "a", "new_string": "a" }),
            &ctx,
        );
        assert!(r.error);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
