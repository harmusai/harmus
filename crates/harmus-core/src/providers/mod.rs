//! Model providers: the layer that talks to every kind of model.
//!
//! - Anthropic native protocol
//! - OpenAI-compatible protocol (OpenAI, OpenRouter, Groq, DeepSeek, Mistral,
//!   xAI, Together, Fireworks, custom endpoints, Ollama's /v1, LM Studio,
//!   llama.cpp — anything with a `/chat/completions`)
//! - Google Gemini native protocol
//! - A mock provider used by the test-suite and `harmus doctor`

use crate::types::{
    AssistantTurn, Message, ModelCapabilities, ModelInfo, ProviderKind, StreamEvent, ToolSpec,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub mod anthropic;
pub mod google;
pub mod mock;
pub mod openai_compat;

/// One chat request to a provider.
pub struct ChatRequest<'a> {
    pub messages: &'a [Message],
    pub system: &'a str,
    pub tools: &'a [ToolSpec],
    pub max_tokens: u32,
}

/// A model provider.
pub trait Provider: Send + Sync {
    /// Provider id (`anthropic`, `openai`, `ollama`, custom...).
    fn id(&self) -> &str;
    /// HTTP base URL.
    fn api_base(&self) -> &str;
    fn kind(&self) -> ProviderKind {
        ProviderKind::Api
    }
    /// What this provider implementation supports. Defaults reflect the
    /// streaming + tool-calling baseline every built-in provider meets.
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
    /// List models offered by this provider (live when possible, catalog
    /// fallback).
    fn list_models(&self) -> Result<Vec<ModelInfo>, String>;
    /// Stream one chat completion. `emit` receives deltas; returns the
    /// finished turn.
    fn chat(
        &self,
        req: &ChatRequest<'_>,
        emit: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<AssistantTurn, String>;
}

/// Shared HTTP agent: bounded timeouts.
pub(crate) fn http() -> ureq::Agent {
    http_with_timeout(Duration::from_secs(600))
}

/// HTTP agent with a caller-provided request timeout.
pub(crate) fn http_with_timeout(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout(timeout.max(Duration::from_secs(5)))
        .build()
}

/// Retry transient failures (transport errors, 429, 5xx) with exponential
/// backoff, honoring `Retry-After`. Cancellation aborts the wait.
pub(crate) fn send_with_retry(
    provider: &str,
    cancel: &AtomicBool,
    mut send: impl FnMut() -> Result<ureq::Response, Box<ureq::Error>>,
) -> Result<ureq::Response, String> {
    const MAX_ATTEMPTS: u32 = 3;
    let mut delay = Duration::from_millis(500);
    let mut last_error = String::new();
    for attempt in 1..=MAX_ATTEMPTS {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        match send() {
            Ok(response) => return Ok(response),
            Err(error) => {
                let (retryable, message, retry_after) = classify_error(provider, *error);
                last_error = message;
                if !retryable || attempt == MAX_ATTEMPTS {
                    return Err(last_error);
                }
                let wait = retry_after.unwrap_or(delay).min(Duration::from_secs(30));
                let deadline = std::time::Instant::now() + wait;
                while std::time::Instant::now() < deadline {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("cancelled".into());
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                delay = (delay * 2).min(Duration::from_secs(10));
            }
        }
    }
    Err(last_error)
}

fn retryable_status(code: u16) -> bool {
    code == 429 || (500..600).contains(&code)
}

/// Maximum characters of a provider error body shown in the transcript.
/// Provider messages are usually much shorter; this only stops a proxy or
/// gateway from dumping an HTML page into the conversation.
const ERROR_DETAIL_LIMIT: usize = 600;

/// Summarize a provider error body for the transcript. JSON error envelopes
/// from OpenAI, Anthropic, and Google all expose a message plus optional
/// type/code/status fields; non-JSON bodies are compacted to one line.
fn provider_error_detail(body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        return String::new();
    }
    let detail = match serde_json::from_str::<Value>(body) {
        Ok(value) => {
            let error = value.get("error").unwrap_or(&value);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
                .or_else(|| value.get("message").and_then(Value::as_str));
            if let Some(message) = message {
                let mut detail = collapse_whitespace(message);
                let mut fields = Vec::new();
                for key in ["type", "code", "status"] {
                    if let Some(value) = error.get(key).and_then(Value::as_str) {
                        fields.push(format!("{key}: {value}"));
                    } else if let Some(value) = error.get(key).and_then(Value::as_u64) {
                        fields.push(format!("{key}: {value}"));
                    }
                }
                if !fields.is_empty() {
                    detail.push_str(" (");
                    detail.push_str(&fields.join(", "));
                    detail.push(')');
                }
                detail
            } else {
                collapse_whitespace(&serde_json::to_string(&value).unwrap_or_else(|_| body.into()))
            }
        }
        Err(_) => collapse_whitespace(body),
    };
    let detail = crate::security::redact_secrets(&detail);
    truncate_chars(&detail, ERROR_DETAIL_LIMIT)
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str(" … [truncated]");
    out
}

fn status_error_message(
    provider: &str,
    code: u16,
    retry_after: Option<Duration>,
    detail: &str,
) -> String {
    let mut message = match code {
        401 | 403 => format!(
            "{provider} authentication failed ({code}); check the API key for this provider."
        ),
        404 => format!("{provider} endpoint not found ({code}); check the provider baseUrl."),
        429 => match retry_after {
            Some(delay) => format!(
                "{provider} rate limit reached (429); retry after {}s.",
                delay.as_secs()
            ),
            None => format!("{provider} rate limit reached (429)."),
        },
        500..=599 => format!(
            "{provider} server error ({code}); the provider may be temporarily unavailable."
        ),
        _ => format!("{provider} error {code}."),
    };
    if !detail.is_empty() {
        message.push_str("\nprovider detail: ");
        message.push_str(detail);
    }
    message
}

/// Classify a ureq error: retryable, message, and any server-provided delay.
fn classify_error(provider: &str, error: ureq::Error) -> (bool, String, Option<Duration>) {
    match error {
        ureq::Error::Status(code, response) => {
            let retry_after = response
                .header("retry-after")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            let body = response.into_string().unwrap_or_default();
            let detail = provider_error_detail(&body);
            let message = status_error_message(provider, code, retry_after, &detail);
            (retryable_status(code), message, retry_after)
        }
        ureq::Error::Transport(t) => {
            let message = format!("{provider} transport error: {t}");
            (true, crate::security::redact_secrets(&message), None)
        }
    }
}

/// Parse tool arguments, repairing common malformed shapes (code fences,
/// trailing commas, prose around the object). Returns a clear error when
/// repair is impossible, so the model can retry instead of the tool running
/// with empty arguments.
pub(crate) fn parse_tool_arguments(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(json!({}));
    }
    let candidates = {
        let mut out = vec![trimmed.to_string()];
        let unfenced = trimmed
            .trim_start_matches("```json")
            .trim_start_matches("```JSON")
            .trim_start_matches("```")
            .trim_end_matches("```")
            .trim()
            .to_string();
        if unfenced != trimmed {
            out.push(unfenced);
        }
        if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
            if start < end {
                out.push(trimmed[start..=end].to_string());
            }
        }
        out
    };
    let trailing_comma = regex::Regex::new(r",(\s*[}\]])").ok();
    for candidate in &candidates {
        if let Ok(value) = serde_json::from_str::<Value>(candidate) {
            if value.is_object() {
                return Ok(value);
            }
            return Err(format!(
                "tool arguments must be a JSON object, got {}",
                json_kind(&value)
            ));
        }
        if let Some(re) = &trailing_comma {
            let repaired = re.replace_all(candidate, "$1").to_string();
            if repaired != *candidate {
                if let Ok(value) = serde_json::from_str::<Value>(&repaired) {
                    if value.is_object() {
                        return Ok(value);
                    }
                }
            }
        }
    }
    Err(format!(
        "tool arguments are not valid JSON: {}",
        crate::util::truncate_str(trimmed, 500)
    ))
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// A consistent error for streams that end without any response.
pub(crate) fn incomplete_stream(provider: &str) -> String {
    format!("{provider} stream ended without a response (interrupted connection or empty completion); retry the request")
}

