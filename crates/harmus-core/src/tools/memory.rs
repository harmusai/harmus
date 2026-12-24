//! The memory tool: record, search, list, and forget durable project facts.

use super::*;
use crate::memory::{self, MemoryKind, MemoryScope};

pub struct MemoryTool;

impl Tool for MemoryTool {
    fn name(&self) -> &'static str {
        "memory"
    }
    fn description(&self) -> &'static str {
        "Record and recall durable project knowledge (architecture, conventions, commands, decisions, known issues, solved problems). `add` stores one concise fact; `search` ranks existing entries; `list` shows recent entries; `forget` deletes one. Store facts, not transcripts, and never store secrets."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["add", "search", "list", "forget"],
                    "description": "What to do"
                },
                "text": prop("The fact to store (add)"),
                "kind": {
                    "type": "string",
                    "enum": ["architecture", "module", "dependency", "convention", "command", "decision", "issue", "solution", "note"],
                    "description": "Entry kind (add)"
                },
                "scope": {
                    "type": "string",
                    "enum": ["project", "global"],
                    "description": "project (default) or global"
                },
                "files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Files the fact relates to"
                },
                "tags": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Free-form tags"
                },
                "pinned": {
                    "type": "boolean",
                    "description": "Always include this entry in the system prompt"
                },
                "query": prop("Search text (search)"),
                "id": prop("Entry id (forget)")
            },
            "required": ["action"]
        })
    }

    fn execute(&self, input: &Value, ctx: &ToolCtx) -> ToolResult {
        if !ctx.config.memory.enabled {
            return ToolResult::err(
                "memory: project memory is disabled (set memory.enabled to enable it)",
            );
        }
        let action = str_field(input, "action").unwrap_or_else(|| "search".into());
        let root = &ctx.root;
        match action.as_str() {
            "add" => {
                let Some(text) = str_field(input, "text") else {
                    return ToolResult::err("memory: `text` is required");
                };
                let kind = str_field(input, "kind")
                    .and_then(|raw| MemoryKind::parse(&raw))
                    .unwrap_or(MemoryKind::Note);
                let scope = str_field(input, "scope")
                    .and_then(|raw| MemoryScope::parse(&raw))
                    .unwrap_or(MemoryScope::Project);
                if scope == MemoryScope::Global && !ctx.config.memory.allow_global {
                    return ToolResult::err(
                        "memory: global memory is disabled (set memory.allowGlobal to enable it)",
                    );
                }
                let files = string_array(input, "files");
                let tags = string_array(input, "tags");
                let pinned = bool_field(input, "pinned");
                match memory::add(
                    root,
                    scope,
                    kind,
                    &text,
                    &format!(
                        "agent session {}",
                        ctx.session.as_ref().map(|s| s.id.as_str()).unwrap_or("-")
                    ),
                    files,
                    tags,
                    pinned,
                    None,
                ) {
                    Ok(outcome) => ToolResult::ok(format!(
                        "{} {} memory entry {} ({}).\n{}",
                        if outcome.duplicate {
                            "Updated"
                        } else {
                            "Recorded"
                        },
                        scope.as_str(),
                        outcome.entry.id,
                        kind.as_str(),
                        outcome.entry.render()
                    )),
                    Err(error) => ToolResult::err(error),
                }
            }
            "search" => {
                let query = str_field(input, "query").unwrap_or_default();
                let entries = memory::search(root, &query, 20);
                if entries.is_empty() {
                    return ToolResult::ok(format!("No memory entries match `{query}`."));
                }
                let mut out = String::new();
                for entry in &entries {
                    out.push_str(&entry.render());
                    out.push_str("\n\n");
                }
                ToolResult::ok(out.trim_end().to_string())
            }
            "list" => {
                let store = memory::load(root);
                if store.entries.is_empty() {
                    return ToolResult::ok("No memory entries recorded.");
                }
                let mut out = String::from("Memory entries:\n");
                for entry in store.entries.iter().take(100) {
                    out.push_str(&format!("  {}\n", entry.index_line()));
                }
                for issue in &store.issues {
                    out.push_str(&format!("  warning: {issue}\n"));
                }
                ToolResult::ok(out)
            }
            "forget" => {
                let Some(id) = str_field(input, "id") else {
                    return ToolResult::err("memory: `id` is required");
                };
                match memory::forget(root, &id) {
                    Ok(entry) => ToolResult::ok(format!("Forgot {}: {}", entry.id, entry.text)),
                    Err(error) => ToolResult::err(error),
                }
            }
            other => ToolResult::err(format!(
                "memory: unknown action `{other}` (add, search, list, forget)"
            )),
        }
    }
}

fn string_array(input: &Value, key: &str) -> Vec<String> {
    input
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> (std::path::PathBuf, ToolCtx) {
        let dir = std::env::temp_dir().join(format!("harmus-memtool-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join(".harmus")).unwrap();
        let ctx = ToolCtx::new(dir.clone(), dir.clone());
        (dir, ctx)
    }

    #[test]
    fn adds_and_searches() {
        let (dir, ctx) = ctx();
        let added = MemoryTool.execute(
            &json!({"action": "add", "text": "the engine is Rust", "kind": "architecture", "pinned": true}),
            &ctx,
        );
        assert!(!added.error, "{}", added.output);
        let found = MemoryTool.execute(&json!({"action": "search", "query": "engine rust"}), &ctx);
        assert!(found.output.contains("the engine is Rust"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_secrets() {
        let (dir, ctx) = ctx();
        let result = MemoryTool.execute(
            &json!({"action": "add", "text": "api key sk-abcdefghijklmnopqrstuvwx"}),
            &ctx,
        );
        assert!(result.error);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn disabled_memory_refuses_all_actions() {
        let (dir, ctx) = ctx();
        let mut config = crate::config::Config::default();
        config.memory.enabled = false;
        let mut ctx = ctx;
        ctx.config = std::sync::Arc::new(config);
        let result = MemoryTool.execute(&json!({"action": "list"}), &ctx);
        assert!(result.error);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
