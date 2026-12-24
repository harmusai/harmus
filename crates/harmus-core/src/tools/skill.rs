//! The skill tool: discover, inspect, activate, and propose reusable
//! procedures.

use super::*;

pub struct SkillTool;

impl Tool for SkillTool {
    fn name(&self) -> &'static str {
        "skill"
    }
    fn description(&self) -> &'static str {
        "Work with reusable skills (Markdown procedures under .harmus/skills). `list` shows available skills, `show` prints one, `activate` returns its instructions, and `propose` records a new skill for the user to review. Proposed skills never overwrite existing ones and cannot run until approved."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "show", "activate", "propose"],
                    "description": "What to do"
                },
                "name": prop("Skill name (show/activate/propose)"),
                "description": prop("One-line description (propose)"),
                "body": prop("Markdown instructions (propose)")
            },
            "required": ["action"]
        })
    }

    fn execute(&self, input: &Value, ctx: &ToolCtx) -> ToolResult {
        let action = str_field(input, "action").unwrap_or_else(|| "list".into());
        let catalog = crate::skills::discover(&ctx.root);
        match action.as_str() {
            "list" => {
                if catalog.skills.is_empty() {
                    return ToolResult::ok(
                        "No skills found. Add Markdown files under .harmus/skills/ to create one.",
                    );
                }
                let mut out = String::from("Skills:\n");
                for skill in &catalog.skills {
                    out.push_str(&format!("  {}\n", skill.summary_line()));
                }
                if !catalog.issues.is_empty() {
                    out.push_str("\nDiagnostics:\n");
                    for issue in &catalog.issues {
                        out.push_str(&format!(
                            "  [{}] {}: {}\n",
                            issue.severity, issue.path, issue.message
                        ));
                    }
                }
                ToolResult::ok(out)
            }
            "show" | "activate" => {
                let Some(name) = str_field(input, "name") else {
                    return ToolResult::err("skill: `name` is required");
                };
                if action == "activate" {
                    match crate::skills::activate(&catalog, &name) {
                        Ok(text) => ToolResult::ok(text),
                        Err(error) => ToolResult::err(error),
                    }
                } else {
                    match catalog.find(&name) {
                        Some(skill) => {
                            let mut out = format!(
                                "{}\nstatus: {}\nscope: {}\npath: {}\n\n",
                                skill.render(),
                                skill.status.as_str(),
                                skill.scope.as_str(),
                                skill.path
                            );
                            for issue in crate::skills::validate(skill) {
                                out.push_str(&format!("[{}] {}\n", issue.severity, issue.message));
                            }
                            ToolResult::ok(out)
                        }
                        None => ToolResult::err(format!("skill: no skill named `{name}`")),
                    }
                }
            }
            "propose" => {
                if !ctx.config.skills.allow_proposal {
                    return ToolResult::err(
                        "skill: proposing skills is disabled (set skills.allowProposal to enable it)",
                    );
                }
                let Some(name) = str_field(input, "name") else {
                    return ToolResult::err("skill: `name` is required");
                };
                let description = str_field(input, "description").unwrap_or_else(|| name.clone());
                let body = str_field(input, "body").unwrap_or_default();
                if body.trim().is_empty() {
                    return ToolResult::err("skill: `body` is required");
                }
                match crate::skills::propose(&ctx.root, &name, &description, &body) {
                    Ok(path) => ToolResult::ok(format!(
                        "Proposed skill `{name}` at {}.\nIt is disabled until the user reviews it and runs `harmus skills approve {name}`.",
                        path.display()
                    )),
                    Err(error) => ToolResult::err(format!("skill: {error}")),
                }
            }
            other => ToolResult::err(format!(
                "skill: unknown action `{other}` (list, show, activate, propose)"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_and_activates_skills() {
        let dir =
            std::env::temp_dir().join(format!("harmus-skilltool-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join(".harmus/skills")).unwrap();
        std::fs::write(
            dir.join(".harmus/skills/build.md"),
            "---\nname: build\ndescription: build it\n---\n\nrun cargo build\n",
        )
        .unwrap();
        let ctx = ToolCtx::new(dir.clone(), dir.clone());
        let list = SkillTool.execute(&json!({"action": "list"}), &ctx);
        assert!(!list.error);
        assert!(list.output.contains("build"));
        let activated = SkillTool.execute(&json!({"action": "activate", "name": "build"}), &ctx);
        assert!(!activated.error, "{}", activated.output);
        assert!(activated.output.contains("run cargo build"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn proposal_is_disabled_by_config() {
        let dir =
            std::env::temp_dir().join(format!("harmus-skilltool-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join(".harmus/skills")).unwrap();
        let mut config = crate::config::Config::default();
        config.skills.allow_proposal = false;
        let mut ctx = ToolCtx::new(dir.clone(), dir.clone());
        ctx.config = std::sync::Arc::new(config);
        let result = SkillTool.execute(
            &json!({"action": "propose", "name": "x", "description": "x", "body": "y"}),
            &ctx,
        );
        assert!(result.error);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
