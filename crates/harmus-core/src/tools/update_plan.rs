//! The update_plan tool: let the agent record progress and revise its plan.

use super::*;

pub struct UpdatePlanTool;

impl Tool for UpdatePlanTool {
    fn name(&self) -> &'static str {
        "update_plan"
    }
    fn description(&self) -> &'static str {
        "Replace the current plan with an updated step list. Mark steps in_progress, completed, or failed as you work, and add or revise steps when the task changes. Send the full list every time."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "goal": prop("Optional revised goal"),
                "steps": {
                    "type": "array",
                    "description": "The complete step list",
                    "items": {
                        "type": "object",
                        "properties": {
                            "title": prop("Step description"),
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "completed", "failed"]
                            },
                            "note": prop("Optional short note"),
                            "depends_on": {
                                "type": "array",
                                "description": "1-based step numbers this step depends on",
                                "items": { "type": "number" }
                            }
                        },
                        "required": ["title"]
                    }
                }
            },
            "required": ["steps"]
        })
    }

    fn execute(&self, input: &Value, ctx: &ToolCtx) -> ToolResult {
        let Some(session) = &ctx.session else {
            return ToolResult::err("update_plan: no active session");
        };
        match session.update_plan(input) {
            Ok(plan) => ToolResult::ok(plan.render()),
            Err(e) => ToolResult::err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;

    #[test]
    fn updates_a_session_plan() {
        let dir =
            std::env::temp_dir().join(format!("harmus-plan-tool-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = std::sync::Arc::new(Session::new(
            dir.clone(),
            dir.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        ));
        session.set_plan(crate::plan::Plan::new("task", vec![]));
        let ctx = ToolCtx::new(dir.clone(), dir.clone()).with_session(session.clone());
        let r = UpdatePlanTool.execute(
            &json!({ "steps": [
                { "title": "read code", "status": "completed" },
                { "title": "patch it", "status": "in_progress" }
            ]}),
            &ctx,
        );
        assert!(!r.error, "{}", r.output);
        assert!(r.output.contains("1/2 done"));
        assert_eq!(session.plan().unwrap().steps.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn requires_a_session() {
        let dir = std::env::temp_dir();
        let ctx = ToolCtx::new(dir.clone(), dir);
        let r = UpdatePlanTool.execute(&json!({ "steps": [{ "title": "x" }] }), &ctx);
        assert!(r.error);
    }
}
