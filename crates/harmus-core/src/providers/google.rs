//! Google Gemini provider (native `streamGenerateContent` SSE protocol).

use super::*;
use crate::types::{ContentBlock, ModelInfo, Role};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub struct GoogleProvider {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub timeout: Duration,
    pub tools_enabled: bool,
}

impl GoogleProvider {
    pub fn new(
        base_url: String,
        api_key: Option<String>,
        model: String,
        timeout: Duration,
        tools_enabled: bool,
    ) -> Self {
        GoogleProvider {
            base_url,
            api_key,
            model,
            timeout,
            tools_enabled,
        }
    }

    fn key(&self) -> Result<String, String> {
        self.api_key.clone().ok_or_else(|| {
            "missing API key: set GEMINI_API_KEY (or HARMUS_GEMINI_API_KEY)".to_string()
        })
    }
}

fn block_to_gemini(block: &ContentBlock) -> Value {
    match block {
        ContentBlock::Text { text } => json!({ "text": text }),
        ContentBlock::ToolUse { id, name, input } => {
            let _ = id;
            json!({ "functionCall": { "name": name, "args": input } })
        }
        ContentBlock::ToolResult { name, content, .. } => {
            json!({ "functionResponse": { "name": name, "response": { "output": content } } })
        }
    }
}

/// Gemini accepts a subset of JSON Schema. Keep the structure (including
/// `required`) and drop keys its function-declaration parser rejects.
fn gemini_parameters(schema: &Value) -> Value {
    let mut params = schema.clone();
    if let Some(object) = params.as_object_mut() {
        for key in ["$schema", "$id", "additionalProperties", "title", "default"] {
            object.remove(key);
        }
        object.entry("type").or_insert_with(|| json!("object"));
        object.entry("properties").or_insert_with(|| json!({}));
    }
    params
}

impl Provider for GoogleProvider {
    fn id(&self) -> &str {
        "google"
    }
    fn api_base(&self) -> &str {
        &self.base_url
    }

