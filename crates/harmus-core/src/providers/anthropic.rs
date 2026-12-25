//! Anthropic Messages API provider (native protocol, SSE streaming).

use super::*;
use crate::types::{ContentBlock, ModelInfo, Usage};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub struct AnthropicProvider {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub timeout: Duration,
    pub tools_enabled: bool,
}

impl AnthropicProvider {
    pub fn new(
        base_url: String,
        api_key: Option<String>,
        model: String,
        timeout: Duration,
        tools_enabled: bool,
    ) -> Self {
        AnthropicProvider {
            base_url,
            api_key,
            model,
            timeout,
            tools_enabled,
        }
    }

    fn key(&self) -> Result<String, String> {
        self.api_key.clone().ok_or_else(|| {
            "missing API key: set ANTHROPIC_API_KEY (or HARMUS_ANTHROPIC_API_KEY)".to_string()
        })
    }
}

fn content_to_anthropic(block: &ContentBlock) -> Value {
    match block {
        ContentBlock::Text { text } => json!({ "type": "text", "text": text }),
        ContentBlock::ToolUse { id, name, input } => {
            json!({ "type": "tool_use", "id": id, "name": name, "input": input })
        }
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } => json!({
            "type": "tool_result",
            "tool_use_id": tool_use_id,
            "content": content,
            "is_error": is_error.unwrap_or(false),
        }),
    }
}

impl Provider for AnthropicProvider {
    fn id(&self) -> &str {
        "anthropic"
    }
    fn api_base(&self) -> &str {
        &self.base_url
    }

    fn list_models(&self) -> Result<Vec<ModelInfo>, String> {
        let key = self.key()?;
        let url = format!(
            "{}/v1/models?limit=100",
            self.base_url.trim_end_matches('/')
        );
        let resp = http_with_timeout(Duration::from_secs(8))
            .get(&url)
            .set("x-api-key", &key)
            .set("anthropic-version", "2023-06-01")
            .call();
        match resp {
            Ok(resp) => {
                let body: Value = resp.into_json().map_err(|e| e.to_string())?;
                let mut out = Vec::new();
                if let Some(data) = body.get("data").and_then(Value::as_array) {
                    for m in data {
                        let id = m.get("id").and_then(Value::as_str).unwrap_or_default();
                        let display = m.get("display_name").and_then(Value::as_str).unwrap_or(id);
                        if !id.is_empty() {
                            out.push(ModelInfo {
                                id: format!("anthropic/{id}"),
                                provider: "anthropic".into(),
                                model: id.to_string(),
                                name: display.to_string(),
                                kind: ProviderKind::Api,
                                context: m.get("context_window").and_then(Value::as_u64),
                                default: None,
                            });
                        }
                    }
                }
                if out.is_empty() {
                    out = super::catalog_models("anthropic", &self.base_url, ProviderKind::Api);
                }
                Ok(out)
            }
            Err(_) => Ok(super::catalog_models(
                "anthropic",
                &self.base_url,
                ProviderKind::Api,
            )),
        }
    }

    fn chat(
        &self,
        req: &ChatRequest<'_>,
        emit: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<AssistantTurn, String> {
        let key = self.key()?;
        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));

        let messages: Vec<Value> = req
            .messages
            .iter()
            .map(|m| json!({ "role": m.role.to_string(), "content": m.content.iter().map(content_to_anthropic).collect::<Vec<_>>() }))
            .collect();
        let tools: Vec<Value> = if self.tools_enabled {
            req.tools
                .iter()
                .map(|t| json!({ "name": t.name, "description": t.description, "input_schema": t.input_schema }))
                .collect()
        } else {
            Vec::new()
        };

        let mut body = json!({
            "model": self.model,
            "max_tokens": req.max_tokens,
            "system": req.system,
            "messages": messages,
            "stream": true,
        });
        if !tools.is_empty() {
            body["tools"] = json!(tools);
        }

        let agent = http_with_timeout(self.timeout);
        let response = super::send_with_retry("anthropic", cancel, || {
            agent
                .post(&url)
                .set("x-api-key", &key)
                .set("anthropic-version", "2023-06-01")
                .set("content-type", "application/json")
                .send_json(body.clone())
                .map_err(Box::new)
        })?;

        let reader = std::io::BufReader::new(response.into_reader());
        let mut turn = AssistantTurn::default();
        let mut tool_id = String::new();
        let mut tool_name = String::new();
        let mut tool_json = String::new();
        let mut finished = false;
        let mut sse = super::SseLines::new(reader, "data:");

        for item in &mut sse {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            let data = item.map_err(|e| format!("anthropic stream read failed: {e}"))?;
            let v: Value = match serde_json::from_str(&data) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let event = v.get("type").and_then(Value::as_str).unwrap_or_default();
            match event {
                "content_block_start" => {
                    let block = v.get("content_block").cloned().unwrap_or(Value::Null);
                    if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                        tool_id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        tool_name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        tool_json.clear();
                    }
                }
                "content_block_delta" => {
                    let delta = v.get("delta").cloned().unwrap_or(Value::Null);
                    match delta
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                    {
                        "text_delta" => {
                            let text = delta
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            turn.text.push_str(&text);
                            emit(StreamEvent::TextDelta(text));
                        }
                        "input_json_delta" => {
                            tool_json.push_str(
                                delta
                                    .get("partial_json")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default(),
                            );
                        }
                        _ => {}
                    }
                }
                "content_block_stop" => {
                    if !tool_name.is_empty() {
                        match super::parse_tool_arguments(&tool_json) {
                            Ok(input) => turn.tool_calls.push(crate::types::ToolCall::new(
                                tool_id.clone(),
                                tool_name.clone(),
                                input,
                            )),
                            Err(e) => turn.tool_calls.push(crate::types::ToolCall {
                                id: tool_id.clone(),
                                name: tool_name.clone(),
                                input: json!({}),
                                parse_error: Some(e),
                            }),
                        }
                        tool_name.clear();
                        tool_json.clear();
                    }
                }
                "message_start" => {
                    let usage = v
                        .pointer("/message/usage/input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    turn.usage.input_tokens = usage;
                }
                "message_delta" => {
                    let usage = v
                        .pointer("/usage/output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    turn.usage.output_tokens = usage;
                    if v.pointer("/delta/stop_reason")
                        .and_then(Value::as_str)
                        .is_some_and(|reason| reason == "max_tokens")
                    {
                        turn.truncated = true;
                    }
                }
                "message_stop" => {
                    finished = true;
                }
                "error" => {
                    let msg = v
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("stream error");
                    return Err(format!(
                        "anthropic stream error: {}",
                        crate::security::redact_secrets(msg)
                    ));
                }
                _ => {}
            }
        }
        let interrupted = !finished
            && !sse.done()
            && (!turn.text.is_empty()
                || !turn.tool_calls.is_empty()
                || turn.usage.input_tokens > 0);
        if interrupted {
            return Err(super::interrupted_stream("anthropic"));
        }
        if !finished
            && turn.text.is_empty()
            && turn.tool_calls.is_empty()
            && turn.usage.input_tokens == 0
        {
            return Err(super::incomplete_stream("anthropic"));
        }
        emit(StreamEvent::Usage(Usage {
            input_tokens: turn.usage.input_tokens,
            output_tokens: turn.usage.output_tokens,
        }));
        Ok(turn)
    }
}