/// A consistent error for streams that delivered content but never finished.
pub(crate) fn interrupted_stream(provider: &str) -> String {
    format!("{provider} stream ended before completion (interrupted connection)")
}

/// Probe whether a local OpenAI-compatible runtime answers at `base`.
pub fn probe_local(base: &str) -> bool {
    let url = format!("{}/models", base.trim_end_matches('/'));
    http()
        .get(&url)
        .timeout(Duration::from_secs(3))
        .call()
        .map(|r| r.status() < 400)
        .unwrap_or(false)
}

/// Catalog models for `harmus-core models` when a live list is unavailable.
/// Entries are `name, context window` per provider.
pub fn catalog_models(provider: &str, base_url: &str, kind: ProviderKind) -> Vec<ModelInfo> {
    let entries: &[(&str, u64)] = match provider {
        "anthropic" => &[
            ("claude-opus-4-1-20250805", 200_000),
            ("claude-sonnet-4-5-20250929", 200_000),
            ("claude-sonnet-4-20250514", 200_000),
            ("claude-haiku-4-5-20251029", 200_000),
        ],
        "openai" => &[
            ("gpt-5.1", 400_000),
            ("gpt-5", 400_000),
            ("gpt-5-mini", 400_000),
            ("o3", 200_000),
        ],
        "google" => &[
            ("gemini-2.5-pro", 1_048_576),
            ("gemini-2.5-flash", 1_048_576),
        ],
        "openrouter" => &[("openrouter/auto", 0)],
        "groq" => &[
            ("llama-3.3-70b-versatile", 128_000),
            ("qwen/qwen3-32b", 128_000),
        ],
        "deepseek" => &[("deepseek-chat", 128_000), ("deepseek-reasoner", 128_000)],
        "mistral" => &[
            ("mistral-large-latest", 128_000),
            ("devstral-medium-latest", 128_000),
            ("codestral-latest", 256_000),
        ],
        "xai" => &[
            ("grok-4", 256_000),
            ("grok-4-fast-non-reasoning", 2_000_000),
        ],
        "together" => &[
            ("meta-llama/Llama-3.3-70B-Instruct-Turbo", 131_072),
            ("Qwen/Qwen2.5-72B-Instruct-Turbo", 32_768),
        ],
        "fireworks" => &[
            ("accounts/fireworks/models/llama-v3p3-70b-instruct", 131_072),
            ("accounts/fireworks/models/kimi-k2-instruct", 131_072),
        ],
        // Unknown/custom: fall back to a probe.
        _ => &[],
    };
    let _ = base_url;
    entries
        .iter()
        .map(|(m, ctx)| ModelInfo {
            id: format!("{provider}/{m}"),
            provider: provider.to_string(),
            model: m.to_string(),
            name: m.to_string(),
            kind,
            context: (*ctx > 0).then_some(*ctx),
            default: None,
        })
        .collect()
}

