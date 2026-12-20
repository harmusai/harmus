//! Pure rendering logic for the TUI: markdown, syntax highlighting, tool
//! output collapsing, input history, and the status line. Kept free of
//! OpenTUI types so it can be unit-tested.

/// A style category mapped to a theme color by the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StyleKey {
    Text,
    Muted,
    Accent,
    Success,
    Error,
    Code,
    CodeBlock,
    Bold,
    Italic,
}

/// A styled run of text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub style: StyleKey,
}

impl Span {
    pub fn new(text: impl Into<String>, style: StyleKey) -> Span {
        Span {
            text: text.into(),
            style,
        }
    }
}

/// One rendered line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StyledLine {
    pub spans: Vec<Span>,
}

impl StyledLine {
    #[cfg(test)]
    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    pub fn char_count(&self) -> usize {
        self.spans.iter().map(|s| s.text.chars().count()).sum()
    }

    /// A line holding one run.
    pub fn plain(text: impl Into<String>, style: StyleKey) -> StyledLine {
        let mut line = StyledLine::default();
        line.push(text, style);
        line
    }

    /// Adds a run to the end of the line.
    pub fn push_span(&mut self, text: impl Into<String>, style: StyleKey) {
        self.push(text, style);
    }

    /// Returns the line with a run inserted before its first span.
    pub fn with_prefix(mut self, text: impl Into<String>, style: StyleKey) -> StyledLine {
        let mut line = StyledLine::default();
        line.push(text, style);
        for span in self.spans.drain(..) {
            line.push(span.text, span.style);
        }
        line
    }

    fn push(&mut self, text: impl Into<String>, style: StyleKey) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.spans.last_mut() {
            if last.style == style {
                last.text.push_str(&text);
                return;
            }
        }
        self.spans.push(Span::new(text, style));
    }
}

/// Renders markdown one line at a time, carrying fenced-code state across
/// calls so a stream can be rendered in chunks without losing the fence.
#[derive(Debug, Clone, Default)]
pub struct MarkdownRenderer {
    in_code: bool,
    lang: String,
}

impl MarkdownRenderer {
    /// Renders the next line. A fence line renders as the fence marker itself.
    pub fn push_line(&mut self, raw: &str) -> StyledLine {
        let line = raw.trim_end();
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if self.in_code {
                self.in_code = false;
                let mut closing = StyledLine::default();
                closing.push("└", StyleKey::Muted);
                return closing;
            }
            self.in_code = true;
            self.lang = trimmed.trim_start_matches("```").trim().to_lowercase();
            let mut opening = StyledLine::default();
            opening.push("┌ ", StyleKey::Muted);
            opening.push(
                if self.lang.is_empty() {
                    "code".to_string()
                } else {
                    self.lang.clone()
                },
                StyleKey::Muted,
            );
            return opening;
        }
        if self.in_code {
            let mut styled = StyledLine::default();
            styled.push("│ ", StyleKey::Muted);
            for span in highlight_code(line, &self.lang) {
                styled.push(span.text, span.style);
            }
            return styled;
        }
        if trimmed.is_empty() {
            return StyledLine::default();
        }
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            let mut styled = StyledLine::default();
            styled.push("─".repeat(40), StyleKey::Muted);
            return styled;
        }
        if let Some(rest) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
        {
            let mut styled = StyledLine::default();
            styled.push("▸ ", StyleKey::Accent);
            styled.push(rest, StyleKey::Bold);
            return styled;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            let mut styled = StyledLine::default();
            styled.push("■ ", StyleKey::Accent);
            styled.push(rest, StyleKey::Bold);
            return styled;
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            let mut styled = StyledLine::default();
            styled.push("│ ", StyleKey::Muted);
            for span in inline(rest, StyleKey::Muted) {
                styled.push(span.text, span.style);
            }
            return styled;
        }
        if let Some(rest) = bullet_content(trimmed) {
            let mut styled = StyledLine::default();
            styled.push("• ", StyleKey::Accent);
            for span in inline(rest, StyleKey::Text) {
                styled.push(span.text, span.style);
            }
            return styled;
        }
        if let Some((marker, rest)) = numbered_item(trimmed) {
            let mut styled = StyledLine::default();
            styled.push(format!("{marker} "), StyleKey::Accent);
            for span in inline(rest, StyleKey::Text) {
                styled.push(span.text, span.style);
            }
            return styled;
        }
        let mut styled = StyledLine::default();
        for span in inline(trimmed, StyleKey::Text) {
            styled.push(span.text, span.style);
        }
        styled
    }
}

