//! The transcript model: entries, incremental scrollback emission, and replay.
//!
//! The scrollback cannot be edited once a row is written, so finished rows are
//! committed exactly once. A streaming assistant message is committed as its
//! lines settle and its unfinished tail stays in memory. Replaying (resize,
//! expand, Ctrl+L) rebuilds every row from the entries; it is the only
//! operation that touches rows already written.

use crate::render::{
    render_markdown, settle_boundary, tool_output_lines, wrap_line, MarkdownRenderer, StyleKey,
    StyledLine,
};

pub const MAX_ENTRIES: usize = 1000;
const COLLAPSED_LINES: usize = 3;

#[derive(Clone, PartialEq, Eq)]
pub enum EntryKind {
    Info,
    User,
    Assistant,
    Tool {
        name: String,
        error: bool,
        done: bool,
    },
    Plan,
    Diff,
    Review,
    Notice,
    Error,
    Verification {
        ok: bool,
    },
}

#[derive(Clone)]
pub struct Entry {
    pub kind: EntryKind,
    pub label: String,
    pub text: String,
    pub expanded: bool,
    written: usize,
    markdown: Option<MarkdownRenderer>,
    first: bool,
    streaming: bool,
}

impl Entry {
    pub fn new(kind: EntryKind, label: impl Into<String>, text: impl Into<String>) -> Entry {
        Entry {
            kind,
            label: label.into(),
            text: text.into(),
            expanded: false,
            written: 0,
            markdown: None,
            first: true,
            streaming: false,
        }
    }

    pub fn tool(
        name: impl Into<String>,
        label: impl Into<String>,
        text: impl Into<String>,
        error: bool,
        done: bool,
    ) -> Entry {
        Entry::new(
            EntryKind::Tool {
                name: name.into(),
                error,
                done,
            },
            label,
            text,
        )
    }

    /// Every row this entry draws, including its prefix.
    pub fn lines(&self, expand_all: bool) -> Vec<StyledLine> {
        match &self.kind {
            EntryKind::Assistant => prefixed(
                render_markdown(&self.text),
                "‹ ",
                StyleKey::Accent,
                "  ",
                StyleKey::Muted,
            ),
            EntryKind::User => {
                let mut lines = vec![StyledLine::default()];
                let body = self
                    .text
                    .split('\n')
                    .map(|line| StyledLine::plain(line, StyleKey::Text))
                    .collect();
                lines.extend(prefixed(
                    body,
                    "› ",
                    StyleKey::Accent,
                    "  ",
                    StyleKey::Muted,
                ));
                lines
            }
            EntryKind::Tool { name, error, done } => {
                let (mark, color) = match (*error, *done) {
                    (true, _) => ("✗ ", StyleKey::Error),
                    (false, true) => ("● ", StyleKey::Accent),
                    (false, false) => ("◌ ", StyleKey::Accent),
                };
                let mut header = StyledLine::plain(mark, color);
                header.push_span(name.as_str(), color);
                header.push_span(format!("  {}", self.label), StyleKey::Muted);
                let mut lines = vec![header];
                if !self.text.trim().is_empty() {
                    let color = if *error {
                        StyleKey::Error
                    } else {
                        StyleKey::Muted
                    };
                    for line in
                        tool_output_lines(&self.text, self.expanded || expand_all, COLLAPSED_LINES)
                    {
                        let mut row = StyledLine::plain("  ", StyleKey::Muted);
                        row.push_span(line, color);
                        lines.push(row);
                    }
                } else if !done {
                    let mut row = StyledLine::plain("  ", StyleKey::Muted);
                    row.push_span("running…", StyleKey::Muted);
                    lines.push(row);
                }
                lines
            }
            EntryKind::Plan => self
                .text
                .lines()
                .map(|line| {
                    StyledLine::plain("  ", StyleKey::Muted).with_suffix(line, StyleKey::Text)
                })
                .collect(),
            EntryKind::Diff => self
                .text
                .lines()
                .map(|line| {
                    let style = if line.starts_with("+++") || line.starts_with("---") {
                        StyleKey::Accent
                    } else if line.starts_with('+') {
                        StyleKey::Success
                    } else if line.starts_with('-') {
                        StyleKey::Error
                    } else if line.starts_with("@@") {
                        StyleKey::Accent
                    } else {
                        StyleKey::Text
                    };
                    StyledLine::plain(line, style)
                })
                .collect(),
            EntryKind::Review => self
                .text
                .lines()
                .map(|line| {
                    let style = if line.contains("[high]") {
                        StyleKey::Error
                    } else if line.contains("[medium]") {
                        StyleKey::Accent
                    } else if line.contains("[low]") {
                        StyleKey::Muted
                    } else {
                        StyleKey::Text
                    };
                    StyledLine::plain("  ", StyleKey::Muted).with_suffix(line, style)
                })
                .collect(),
            EntryKind::Info => self
                .text
                .lines()
                .map(|line| {
                    StyledLine::plain("  ", StyleKey::Muted).with_suffix(line, StyleKey::Muted)
                })
                .collect(),
            EntryKind::Notice => self
                .text
                .lines()
                .map(|line| {
                    StyledLine::plain("· ", StyleKey::Accent).with_suffix(line, StyleKey::Muted)
                })
                .collect(),
            EntryKind::Error => prefixed(
                self.text
                    .lines()
                    .map(|line| StyledLine::plain(line, StyleKey::Error))
                    .collect(),
                "✗ ",
                StyleKey::Error,
                "  ",
                StyleKey::Error,
            ),
            EntryKind::Verification { ok } => {
                let (mark, style) = if *ok {
                    ("✓ ", StyleKey::Success)
                } else {
                    ("✗ ", StyleKey::Error)
                };
                self.text
                    .lines()
                    .map(|line| StyledLine::plain(mark, style).with_suffix(line, style))
                    .collect()
            }
        }
    }
}

