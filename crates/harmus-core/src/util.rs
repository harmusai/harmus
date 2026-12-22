//! Small helpers: ids, home directory, timestamps, env overrides.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A short, sortable, unique-enough id: UTC timestamp + counter + pid mix.
pub fn short_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u128;
    let mix = nanos ^ ((count as u128) << 48) ^ pid;
    format!("{mix:016x}")[..12].to_string()
}

/// `YYYYMMDD-HHMMSS` UTC stamp for session filenames.
pub fn timestamp_compact() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days as i64);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// RFC3339-ish UTC timestamp.
pub fn timestamp_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days as i64);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Days-since-epoch to civil date (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The user's home directory (`~`), honoring HOME/USERPROFILE.
pub fn home_dir() -> PathBuf {
    if let Some(h) = std::env::var_os("HARMUS_HOME") {
        return PathBuf::from(h);
    }
    if let Some(h) = std::env::var_os("HOME") {
        return PathBuf::from(h);
    }
    if let Some(h) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(h);
    }
    PathBuf::from(".")
}

/// Global agent directory: `~/.harmus`.
pub fn global_agent_dir() -> PathBuf {
    home_dir().join(crate::AGENT_DIR)
}

/// Canonicalize, falling back to the absolute form when the path does not
/// exist yet.
pub fn absolute(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(_) => {
            let mut p = path.to_path_buf();
            if p.is_relative() {
                if let Ok(cwd) = std::env::current_dir() {
                    p = cwd.join(p);
                }
            }
            p
        }
    }
}

/// Case-normalized path key for dedup across case-insensitive filesystems.
pub fn path_key(path: &Path) -> String {
    absolute(path).to_string_lossy().to_lowercase()
}

/// Read env with fallback chain: `HARMUS_<NAME>` first, then `<NAME>`.
pub fn env_prefixed(name: &str) -> Option<String> {
    if let Ok(v) = std::env::var(format!("HARMUS_{name}")) {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    if let Ok(v) = std::env::var(name) {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    None
}

/// Strip a UTF-8 BOM.
pub fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

/// Stable content hash for change tracking and checkpoint validation.
pub fn content_hash(text: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Human byte size.
pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    if bytes < KB {
        format!("{bytes}B")
    } else if bytes < KB * KB {
        format!("{:.1}KB", bytes as f64 / KB as f64)
    } else if bytes < KB * KB * KB {
        format!("{:.1}MB", bytes as f64 / (KB * KB) as f64)
    } else {
        format!("{:.1}GB", bytes as f64 / (KB * KB * KB) as f64)
    }
}

/// Write a file atomically: write a sibling temp file, then rename it into
/// place. Falls back to remove-then-rename on platforms where rename cannot
/// replace an existing file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let tmp = parent.join(format!(".{name}.harmus-{}.tmp", short_id()));
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(first) => {
            let removed = std::fs::remove_file(path);
            match std::fs::rename(&tmp, path) {
                Ok(()) => Ok(()),
                Err(second) => {
                    let _ = std::fs::remove_file(&tmp);
                    Err(if removed.is_err() { first } else { second })
                }
            }
        }
    }
}

/// Read a file back and confirm it matches the bytes that were just written.
/// A short read, a stale cache, or a filesystem fault then surfaces as an
/// error instead of a silently truncated file.
pub fn verify_written(path: &Path, expected: &[u8]) -> std::io::Result<()> {
    let actual = std::fs::read(path)?;
    if actual == expected {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "read-back mismatch: {} byte(s) on disk, expected {}",
            actual.len(),
            expected.len()
        )))
    }
}

/// Whether bytes look like a binary file: a NUL byte in the prefix.
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|b| *b == 0)
}

/// The dominant line ending in a text (`\r\n` or `\n`).
pub fn dominant_line_ending(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// Human duration from milliseconds.
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// Truncate a string to `max` bytes on a char boundary, appending a notice.
pub fn truncate_str(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = max;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = s[..cut].to_string();
    out.push_str(&format!(
        "\n… truncated ({}, full length {} bytes)",
        format_size(max as u64),
        s.len()
    ));
    out
}

/// `1 turn`, `2 turns`.
pub fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique() {
        let a = short_id();
        let b = short_id();
        assert_ne!(a, b);
    }

    #[test]
    fn truncation_respects_boundaries() {
        let s = "héllo wörld";
        let t = truncate_str(s, 5);
        assert!(t.starts_with("h"));
        assert!(t.contains("truncated"));
    }

    #[test]
    fn sizes_format() {
        assert_eq!(format_size(10), "10B");
        assert_eq!(format_size(2048), "2.0KB");
    }
}
