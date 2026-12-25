//! OpenAI-compatible provider: `/chat/completions` with SSE streaming.
//!
//! One implementation covers every OpenAI-shaped endpoint — hosted APIs
//! (OpenAI, OpenRouter, Groq, DeepSeek, Mistral, xAI, Together, Fireworks)
//! and local runtimes (Ollama's /v1, LM Studio, llama.cpp's server, vLLM,
//! LiteLLM) plus any custom endpoint configured by the user.

use super::*;
use crate::types::{ContentBlock, ModelInfo, Role, Usage};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub struct OpenAiCompatibleProvider {
    pub provider_id: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub timeout: Duration,
    pub tools_enabled: bool,
}

impl OpenAiCompatibleProvider {
    pub fn new(
        provider_id: String,
        base_url: String,
        api_key: Option<String>,
        model: String,
        timeout: Duration,
        tools_enabled: bool,
    ) -> Self {
        OpenAiCompatibleProvider {
            provider_id,
            base_url,
            api_key,
            model,
            timeout,
            tools_enabled,
        }
    }

    fn kind(&self) -> ProviderKind {
        let b = &self.base_url;
        if b.starts_with("http://localhost")
            || b.starts_with("http://127.")
            || b.starts_with("http://0.0.0.0")
            || b.starts_with("http://[::1]")
        {
            ProviderKind::Local
        } else {
            ProviderKind::Api
        }
    }

    fn list_url(&self) -> String {
        format!("{}/models", self.base_url.trim_end_matches('/'))
    }

    fn chat_url(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }
}

fn message_to_openai(m: &crate::types::Message) -> Value {
    let text: String = m
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    match m.role {
        Role::User => {
            let tool_results: Vec<Value> = m
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => Some(
                        json!({ "role": "tool", "tool_call_id": tool_use_id, "content": content }),
                    ),
                    _ => None,
                })
                .collect();
            if tool_results.is_empty() {
                json!({ "role": "user", "content": text })
            } else if m
                .content
                .iter()
                .all(|b| matches!(b, ContentBlock::ToolResult { .. }))
            {
                Value::Array(tool_results)
            } else {
                // Tool results must directly follow the assistant tool calls,
                // so a text block in the same turn comes after them.
                let mut v = tool_results;
                if !text.is_empty() {
                    v.push(json!({ "role": "user", "content": text }));
                }
                Value::Array(v)
            }
        }
        Role::Assistant => {
            let tool_calls: Vec<Value> = m
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, name, input } => Some(json!({
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": serde_json::to_string(input).unwrap_or_default() }
                    })),
                    _ => None,
                })
                .collect();
            if tool_calls.is_empty() {
                json!({ "role": "assistant", "content": text })
            } else {
                let content = if text.is_empty() {
                    Value::Null
                } else {
                    json!(text)
                };
                json!({ "role": "assistant", "content": content, "tool_calls": tool_calls })
            }
        }
    }
}

impl Provider for OpenAiCompatibleProvider {
    fn id(&self) -> &str {
        &self.provider_id
    }
    fn api_base(&self) -> &str {
        &self.base_url
    }
    fn kind(&self) -> ProviderKind {
        self.kind()
    }

    fn list_models(&self) -> Result<Vec<ModelInfo>, String> {
        let mut req = http_with_timeout(Duration::from_secs(8)).get(&self.list_url());
        if let Some(key) = &self.api_key {
            req = req.set("authorization", &format!("Bearer {key}"));
        }
        let resp = req.call();
        let kind = self.kind();
        match resp {
            Ok(resp) => {
                let body: Value = resp.into_json().map_err(|e| e.to_string())?;
                let mut out = Vec::new();
                if let Some(data) = body.get("data").and_then(Value::as_array) {
                    for m in data {
                        let id = m.get("id").and_then(Value::as_str).unwrap_or_default();
                        if !id.is_empty() {
                            out.push(ModelInfo {
                                id: format!("{}/{}", self.provider_id, id),
                                provider: self.provider_id.clone(),
                                model: id.to_string(),
                                name: id.to_string(),
                                kind,
                                context: m.get("context_length").and_then(Value::as_u64),
                                default: None,
                            });
                        }
                    }
                }
                out.sort_by(|a, b| a.model.cmp(&b.model));
                if out.is_empty() {
                    out = super::catalog_models(&self.provider_id, &self.base_url, kind);
                }
                Ok(out)
            }
            Err(_) => Ok(super::catalog_models(
                &self.provider_id,
                &self.base_url,
                kind,
            )),
        }
    }