trait Suffix {
    fn with_suffix(self, text: impl Into<String>, style: StyleKey) -> StyledLine;
}

impl Suffix for StyledLine {
    fn with_suffix(mut self, text: impl Into<String>, style: StyleKey) -> StyledLine {
        self.push_span(text, style);
        self
    }
}

fn prefixed(
    lines: Vec<StyledLine>,
    first_prefix: &'static str,
    first_style: StyleKey,
    rest_prefix: &'static str,
    rest_style: StyleKey,
) -> Vec<StyledLine> {
    lines
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            if index == 0 {
                line.with_prefix(first_prefix, first_style)
            } else {
                line.with_prefix(rest_prefix, rest_style)
            }
        })
        .collect()
}

#[derive(Default)]
pub struct Transcript {
    entries: Vec<Entry>,
    committed: usize,
    expand_all: bool,
    /// Leading entries that survive `load` and `clear` (the banner).
    header: usize,
    /// Entries produced while a message is streaming. They are inserted after
    /// the message so a notice cannot split it.
    deferred: Vec<Entry>,
}

impl Transcript {
    pub fn new() -> Transcript {
        Transcript::default()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn toggle_expand(&mut self) -> bool {
        self.expand_all = !self.expand_all;
        self.expand_all
    }

    pub fn clear(&mut self) {
        let header = self.header.min(self.entries.len());
        self.entries.truncate(header);
        self.deferred.clear();
        self.committed = 0;
    }

    /// Marks the current entries as the banner that `load` and `clear` keep.
    pub fn mark_header(&mut self) {
        self.header = self.entries.len();
    }

    /// Replaces the transcript, as when a session is resumed.
    pub fn load(&mut self, entries: Vec<Entry>) {
        let header = self.header.min(self.entries.len());
        self.entries.truncate(header);
        self.entries.extend(entries);
        self.deferred.clear();
        self.committed = 0;
    }

    fn streaming(&self) -> bool {
        self.entries.iter().any(|entry| entry.streaming)
    }

    /// Adds a finished entry. Entries other than tools wait for a streaming
    /// message to end so the message stays whole.
    pub fn push(&mut self, entry: Entry) {
        if self.streaming() && !matches!(entry.kind, EntryKind::Tool { .. }) {
            self.deferred.push(entry);
            return;
        }
        self.finalize_stream();
        self.push_raw(entry);
    }

    fn push_raw(&mut self, entry: Entry) {
        if self.entries.len() >= MAX_ENTRIES {
            let excess = self.entries.len() - MAX_ENTRIES + 1;
            self.entries.drain(0..excess);
            self.committed = self.committed.saturating_sub(excess);
            self.header = self.header.saturating_sub(excess);
        }
        self.entries.push(entry);
    }

    pub fn begin_assistant(&mut self) {
        self.finalize_stream();
        let mut entry = Entry::new(EntryKind::Assistant, "", "");
        entry.markdown = Some(MarkdownRenderer::default());
        entry.streaming = true;
        self.push_raw(entry);
    }

    pub fn append_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let streaming = self
            .entries
            .iter_mut()
            .rev()
            .find(|entry| entry.streaming && matches!(entry.kind, EntryKind::Assistant));
        match streaming {
            Some(entry) => entry.text.push_str(text),
            None => {
                self.begin_assistant();
                if let Some(entry) = self.entries.last_mut() {
                    entry.text.push_str(text);
                }
            }
        }
    }

