//! The bash tool: shell command execution with timeouts, cancellation, and
//! process-group cleanup.

use super::*;
use std::time::Duration;

pub struct BashTool;

/// Combined output cap for the model-facing result.
const OUTPUT_LIMIT: usize = 100 * 1024;

impl Tool for BashTool {
    fn name(&self) -> &'static str {
        "bash"
    }
    fn description(&self) -> &'static str {
        "Execute a shell command (bash on Unix, PowerShell on Windows) with combined stdout and stderr. Use it for builds, tests, git, and inspection. Prefer read for whole files and grep/glob for searching. Commands run with a timeout (default 120s) and are killed on cancellation."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": prop("Shell command to execute"),
                "timeout": { "type": "number", "description": "Timeout in seconds (default from config, usually 120)" }
            },
            "required": ["command"]
        })
    }

    fn execute(&self, input: &Value, ctx: &ToolCtx) -> ToolResult {
        let Some(command) = str_field(input, "command") else {
            return ToolResult::err("bash: missing required field `command`");
        };
        let timeout_secs = input
            .get("timeout")
            .and_then(Value::as_f64)
            .filter(|t| *t > 0.0)
            .unwrap_or(ctx.config.bash_timeout_secs as f64);
        match crate::process::run_shell(
            &command,
            &ctx.cwd,
            Some(Duration::from_secs_f64(timeout_secs.clamp(1.0, 86_400.0))),
            &ctx.cancel,
            &ctx.env,
            OUTPUT_LIMIT,
        ) {
            Ok(outcome) => {
                let mut out = outcome.output.clone();
                if outcome.timed_out {
                    out.push_str(&format!("\n[harmus] timed out after {timeout_secs:.0}s"));
                    return ToolResult::err(out);
                }
                if outcome.cancelled {
                    out.push_str("\n[harmus] cancelled by user");
                    return ToolResult::err(out);
                }
                if outcome.truncated {
                    out.push_str(&format!(
                        "\n[harmus] output truncated at {}",
                        crate::util::format_size(OUTPUT_LIMIT as u64)
                    ));
                }
                let code = outcome
                    .exit
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "?".to_string());
                out.push_str(&format!(
                    "\n(exit {code}, {})",
                    crate::util::format_duration_ms(outcome.duration_ms)
                ));
                ToolResult::ok(out)
            }
            Err(e) => ToolResult::err(format!("bash: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_and_reports_exit_code() {
        let dir = std::env::temp_dir();
        let ctx = ToolCtx::new(dir.clone(), dir);
        let r = BashTool.execute(&json!({ "command": "echo hello" }), &ctx);
        assert!(!r.error, "{}", r.output);
        assert!(r.output.contains("hello"));
        assert!(r.output.contains("(exit 0,"));
    }

    #[test]
    fn default_timeout_is_configured() {
        let dir = std::env::temp_dir();
        let mut ctx = ToolCtx::new(dir.clone(), dir);
        ctx.config = Arc::new(Config {
            bash_timeout_secs: 1,
            ..Config::default()
        });
        let r = BashTool.execute(&json!({ "command": "sleep 5" }), &ctx);
        assert!(r.error);
        assert!(r.output.contains("timed out"));
    }
}