    fn chat(
        &self,
        req: &ChatRequest<'_>,
        emit: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<AssistantTurn, String> {
        let label = self.provider_id.as_str();

        let messages: Vec<Value> = req
            .messages
            .iter()
            .flat_map(|m| match message_to_openai(m) {
                Value::Array(items) => items,
                single => vec![single],
            })
            .collect();
        let tools: Vec<Value> = if self.tools_enabled {
            req.tools.iter().map(super::openai_tool).collect()
        } else {
            Vec::new()
        };

        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "max_tokens": req.max_tokens,
            "stream": true,
        });
        if !tools.is_empty() {
            body["tools"] = json!(tools);
        }
        let mut body_with_usage = body.clone();
        body_with_usage["stream_options"] = json!({ "include_usage": true });

        let agent = http_with_timeout(self.timeout);
        let post = |b: &Value| -> Result<ureq::Response, Box<ureq::Error>> {
            let mut r = agent.post(&self.chat_url());
            if let Some(key) = &self.api_key {
                r = r.set("authorization", &format!("Bearer {key}"));
            }
            if self.provider_id == "openrouter" {
                r = r.set("x-title", "Harmus");
            }
            r.set("content-type", "application/json")
                .send_json(b.clone())
                .map_err(Box::new)
        };

        // Most servers accept stream_options; some local runtimes reject it.
        let response = match super::send_with_retry(label, cancel, || post(&body_with_usage)) {
            Ok(r) => r,
            Err(e) => {
                if e.contains("stream_options") || e.contains("include_usage") {
                    super::send_with_retry(label, cancel, || post(&body))?
                } else {
                    return Err(e);
                }
            }
        };

        let reader = std::io::BufReader::new(response.into_reader());
        let mut turn = AssistantTurn::default();
        // (index, id, name, accumulated arguments JSON)
        let mut partial_tools: Vec<(usize, String, String, String)> = Vec::new();
        let mut finished = false;
        let mut sse = super::SseLines::new(reader, "data:");

