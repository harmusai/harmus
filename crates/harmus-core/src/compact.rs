//! Context compaction: estimate token usage and summarize older history
//! when it approaches the model's context window.
//!
//! Compaction keeps the system prompt, the current plan, and the most recent
//! messages verbatim. Older messages become one summary message. Tool calls
//! and their results are never split across the compaction boundary.

use crate::config::Config;
use crate::providers::{ChatRequest, Provider};
use crate::session::Session;
use crate::types::{ContentBlock, Message, Role, StreamEvent};
use std::sync::atomic::{AtomicBool, Ordering};

/// Result of one compaction.
#[derive(Debug, Clone)]
pub struct CompactionOutcome {
    pub summary: String,
    pub removed: usize,
    pub kept: usize,
    pub before_tokens: u64,
    pub after_tokens: u64,
    pub used_model: bool,
}

/// Rough token estimate: four characters per token, rounded up.
pub fn estimate_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    (text.chars().count() as u64).div_ceil(4)
}

/// Estimated tokens for one message.
pub fn message_tokens(message: &Message) -> u64 {
    let mut tokens = 4;
    for block in &message.content {
        tokens += match block {
            ContentBlock::Text { text } => estimate_tokens(text),
            ContentBlock::ToolUse { name, input, .. } => {
                estimate_tokens(name)
                    + estimate_tokens(&serde_json::to_string(input).unwrap_or_default())
            }
            ContentBlock::ToolResult { content, name, .. } => {
                estimate_tokens(content) + estimate_tokens(name)
            }
        };
    }
    tokens
}

/// Estimated tokens for the full request (history + system prompt).
pub fn history_tokens(messages: &[Message], system: &str) -> u64 {
    messages.iter().map(message_tokens).sum::<u64>() + estimate_tokens(system)
}

/// Whether history has crossed the configured fraction of the window.
pub fn should_compact(tokens: u64, context_window: u64, threshold: f64) -> bool {
    if context_window == 0 {
        return false;
    }
    tokens as f64 >= context_window as f64 * threshold.clamp(0.2, 0.98)
}

fn is_request_boundary(message: &Message) -> bool {
    message.role == Role::User
        && message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { .. }))
        && !message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
}

/// The index to keep from: the largest request boundary that keeps at least
/// `keep_recent` messages. `None` when compaction would not remove anything.
pub fn find_boundary(messages: &[Message], keep_recent: usize) -> Option<usize> {
    if messages.len() <= keep_recent.max(1) {
        return None;
    }
    let limit = messages.len().saturating_sub(keep_recent.max(1));
    (1..=limit)
        .rev()
        .find(|index| is_request_boundary(&messages[*index]))
}

fn render_for_summary(messages: &[Message]) -> String {
    let mut out = String::new();
    for message in messages {
        let role = match message.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        for block in &message.content {
            match block {
                ContentBlock::Text { text } => {
                    if !text.trim().is_empty() {
                        out.push_str(&format!("[{role}] {}\n", text.trim()));
                    }
                }
                ContentBlock::ToolUse { name, input, .. } => {
                    out.push_str(&format!(
                        "[{role}] called tool {name}: {}\n",
                        crate::util::truncate_str(&input.to_string(), 500)
                    ));
                }
                ContentBlock::ToolResult {
                    name,
                    content,
                    is_error,
                    ..
                } => {
                    let label = if is_error.unwrap_or(false) {
                        "tool error"
                    } else {
                        "tool result"
                    };
                    out.push_str(&format!(
                        "[{label} {name}] {}\n",
                        crate::util::truncate_str(content, 1500)
                    ));
                }
            }
        }
    }
    crate::util::truncate_str(&out, 40_000)
}

/// The prompt sent to the model to summarize removed history.
pub fn summary_prompt(messages: &[Message]) -> String {
    format!(
        "Summarize the earlier part of this coding session for use as context.\n\n\
Preserve, in compact form:\n\
- the user's requests and any constraints or preferences\n\
- files read or changed, with paths\n\
- decisions made and why\n\
- commands and test results that matter (failures especially)\n\
- unfinished work and next steps\n\n\
Do not invent facts. Write at most 500 words. Plain text only.\n\n\
Transcript:\n\n{}",
        render_for_summary(messages)
    )
}

/// A deterministic summary used when the model call fails.
pub fn extractive_summary(messages: &[Message]) -> String {
    let mut requests = Vec::new();
    let mut tools = Vec::new();
    let mut last_assistant = String::new();
    for message in messages {
        for block in &message.content {
            match block {
                ContentBlock::Text { text } => {
                    if message.role == Role::User && !text.trim().is_empty() {
                        requests.push(crate::util::truncate_str(text.trim(), 300));
                    } else if message.role == Role::Assistant && !text.trim().is_empty() {
                        last_assistant = crate::util::truncate_str(text.trim(), 800);
                    }
                }
                ContentBlock::ToolUse { name, .. } if !tools.contains(name) => {
                    tools.push(name.clone());
                }
                _ => {}
            }
        }
    }
    let mut out = String::from("Deterministic summary (model summarization unavailable).\n");
    if !requests.is_empty() {
        out.push_str("Requests:\n");
        for request in requests.iter().rev().take(8).rev() {
            out.push_str(&format!("- {request}\n"));
        }
    }
    if !tools.is_empty() {
        out.push_str(&format!("Tools used: {}\n", tools.join(", ")));
    }
    if !last_assistant.is_empty() {
        out.push_str(&format!("Last assistant message:\n{last_assistant}\n"));
    }
    out
}

