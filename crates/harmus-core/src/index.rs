//! Incremental repository index.
//!
//! The index caches per-file facts (language, symbols, resolved local
//! imports) keyed by size and modification time, so a warm run only re-reads
//! files that changed. It answers the questions the agent actually asks —
//! what depends on this file, which tests cover it, where symbols are
//! defined, which modules exist — without loading the repository into the
//! model context.
//!
//! The index is stored at `.harmus/index/repo-index.json` and is derived
//! state: deleting it is always safe.

use crate::repo::Impact;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Index format version. Bumped when the cached shape changes.
pub const INDEX_VERSION: u32 = 1;

/// One indexed file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IndexedFile {
    pub path: String,
    pub language: String,
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub mtime: u64,
    /// Content hash, computed when the file was parsed.
    #[serde(default)]
    pub hash: String,
    #[serde(default)]
    pub symbols: Vec<String>,
    /// Resolved local imports (workspace-relative paths).
    #[serde(default)]
    pub imports: Vec<String>,
    #[serde(default)]
    pub is_test: bool,
}

/// A dependency edge between workspace files.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub struct IndexEdge {
    pub from: String,
    pub to: String,
}

/// The cached repository index.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RepoIndex {
    pub version: u32,
    pub root: String,
    pub files: BTreeMap<String, IndexedFile>,
    pub edges: Vec<IndexEdge>,
    pub built_at: String,
}

impl RepoIndex {
    /// Files that import `path` directly.
    pub fn importers(&self, path: &str) -> Vec<String> {
        self.edges
            .iter()
            .filter(|edge| edge.to == path)
            .map(|edge| edge.from.clone())
            .collect()
    }

    /// Files `path` imports directly.
    pub fn imports_of(&self, path: &str) -> Vec<String> {
        self.edges
            .iter()
            .filter(|edge| edge.from == path)
            .map(|edge| edge.to.clone())
            .collect()
    }

    pub fn symbols(&self, name: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for file in self.files.values() {
            if file.symbols.iter().any(|symbol| symbol == name) {
                out.push((file.path.clone(), name.to_string()));
            }
        }
        out
    }

    /// Test files that reach `path` through the import graph.
    pub fn tests_for(&self, path: &str, depth: usize) -> Vec<String> {
        let mut tests: BTreeSet<String> = BTreeSet::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<(String, usize)> = VecDeque::new();
        queue.push_back((path.to_string(), 0));
        while let Some((node, level)) = queue.pop_front() {
            if !seen.insert(node.clone()) || level > depth {
                continue;
            }
            for importer in self.importers(&node) {
                let is_test = self
                    .files
                    .get(&importer)
                    .map(|file| file.is_test)
                    .unwrap_or(false);
                if is_test {
                    tests.insert(importer.clone());
                }
                queue.push_back((importer, level + 1));
            }
        }
        tests.into_iter().collect()
    }

    /// Entry-point-looking files.
    pub fn entry_points(&self) -> Vec<String> {
        self.files
            .values()
            .filter(|file| is_entry_point(&file.path))
            .map(|file| file.path.clone())
            .take(50)
            .collect()
    }

    /// Top-level module summary: files and symbols per directory.
    pub fn modules(&self) -> BTreeMap<String, ModuleSummary> {
        let mut modules: BTreeMap<String, ModuleSummary> = BTreeMap::new();
        for file in self.files.values() {
            let module = file.path.split('/').next().unwrap_or("(root)").to_string();
            let entry = modules.entry(module).or_default();
            entry.files += 1;
            entry.symbols += file.symbols.len();
        }
        modules
    }
}

/// Files and symbol count for one module directory.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModuleSummary {
    pub files: usize,
    pub symbols: usize,
}

/// How the index was built.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexStats {
    pub files_total: usize,
    pub parsed: usize,
    pub reused: usize,
    pub removed: usize,
    pub duration_ms: u64,
    /// True when no previous index was available.
    pub cold: bool,
}

impl IndexStats {
    pub fn summary_line(&self) -> String {
        format!(
            "index: {} file(s), {} parsed, {} reused, {} removed ({} ms{})",
            self.files_total,
            self.parsed,
            self.reused,
            self.removed,
            self.duration_ms,
            if self.cold { ", cold" } else { ", incremental" }
        )
    }
}

/// Where the index is stored.
pub fn index_path(root: &Path) -> PathBuf {
    root.join(crate::AGENT_DIR)
        .join("index")
        .join("repo-index.json")
}

