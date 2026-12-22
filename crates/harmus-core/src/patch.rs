//! Structured patch application: a unified-diff parser and applier used by
//! the `apply_patch` tool.
//!
//! Supported: multiple files per patch, hunk offsets with a bounded search,
//! file creation (`--- /dev/null`), file deletion (`+++ /dev/null`), and the
//! `\ No newline at end of file` marker. Renames and binary patches are
//! rejected with a clear error.

use std::path::{Component, Path, PathBuf};

/// One line of a hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HunkLine {
    Context(String),
    Add(String),
    Del(String),
}

/// A single `@@` hunk.
#[derive(Debug, Clone)]
pub struct Hunk {
    pub old_start: usize,
    pub old_len: usize,
    pub new_start: usize,
    pub new_len: usize,
    pub lines: Vec<HunkLine>,
}

impl Hunk {
    fn old_block(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter_map(|l| match l {
                HunkLine::Context(s) | HunkLine::Del(s) => Some(s.as_str()),
                HunkLine::Add(_) => None,
            })
            .collect()
    }

    fn new_block(&self) -> Vec<String> {
        self.lines
            .iter()
            .filter_map(|l| match l {
                HunkLine::Context(s) | HunkLine::Add(s) => Some(s.clone()),
                HunkLine::Del(_) => None,
            })
            .collect()
    }
}

/// All hunks for one file.
#[derive(Debug, Clone)]
pub struct FilePatch {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub hunks: Vec<Hunk>,
    /// The patch ends without a trailing newline on the last line.
    pub no_final_newline: bool,
}

impl FilePatch {
    pub fn is_new(&self) -> bool {
        self.old_path.is_none()
    }

    pub fn is_delete(&self) -> bool {
        self.new_path.is_none()
    }

    /// The path to read from and write to (renames are not supported).
    pub fn path(&self) -> Result<&str, String> {
        match (&self.old_path, &self.new_path) {
            (Some(old), Some(new)) if old != new => Err(format!(
                "apply_patch: renames are not supported (`{old}` → `{new}`); create the new file and delete the old one in two patches"
            )),
            (_, Some(new)) => Ok(new),
            (Some(old), None) => Ok(old),
            (None, None) => Err("apply_patch: file section has no path".into()),
        }
    }
}