/// Render assistant markdown into styled lines.
pub fn render_markdown(text: &str) -> Vec<StyledLine> {
    let mut renderer = MarkdownRenderer::default();
    let lines: Vec<StyledLine> = text
        .split('\n')
        .map(|line| renderer.push_line(line))
        .collect();
    if lines.is_empty() {
        vec![StyledLine::default()]
    } else {
        lines
    }
}

/// The end of the longest prefix of `text[written..]` that is safe to commit
/// to the scrollback. Complete lines are always safe. A long plain paragraph
/// is split at a word boundary so streaming stays visible, but only when the
/// split leaves inline markup balanced. Structural lines (lists, headings,
/// quotes, fences, tables) wait for their newline: splitting them would turn
/// one bullet or code line into several unrelated markdown lines.
pub fn settle_boundary(text: &str, written: usize, width: usize) -> usize {
    let written = written.min(text.len());
    if written >= text.len() {
        return text.len();
    }
    if let Some(newline) = text[written..].find('\n') {
        return written + newline + 1;
    }
    let line_start = text[..written].rfind('\n').map_or(0, |at| at + 1);
    if structural_prefix(&text[line_start..]) {
        return written;
    }
    let width = width.saturating_sub(2).max(16);
    let pending = &text[written..];
    let chars: Vec<(usize, char)> = pending.char_indices().collect();
    if chars.len() < width {
        return written;
    }
    let limit = width.min(chars.len());
    let cut = (0..limit)
        .rev()
        .find(|&i| chars[i].1.is_whitespace())
        .map(|i| i + 1)
        .unwrap_or(limit);
    if cut == 0 {
        return written;
    }
    let cut_byte = chars.get(cut).map_or(pending.len(), |(byte, _)| *byte);
    if !inline_balanced(&pending[..cut_byte]) {
        return written;
    }
    written + cut_byte
}

/// Markdown lines whose continuation must not be re-parsed as a new line.
fn structural_prefix(line: &str) -> bool {
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    if indent >= 4 {
        return true;
    }
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    let numbered = {
        let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
        digits > 0 && (trimmed[digits..].starts_with(". ") || trimmed[digits..].starts_with(") "))
    };
    trimmed.starts_with("```")
        || (hashes > 0 && trimmed[hashes..].starts_with(' '))
        || trimmed.starts_with("> ")
        || trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("+ ")
        || trimmed.starts_with('|')
        || trimmed.starts_with("---")
        || trimmed.starts_with("***")
        || numbered
}

/// Wraps one rendered row to `max` cells, repeating its prefix as a hanging
/// indent. The scrollback cannot reflow rows the way a terminal reflows soft
/// wraps, so wrapping here keeps continuation lines aligned under the text.
pub fn wrap_line(line: StyledLine, max: usize) -> Vec<StyledLine> {
    let max = max.max(8);
    if line.char_count() <= max {
        return vec![line];
    }
    let chars: Vec<(char, StyleKey)> = line
        .spans
        .iter()
        .flat_map(|span| span.text.chars().map(move |c| (c, span.style)))
        .collect();
    let indent = hanging_indent(&chars).min(max / 2);
    let mut rows = Vec::new();
    let mut start = 0;
    let mut first = true;
    while start < chars.len() {
        if !first {
            while start < chars.len() && chars[start].0 == ' ' {
                start += 1;
            }
            if start >= chars.len() {
                break;
            }
        }
        let limit = if first {
            max
        } else {
            max.saturating_sub(indent).max(8)
        };
        let mut end = (start + limit).min(chars.len());
        if end < chars.len() {
            if let Some(space) = (start..end).rev().find(|&at| chars[at].0 == ' ') {
                if space > start {
                    end = space;
                }
            }
        }
        while end > start && chars[end - 1].0 == ' ' {
            end -= 1;
        }
        if end <= start {
            end = (start + limit).min(chars.len());
        }
        let mut row = StyledLine::default();
        if !first {
            row.push(" ".repeat(indent), StyleKey::Muted);
        }
        for &(c, style) in &chars[start..end] {
            row.push(c.to_string(), style);
        }
        rows.push(row);
        start = end;
        while start < chars.len() && chars[start].0 == ' ' {
            start += 1;
        }
        first = false;
    }
    if rows.is_empty() {
        vec![line]
    } else {
        rows
    }
}