/// Compact the session history when it exceeds the threshold.
pub fn compact(
    session: &Session,
    provider: &dyn Provider,
    config: &Config,
    cancel: &AtomicBool,
) -> Result<Option<CompactionOutcome>, String> {
    let messages = session.messages();
    let before = history_tokens(&messages, &session.system_prompt);
    if !should_compact(before, session.context_window(), config.compact_threshold) {
        return Ok(None);
    }
    let Some(boundary) = find_boundary(&messages, config.compact_keep_recent) else {
        return Ok(None);
    };
    let removed = &messages[..boundary];
    let kept = &messages[boundary..];
    let prompt = summary_prompt(removed);

    let mut summary = String::new();
    let mut used_model = false;
    if !cancel.load(Ordering::Relaxed) {
        let request_messages = vec![Message::user_text(prompt)];
        let request = ChatRequest {
            messages: &request_messages,
            system: "You summarize coding sessions accurately and concisely.",
            tools: &[],
            max_tokens: 2000,
        };
        let mut emit = |_event: StreamEvent| {};
        match provider.chat(&request, &mut emit, cancel) {
            Ok(turn) if !turn.text.trim().is_empty() => {
                summary = turn.text.trim().to_string();
                used_model = true;
            }
            _ => {}
        }
    }
    if summary.is_empty() {
        summary = extractive_summary(removed);
    }

    let mut new_history = Vec::with_capacity(kept.len() + 1);
    new_history.push(Message::user_text(format!(
        "[Compacted conversation summary — earlier turns, retained for context]\n{summary}"
    )));
    new_history.extend_from_slice(kept);
    let after = history_tokens(&new_history, &session.system_prompt);

    session.replace_history(new_history);
    session.record_compaction(&summary, removed.len(), kept.len(), before, after);

    Ok(Some(CompactionOutcome {
        summary,
        removed: removed.len(),
        kept: kept.len(),
        before_tokens: before,
        after_tokens: after,
        used_model,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AssistantTurn, ModelInfo, Usage};

    struct SummaryProvider {
        fail: bool,
    }

    impl Provider for SummaryProvider {
        fn id(&self) -> &str {
            "summary-test"
        }
        fn api_base(&self) -> &str {
            "mock://summary"
        }
        fn list_models(&self) -> Result<Vec<ModelInfo>, String> {
            Ok(vec![])
        }
        fn chat(
            &self,
            _req: &ChatRequest<'_>,
            emit: &mut dyn FnMut(StreamEvent),
            _cancel: &AtomicBool,
        ) -> Result<AssistantTurn, String> {
            if self.fail {
                return Err("provider down".into());
            }
            emit(StreamEvent::TextDelta("summary".into()));
            Ok(AssistantTurn {
                truncated: false,
                text:
                    "The user asked to refactor the parser. Files: src/parse.rs. Next: add tests."
                        .into(),
                tool_calls: vec![],
                usage: Usage::default(),
            })
        }
    }

    fn session_with_history(turns: usize) -> (std::path::PathBuf, Session) {
        let root = std::env::temp_dir().join(format!("harmus-compact-{}", crate::util::short_id()));
        std::fs::create_dir_all(&root).unwrap();
        let session = Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "system prompt".into(),
        );
        for i in 0..turns {
            session.push_message(Message::user_text(format!(
                "request {i}: {}",
                "x".repeat(200)
            )));
            session.push_message(Message::assistant(vec![ContentBlock::text(format!(
                "answer {i}: {}",
                "y".repeat(200)
            ))]));
        }
        (root, session)
    }

    #[test]
    fn estimates_tokens_and_thresholds() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert!(should_compact(750, 1000, 0.75));
        assert!(!should_compact(700, 1000, 0.75));
        assert!(!should_compact(1_000_000, 0, 0.75));
    }

    #[test]
    fn boundary_keeps_recent_and_starts_at_a_request() {
        let (_root, session) = session_with_history(5);
        let messages = session.messages();
        let boundary = find_boundary(&messages, 4).unwrap();
        assert!(boundary > 0);
        assert!(is_request_boundary(&messages[boundary]));
        assert!(messages.len() - boundary >= 4);
        assert!(find_boundary(&messages, 100).is_none());
    }

    #[test]
    fn compacts_with_model_summary() {
        let (root, session) = session_with_history(20);
        session.set_context_window(500);
        let config = Config {
            compact_threshold: 0.5,
            compact_keep_recent: 4,
            ..Default::default()
        };
        let provider = SummaryProvider { fail: false };
        let outcome = compact(&session, &provider, &config, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert!(outcome.used_model);
        assert!(outcome.removed > 0);
        assert!(outcome.after_tokens < outcome.before_tokens);
        let history = session.messages();
        assert!(history.len() < 41);
        assert!(
            matches!(&history[0].content[0], ContentBlock::Text { text } if text.contains("Compacted conversation summary"))
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn falls_back_to_extractive_summary() {
        let (root, session) = session_with_history(20);
        session.set_context_window(500);
        let config = Config {
            compact_threshold: 0.5,
            compact_keep_recent: 4,
            ..Default::default()
        };
        let provider = SummaryProvider { fail: true };
        let outcome = compact(&session, &provider, &config, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert!(!outcome.used_model);
        assert!(outcome.summary.contains("Deterministic summary"));
        assert!(outcome.summary.contains("request"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn does_not_compact_below_threshold() {
        let (root, session) = session_with_history(2);
        let provider = SummaryProvider { fail: false };
        let outcome = compact(
            &session,
            &provider,
            &Config::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(outcome.is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
