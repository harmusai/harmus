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

/// One matching line in the conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub entry: usize,
    pub role: &'static str,
    /// One-based line number inside the entry.
    pub line: usize,
    /// Absolute rendered row, used to scroll to the match.
    pub row: usize,
    pub before: Option<String>,
    pub text: String,
    pub after: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchResults {
    pub hits: Vec<SearchHit>,
    pub truncated: bool,
}

/// A completed shell command whose exit status is not zero.
fn failed_exit(output: &str) -> bool {
    output
        .lines()
        .rev()
        .find(|line| line.starts_with("(exit "))
        .is_some_and(|line| !line.starts_with("(exit 0,"))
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
                let failed = *error || (name == "bash" && failed_exit(&self.text));
                let (mark, color) = match (failed, *done) {
                    (true, _) => ("✗ ", StyleKey::Error),
                    (false, true) => ("● ", StyleKey::Accent),
                    (false, false) => ("◌ ", StyleKey::Accent),
                };
                let mut header = StyledLine::plain(mark, color);
                header.push_span(name.as_str(), color);
                header.push_span(format!("  {}", self.label), StyleKey::Muted);
                let mut lines = vec![header];
                if !self.text.trim().is_empty() {
                    for line in tool_output_lines(
                        &self.text,
                        self.expanded || expand_all,
                        COLLAPSED_LINES,
                        failed,
                    ) {
                        let style = if *error
                            || (name == "bash"
                                && (line.starts_with("[harmus]")
                                    || (line.starts_with("(exit ")
                                        && !line.starts_with("(exit 0,"))))
                        {
                            StyleKey::Error
                        } else {
                            StyleKey::Muted
                        };
                        let mut row = StyledLine::plain("  ", StyleKey::Muted);
                        row.push_span(line, style);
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
                    .enumerate()
                    .map(|(index, line)| {
                        let style = if index == 0 {
                            StyleKey::Error
                        } else {
                            StyleKey::Muted
                        };
                        StyledLine::plain(line, style)
                    })
                    .collect(),
                "✗ ",
                StyleKey::Error,
                "  ",
                StyleKey::Muted,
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
    revision: u64,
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

    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn toggle_expand(&mut self) -> bool {
        self.expand_all = !self.expand_all;
        self.bump();
        self.expand_all
    }

    pub fn clear(&mut self) {
        let header = self.header.min(self.entries.len());
        self.entries.truncate(header);
        self.deferred.clear();
        self.committed = 0;
        self.bump();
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
        self.bump();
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
        self.bump();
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
        self.bump();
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
            self.bump();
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
            self.bump();
            return;
        }
        self.push(Entry::tool(name, "", output, error, true));
    }

    /// Finds matching user and assistant rows, with one line of context.
    /// Rows are the same wrapped rows the viewport draws, so a hit can be
    /// scrolled into view and highlighted.
    pub fn search(&self, query: &str, width: usize) -> SearchResults {
        const MAX_HITS: usize = 200;
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return SearchResults::default();
        }
        let mut results = SearchResults::default();
        let mut base_row = 0;
        for (entry, item) in self.entries.iter().enumerate() {
            let lines = item.lines(self.expand_all);
            let texts: Vec<String> = lines.iter().map(|line| line.text()).collect();
            let role = match item.kind {
                EntryKind::User => Some("you"),
                EntryKind::Assistant => Some("assistant"),
                _ => None,
            };
            let mut row = base_row;
            for (index, text) in texts.iter().enumerate() {
                if let Some(role) = role {
                    if text.to_lowercase().contains(&needle) {
                        if results.hits.len() == MAX_HITS {
                            results.truncated = true;
                            return results;
                        }
                        results.hits.push(SearchHit {
                            entry,
                            role,
                            line: index + 1,
                            row,
                            before: index
                                .checked_sub(1)
                                .and_then(|before| texts.get(before).cloned()),
                            text: text.clone(),
                            after: texts.get(index + 1).cloned(),
                        });
                    }
                }
                row += wrap_line(lines[index].clone(), width).len();
            }
            base_row = row;
        }
        results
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
                    for line in lines {
                        rows.extend(wrap_line(line, width));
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

    /// Replays into a screen with `visible` rows. A short transcript is
    /// bottom-aligned above the footer.
    #[cfg(test)]
    pub fn replay_padded(&mut self, width: usize, visible: usize) -> Vec<StyledLine> {
        let mut rows = self.replay(width);
        if visible <= rows.len() {
            return rows;
        }
        let padding = visible - rows.len();
        let mut padded: Vec<StyledLine> = std::iter::repeat_with(StyledLine::default)
            .take(padding)
            .collect();
        padded.append(&mut rows);
        padded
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
    fn error_details_are_muted_after_the_summary() {
        let entry = Entry::new(
            EntryKind::Error,
            "",
            "provider failed\nprovider detail: bad key\n\nRecovery: retry",
        );
        let lines = entry.lines(false);
        assert_eq!(lines[0].spans.last().unwrap().style, StyleKey::Error);
        assert_eq!(lines[1].spans.last().unwrap().style, StyleKey::Muted);
        assert_eq!(lines[3].spans.last().unwrap().style, StyleKey::Muted);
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

    #[test]
    fn short_replays_are_bottom_aligned() {
        let mut transcript = Transcript::new();
        transcript.push(Entry::new(EntryKind::Info, "", "banner"));
        transcript.mark_header();
        transcript.push(Entry::new(EntryKind::User, "", "hi"));
        let rows = flat(&transcript.replay_padded(40, 10));
        assert_eq!(rows.len(), 10);
        assert_eq!(rows[7], "  banner");
        assert_eq!(rows[8], "");
        assert_eq!(rows[9], "› hi");
    }

    #[test]
    fn long_replays_are_not_padded() {
        let mut transcript = Transcript::new();
        transcript.push(Entry::new(EntryKind::Info, "", "banner"));
        transcript.mark_header();
        transcript.push(Entry::new(EntryKind::User, "", "hi"));
        let rows = flat(&transcript.replay_padded(40, 1));
        assert_eq!(rows, vec!["  banner", "", "› hi"]);
    }

    #[test]
    fn replays_without_a_header_are_bottom_aligned() {
        let mut transcript = Transcript::new();
        transcript.push(Entry::new(EntryKind::User, "", "hi"));
        let rows = flat(&transcript.replay_padded(40, 5));
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[3], "");
        assert_eq!(rows[4], "› hi");
    }

    #[test]
    fn search_matches_user_and_assistant_lines_with_context() {
        let mut transcript = Transcript::new();
        transcript.push(Entry::new(EntryKind::User, "", "alpha\nbeta line"));
        transcript.push(Entry::new(EntryKind::Assistant, "", "Gamma BETA\nlast"));
        transcript.push(Entry::tool("bash", "echo beta", "beta", false, true));

        let results = transcript.search("beta", 80);
        assert_eq!(results.hits.len(), 2);
        assert_eq!(results.hits[0].role, "you");
        assert_eq!(results.hits[0].line, 3);
        assert_eq!(results.hits[0].row, 2);
        assert_eq!(results.hits[0].before.as_deref(), Some("› alpha"));
        assert_eq!(results.hits[0].text, "  beta line");
        assert_eq!(results.hits[1].role, "assistant");
        assert_eq!(results.hits[1].line, 1);
        assert_eq!(results.hits[1].row, 3);
        assert_eq!(results.hits[1].after.as_deref(), Some("  last"));
    }

    #[test]
    fn search_handles_empty_and_missing_queries() {
        let mut transcript = Transcript::new();
        transcript.push(Entry::new(EntryKind::User, "", "hello"));
        assert!(transcript.search("", 80).hits.is_empty());
        assert!(transcript.search("missing", 80).hits.is_empty());
    }

    #[test]
    fn long_diff_lines_wrap_with_a_hanging_indent() {
        let mut transcript = Transcript::new();
        transcript.push(Entry::new(
            EntryKind::Diff,
            "",
            format!("+{}", "x".repeat(80)),
        ));
        let rows = flat(&transcript.flush(30));
        assert!(rows.len() > 1);
        assert!(rows[1].starts_with(' '), "{:?}", rows[1]);
    }

    #[test]
    fn nonzero_exit_is_marked_as_a_failure() {
        let entry = Entry::tool("bash", "echo boom", "boom\n(exit 1, 2ms)", false, true);
        let lines = entry.lines(false);
        assert!(lines[0].text().starts_with("✗ bash"), "{:?}", lines[0]);
        assert!(
            lines
                .iter()
                .any(|line| line.spans.iter().any(|span| {
                    span.text.contains("(exit 1,") && span.style == StyleKey::Error
                })),
            "{lines:?}"
        );
    }

    #[test]
    fn only_bash_exit_status_marks_a_failure() {
        let entry = Entry::tool("read", "notes.txt", "(exit 1, not a status)", false, true);
        assert!(entry.lines(false)[0].text().starts_with("● read"));
    }

    #[test]
    fn successful_bash_exit_is_not_a_failure() {
        let entry = Entry::tool("bash", "echo ok", "ok\n(exit 0, 2ms)", false, true);
        assert!(entry.lines(false)[0].text().starts_with("● bash"));
    }
}
