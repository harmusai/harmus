//! Checkpoints: snapshots of files before Harmus changes them, so an
//! agent-generated change can be inspected and safely reverted.
//!
//! Checkpoints live under `.harmus/checkpoints/<session>/`. Restoration
//! never runs a destructive git command and never touches a file Harmus did
//! not record. If a file changed again after Harmus wrote it, restoration
//! reports a conflict instead of overwriting the newer content.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// One recorded change, with the original content when there was one.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointEntry {
    pub id: String,
    pub session_id: String,
    pub path: String,
    /// Path relative to the workspace root, for display.
    pub relative: String,
    /// `created`, `modified`, `updated`, or `deleted`.
    pub action: String,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_hash: Option<String>,
    /// Snapshot file name under the session checkpoint directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// A restoration conflict: the file is not in the state Harmus left it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreConflict {
    pub path: String,
    pub reason: String,
}

/// Result of a restoration attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreReport {
    pub session_id: String,
    pub restored: Vec<String>,
    pub conflicts: Vec<RestoreConflict>,
    pub skipped: Vec<String>,
}

impl RestoreReport {
    pub fn render(&self) -> String {
        let mut out = format!("checkpoint restore (session {})\n", self.session_id);
        if self.restored.is_empty() {
            out.push_str("  restored: none\n");
        } else {
            out.push_str(&format!("  restored: {}\n", self.restored.len()));
            for path in &self.restored {
                out.push_str(&format!("    {path}\n"));
            }
        }
        for conflict in &self.conflicts {
            out.push_str(&format!(
                "  conflict: {} — {}\n",
                conflict.path, conflict.reason
            ));
        }
        for path in &self.skipped {
            out.push_str(&format!("  skipped: {path}\n"));
        }
        if !self.conflicts.is_empty() {
            out.push_str(
                "  conflicts were left untouched; use --force only after inspecting them\n",
            );
        }
        out
    }
}

/// Directory holding one session's checkpoints.
pub fn session_dir(root: &Path, session_id: &str) -> PathBuf {
    root.join(".harmus")
        .join("checkpoints")
        .join(sanitize(session_id))
}

fn sanitize(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn relative_to(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .to_string()
}

/// Record a change before/after it happens. The original content is copied
/// into the checkpoint directory when it exists.
#[allow(clippy::too_many_arguments)]
pub fn record(
    root: &Path,
    session_id: &str,
    path: &Path,
    action: &str,
    tool: &str,
    before: Option<&str>,
    after: Option<&str>,
    task_id: Option<&str>,
) -> Result<CheckpointEntry, String> {
    let dir = session_dir(root, session_id);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("checkpoint: cannot create {}: {e}", dir.display()))?;
    let id = format!(
        "{}-{}",
        crate::util::timestamp_compact(),
        crate::util::short_id()
    );
    let snapshot = if let Some(content) = before {
        let name = format!("{id}.snap");
        std::fs::write(dir.join(&name), content.as_bytes())
            .map_err(|e| format!("checkpoint: cannot write snapshot: {e}"))?;
        Some(name)
    } else {
        None
    };
    let entry = CheckpointEntry {
        id,
        session_id: session_id.to_string(),
        path: path.to_string_lossy().to_string(),
        relative: relative_to(root, path),
        action: action.to_string(),
        tool: tool.to_string(),
        before_hash: before.map(crate::util::content_hash),
        after_hash: after.map(crate::util::content_hash),
        snapshot,
        at: crate::util::timestamp_iso(),
        task_id: task_id.map(str::to_string),
    };
    let line = serde_json::to_string(&entry)
        .map_err(|e| format!("checkpoint: cannot encode entry: {e}"))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("manifest.jsonl"))
        .map_err(|e| format!("checkpoint: cannot open manifest: {e}"))?;
    writeln!(file, "{line}").map_err(|e| format!("checkpoint: cannot write manifest: {e}"))?;
    Ok(entry)
}

/// Read every checkpoint entry for a session, oldest first.
pub fn list(root: &Path, session_id: &str) -> Vec<CheckpointEntry> {
    let manifest = session_dir(root, session_id).join("manifest.jsonl");
    let Ok(text) = std::fs::read_to_string(&manifest) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<CheckpointEntry>(line).ok())
        .collect()
}

/// The most recent session id that has checkpoints.
pub fn latest_session(root: &Path) -> Option<String> {
    let dir = root.join(".harmus").join("checkpoints");
    let mut ids: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    ids.sort();
    ids.pop()
}