    pub fn finalize_stream(&mut self) {
        let was_streaming = self.streaming();
        for entry in &mut self.entries {
            entry.streaming = false;
        }
        if was_streaming {
            for entry in std::mem::take(&mut self.deferred) {
                self.push_raw(entry);
            }
        }
    }

    pub fn push_tool_start(&mut self, name: &str, label: String) {
        self.push(Entry::tool(name, label, "", false, false));
    }

    #[cfg(test)]
    pub fn finish_tool(&mut self, name: &str, output: impl Into<String>, error: bool) {
        self.finish_tool_at(name, output, error, 0);
    }

    /// Finishes a tool entry and records how long it took. `bash` already
    /// reports its duration with the exit code, so it is left alone.
    pub fn finish_tool_at(
        &mut self,
        name: &str,
        output: impl Into<String>,
        error: bool,
        duration_ms: u64,
    ) {
        let output = output.into();
        let position = self.entries.iter().rposition(|entry| {
            matches!(
                &entry.kind,
                EntryKind::Tool { name: open, done: false, .. } if open.as_str() == name
            )
        });
        if let Some(index) = position {
            let entry = &mut self.entries[index];
            entry.text = output;
            if duration_ms > 0 && name != "bash" {
                entry.label = format!(
                    "{} · {}",
                    entry.label,
                    harmus_core::util::format_duration_ms(duration_ms)
                );
            }
            entry.kind = EntryKind::Tool {
                name: name.to_string(),
                error,
                done: true,
            };
            return;
        }
        self.push(Entry::tool(name, "", output, error, true));
    }

    /// Returns the rows that became final since the last call, oldest first.
    pub fn flush(&mut self, width: usize) -> Vec<StyledLine> {
        let mut rows = Vec::new();
        while self.committed < self.entries.len() {
            let index = self.committed;
            let expand_all = self.expand_all;
            let kind = self.entries[index].kind.clone();
            match kind {
                EntryKind::Tool { done: false, .. } => break,
                EntryKind::Assistant => {
                    let streaming = self.entries[index].streaming;
                    if self.entries[index].text.trim().is_empty() && !streaming {
                        self.committed += 1;
                        continue;
                    }
                    let written = self.entries[index].written;
                    let len = self.entries[index].text.len();
                    let boundary = if streaming {
                        settle_boundary(&self.entries[index].text, written, width)
                    } else {
                        len
                    };
                    let mut progressed = false;
                    if boundary > written {
                        let segment = self.entries[index].text[written..boundary].to_string();
                        let mut parts: Vec<&str> = segment.split('\n').collect();
                        if segment.ends_with('\n') {
                            parts.pop();
                        }
                        let entry = &mut self.entries[index];
                        let markdown = entry.markdown.get_or_insert_with(MarkdownRenderer::default);
                        for part in parts {
                            let line = markdown.push_line(part);
                            let (prefix, style) = if entry.first {
                                ("‹ ", StyleKey::Accent)
                            } else {
                                ("  ", StyleKey::Muted)
                            };
                            entry.first = false;
                            rows.extend(wrap_line(line.with_prefix(prefix, style), width));
                        }
                        entry.written = boundary;
                        progressed = true;
                    }
                    if streaming {
                        if progressed {
                            continue;
                        }
                        break;
                    }
                    self.committed += 1;
                }
                _ => {
                    let lines = self.entries[index].lines(expand_all);
                    let wrap = !matches!(kind, EntryKind::Diff);
                    for line in lines {
                        if wrap {
                            rows.extend(wrap_line(line, width));
                        } else {
                            rows.push(line);
                        }
                    }
                    self.committed += 1;
                }
            }
        }
        rows
    }