/// JSON schema fragment for a tool in OpenAI style.
pub(crate) fn openai_tool(spec: &ToolSpec) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": spec.name,
            "description": spec.description,
            "parameters": spec.input_schema,
        }
    })
}

/// Parse an SSE stream line-by-line: yields each `data:` payload.
pub(crate) struct SseLines<R: std::io::BufRead> {
    reader: R,
    data_prefix: &'static str,
    done: bool,
}

impl<R: std::io::BufRead> SseLines<R> {
    pub fn new(reader: R, data_prefix: &'static str) -> Self {
        SseLines {
            reader,
            data_prefix,
            done: false,
        }
    }

    /// Whether the stream ended with an explicit `[DONE]` marker.
    pub fn done(&self) -> bool {
        self.done
    }
}

impl<R: std::io::BufRead> Iterator for SseLines<R> {
    type Item = Result<String, String>;
    fn next(&mut self) -> Option<Self::Item> {
        let mut line = String::new();
        loop {
            line.clear();
            match self.reader.read_line(&mut line) {
                Ok(0) => return None,
                Ok(_) => {
                    let trimmed = line.trim_end();
                    if let Some(data) = trimmed.strip_prefix(self.data_prefix) {
                        let data = data.strip_prefix(' ').unwrap_or(data);
                        if data == "[DONE]" {
                            self.done = true;
                            return None;
                        }
                        return Some(Ok(data.to_string()));
                    }
                    // other event lines are ignored
                }
                Err(e) => return Some(Err(e.to_string())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_lines_reports_the_done_marker() {
        let mut lines = SseLines::new(std::io::Cursor::new("data: one\n\ndata: [DONE]\n"), "data:");
        assert_eq!(lines.next().unwrap().unwrap(), "one");
        assert!(lines.next().is_none());
        assert!(lines.done());
    }

    #[test]
    fn parses_plain_tool_arguments() {
        let v = parse_tool_arguments(r#"{"path":"a.rs","limit":3}"#).unwrap();
        assert_eq!(v["path"], "a.rs");
        assert_eq!(v["limit"], 3);
    }

    #[test]
    fn parses_fenced_and_embedded_arguments() {
        let fenced = parse_tool_arguments("```json\n{\"pattern\":\"fn main\"}\n```").unwrap();
        assert_eq!(fenced["pattern"], "fn main");
        let embedded = parse_tool_arguments("calling with {\"path\":\"x\"} now").unwrap();
        assert_eq!(embedded["path"], "x");
    }

    #[test]
    fn repairs_trailing_commas() {
        let v = parse_tool_arguments(r#"{"path":"a",}"#).unwrap();
        assert_eq!(v["path"], "a");
    }

    #[test]
    fn rejects_non_object_arguments() {
        let err = parse_tool_arguments("[1,2,3]").unwrap_err();
        assert!(err.contains("must be a JSON object"), "{err}");
        assert!(parse_tool_arguments("not json").is_err());
    }

    #[test]
    fn empty_arguments_are_an_empty_object() {
        assert_eq!(parse_tool_arguments("  ").unwrap(), json!({}));
    }

    #[test]
    fn retries_rate_limits_and_server_errors_only() {
        assert!(retryable_status(429));
        assert!(retryable_status(500));
        assert!(retryable_status(503));
        assert!(!retryable_status(400));
        assert!(!retryable_status(401));
        assert!(!retryable_status(404));
    }

    #[test]
    fn sse_lines_skip_events_and_stop_at_done() {
        let input =
            ": keep-alive\nevent: message\ndata: {\"a\":1}\n\ndata: [DONE]\ndata: ignored\n";
        let lines: Vec<String> = SseLines::new(std::io::Cursor::new(input.as_bytes()), "data:")
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(lines, vec!["{\"a\":1}"]);
    }

    #[test]
    fn error_detail_reads_json_envelopes() {
        let openai = provider_error_detail(
            r#"{"error":{"message":"invalid API key","type":"invalid_request_error","code":"invalid_api_key"}}"#,
        );
        assert_eq!(
            openai,
            "invalid API key (type: invalid_request_error, code: invalid_api_key)"
        );
        let google = provider_error_detail(
            r#"{"error":{"code":400,"message":"bad request","status":"INVALID_ARGUMENT"}}"#,
        );
        assert_eq!(google, "bad request (code: 400, status: INVALID_ARGUMENT)");
    }

    #[test]
    fn error_detail_compacts_multiline_bodies() {
        let detail = provider_error_detail("  gateway\n\nfailed\n  upstream  ");
        assert_eq!(detail, "gateway failed upstream");
    }

    #[test]
    fn error_detail_redacts_and_truncates() {
        let detail = provider_error_detail(&format!(
            "failed with Bearer abcdefghijklmnop and {}",
            "x".repeat(ERROR_DETAIL_LIMIT * 2)
        ));
        assert!(!detail.contains("abcdefghijklmnop"), "{detail}");
        assert!(detail.contains("[redacted]"), "{detail}");
        assert!(detail.contains("[truncated]"), "{detail}");
        assert!(detail.chars().count() <= ERROR_DETAIL_LIMIT + 16);
    }

    #[test]
    fn status_messages_keep_codes_and_guidance() {
        let auth = status_error_message("openai", 401, None, "invalid key");
        assert!(auth.contains("authentication failed (401)"), "{auth}");
        assert!(auth.contains("provider detail: invalid key"), "{auth}");
        let rate = status_error_message("openai", 429, Some(Duration::from_secs(7)), "slow down");
        assert!(rate.contains("rate limit reached (429)"), "{rate}");
        assert!(rate.contains("retry after 7s"), "{rate}");
        let server = status_error_message("anthropic", 503, None, "maintenance");
        assert!(server.contains("server error (503)"), "{server}");
        assert!(server.contains("provider detail: maintenance"), "{server}");
    }
}