/// Restore every file recorded for a session.
///
/// A file is restored only when its current content still matches what
/// Harmus wrote. If it changed again, it is reported as a conflict and left
/// untouched unless `force` is set. The force path still only touches paths
/// in the checkpoint manifest.
pub fn restore(root: &Path, session_id: &str, force: bool) -> Result<RestoreReport, String> {
    let entries = list(root, session_id);
    if entries.is_empty() {
        return Err(format!(
            "no checkpoints recorded for session `{session_id}`"
        ));
    }
    let dir = session_dir(root, session_id);

    // First occurrence holds the original state; last holds what Harmus left.
    let mut originals: BTreeMap<String, CheckpointEntry> = BTreeMap::new();
    let mut finals: BTreeMap<String, CheckpointEntry> = BTreeMap::new();
    for entry in &entries {
        originals
            .entry(entry.path.clone())
            .or_insert_with(|| entry.clone());
        finals.insert(entry.path.clone(), entry.clone());
    }

    let mut report = RestoreReport {
        session_id: session_id.to_string(),
        restored: Vec::new(),
        conflicts: Vec::new(),
        skipped: Vec::new(),
    };

    for (path, first) in originals {
        let final_entry = finals.get(&path).cloned().unwrap_or_else(|| first.clone());
        let path_buf = PathBuf::from(&path);
        if path_buf.strip_prefix(root).is_err() {
            report
                .skipped
                .push(format!("{}: outside the workspace root", first.relative));
            continue;
        }
        let current = std::fs::read_to_string(&path_buf).ok();
        let current_hash = current.as_deref().map(crate::util::content_hash);

        let matches = match final_entry.action.as_str() {
            "created" => current_hash == final_entry.after_hash,
            "deleted" => current.is_none(),
            _ => current_hash == final_entry.after_hash,
        };
        if !matches && !force {
            report.conflicts.push(RestoreConflict {
                path: first.relative.clone(),
                reason: "changed after Harmus wrote it; refusing to overwrite newer content"
                    .to_string(),
            });
            continue;
        }

        let result = match &first.snapshot {
            Some(name) => {
                let snapshot_path = dir.join(name);
                match std::fs::read_to_string(&snapshot_path) {
                    Ok(content) => crate::util::write_atomic(&path_buf, content.as_bytes())
                        .map_err(|e| format!("cannot restore {}: {e}", path_buf.display())),
                    Err(e) => Err(format!(
                        "cannot read snapshot {} for {}: {e}",
                        snapshot_path.display(),
                        first.relative
                    )),
                }
            }
            None => {
                if path_buf.exists() {
                    std::fs::remove_file(&path_buf)
                        .map_err(|e| format!("cannot remove {}: {e}", path_buf.display()))
                } else {
                    Ok(())
                }
            }
        };

        match result {
            Ok(()) => report.restored.push(first.relative.clone()),
            Err(e) => report.skipped.push(format!("{}: {e}", first.relative)),
        }
    }

    let record = serde_json::json!({
        "type": "restore",
        "at": crate::util::timestamp_iso(),
        "restored": report.restored,
        "conflicts": report.conflicts,
    });
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("manifest.jsonl"))
        .and_then(|mut f| writeln!(f, "{record}"));

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harmus-cp-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn restores_modified_created_and_deleted_files() {
        let root = root();
        let modified = root.join("modified.txt");
        std::fs::write(&modified, "original").unwrap();
        record(
            &root,
            "s1",
            &modified,
            "modified",
            "edit",
            Some("original"),
            Some("changed"),
            None,
        )
        .unwrap();
        std::fs::write(&modified, "changed").unwrap();

        let created = root.join("created.txt");
        record(
            &root,
            "s1",
            &created,
            "created",
            "write",
            None,
            Some("new"),
            None,
        )
        .unwrap();
        std::fs::write(&created, "new").unwrap();

        let deleted = root.join("deleted.txt");
        std::fs::write(&deleted, "keep me").unwrap();
        record(
            &root,
            "s1",
            &deleted,
            "deleted",
            "apply_patch",
            Some("keep me"),
            None,
            None,
        )
        .unwrap();
        std::fs::remove_file(&deleted).unwrap();

        let report = restore(&root, "s1", false).unwrap();
        assert_eq!(report.restored.len(), 3);
        assert_eq!(std::fs::read_to_string(&modified).unwrap(), "original");
        assert!(!created.exists());
        assert_eq!(std::fs::read_to_string(&deleted).unwrap(), "keep me");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn refuses_to_overwrite_newer_user_changes() {
        let root = root();
        let path = root.join("a.txt");
        std::fs::write(&path, "original").unwrap();
        record(
            &root,
            "s2",
            &path,
            "modified",
            "edit",
            Some("original"),
            Some("agent"),
            None,
        )
        .unwrap();
        std::fs::write(&path, "agent").unwrap();
        // The user edits after the agent.
        std::fs::write(&path, "user edit").unwrap();

        let report = restore(&root, "s2", false).unwrap();
        assert!(report.restored.is_empty());
        assert_eq!(report.conflicts.len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "user edit");

        let forced = restore(&root, "s2", true).unwrap();
        assert_eq!(forced.restored.len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn uses_first_original_across_repeated_changes() {
        let root = root();
        let path = root.join("a.txt");
        std::fs::write(&path, "v1").unwrap();
        record(
            &root,
            "s3",
            &path,
            "modified",
            "edit",
            Some("v1"),
            Some("v2"),
            None,
        )
        .unwrap();
        record(
            &root,
            "s3",
            &path,
            "modified",
            "edit",
            Some("v2"),
            Some("v3"),
            None,
        )
        .unwrap();
        std::fs::write(&path, "v3").unwrap();

        let report = restore(&root, "s3", false).unwrap();
        assert_eq!(report.restored.len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v1");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn lists_entries_and_latest_session() {
        let root = root();
        let path = root.join("a.txt");
        std::fs::write(&path, "x").unwrap();
        record(
            &root,
            "20260101-000000-abc",
            &path,
            "modified",
            "edit",
            Some("x"),
            Some("y"),
            Some("t1"),
        )
        .unwrap();
        let entries = list(&root, "20260101-000000-abc");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].task_id.as_deref(), Some("t1"));
        assert_eq!(
            latest_session(&root).as_deref(),
            Some("20260101-000000-abc")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