    /// Rebuilds every row after the scrollback was cleared.
    pub fn replay(&mut self, width: usize) -> Vec<StyledLine> {
        self.committed = 0;
        for entry in &mut self.entries {
            entry.written = 0;
            entry.markdown = Some(MarkdownRenderer::default());
            entry.first = true;
        }
        self.flush(width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(lines: &[StyledLine]) -> Vec<String> {
        lines.iter().map(|line| line.text()).collect()
    }

    #[test]
    fn user_entry_gets_a_separator_and_prefix() {
        let mut transcript = Transcript::new();
        transcript.push(Entry::new(EntryKind::User, "", "hello"));
        let rows = flat(&transcript.flush(80));
        assert_eq!(rows, vec!["", "› hello"]);
        assert!(transcript.flush(80).is_empty());
    }

    #[test]
    fn streaming_commits_only_settled_lines() {
        let mut transcript = Transcript::new();
        transcript.begin_assistant();
        transcript.append_text("first line\nsecond");
        let rows = flat(&transcript.flush(80));
        assert_eq!(rows, vec!["‹ first line"]);
        assert!(transcript.flush(80).is_empty());
        transcript.append_text(" line\n");
        let rows = flat(&transcript.flush(80));
        assert_eq!(rows, vec!["  second line"]);
        transcript.finalize_stream();
        assert!(transcript.flush(80).is_empty());
    }

    #[test]
    fn long_lines_stream_without_a_newline() {
        let mut transcript = Transcript::new();
        transcript.begin_assistant();
        transcript.append_text(&"word ".repeat(40));
        let rows = transcript.flush(20);
        assert!(!rows.is_empty());
        let settled = flat(&rows);
        assert!(settled
            .iter()
            .all(|row| row.starts_with("‹ ") || row.starts_with("  ")));
        let replayed = flat(&transcript.replay(20));
        assert_eq!(replayed, settled);
    }

    #[test]
    fn tool_entries_wait_until_they_finish() {
        let mut transcript = Transcript::new();
        transcript.push_tool_start("bash", "echo hi".into());
        assert!(transcript.flush(80).is_empty());
        transcript.finish_tool("bash", "hi", false);
        let rows = flat(&transcript.flush(80));
        assert_eq!(rows[0], "● bash  echo hi");
        assert_eq!(rows[1], "  hi");
    }

    #[test]
    fn multiline_errors_use_one_marker() {
        let mut transcript = Transcript::new();
        transcript.push(Entry::new(EntryKind::Error, "", "boom\n\nRecovery: retry"));
        let rows = flat(&transcript.flush(80));
        assert_eq!(rows[0], "✗ boom");
        assert_eq!(rows[1], "  ");
        assert_eq!(rows[2], "  Recovery: retry");
    }

    #[test]
    fn failed_tool_entries_are_marked() {
        let mut transcript = Transcript::new();
        transcript.push_tool_start("bash", "false".into());
        transcript.finish_tool("bash", "exit 1", true);
        let rows = flat(&transcript.flush(80));
        assert!(rows[0].starts_with("✗ bash"));
    }

    #[test]
    fn replay_reproduces_committed_rows() {
        let mut transcript = Transcript::new();
        transcript.push(Entry::new(EntryKind::Info, "", "one"));
        transcript.begin_assistant();
        transcript.append_text("two\nthree\n");
        let first = flat(&transcript.flush(80));
        let replayed = flat(&transcript.replay(80));
        assert_eq!(first, replayed);
        assert!(transcript.flush(80).is_empty());
    }

    #[test]
    fn load_keeps_only_the_marked_header() {
        let mut transcript = Transcript::new();
        transcript.push(Entry::new(EntryKind::Info, "", "banner"));
        transcript.mark_header();
        transcript.push(Entry::new(EntryKind::Info, "", "session list"));
        transcript.push(Entry::new(EntryKind::User, "", "old"));
        transcript.load(vec![Entry::new(EntryKind::User, "", "resumed")]);
        let rows = flat(&transcript.replay(80));
        assert_eq!(rows[0], "  banner");
        assert!(rows.iter().any(|row| row == "› resumed"));
        assert!(!rows.iter().any(|row| row.contains("session list")));
        assert!(!rows.iter().any(|row| row.contains("old")));
    }

    #[test]
    fn clear_keeps_the_banner() {
        let mut transcript = Transcript::new();
        transcript.push(Entry::new(EntryKind::Info, "", "banner"));
        transcript.mark_header();
        transcript.push(Entry::new(EntryKind::User, "", "old"));
        transcript.clear();
        let rows = flat(&transcript.replay(80));
        assert_eq!(rows, vec!["  banner"]);
    }

    #[test]
    fn long_bullets_wrap_with_a_hanging_indent() {
        let mut transcript = Transcript::new();
        transcript.begin_assistant();
        transcript.append_text("- a bullet that is long enough to wrap in a narrow terminal\n");
        transcript.finalize_stream();
        let rows = flat(&transcript.flush(30));
        assert!(rows[0].starts_with("‹ • a bullet"));
        assert!(rows.len() > 1);
        assert!(rows[1].starts_with("    "), "{:?}", rows[1]);
        assert!(!rows[1].contains("•"));
    }

    #[test]
    fn assistant_fence_state_survives_flushes() {
        let mut transcript = Transcript::new();
        transcript.begin_assistant();
        transcript.append_text("```rust\nfn main() {}\n");
        let rows = flat(&transcript.flush(80));
        assert_eq!(rows[0], "‹ ┌ rust");
        assert!(rows[1].starts_with("  │ fn"));
        transcript.append_text("```\n");
        let rows = flat(&transcript.flush(80));
        assert!(rows.contains(&"  └".to_string()));
    }

    #[test]
    fn empty_assistant_entries_are_skipped() {
        let mut transcript = Transcript::new();
        transcript.begin_assistant();
        transcript.finalize_stream();
        transcript.push(Entry::new(EntryKind::Info, "", "after"));
        let rows = flat(&transcript.flush(80));
        assert_eq!(rows, vec!["  after"]);
    }

    #[test]
    fn notices_do_not_split_a_streaming_message() {
        let mut transcript = Transcript::new();
        transcript.begin_assistant();
        transcript.append_text("one\n");
        transcript.push(Entry::new(EntryKind::Notice, "", "queued"));
        transcript.append_text("two\n");
        transcript.finalize_stream();
        let rows = flat(&transcript.flush(80));
        assert_eq!(rows, vec!["‹ one", "  two", "· queued"]);
    }

    #[test]
    fn transcript_is_bounded() {
        let mut transcript = Transcript::new();
        for i in 0..(MAX_ENTRIES + 20) {
            transcript.push(Entry::new(EntryKind::Info, "", i.to_string()));
        }
        assert_eq!(transcript.len(), MAX_ENTRIES);
        assert!(!transcript.flush(80).is_empty());
    }
}