    fn list_models(&self) -> Result<Vec<ModelInfo>, String> {
        let key = self.key()?;
        let url = format!("{}/v1beta/models", self.base_url.trim_end_matches('/'));
        let resp = http_with_timeout(Duration::from_secs(8))
            .get(&url)
            .set("x-goog-api-key", &key)
            .call();
        match resp {
            Ok(resp) => {
                let body: Value = resp.into_json().map_err(|e| e.to_string())?;
                let mut out = Vec::new();
                if let Some(models) = body.get("models").and_then(Value::as_array) {
                    for m in models {
                        let name = m
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .trim_start_matches("models/")
                            .to_string();
                        if name.is_empty() {
                            continue;
                        }
                        out.push(ModelInfo {
                            id: format!("google/{name}"),
                            provider: "google".into(),
                            model: name.clone(),
                            name,
                            kind: ProviderKind::Api,
                            context: None,
                            default: None,
                        });
                    }
                }
                out.retain(|m| !m.model.contains("embedding") && !m.model.contains("aqa"));
                if out.is_empty() {
                    out = super::catalog_models("google", &self.base_url, ProviderKind::Api);
                }
                Ok(out)
            }
            Err(_) => Ok(super::catalog_models(
                "google",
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
        let url = format!(
            "{}/v1beta/models/{}:streamGenerateContent?alt=sse",
            self.base_url.trim_end_matches('/'),
            self.model
        );

        // Gemini has no tool-call ids; we synthesize one per call and echo the
        // name back as the functionResponse identity.
        let contents: Vec<Value> = req
            .messages
            .iter()
            .map(|m| {
                let role = match m.role {
                    Role::User => "user",
                    Role::Assistant => "model",
                };
                let parts: Vec<Value> = m
                    .content
                    .iter()
                    .map(|b| match b {
                        ContentBlock::ToolResult { name, content, .. } => {
                            json!({ "functionResponse": { "name": name, "response": { "output": content } } })
                        }
                        other => block_to_gemini(other),
                    })
                    .collect();
                json!({ "role": role, "parts": parts })
            })
            .collect();

        let tools: Vec<Value> = if self.tools_enabled {
            req.tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": gemini_parameters(&t.input_schema),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };

        let mut body = json!({
            "systemInstruction": { "parts": [{ "text": req.system }] },
            "contents": contents,
            "generationConfig": { "maxOutputTokens": req.max_tokens },
        });
        if !tools.is_empty() {
            body["tools"] = json!([{ "functionDeclarations": tools }]);
        }

        let agent = http_with_timeout(self.timeout);
        let response = super::send_with_retry("google", cancel, || {
            agent
                .post(&url)
                .set("content-type", "application/json")
                .set("x-goog-api-key", &key)
                .send_json(body.clone())
                .map_err(Box::new)
        })?;

        let reader = std::io::BufReader::new(response.into_reader());
        let mut turn = AssistantTurn::default();
        let mut call_seq: u64 = 0;
        let mut finished = false;
        let mut sse = super::SseLines::new(reader, "data:");

        for item in &mut sse {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            let data = item.map_err(|e| format!("google stream read failed: {e}"))?;
            let v: Value = match serde_json::from_str(&data) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if let Some(parts) = v
                .pointer("/candidates/0/content/parts")
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        turn.text.push_str(text);
                        emit(StreamEvent::TextDelta(text.to_string()));
                    }
                    if let Some(fc) = part.get("functionCall") {
                        let name = fc
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let raw_args = fc.get("args").cloned().unwrap_or(json!({}));
                        call_seq += 1;
                        let id = format!("gemini-{call_seq}");
                        match raw_args {
                            Value::String(text) => match super::parse_tool_arguments(&text) {
                                Ok(input) => turn
                                    .tool_calls
                                    .push(crate::types::ToolCall::new(id, name, input)),
                                Err(e) => turn.tool_calls.push(crate::types::ToolCall {
                                    id,
                                    name,
                                    input: json!({}),
                                    parse_error: Some(e),
                                }),
                            },
                            other => turn
                                .tool_calls
                                .push(crate::types::ToolCall::new(id, name, other)),
                        }
                    }
                }
            }
            if let Some(reason) = v
                .pointer("/candidates/0/finishReason")
                .and_then(Value::as_str)
                .filter(|reason| !reason.is_empty())
            {
                finished = true;
                match reason {
                    "MAX_TOKENS" => turn.truncated = true,
                    "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => {
                        return Err(format!(
                            "google stopped generating: finishReason {reason}. The request was blocked by the model's safety filters; revise the prompt."
                        ));
                    }
                    _ => {}
                }
            }
            if let Some(error) = v.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("stream error");
                return Err(format!(
                    "google stream error: {}",
                    crate::security::redact_secrets(message)
                ));
            }
            if let Some(u) = v.get("usageMetadata") {
                turn.usage.input_tokens = u
                    .get("promptTokenCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                turn.usage.output_tokens = u
                    .get("candidatesTokenCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                emit(StreamEvent::Usage(turn.usage));
            }
        }
        let interrupted = !finished
            && !sse.done()
            && (!turn.text.is_empty()
                || !turn.tool_calls.is_empty()
                || turn.usage.input_tokens > 0);
        if interrupted {
            return Err(super::interrupted_stream("google"));
        }
        if !finished
            && turn.text.is_empty()
            && turn.tool_calls.is_empty()
            && turn.usage.input_tokens == 0
        {
            return Err(super::incomplete_stream("google"));
        }
        Ok(turn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_schemas_keep_required_and_drop_unsupported_keys() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "file" }
            },
            "required": ["path"],
            "additionalProperties": false
        });
        let params = gemini_parameters(&schema);
        assert_eq!(params["required"], json!(["path"]));
        assert_eq!(params["properties"]["path"]["type"], "string");
        assert!(params.get("$schema").is_none());
        assert!(params.get("additionalProperties").is_none());
    }
}