/// Load a saved index, if it matches this root and format version.
pub fn load(root: &Path) -> Option<RepoIndex> {
    let text = std::fs::read_to_string(index_path(root)).ok()?;
    let index: RepoIndex = serde_json::from_str(&text).ok()?;
    (index.version == INDEX_VERSION && index.root == root.to_string_lossy()).then_some(index)
}

/// Persist an index.
pub fn save(root: &Path, index: &RepoIndex) -> Result<(), String> {
    let path = index_path(root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let text = serde_json::to_string(index).map_err(|e| format!("index: {e}"))?;
    crate::util::write_atomic(&path, text.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Build the index, reusing unchanged files from `previous`.
pub fn build(
    root: &Path,
    previous: Option<&RepoIndex>,
    max_files: usize,
) -> (RepoIndex, IndexStats) {
    let started = Instant::now();
    let mut stats = IndexStats {
        cold: previous.is_none(),
        ..IndexStats::default()
    };
    let max_files = max_files.max(100);
    let mut files: BTreeMap<String, IndexedFile> = BTreeMap::new();

    for rel in crate::ignore::walk_files(root).into_iter().take(max_files) {
        if !crate::repo::is_source(&rel) {
            continue;
        }
        let abs = root.join(&rel);
        let Ok(meta) = abs.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
            continue;
        }
        let path = rel.to_string_lossy().replace('\\', "/");
        let size = meta.len();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let language = crate::repo::language_name(&rel).to_string();
        if let Some(cached) = previous.and_then(|index| index.files.get(&path)) {
            if cached.size == size && cached.mtime == mtime && cached.language == language {
                stats.reused += 1;
                files.insert(path, cached.clone());
                continue;
            }
        }
        let Ok(text) = std::fs::read_to_string(&abs) else {
            continue;
        };
        if text.contains('\0') {
            continue;
        }
        stats.parsed += 1;
        let mut imports: Vec<String> = crate::repo::imports_for(&rel, &text)
            .into_iter()
            .filter_map(|target| crate::repo::resolve_import(root, &rel, &target))
            .map(|resolved| resolved.to_string_lossy().replace('\\', "/"))
            .filter(|target| target != &path)
            .collect();
        imports.sort();
        imports.dedup();
        files.insert(
            path.clone(),
            IndexedFile {
                path,
                language,
                size,
                mtime,
                hash: crate::util::content_hash(&text),
                symbols: crate::symbols::definitions_in(&rel, &text),
                imports,
                is_test: crate::repo::is_test_file(&rel),
            },
        );
    }

    if let Some(previous) = previous {
        stats.removed = previous
            .files
            .keys()
            .filter(|path| !files.contains_key(*path))
            .count();
    }

    let mut edges: BTreeSet<IndexEdge> = BTreeSet::new();
    for file in files.values() {
        for target in &file.imports {
            if files.contains_key(target) {
                edges.insert(IndexEdge {
                    from: file.path.clone(),
                    to: target.clone(),
                });
            }
        }
    }
    stats.files_total = files.len();
    stats.duration_ms = started.elapsed().as_millis() as u64;
    let index = RepoIndex {
        version: INDEX_VERSION,
        root: root.to_string_lossy().to_string(),
        files,
        edges: edges.into_iter().collect(),
        built_at: crate::util::timestamp_iso(),
    };
    (index, stats)
}

/// Load the saved index when it is usable, otherwise build and save one.
/// `force` rebuilds every file.
pub fn refresh(root: &Path, force: bool, max_files: usize) -> (RepoIndex, IndexStats) {
    let previous = (!force).then(|| load(root)).flatten();
    let (index, stats) = build(root, previous.as_ref(), max_files);
    let _ = save(root, &index);
    (index, stats)
}

/// Reverse-dependency impact for changed files, using the index.
pub fn impact(index: &RepoIndex, changed: &[String], depth: usize) -> Impact {
    let depth = depth.clamp(1, 8);
    let mut dependents: BTreeSet<String> = BTreeSet::new();
    let mut tests: BTreeSet<String> = BTreeSet::new();
    for path in changed {
        let normalized = path.replace('\\', "/");
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<(String, usize)> = VecDeque::new();
        queue.push_back((normalized.clone(), 0));
        while let Some((node, level)) = queue.pop_front() {
            if !seen.insert(node.clone()) || level > depth {
                continue;
            }
            for importer in index.importers(&node) {
                if importer == normalized {
                    continue;
                }
                if index
                    .files
                    .get(&importer)
                    .map(|file| file.is_test)
                    .unwrap_or(false)
                {
                    tests.insert(importer.clone());
                } else {
                    dependents.insert(importer.clone());
                }
                queue.push_back((importer, level + 1));
            }
        }
    }
    Impact {
        changed: changed.to_vec(),
        dependents: dependents.into_iter().collect(),
        tests: tests.into_iter().collect(),
        depth,
    }
}

/// Where a symbol is defined and referenced. Definitions come from the index;
/// references need a bounded text scan.
pub fn symbol_report(index: &RepoIndex, root: &Path, symbol: &str, max: usize) -> String {
    let symbol = symbol.trim();
    if symbol.is_empty() {
        return "symbol: provide a name".into();
    }
    let definitions = index.symbols(symbol);
    let references = crate::symbols::search(root, symbol, true, max);
    let mut out = format!("Symbol `{symbol}`\n");
    if definitions.is_empty() {
        out.push_str("  definitions (indexed): none\n");
    } else {
        out.push_str("  definitions (indexed):\n");
        for (path, _) in definitions.iter().take(max) {
            out.push_str(&format!("    {path}\n"));
        }
    }
    if references.is_empty() {
        out.push_str("  references: none found\n");
    } else {
        out.push_str(&format!(
            "  references ({} shown):\n",
            references.len().min(max)
        ));
        for hit in references.iter().take(max) {
            out.push_str(&format!(
                "    {}:{} [{}] {}\n",
                hit.path,
                hit.line,
                hit.kind,
                crate::util::truncate_str(hit.text.trim(), 120)
            ));
        }
    }
    out
}

fn is_entry_point(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    matches!(
        file,
        "main.rs"
            | "lib.rs"
            | "main.go"
            | "main.py"
            | "__main__.py"
            | "app.py"
            | "index.ts"
            | "index.js"
            | "main.ts"
            | "main.js"
            | "bin.ts"
            | "cli.ts"
            | "mod.rs"
    ) || path.starts_with("bin/")
        || path.starts_with("src/bin/")
        || path.contains("/bin/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harmus-index-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "mod util;\npub fn run() {}\n").unwrap();
        std::fs::write(dir.join("src/util.rs"), "pub fn helper() {}\n").unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        dir
    }

    #[test]
    fn indexes_files_symbols_and_edges() {
        let root = root();
        let (index, stats) = build(&root, None, 1000);
        assert!(stats.cold);
        assert!(stats.parsed >= 3, "{stats:?}");
        assert!(index.files.contains_key("src/lib.rs"));
        assert!(index.files["src/lib.rs"]
            .symbols
            .contains(&"run".to_string()));
        assert!(index
            .edges
            .iter()
            .any(|edge| edge.from == "src/lib.rs" && edge.to == "src/util.rs"));
        assert!(index.entry_points().contains(&"src/main.rs".to_string()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn warm_runs_reuse_unchanged_files() {
        let root = root();
        let (first, _) = build(&root, None, 1000);
        let (second, stats) = build(&root, Some(&first), 1000);
        assert_eq!(stats.parsed, 0, "{stats:?}");
        assert!(stats.reused >= 3, "{stats:?}");
        assert!(!stats.cold);
        assert_eq!(first.files, second.files);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn changed_files_are_reparsed() {
        let root = root();
        let (first, _) = build(&root, None, 1000);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(
            root.join("src/util.rs"),
            "pub fn helper() {}\npub fn added() {}\n",
        )
        .unwrap();
        let (second, stats) = build(&root, Some(&first), 1000);
        assert!(stats.parsed >= 1, "{stats:?}");
        assert!(second.files["src/util.rs"]
            .symbols
            .contains(&"added".to_string()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn impact_finds_dependents_and_tests() {
        let root = root();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(
            root.join("tests/util_test.rs"),
            "use crate::util;\nfn t() { util::helper(); }\n",
        )
        .unwrap();
        let (index, _) = build(&root, None, 1000);
        let impact = impact(&index, &["src/util.rs".into()], 3);
        assert!(impact.dependents.contains(&"src/lib.rs".to_string()));
        assert!(
            impact.tests.iter().any(|path| path.contains("util_test")),
            "{impact:?}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn refresh_saves_and_reloads() {
        let root = root();
        let (first, _) = refresh(&root, true, 1000);
        let loaded = load(&root).unwrap();
        assert_eq!(first.files.len(), loaded.files.len());
        let (_, stats) = refresh(&root, false, 1000);
        assert_eq!(stats.parsed, 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn symbol_report_uses_the_index_and_a_scan() {
        let root = root();
        let (index, _) = build(&root, None, 1000);
        let report = symbol_report(&index, &root, "helper", 20);
        assert!(report.contains("src/util.rs"), "{report}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn modules_group_by_top_level_directory() {
        let root = root();
        let (index, _) = build(&root, None, 1000);
        let modules = index.modules();
        assert_eq!(modules.get("src").map(|m| m.files), Some(3));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