fn hanging_indent(chars: &[(char, StyleKey)]) -> usize {
    let mut pos = chars.iter().take_while(|(c, _)| *c == ' ').count();
    let mut indent = pos;
    loop {
        let rest: String = chars[pos..].iter().take(8).map(|(c, _)| *c).collect();
        let marker = if [
            "• ", "▸ ", "│ ", "┌ ", "└ ", "· ", "✗ ", "● ", "◌ ", "‹ ", "› ", "✓ ",
        ]
        .iter()
        .any(|prefix| rest.starts_with(prefix))
        {
            2
        } else {
            let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
            if digits > 0 && (rest[digits..].starts_with(". ") || rest[digits..].starts_with(") "))
            {
                digits + 2
            } else {
                break;
            }
        };
        indent += marker;
        pos += marker;
        if pos >= chars.len() {
            break;
        }
    }
    indent
}

fn inline_balanced(text: &str) -> bool {
    let (mut ticks, mut stars, mut underscores) = (0u32, 0u32, 0u32);
    let mut brackets = 0i32;
    for c in text.chars() {
        match c {
            '`' => ticks += 1,
            '*' => stars += 1,
            '_' => underscores += 1,
            '[' => brackets += 1,
            ']' => brackets -= 1,
            _ => {}
        }
    }
    ticks % 2 == 0 && stars % 2 == 0 && underscores % 2 == 0 && brackets == 0
}

fn bullet_content(line: &str) -> Option<&str> {
    for prefix in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return Some(rest);
        }
    }
    None
}

fn numbered_item(line: &str) -> Option<(String, &str)> {
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let rest = &line[digits..];
    if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
        return Some((format!("{}.", &line[..digits]), rest));
    }
    None
}