/// Parse a unified diff. Metadata lines (`diff --git`, `index`, modes,
/// similarity, rename) are accepted and ignored; renames are rejected when
/// the patch is applied.
pub fn parse(patch: &str) -> Result<Vec<FilePatch>, String> {
    let normalized = patch.replace("\r\n", "\n");
    let raw: Vec<&str> = normalized.split('\n').collect();
    let mut files: Vec<FilePatch> = Vec::new();
    let mut current: Option<FilePatch> = None;
    let mut i = 0usize;

    while i < raw.len() {
        let line = raw[i];
        if line.starts_with("diff --git ") {
            flush(&mut files, &mut current);
            current = Some(FilePatch {
                old_path: None,
                new_path: None,
                hunks: Vec::new(),
                no_final_newline: false,
            });
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            let starts_new_section = current
                .as_ref()
                .map(|f| !f.hunks.is_empty() || (f.old_path.is_some() && f.new_path.is_some()))
                .unwrap_or(false);
            if starts_new_section {
                flush(&mut files, &mut current);
            }
            let file = current.get_or_insert_with(|| FilePatch {
                old_path: None,
                new_path: None,
                hunks: Vec::new(),
                no_final_newline: false,
            });
            file.old_path = parse_path(rest);
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            let file = current.get_or_insert_with(|| FilePatch {
                old_path: None,
                new_path: None,
                hunks: Vec::new(),
                no_final_newline: false,
            });
            file.new_path = parse_path(rest);
            i += 1;
            continue;
        }
        if line.starts_with("@@") {
            let file = current
                .as_mut()
                .ok_or_else(|| "apply_patch: hunk before any file header".to_string())?;
            let (hunk, next, no_newline) = parse_hunk(&raw, i)?;
            file.no_final_newline |= no_newline;
            file.hunks.push(hunk);
            i = next;
            continue;
        }
        if line == "\\ No newline at end of file" {
            if let Some(file) = current.as_mut() {
                file.no_final_newline = true;
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    flush(&mut files, &mut current);

    if files.is_empty() {
        return Err(
            "apply_patch: no file sections found — provide a unified diff (`---`, `+++`, `@@`)"
                .into(),
        );
    }
    for file in &files {
        if file.hunks.is_empty() {
            return Err(format!(
                "apply_patch: file `{}` has no hunks",
                file.new_path
                    .as_deref()
                    .or(file.old_path.as_deref())
                    .unwrap_or("?")
            ));
        }
        file.path()?;
    }
    Ok(files)
}

fn flush(files: &mut Vec<FilePatch>, current: &mut Option<FilePatch>) {
    if let Some(file) = current.take() {
        if file.old_path.is_some() || file.new_path.is_some() {
            files.push(file);
        }
    }
}

fn parse_path(rest: &str) -> Option<String> {
    let path = rest.split('\t').next().unwrap_or(rest).trim();
    if path.is_empty() || path == "/dev/null" {
        return None;
    }
    let stripped = path
        .strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path);
    Some(stripped.to_string())
}

fn parse_hunk(raw: &[&str], start: usize) -> Result<(Hunk, usize, bool), String> {
    let header = raw[start];
    let (old_start, old_len, new_start, new_len) = parse_hunk_header(header)?;
    let mut lines = Vec::new();
    let mut old_remaining = old_len;
    let mut new_remaining = new_len;
    let mut i = start + 1;
    while i < raw.len() && (old_remaining > 0 || new_remaining > 0) {
        let line = raw[i];
        if line == "\\ No newline at end of file" {
            i += 1;
            continue;
        }
        match line.chars().next() {
            Some(' ') => {
                lines.push(HunkLine::Context(line[1..].to_string()));
                old_remaining = old_remaining.saturating_sub(1);
                new_remaining = new_remaining.saturating_sub(1);
            }
            Some('-') => {
                lines.push(HunkLine::Del(line[1..].to_string()));
                old_remaining = old_remaining.saturating_sub(1);
            }
            Some('+') => {
                lines.push(HunkLine::Add(line[1..].to_string()));
                new_remaining = new_remaining.saturating_sub(1);
            }
            _ => break,
        }
        i += 1;
    }
    if old_remaining > 0 || new_remaining > 0 {
        return Err(format!(
            "apply_patch: hunk at line {} is truncated (expected {} old / {} new lines)",
            start + 1,
            old_len,
            new_len
        ));
    }
    // Consume a no-newline marker that belongs to this hunk.
    let mut no_newline = false;
    if i < raw.len() && raw[i] == "\\ No newline at end of file" {
        no_newline = true;
        i += 1;
    }
    Ok((
        Hunk {
            old_start,
            old_len,
            new_start,
            new_len,
            lines,
        },
        i,
        no_newline,
    ))
}

fn parse_hunk_header(header: &str) -> Result<(usize, usize, usize, usize), String> {
    let mut parts = header.split_whitespace();
    let _ = parts.next();
    let old = parts
        .next()
        .ok_or_else(|| format!("apply_patch: malformed hunk header `{header}`"))?;
    let new = parts
        .next()
        .ok_or_else(|| format!("apply_patch: malformed hunk header `{header}`"))?;
    let (old_start, old_len) = parse_range(old, '-')?;
    let (new_start, new_len) = parse_range(new, '+')?;
    Ok((old_start, old_len, new_start, new_len))
}

fn parse_range(token: &str, sign: char) -> Result<(usize, usize), String> {
    let rest = token
        .strip_prefix(sign)
        .ok_or_else(|| format!("apply_patch: malformed range `{token}`"))?;
    let (start, len) = match rest.split_once(',') {
        Some((s, l)) => (s, l),
        None => (rest, "1"),
    };
    let start: usize = start
        .parse()
        .map_err(|_| format!("apply_patch: malformed range `{token}`"))?;
    let len: usize = len
        .parse()
        .map_err(|_| format!("apply_patch: malformed range `{token}`"))?;
    Ok((start, len))
}

/// The result of applying hunks to one file's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedText {
    pub text: String,
    pub added: usize,
    pub removed: usize,
}

/// How far from the expected line a hunk may be found.
const SEARCH_RADIUS: usize = 4000;

/// Apply hunks to text. Throws when context does not match or a hunk could
/// match in more than one place.
pub fn apply_hunks(
    original: &str,
    hunks: &[Hunk],
    no_final_newline: bool,
) -> Result<AppliedText, String> {
    validate_hunks(hunks)?;
    let crlf = original.contains("\r\n");
    let normalized = original.replace("\r\n", "\n");
    let ends_with_newline = normalized.ends_with('\n');
    let mut lines: Vec<String> = normalized.split('\n').map(|s| s.to_string()).collect();
    if ends_with_newline {
        lines.pop();
    }
    if original.is_empty() {
        lines.clear();
    }

    let mut added = 0usize;
    let mut removed = 0usize;

    for (idx, hunk) in hunks.iter().enumerate() {
        let old_block = hunk.old_block();
        let new_block = hunk.new_block();
        let expected = if hunk.old_start == 0 {
            0
        } else {
            hunk.old_start - 1
        };
        let start = locate(&lines, &old_block, expected)
            .map_err(|e| format!("hunk {} ({}): {e}", idx + 1, header_label(hunk)))?;
        added += hunk
            .lines
            .iter()
            .filter(|l| matches!(l, HunkLine::Add(_)))
            .count();
        removed += hunk
            .lines
            .iter()
            .filter(|l| matches!(l, HunkLine::Del(_)))
            .count();
        lines.splice(start..start + old_block.len(), new_block);
    }

    let mut text = lines.join("\n");
    let trailing = ends_with_newline || (!no_final_newline && original.is_empty());
    if trailing && !no_final_newline {
        text.push('\n');
    }
    if crlf {
        text = text.replace('\n', "\r\n");
    }
    Ok(AppliedText {
        text,
        added,
        removed,
    })
}

/// Reject hunks that cannot be applied in order: out-of-order hunks and
/// overlapping old ranges corrupt a file even when each context happens to
/// match. Duplicate hunks are rejected because they usually mean the model
/// pasted the same change twice.
fn validate_hunks(hunks: &[Hunk]) -> Result<(), String> {
    for (index, hunk) in hunks.iter().enumerate() {
        if hunks[..index]
            .iter()
            .any(|earlier| same_hunk(earlier, hunk))
        {
            return Err(format!(
                "hunk {} duplicates an earlier hunk; remove the duplicate",
                index + 1
            ));
        }
        let Some(previous) = index.checked_sub(1).and_then(|i| hunks.get(i)) else {
            continue;
        };
        if hunk.old_start < previous.old_start {
            return Err(format!(
                "hunk {} starts at line {} before hunk {} at line {}; hunks must be in file order",
                index + 1,
                hunk.old_start,
                index,
                previous.old_start
            ));
        }
        let previous_end = previous.old_start.saturating_add(previous.old_len);
        if previous.old_len > 0 && hunk.old_start < previous_end {
            return Err(format!(
                "hunk {} (line {}) overlaps hunk {} (lines {}-{}); split or reorder the patch",
                index + 1,
                hunk.old_start,
                index,
                previous.old_start,
                previous_end.saturating_sub(1)
            ));
        }
    }
    Ok(())
}

fn same_hunk(a: &Hunk, b: &Hunk) -> bool {
    a.old_start == b.old_start
        && a.old_len == b.old_len
        && a.new_start == b.new_start
        && a.new_len == b.new_len
        && a.lines == b.lines
}

fn header_label(hunk: &Hunk) -> String {
    format!(
        "@@ -{},{} +{},{} @@",
        hunk.old_start, hunk.old_len, hunk.new_start, hunk.new_len
    )
}

fn locate(lines: &[String], block: &[&str], expected: usize) -> Result<usize, String> {
    if block.is_empty() {
        let at = expected.min(lines.len());
        return Ok(at);
    }
    if expected + block.len() <= lines.len() && matches_at(lines, block, expected) {
        return Ok(expected);
    }
    let mut found: Option<usize> = None;
    for delta in 1..=SEARCH_RADIUS {
        for candidate in [expected.saturating_sub(delta), expected + delta] {
            if candidate + block.len() > lines.len() {
                continue;
            }
            if matches_at(lines, block, candidate) {
                if found.is_some() {
                    return Err(
                        "context matches more than one location; include more surrounding lines"
                            .into(),
                    );
                }
                found = Some(candidate);
            }
        }
        if let Some(found) = found {
            // Keep searching a little further to detect ambiguity.
            for delta2 in (delta + 1)..=(delta + 50).min(SEARCH_RADIUS) {
                for candidate in [expected.saturating_sub(delta2), expected + delta2] {
                    if candidate + block.len() <= lines.len() && matches_at(lines, block, candidate)
                    {
                        return Err("context matches more than one location; include more surrounding lines".into());
                    }
                }
            }
            return Ok(found);
        }
    }
    Err(format!(
        "context not found near line {}; read the file and regenerate the patch from its current content",
        expected + 1
    ))
}

fn matches_at(lines: &[String], block: &[&str], start: usize) -> bool {
    block
        .iter()
        .enumerate()
        .all(|(i, expected)| lines.get(start + i).map(|l| l.as_str()) == Some(*expected))
}

/// What happened to one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchOutcome {
    pub path: String,
    pub action: &'static str,
    pub added: usize,
    pub removed: usize,
}