        for item in &mut sse {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            let data = item.map_err(|e| format!("{label} stream read failed: {e}"))?;
            let v: Value = match serde_json::from_str(&data) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if let Some(error) = v.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("stream error");
                return Err(format!(
                    "{label} stream error: {}",
                    crate::security::redact_secrets(message)
                ));
            }
            if let Some(reason) = v
                .pointer("/choices/0/finish_reason")
                .and_then(Value::as_str)
                .filter(|reason| !reason.is_empty())
            {
                finished = true;
                if reason == "length" || reason == "max_tokens" {
                    turn.truncated = true;
                }
                if reason == "content_filter" {
                    return Err(
                        "the provider blocked the response (finish_reason content_filter); revise the prompt and retry"
                            .into(),
                    );
                }
            }
            let delta = v
                .pointer("/choices/0/delta")
                .cloned()
                .unwrap_or(Value::Null);
            if let Some(text) = delta.get("content") {
                // Some OpenAI-compatible servers stream content as an array
                // of parts instead of a plain string.
                let text = match text {
                    Value::String(s) => Some(s.clone()),
                    Value::Array(parts) => {
                        let joined: String = parts
                            .iter()
                            .filter_map(|part| {
                                part.get("text")
                                    .and_then(Value::as_str)
                                    .or_else(|| part.as_str())
                            })
                            .collect();
                        Some(joined)
                    }
                    _ => None,
                };
                if let Some(text) = text.filter(|text| !text.is_empty()) {
                    turn.text.push_str(&text);
                    emit(StreamEvent::TextDelta(text));
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let fnobj = call.get("function").cloned().unwrap_or(Value::Null);
                    let name = fnobj
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let arg = fnobj
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    match partial_tools.iter_mut().find(|(i, _, _, _)| *i == index) {
                        Some((_, _, name_ref, args)) => {
                            if name_ref.is_empty() && !name.is_empty() {
                                *name_ref = name;
                            }
                            args.push_str(&arg);
                        }
                        None => {
                            let id = call
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("call-{index}"));
                            partial_tools.push((index, id, name, arg));
                        }
                    }
                }
            }
            if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
                turn.usage.input_tokens =
                    u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
                turn.usage.output_tokens = u
                    .get("completion_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                emit(StreamEvent::Usage(turn.usage));
            }
        }

        let interrupted = !finished
            && !sse.done()
            && (!turn.text.is_empty() || !partial_tools.is_empty() || turn.usage.input_tokens > 0);
        if interrupted {
            return Err(super::interrupted_stream(label));
        }

        for (_, id, name, args) in partial_tools {
            if name.is_empty() {
                continue;
            }
            match super::parse_tool_arguments(&args) {
                Ok(input) => turn
                    .tool_calls
                    .push(crate::types::ToolCall::new(id, name, input)),
                Err(e) => turn.tool_calls.push(crate::types::ToolCall {
                    id,
                    name,
                    input: json!({}),
                    parse_error: Some(e),
                }),
            }
        }

        if !finished
            && turn.text.is_empty()
            && turn.tool_calls.is_empty()
            && turn.usage.input_tokens == 0
        {
            return Err(super::incomplete_stream(label));
        }
        emit(StreamEvent::Usage(Usage {
            input_tokens: turn.usage.input_tokens,
            output_tokens: turn.usage.output_tokens,
        }));
        Ok(turn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn sse_body(chunks: &[Value]) -> String {
        let mut body = String::new();
        for chunk in chunks {
            body.push_str(&format!("data: {chunk}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        body
    }

    /// Serve one HTTP response per entry, then close the listener.
    fn serve_n(responses: Vec<(u16, String)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut data = Vec::new();
                let mut buf = [0u8; 1024];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            data.extend_from_slice(&buf[..n]);
                            if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                                let headers = String::from_utf8_lossy(&data[..end]).to_lowercase();
                                let length = headers
                                    .lines()
                                    .find_map(|line| line.strip_prefix("content-length:"))
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                                    .unwrap_or(0);
                                if data.len() >= end + 4 + length {
                                    break;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                let reason = if status == 200 {
                    "OK"
                } else {
                    "Internal Server Error"
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    fn provider(base: String) -> OpenAiCompatibleProvider {
        OpenAiCompatibleProvider::new(
            "test".into(),
            base,
            None,
            "test-model".into(),
            Duration::from_secs(5),
            true,
        )
    }

    fn chat(provider: &OpenAiCompatibleProvider) -> Result<crate::types::AssistantTurn, String> {
        let req = ChatRequest {
            messages: &[],
            system: "",
            tools: &[],
            max_tokens: 128,
        };
        let mut emit = |_event: StreamEvent| {};
        provider.chat(&req, &mut emit, &AtomicBool::new(false))
    }

    #[test]
    fn streams_text_and_assembles_fragmented_tool_calls() {
        let body = sse_body(&[
            json!({"choices": [{"delta": {"content": "hel"}}]}),
            json!({"choices": [{"delta": {"content": "lo"}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call-1", "function": {"name": "read", "arguments": "{\"path\":"}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"a.txt\"}"}}]}}]}),
            json!({"choices": [{"finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 3, "completion_tokens": 4}}),
        ]);
        let provider = provider(serve_n(vec![(200, body)]));
        let mut deltas = String::new();
        let req = ChatRequest {
            messages: &[],
            system: "",
            tools: &[],
            max_tokens: 128,
        };
        let mut emit = |event: StreamEvent| {
            if let StreamEvent::TextDelta(text) = event {
                deltas.push_str(&text);
            }
        };
        let turn = provider
            .chat(&req, &mut emit, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(turn.text, "hello");
        assert_eq!(deltas, "hello");
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].name, "read");
        assert_eq!(turn.tool_calls[0].input["path"], "a.txt");
        assert!(turn.tool_calls[0].parse_error.is_none());
        assert_eq!(turn.usage.input_tokens, 3);
        assert_eq!(turn.usage.output_tokens, 4);
    }

    #[test]
    fn a_finished_empty_response_is_not_a_transport_error() {
        let body = sse_body(&[json!({"choices": [{"finish_reason": "stop"}]})]);
        let provider = provider(serve_n(vec![(200, body)]));
        let turn = chat(&provider).unwrap();
        assert!(turn.text.is_empty());
        assert!(turn.tool_calls.is_empty());
    }

    #[test]
    fn malformed_tool_arguments_are_preserved_for_the_agent() {
        let body = sse_body(&[
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call-1", "function": {"name": "read", "arguments": "{bad"}}]}}]}),
            json!({"choices": [{"finish_reason": "tool_calls"}]}),
        ]);
        let provider = provider(serve_n(vec![(200, body)]));
        let turn = chat(&provider).unwrap();
        assert_eq!(turn.tool_calls.len(), 1);
        assert!(turn.tool_calls[0].parse_error.is_some());
    }

    #[test]
    fn max_tokens_is_treated_as_truncation() {
        let body = sse_body(&[
            json!({"choices": [{"delta": {"content": "half"}}]}),
            json!({"choices": [{"finish_reason": "max_tokens"}]}),
        ]);
        let provider = provider(serve_n(vec![(200, body)]));
        let turn = chat(&provider).unwrap();
        assert_eq!(turn.text, "half");
        assert!(turn.truncated);
    }

    #[test]
    fn transient_server_errors_are_retried() {
        let ok = sse_body(&[
            json!({"choices": [{"delta": {"content": "ok"}}]}),
            json!({"choices": [{"finish_reason": "stop"}]}),
        ]);
        let provider = provider(serve_n(vec![
            (500, "{\"error\":{\"message\":\"temporary\"}}".into()),
            (200, ok),
        ]));
        let turn = chat(&provider).unwrap();
        assert_eq!(turn.text, "ok");
    }

    #[test]
    fn converts_tool_messages() {
        let message = crate::types::Message::user_blocks(vec![ContentBlock::ToolResult {
            tool_use_id: "call-1".into(),
            name: "read".into(),
            content: "contents".into(),
            is_error: Some(false),
        }]);
        let value = message_to_openai(&message);
        let array = value.as_array().unwrap();
        assert_eq!(array[0]["role"], "tool");
        assert_eq!(array[0]["tool_call_id"], "call-1");
        assert!(array[0].get("is_error").is_none());
    }

    #[test]
    fn tool_results_precede_a_text_nudge_in_the_same_turn() {
        let message = crate::types::Message::user_blocks(vec![
            ContentBlock::ToolResult {
                tool_use_id: "call-1".into(),
                name: "read".into(),
                content: "contents".into(),
                is_error: Some(false),
            },
            ContentBlock::text("continue"),
        ]);
        let value = message_to_openai(&message);
        let array = value.as_array().unwrap();
        assert_eq!(array.len(), 2);
        assert_eq!(array[0]["role"], "tool");
        assert_eq!(array[1]["role"], "user");
        assert_eq!(array[1]["content"], "continue");
    }

    #[test]
    fn converts_assistant_tool_calls() {
        let message = crate::types::Message::assistant(vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "read".into(),
            input: json!({"path": "a"}),
        }]);
        let value = message_to_openai(&message);
        assert_eq!(value["tool_calls"][0]["function"]["name"], "read");
        assert!(value["content"].is_null());
    }
}