/// Parse inline markdown: code spans, bold, italic, and links.
fn inline(text: &str, base: StyleKey) -> Vec<Span> {
    let chars: Vec<char> = text.chars().collect();
    let mut spans = Vec::new();
    let mut buffer = String::new();
    let mut i = 0;
    let flush = |buffer: &mut String, spans: &mut Vec<Span>| {
        if !buffer.is_empty() {
            spans.push(Span::new(std::mem::take(buffer), base));
        }
    };
    while i < chars.len() {
        if chars[i] == '`' {
            if let Some(end) = find_char(&chars, i + 1, '`') {
                flush(&mut buffer, &mut spans);
                spans.push(Span::new(
                    chars[i + 1..end].iter().collect::<String>(),
                    StyleKey::Code,
                ));
                i = end + 1;
                continue;
            }
        }
        if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            if let Some(end) = find_pair(&chars, i + 2, '*', '*') {
                flush(&mut buffer, &mut spans);
                spans.push(Span::new(
                    chars[i + 2..end].iter().collect::<String>(),
                    StyleKey::Bold,
                ));
                i = end + 2;
                continue;
            }
        }
        if (chars[i] == '*' || chars[i] == '_') && i + 1 < chars.len() {
            let marker = chars[i];
            if let Some(end) = find_char(&chars, i + 1, marker) {
                if end > i + 1 {
                    flush(&mut buffer, &mut spans);
                    spans.push(Span::new(
                        chars[i + 1..end].iter().collect::<String>(),
                        StyleKey::Italic,
                    ));
                    i = end + 1;
                    continue;
                }
            }
        }
        if chars[i] == '[' {
            if let Some(close) = find_char(&chars, i + 1, ']') {
                if close + 1 < chars.len() && chars[close + 1] == '(' {
                    if let Some(end) = find_char(&chars, close + 2, ')') {
                        flush(&mut buffer, &mut spans);
                        spans.push(Span::new(
                            chars[i + 1..close].iter().collect::<String>(),
                            StyleKey::Accent,
                        ));
                        spans.push(Span::new(" (", StyleKey::Muted));
                        spans.push(Span::new(
                            chars[close + 2..end].iter().collect::<String>(),
                            StyleKey::Muted,
                        ));
                        spans.push(Span::new(")", StyleKey::Muted));
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        buffer.push(chars[i]);
        i += 1;
    }
    flush(&mut buffer, &mut spans);
    if spans.is_empty() {
        spans.push(Span::new(String::new(), base));
    }
    spans
}

fn find_char(chars: &[char], start: usize, target: char) -> Option<usize> {
    (start..chars.len()).find(|i| chars[*i] == target)
}

fn find_pair(chars: &[char], start: usize, first: char, second: char) -> Option<usize> {
    let mut i = start;
    while i + 1 < chars.len() {
        if chars[i] == first && chars[i + 1] == second {
            return Some(i);
        }
        i += 1;
    }
    None
}

const KEYWORDS: &[&str] = &[
    "fn",
    "let",
    "mut",
    "pub",
    "use",
    "mod",
    "struct",
    "enum",
    "impl",
    "trait",
    "match",
    "if",
    "else",
    "for",
    "while",
    "loop",
    "return",
    "async",
    "await",
    "const",
    "static",
    "type",
    "where",
    "self",
    "function",
    "class",
    "interface",
    "export",
    "import",
    "from",
    "default",
    "extends",
    "new",
    "this",
    "var",
    "def",
    "lambda",
    "pass",
    "raise",
    "try",
    "except",
    "with",
    "as",
    "in",
    "not",
    "and",
    "or",
    "func",
    "package",
    "range",
    "defer",
    "go",
    "chan",
    "select",
    "map",
    "switch",
    "case",
    "break",
    "continue",
    "true",
    "false",
    "null",
    "nil",
    "None",
    "True",
    "False",
    "void",
    "int",
    "string",
    "bool",
];

/// Lightweight syntax highlighting for fenced code.
pub fn highlight_code(line: &str, lang: &str) -> Vec<Span> {
    if lang.is_empty() {
        return vec![Span::new(line, StyleKey::CodeBlock)];
    }
    let comment = match lang {
        "python" | "py" | "sh" | "bash" | "yaml" | "yml" | "toml" | "rb" => "#",
        "sql" | "lua" => "--",
        _ => "//",
    };
    let chars: Vec<char> = line.chars().collect();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            let start = i;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            spans.push(Span::new(
                chars[start..i].iter().collect::<String>(),
                StyleKey::CodeBlock,
            ));
            continue;
        }
        let suffix: String = chars[i..].iter().collect();
        if suffix.starts_with(comment) {
            spans.push(Span::new(suffix, StyleKey::Muted));
            break;
        }
        if c == '"' || c == '\'' || c == '`' {
            let quote = c;
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            spans.push(Span::new(
                chars[start..i.min(chars.len())].iter().collect::<String>(),
                StyleKey::Success,
            ));
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '.' || chars[i] == '_')
            {
                i += 1;
            }
            spans.push(Span::new(
                chars[start..i].iter().collect::<String>(),
                StyleKey::Code,
            ));
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let style = if KEYWORDS.contains(&word.as_str()) {
                StyleKey::Accent
            } else {
                StyleKey::CodeBlock
            };
            spans.push(Span::new(word, style));
            continue;
        }
        spans.push(Span::new(c.to_string(), StyleKey::CodeBlock));
        i += 1;
    }
    spans
}

/// Collapse or expand a tool output for display.
pub fn tool_output_lines(output: &str, expanded: bool, collapsed_lines: usize) -> Vec<String> {
    let lines: Vec<&str> = output.trim_end().split('\n').collect();
    if output.trim().is_empty() {
        return vec!["(no output)".to_string()];
    }
    if expanded {
        return lines.into_iter().map(str::to_string).collect();
    }
    let shown = collapsed_lines.max(1);
    if lines.len() <= shown {
        return lines.into_iter().map(str::to_string).collect();
    }
    let mut out: Vec<String> = lines[..shown].iter().map(|s| s.to_string()).collect();
    out.push(format!(
        "… {} more line(s) (Ctrl+O to expand)",
        lines.len() - shown
    ));
    out
}

/// Input history with a draft slot.
#[derive(Debug, Default)]
pub struct History {
    entries: Vec<String>,
    index: Option<usize>,
    draft: String,
}

impl History {
    pub fn push(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if self.entries.last().map(|e| e == line).unwrap_or(false) {
            self.index = None;
            return;
        }
        self.entries.push(line.to_string());
        self.index = None;
    }

    pub fn previous(&mut self, current: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let index = match self.index {
            Some(0) => 0,
            Some(i) => i - 1,
            None => {
                self.draft = current.to_string();
                self.entries.len() - 1
            }
        };
        self.index = Some(index);
        self.entries.get(index).cloned()
    }