/// Apply one parsed file patch under `root`. Paths must stay inside `root`.
pub fn apply_file(root: &Path, file: &FilePatch) -> Result<PatchOutcome, String> {
    let rel = file.path()?.to_string();
    let path = safe_join(root, &rel)?;

    if file.is_new() {
        if path.exists()
            && std::fs::read_to_string(&path)
                .map(|s| !s.is_empty())
                .unwrap_or(true)
        {
            return Err(format!(
                "apply_patch: cannot create `{rel}`: it already exists and is not empty"
            ));
        }
        let applied = apply_hunks("", &file.hunks, file.no_final_newline)?;
        write_file(&path, &applied.text)?;
        return Ok(PatchOutcome {
            path: rel,
            action: "created",
            added: applied.added,
            removed: 0,
        });
    }

    if file.is_delete() {
        let original = std::fs::read_to_string(&path)
            .map_err(|e| format!("apply_patch: cannot read `{rel}`: {e}"))?;
        let applied = apply_hunks(&original, &file.hunks, file.no_final_newline)?;
        if !applied.text.trim().is_empty() {
            return Err(format!(
                "apply_patch: refusing to delete `{rel}`: the patch leaves {} byte(s) behind",
                applied.text.len()
            ));
        }
        std::fs::remove_file(&path)
            .map_err(|e| format!("apply_patch: cannot delete `{rel}`: {e}"))?;
        return Ok(PatchOutcome {
            path: rel,
            action: "deleted",
            added: 0,
            removed: applied.removed,
        });
    }

    let original = std::fs::read_to_string(&path)
        .map_err(|e| format!("apply_patch: cannot read `{rel}`: {e}"))?;
    let applied = apply_hunks(&original, &file.hunks, file.no_final_newline)?;
    write_file(&path, &applied.text)?;
    Ok(PatchOutcome {
        path: rel,
        action: "updated",
        added: applied.added,
        removed: applied.removed,
    })
}

