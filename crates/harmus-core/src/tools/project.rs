//! The project tool: a bounded repository overview and reverse-dependency
//! impact analysis, so the agent can orient itself before editing.

use super::*;
use crate::repo;

pub struct ProjectTool;

impl Tool for ProjectTool {
    fn name(&self) -> &'static str {
        "project"
    }
    fn description(&self) -> &'static str {
        "Summarize the repository: languages, build systems, frameworks, entry points, test roots, config files, and top-level layout. Pass `impact` paths to list files that depend on them and the tests likely to cover them. Read-only and bounded."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "impact": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Files to analyze for reverse dependencies instead of listing the top level"
                },
                "depth": {
                    "type": "integer",
                    "description": "Dependency depth for impact analysis (default 2)"
                }
            },
            "required": []
        })
    }

    fn execute(&self, input: &Value, ctx: &ToolCtx) -> ToolResult {
        let impact: Vec<String> = input
            .get("impact")
            .and_then(Value::as_array)
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let mut out = String::new();
        if impact.is_empty() {
            let overview = repo::overview(&ctx.root);
            out.push_str(&format!("Repository: {}\n", overview.root));
            out.push_str(&format!(
                "  {} file(s), {}\n",
                overview.file_count,
                crate::util::format_size(overview.total_bytes)
            ));
            out.push_str(&format!("  {}\n", overview.summary_line()));
            if !overview.package_managers.is_empty() {
                out.push_str(&format!(
                    "  package managers: {}\n",
                    overview.package_managers.join(", ")
                ));
            }
            if !overview.entry_points.is_empty() {
                out.push_str(&format!(
                    "  entry points: {}\n",
                    overview
                        .entry_points
                        .iter()
                        .take(20)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !overview.config_files.is_empty() {
                out.push_str(&format!(
                    "  config: {}\n",
                    overview
                        .config_files
                        .iter()
                        .take(20)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !overview.dependencies.is_empty() {
                out.push_str(&format!(
                    "  dependencies: {}{}\n",
                    overview
                        .dependencies
                        .iter()
                        .take(40)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", "),
                    if overview.dependencies.len() > 40 {
                        ", …"
                    } else {
                        ""
                    }
                ));
            }
            out.push_str("\nTop level:\n");
            if let Ok(entries) = std::fs::read_dir(&ctx.cwd) {
                let mut names: Vec<String> = entries
                    .flatten()
                    .filter_map(|entry| {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if name.starts_with('.') && name != ".harmus.md" {
                            return None;
                        }
                        let kind = if entry.path().is_dir() { "/" } else { "" };
                        Some(format!("{name}{kind}"))
                    })
                    .collect();
                names.sort();
                for name in names.iter().take(60) {
                    out.push_str(&format!("  {name}\n"));
                }
                if names.len() > 60 {
                    out.push_str("  …\n");
                }
            }
        } else {
            let depth = input
                .get("depth")
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .clamp(1, 5) as usize;
            out.push('\n');
            out.push_str(&repo::impact(&ctx.root, &impact, depth).render());
        }
        ToolResult::ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_languages_and_entry_points() {
        let dir = std::env::temp_dir().join(format!("harmus-project-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\n\n[dependencies]\nserde = \"1\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        let ctx = ToolCtx::new(dir.clone(), dir.clone());
        let r = ProjectTool.execute(&json!({}), &ctx);
        assert!(!r.error, "{}", r.output);
        assert!(r.output.contains("rust"), "{}", r.output);
        assert!(r.output.contains("src/main.rs"), "{}", r.output);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn impact_lists_dependents() {
        let dir = std::env::temp_dir().join(format!("harmus-project-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/util.ts"), "export const x = 1;\n").unwrap();
        std::fs::write(
            dir.join("src/main.ts"),
            "import { x } from './util';\nconsole.log(x);\n",
        )
        .unwrap();
        let ctx = ToolCtx::new(dir.clone(), dir.clone());
        let r = ProjectTool.execute(&json!({"impact": ["src/util.ts"]}), &ctx);
        assert!(!r.error, "{}", r.output);
        assert!(r.output.contains("src/main.ts"), "{}", r.output);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