    pub fn next(&mut self) -> Option<String> {
        let index = self.index?;
        if index + 1 >= self.entries.len() {
            self.index = None;
            return Some(std::mem::take(&mut self.draft));
        }
        self.index = Some(index + 1);
        self.entries.get(index + 1).cloned()
    }

    pub fn reset(&mut self) {
        self.index = None;
        self.draft.clear();
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Inputs for the status line.
pub struct StatusInfo<'a> {
    pub model: &'a str,
    pub context_percent: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub running: bool,
    pub spinner: &'a str,
    /// What the agent is doing right now, such as a running tool. Takes the
    /// place of the generic `working` state.
    pub activity: Option<&'a str>,
    pub plan: Option<&'a str>,
}

/// Compose the status line. The state comes first so a narrow terminal
/// truncates the least important tail instead of hiding what is happening.
pub fn status_line(info: &StatusInfo<'_>) -> String {
    let state = match (info.running, info.activity) {
        (true, Some(activity)) => format!("{} {activity}", info.spinner),
        (true, None) => format!("{} working", info.spinner),
        (false, _) => "ready".to_string(),
    };
    let mut line = format!(
        "{} · {} · ctx {:.0}%",
        state, info.model, info.context_percent
    );
    if info.input_tokens > 0 || info.output_tokens > 0 {
        line.push_str(&format!(
            " · {} in / {} out",
            info.input_tokens, info.output_tokens
        ));
    }
    if let Some(plan) = info.plan {
        line.push_str(&format!(" · plan {plan}"));
    }
    line
}

/// Fills `rows` to `visible` with blank rows. A replay starts the scrollback
/// at the top of the screen, so short transcripts need the filler to keep the
/// footer at the bottom.
pub fn pad_rows(mut rows: Vec<StyledLine>, visible: usize) -> Vec<StyledLine> {
    if rows.len() < visible {
        rows.resize_with(visible, StyledLine::default);
    }
    rows
}

#[cfg(test)]
mod tests {

    #[test]
    fn padding_fills_short_transcripts() {
        let padded = pad_rows(vec![StyledLine::plain("one", StyleKey::Text)], 3);
        assert_eq!(padded.len(), 3);
        assert_eq!(padded[0].text(), "one");
        assert_eq!(padded[2].text(), "");
    }

    use super::*;

    #[test]
    fn renders_headings_bullets_and_code() {
        let text = "# Title\n\nSome **bold** and `code`.\n- item one\n1. first\n```rust\nfn main() { let x = \"hi\"; } // c\n```\n";
        let lines = render_markdown(text);
        let flat: Vec<String> = lines.iter().map(|l| l.text()).collect();
        assert!(flat.iter().any(|l| l.contains("Title")));
        assert!(flat.iter().any(|l| l.contains("• item one")));
        assert!(flat.iter().any(|l| l.contains("1. first")));
        let code = lines.iter().find(|l| l.text().contains("fn main")).unwrap();
        assert!(code
            .spans
            .iter()
            .any(|s| s.text == "fn" && s.style == StyleKey::Accent));
        assert!(code
            .spans
            .iter()
            .any(|s| s.text.contains("\"hi\"") && s.style == StyleKey::Success));
        assert!(code
            .spans
            .iter()
            .any(|s| s.style == StyleKey::Muted && s.text.contains("// c")));
        let bold = lines.iter().find(|l| l.text().contains("bold")).unwrap();
        assert!(bold
            .spans
            .iter()
            .any(|s| s.style == StyleKey::Bold && s.text == "bold"));
    }

    #[test]
    fn renders_links_and_blockquotes() {
        let lines = render_markdown("> quoted\nSee [docs](https://example.com).");
        assert_eq!(lines[0].text(), "│ quoted");
        assert!(lines[1].text().contains("docs (https://example.com)"));
    }

    #[test]
    fn collapses_tool_output() {
        let output = "1\n2\n3\n4\n5";
        let collapsed = tool_output_lines(output, false, 3);
        assert_eq!(collapsed.len(), 4);
        assert!(collapsed[3].contains("2 more"));
        let expanded = tool_output_lines(output, true, 3);
        assert_eq!(expanded.len(), 5);
        assert_eq!(
            tool_output_lines("", false, 3),
            vec!["(no output)".to_string()]
        );
    }

