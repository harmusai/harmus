//! Shared chat/agent types.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Conversation roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        })
    }
}

/// A block of message content. Tool results travel as user-side blocks;
/// tool invocations as assistant-side blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        /// Name of the tool that produced this result (Gemini's protocol
        /// needs it; others key off tool_use_id).
        #[serde(default)]
        name: String,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        ContentBlock::Text { text: text.into() }
    }

    /// Plain-text rendering used when persisting to sessions and rendering
    /// transcripts.
    pub fn display(&self) -> String {
        match self {
            ContentBlock::Text { text } => text.clone(),
            ContentBlock::ToolUse { name, input, .. } => {
                format!("tool call `{name}` {input}")
            }
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                if is_error.unwrap_or(false) {
                    format!("tool error: {content}")
                } else {
                    format!("tool result: {content}")
                }
            }
        }
    }
}

/// One message in a conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Message {
            role: Role::User,
            content: vec![ContentBlock::text(text)],
        }
    }
    pub fn user_blocks(blocks: Vec<ContentBlock>) -> Self {
        Message {
            role: Role::User,
            content: blocks,
        }
    }
    pub fn assistant(content: Vec<ContentBlock>) -> Self {
        Message {
            role: Role::Assistant,
            content,
        }
    }
}

/// A tool advertised to the model. `input_schema` is a JSON Schema object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// A tool invocation the model produced.
#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
    /// Set when the provider sent arguments that are not valid JSON. The
    /// agent reports this to the model instead of executing the call.
    pub parse_error: Option<String>,
}

impl ToolCall {
    pub fn new(id: impl Into<String>, name: impl Into<String>, input: Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            input,
            parse_error: None,
        }
    }
}

/// Token usage for a request.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, other: Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
    }
}

/// Streaming events emitted while a provider streams a response.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    TextDelta(String),
    Usage(Usage),
    /// A provider-level notice the caller may surface (for example a
    /// fallback provider answering after a failure). Never model output.
    Notice(String),
}

/// The finished assistant turn after streaming completes.
#[derive(Debug, Clone, Default)]
pub struct AssistantTurn {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    /// Set when the provider stopped because it reached the output token
    /// limit (`finish_reason: "length"`, `stop_reason: "max_tokens"`,
    /// `finishReason: "MAX_TOKENS"`). The text or tool arguments may be cut
    /// off, so the agent must not treat the turn as a completion.
    pub truncated: bool,
}

/// Whether a provider talks to a remote API or a local runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Api,
    Local,
}

/// What a provider/model can do. Providers report what they actually
/// implement; callers must not assume every model supports everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCapabilities {
    pub tools: bool,
    pub streaming: bool,
    pub structured_output: bool,
    pub vision: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
}

impl Default for ModelCapabilities {
    fn default() -> Self {
        ModelCapabilities {
            tools: true,
            streaming: true,
            structured_output: false,
            vision: false,
            context: None,
        }
    }
}

/// A model a provider offers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Fully-qualified id: `provider/model`.
    pub id: String,
    pub provider: String,
    /// Model name as passed to the provider.
    pub model: String,
    /// Human-readable name.
    pub name: String,
    pub kind: ProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
}
