//! The mock provider: deterministic, offline. Used by the test-suite and by
//! `harmus doctor` to validate the whole agent loop without a model.

use super::*;
use crate::types::{ContentBlock, Message, ModelInfo, Role};
use serde_json::json;
use std::sync::atomic::AtomicBool;

pub struct MockProvider {
    pub model: String,
}

impl Provider for MockProvider {
    fn id(&self) -> &str {
        "mock"
    }
    fn api_base(&self) -> &str {
        "mock://local"
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Local
    }

    fn list_models(&self) -> Result<Vec<ModelInfo>, String> {
        Ok(vec![
            ModelInfo {
                id: "mock/echo".into(),
                provider: "mock".into(),
                model: "echo".into(),
                name: "echo (offline test model)".into(),
                kind: ProviderKind::Local,
                context: Some(8192),
                default: Some(true),
            },
            ModelInfo {
                id: "mock/tools".into(),
                provider: "mock".into(),
                model: "tools".into(),
                name: "tools (offline, exercises built-in tools)".into(),
                kind: ProviderKind::Local,
                context: Some(8192),
                default: None,
            },
            ModelInfo {
                id: "mock/external".into(),
                provider: "mock".into(),
                model: "external".into(),
                name: "external (offline, exercises plugin tools)".into(),
                kind: ProviderKind::Local,
                context: Some(8192),
                default: None,
            },
            ModelInfo {
                id: "mock/write".into(),
                provider: "mock".into(),
                model: "write".into(),
                name: "write (offline, writes mock_output.txt once)".into(),
                kind: ProviderKind::Local,
                context: Some(8192),
                default: None,
            },
            ModelInfo {
                id: "mock/plan".into(),
                provider: "mock".into(),
                model: "plan".into(),
                name: "plan (offline, returns a structured plan)".into(),
                kind: ProviderKind::Local,
                context: Some(8192),
                default: None,
            },
        ])
    }

    fn chat(
        &self,
        req: &ChatRequest<'_>,
        emit: &mut dyn FnMut(StreamEvent),
        _cancel: &AtomicBool,
    ) -> Result<AssistantTurn, String> {
        let last_user_text: String = req
            .messages
            .iter()
            .rev()
            .find_map(|m| {
                let is_user_text = m.role == Role::User
                    && m.content
                        .iter()
                        .any(|b| matches!(b, ContentBlock::Text { .. }));
                is_user_text.then(|| {
                    m.content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Text { text } => Some(text.clone()),
                            _ => None,
                        })
                        .collect::<String>()
                })
            })
            .unwrap_or_default();

        let last_is_tool_result = req
            .messages
            .last()
            .map(|m: &Message| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
            })
            .unwrap_or(false);

        let mut turn = AssistantTurn::default();
        if self.model == "plan" {
            let goal = last_user_text
                .split("\n\n")
                .nth(1)
                .unwrap_or(last_user_text.as_str())
                .trim()
                .to_string();
            turn.text = format!(
                "{{\"goal\": \"{}\", \"steps\": [{{\"title\": \"inspect the relevant code\"}}, {{\"title\": \"make the change\"}}, {{\"title\": \"run verification\"}}]}}",
                goal.replace('"', "'")
            );
            emit(StreamEvent::TextDelta(turn.text.clone()));
            turn.usage = crate::types::Usage {
                input_tokens: 5,
                output_tokens: 20,
            };
            return Ok(turn);
        }
        if self.model == "tools" && !last_is_tool_result && !last_user_text.trim().is_empty() {
            // Exercise a tool call round-trip: run bash `echo`.
            turn.tool_calls.push(crate::types::ToolCall::new(
                "mock-1",
                "bash",
                json!({ "command": "echo hello-from-harmus-mock" }),
            ));
            turn.text = "[mock] running a tool…".into();
            emit(StreamEvent::TextDelta(turn.text.clone()));
            turn.usage = crate::types::Usage {
                input_tokens: 10,
                output_tokens: 10,
            };
            return Ok(turn);
        }
        if self.model == "write" && !last_is_tool_result && !last_user_text.trim().is_empty() {
            // Exercise a write round-trip so orchestration and integration can
            // be driven end to end without a network model.
            turn.tool_calls.push(crate::types::ToolCall::new(
                "mock-write-1",
                "write",
                json!({ "path": "mock_output.txt", "content": "written by mock/write\n" }),
            ));
            turn.text = "[mock] writing mock_output.txt…".into();
            emit(StreamEvent::TextDelta(turn.text.clone()));
            turn.usage = crate::types::Usage {
                input_tokens: 10,
                output_tokens: 10,
            };
            return Ok(turn);
        }
        if self.model == "external" && !last_is_tool_result && !last_user_text.trim().is_empty() {
            // Exercise an external (plugin) tool round-trip: call the first
            // non-built-in tool advertised in the request.
            if let Some(spec) = req
                .tools
                .iter()
                .find(|t| !crate::tools::is_builtin(&t.name))
            {
                turn.tool_calls.push(crate::types::ToolCall::new(
                    "mock-ext-1",
                    spec.name.clone(),
                    json!({ "text": last_user_text.trim() }),
                ));
                turn.text = format!("[mock] calling external tool {}…", spec.name);
                emit(StreamEvent::TextDelta(turn.text.clone()));
                turn.usage = crate::types::Usage {
                    input_tokens: 10,
                    output_tokens: 10,
                };
                return Ok(turn);
            }
            turn.text = "[mock] no external tool available".into();
            emit(StreamEvent::TextDelta(turn.text.clone()));
            return Ok(turn);
        }

        let reply = if last_is_tool_result {
            "mock turn complete: the tool ran.".to_string()
        } else {
            format!("mock echo: {}", last_user_text.trim())
        };
        for ch in reply.chars() {
            emit(StreamEvent::TextDelta(ch.to_string()));
        }
        turn.text = reply;
        turn.usage = crate::types::Usage {
            input_tokens: 8,
            output_tokens: 8,
        };
        Ok(turn)
    }
}

/// Register the mock provider for a resolved model id like `mock/echo`.
pub fn try_instantiate_mock(model: &str) -> Option<Box<dyn Provider>> {
    if model.starts_with("mock/") || model == "mock" {
        Some(Box::new(MockProvider {
            model: model.trim_start_matches("mock/").to_string(),
        }))
    } else {
        None
    }
}