    #[test]
    fn history_navigates_and_restores_draft() {
        let mut history = History::default();
        history.push("one");
        history.push("two");
        assert_eq!(history.previous("draft").as_deref(), Some("two"));
        assert_eq!(history.previous("draft").as_deref(), Some("one"));
        assert_eq!(history.previous("draft").as_deref(), Some("one"));
        assert_eq!(history.next().as_deref(), Some("two"));
        assert_eq!(history.next().as_deref(), Some("draft"));
        assert_eq!(history.next(), None);
    }

    #[test]
    fn history_ignores_duplicates() {
        let mut history = History::default();
        history.push("same");
        history.push("same");
        assert_eq!(history.len(), 1);
        assert!(History::default().previous("x").is_none());
    }

    #[test]
    fn status_line_reports_usage_and_state() {
        let line = status_line(&StatusInfo {
            model: "anthropic/claude",
            context_percent: 42.4,
            input_tokens: 1200,
            output_tokens: 340,
            running: true,
            spinner: "⠋",
            activity: None,
            plan: Some("1/3 done"),
        });
        assert!(line.starts_with("⠋ working"));
        assert!(line.contains("anthropic/claude"));
        assert!(line.contains("ctx 42%"));
        assert!(line.contains("1200 in / 340 out"));
        assert!(line.contains("1/3 done"));
    }

    #[test]
    fn status_line_shows_the_active_tool() {
        let line = status_line(&StatusInfo {
            model: "mock/echo",
            context_percent: 1.0,
            input_tokens: 0,
            output_tokens: 0,
            running: true,
            spinner: "⠙",
            activity: Some("bash · cargo test"),
            plan: None,
        });
        assert!(line.starts_with("⠙ bash · cargo test"));
        assert!(!line.contains("working"));
        assert!(!line.contains("0 in / 0 out"));
    }

    #[test]
    fn wrap_line_repeats_the_prefix_as_a_hanging_indent() {
        let line = StyledLine::plain(
            "  • the quick brown fox jumps over the lazy dog",
            StyleKey::Text,
        );
        let rows = wrap_line(line, 24);
        assert!(rows.len() > 1);
        assert!(rows[0].text().starts_with("  • "));
        for row in &rows[1..] {
            assert!(row.text().starts_with("    "), "{:?}", row.text());
        }
    }

    #[test]
    fn settle_boundary_keeps_structural_lines_whole() {
        let text = "- a bullet that is long enough to need wrapping in a narrow terminal";
        assert_eq!(settle_boundary(text, 0, 20), 0);
        let code = "```rust fn main() { println!(\"long\"); }";
        assert_eq!(settle_boundary(code, 0, 20), 0);
    }

    #[test]
    fn markdown_state_survives_streamed_chunks() {
        let mut renderer = MarkdownRenderer::default();
        let first = renderer.push_line("before");
        assert_eq!(first.text(), "before");
        let open = renderer.push_line("```rust");
        assert_eq!(open.text(), "┌ rust");
        let code = renderer.push_line("fn main() {}");
        assert!(code
            .spans
            .iter()
            .any(|s| s.text == "fn" && s.style == StyleKey::Accent));
        let close = renderer.push_line("```");
        assert_eq!(close.text(), "└");
        let after = renderer.push_line("after");
        assert_eq!(after.text(), "after");
    }

    #[test]
    fn settle_boundary_commits_complete_lines() {
        assert_eq!(settle_boundary("hello\nworld", 0, 80), 6);
        assert_eq!(settle_boundary("hello\nworld", 6, 80), 6);
        assert_eq!(settle_boundary("hello\n", 0, 80), 6);
    }

    #[test]
    fn settle_boundary_splits_long_lines_at_words() {
        let text = "word ".repeat(40);
        let boundary = settle_boundary(&text, 0, 20);
        assert!(boundary > 0 && boundary <= 20);
        assert!(text[..boundary].ends_with(' '));
    }

    #[test]
    fn settle_boundary_waits_for_open_markup() {
        let text = format!("*{}", "bold ".repeat(40));
        assert_eq!(settle_boundary(&text, 0, 20), 0);
    }

    #[test]
    fn settle_boundary_hard_breaks_a_long_word() {
        let text = "x".repeat(200);
        assert_eq!(settle_boundary(&text, 0, 32), 30);
    }

    #[test]
    fn code_highlighting_handles_unknown_language() {
        let spans = highlight_code("hello world", "");
        assert_eq!(spans, vec![Span::new("hello world", StyleKey::CodeBlock)]);
    }
}