fn write_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("apply_patch: cannot create {}: {e}", parent.display()))?;
    }
    crate::util::write_atomic(path, content.as_bytes())
        .map_err(|e| format!("apply_patch: cannot write {}: {e}", path.display()))
}

/// Join a patch path onto the root, rejecting absolute paths and `..`.
pub fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let candidate = Path::new(rel);
    if candidate.is_absolute() {
        return Err(format!(
            "apply_patch: absolute paths are not allowed (`{rel}`)"
        ));
    }
    if candidate.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(format!("apply_patch: path escapes the workspace (`{rel}`)"));
    }
    Ok(root.join(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_applies_a_modification() {
        let patch = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,3 +1,4 @@\n fn a() {}\n-fn b() {}\n+fn b() { changed }\n+fn c() {}\n fn d() {}\n";
        let files = parse(patch).unwrap();
        assert_eq!(files.len(), 1);
        let applied =
            apply_hunks("fn a() {}\nfn b() {}\nfn d() {}\n", &files[0].hunks, false).unwrap();
        assert_eq!(
            applied.text,
            "fn a() {}\nfn b() { changed }\nfn c() {}\nfn d() {}\n"
        );
        assert_eq!((applied.added, applied.removed), (2, 1));
    }

    #[test]
    fn creates_and_deletes_files() {
        let dir = std::env::temp_dir().join(format!("harmus-patch-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();

        let create = "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+hello\n+world\n";
        let files = parse(create).unwrap();
        assert!(files[0].is_new());
        apply_file(&dir, &files[0]).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("new.txt")).unwrap(),
            "hello\nworld\n"
        );

        let delete = "--- a/new.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-hello\n-world\n";
        let files = parse(delete).unwrap();
        assert!(files[0].is_delete());
        apply_file(&dir, &files[0]).unwrap();
        assert!(!dir.join("new.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_hunks_at_an_offset() {
        let original = "one\ntwo\nthree\nfour\nfive\n";
        let patch = "--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n three\n-four\n+four!\n";
        let files = parse(patch).unwrap();
        let applied = apply_hunks(original, &files[0].hunks, false).unwrap();
        assert!(applied.text.contains("four!"));
    }

    #[test]
    fn rejects_mismatched_context() {
        let patch = "--- a/f\n+++ b/f\n@@ -1,1 +1,1 @@\n-nope\n+yes\n";
        let files = parse(patch).unwrap();
        let err = apply_hunks("actual\n", &files[0].hunks, false).unwrap_err();
        assert!(err.contains("context not found"));
    }

    #[test]
    fn rejects_escaping_paths() {
        assert!(safe_join(Path::new("/tmp/root"), "../outside").is_err());
        assert!(safe_join(Path::new("/tmp/root"), "/etc/passwd").is_err());
        assert!(safe_join(Path::new("/tmp/root"), "src/main.rs").is_ok());
    }

    #[test]
    fn no_newline_marker_is_honored() {
        let patch = "--- a/f\n+++ b/f\n@@ -1,1 +1,1 @@\n-a\n+b\n\\ No newline at end of file\n";
        let files = parse(patch).unwrap();
        let applied = apply_hunks("a\n", &files[0].hunks, files[0].no_final_newline).unwrap();
        assert_eq!(applied.text, "b");
    }

    #[test]
    fn preserves_crlf() {
        let patch = "--- a/f\n+++ b/f\n@@ -1,1 +1,1 @@\n-a\n+b\n";
        let files = parse(patch).unwrap();
        let applied = apply_hunks("a\r\n", &files[0].hunks, false).unwrap();
        assert_eq!(applied.text, "b\r\n");
    }

    #[test]
    fn rejects_out_of_order_hunks() {
        let patch = "--- a/f\n+++ b/f\n@@ -3,1 +3,1 @@\n-c\n+C\n@@ -1,1 +1,1 @@\n-a\n+A\n";
        let files = parse(patch).unwrap();
        let err = apply_hunks("a\nb\nc\n", &files[0].hunks, false).unwrap_err();
        assert!(err.contains("file order"), "{err}");
    }

    #[test]
    fn rejects_overlapping_hunks() {
        let patch = "--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n a\n-b\n+B\n@@ -2,2 +2,2 @@\n b\n-c\n+C\n";
        let files = parse(patch).unwrap();
        let err = apply_hunks("a\nb\nc\n", &files[0].hunks, false).unwrap_err();
        assert!(err.contains("overlaps"), "{err}");
    }

    #[test]
    fn rejects_duplicate_hunks() {
        let patch = "--- a/f\n+++ b/f\n@@ -1,1 +1,1 @@\n-a\n+A\n@@ -1,1 +1,1 @@\n-a\n+A\n";
        let files = parse(patch).unwrap();
        let err = apply_hunks("a\n", &files[0].hunks, false).unwrap_err();
        assert!(err.contains("duplicates"), "{err}");
    }

    #[test]
    fn multiple_files_in_one_patch() {
        let patch =
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+new\n\
diff --git a/b.txt b/b.txt\n--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-x\n+y\n";
        let files = parse(patch).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[1].path().unwrap(), "b.txt");
    }
}
