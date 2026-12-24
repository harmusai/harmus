//! Repository intelligence: structure, languages, frameworks, build systems,
//! dependencies, entry points, tests, and a lightweight import dependency
//! graph used for impact analysis.
//!
//! Everything here is read-only and bounded. The graph is intentionally
//! approximate: it resolves local imports and modules, and ignores external
//! packages. That is enough to answer "what may break if I change this file"
//! without pretending to be a full language server.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MAX_SCAN_FILES: usize = 50_000;
const MAX_GRAPH_FILES: usize = 5_000;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// File counts and bytes per language.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LanguageStat {
    pub name: String,
    pub files: usize,
    pub bytes: u64,
}

/// A detected repository.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RepoOverview {
    pub root: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub languages: Vec<LanguageStat>,
    pub frameworks: Vec<String>,
    pub build_systems: Vec<String>,
    pub package_managers: Vec<String>,
    pub entry_points: Vec<String>,
    pub test_roots: Vec<String>,
    pub config_files: Vec<String>,
    pub dependencies: Vec<String>,
}

impl RepoOverview {
    /// A short description suitable for the system prompt.
    pub fn summary_line(&self) -> String {
        let languages = self
            .languages
            .iter()
            .take(4)
            .map(|l| l.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let mut parts = Vec::new();
        if !languages.is_empty() {
            parts.push(format!("languages: {languages}"));
        }
        if !self.build_systems.is_empty() {
            parts.push(format!("build: {}", self.build_systems.join(", ")));
        }
        if !self.frameworks.is_empty() {
            parts.push(format!("frameworks: {}", self.frameworks.join(", ")));
        }
        if !self.test_roots.is_empty() {
            parts.push(format!("tests: {}", self.test_roots.join(", ")));
        }
        if parts.is_empty() {
            "no project metadata detected".to_string()
        } else {
            parts.join(" · ")
        }
    }
}

/// Detect languages, tooling, dependencies, and entry points.
pub fn overview(root: &Path) -> RepoOverview {
    let files = crate::ignore::walk_files(root);
    let mut languages: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    let mut total_bytes = 0u64;
    let mut source_files: Vec<PathBuf> = Vec::new();
    for rel in files.iter().take(MAX_SCAN_FILES) {
        let abs = root.join(rel);
        let Ok(meta) = abs.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        total_bytes += meta.len();
        let language = language_name(rel);
        if language != "other" {
            let entry = languages.entry(language.to_string()).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += meta.len();
            source_files.push(rel.clone());
        }
    }
    let mut languages: Vec<LanguageStat> = languages
        .into_iter()
        .map(|(name, (files, bytes))| LanguageStat { name, files, bytes })
        .collect();
    languages.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));

    let dependencies = detect_dependencies(root, &files);
    let frameworks = detect_frameworks(&dependencies);
    let build_systems = detect_build_systems(root);
    let package_managers = detect_package_managers(root);
    let entry_points = detect_entry_points(root, &files);
    let test_roots = detect_test_roots(root, &source_files);
    let config_files = detect_config_files(root);

    RepoOverview {
        root: root.to_string_lossy().to_string(),
        file_count: files.len(),
        total_bytes,
        languages,
        frameworks,
        build_systems,
        package_managers,
        entry_points,
        test_roots,
        config_files,
        dependencies,
    }
}

/// Map a path to a language name.
pub fn language_name(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_lowercase();
    match ext.as_str() {
        "rs" => "rust",
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "py" | "pyi" => "python",
        "go" => "go",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "cs" => "csharp",
        "swift" => "swift",
        "rb" => "ruby",
        "php" => "php",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "m" | "mm" => "objective-c",
        "scala" => "scala",
        "sh" | "bash" | "zsh" | "fish" => "shell",
        "html" | "htm" => "html",
        "css" | "scss" | "sass" | "less" => "css",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" | "mdx" => "markdown",
        "sql" => "sql",
        _ => "other",
    }
}

pub(crate) fn is_source(path: &Path) -> bool {
    matches!(
        language_name(path),
        "rust"
            | "typescript"
            | "javascript"
            | "python"
            | "go"
            | "java"
            | "kotlin"
            | "csharp"
            | "swift"
            | "ruby"
            | "php"
            | "c"
            | "cpp"
            | "scala"
    )
}

fn read_manifest(root: &Path, name: &str) -> String {
    std::fs::read_to_string(root.join(name)).unwrap_or_default()
}

fn detect_dependencies(root: &Path, files: &[PathBuf]) -> Vec<String> {
    let mut deps = BTreeSet::new();
    parse_cargo_dependencies(&read_manifest(root, "Cargo.toml"), &mut deps);
    parse_package_dependencies(&read_manifest(root, "package.json"), &mut deps);
    parse_requirements(&read_manifest(root, "requirements.txt"), &mut deps);
    parse_pyproject(&read_manifest(root, "pyproject.toml"), &mut deps);
    parse_go_mod(&read_manifest(root, "go.mod"), &mut deps);

    let mut manifests = 0usize;
    for rel in files {
        if manifests >= 100 {
            break;
        }
        let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if !matches!(name, "Cargo.toml" | "package.json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(root.join(rel)) else {
            continue;
        };
        manifests += 1;
        if name == "Cargo.toml" {
            parse_cargo_dependencies(&text, &mut deps);
        } else {
            parse_package_dependencies(&text, &mut deps);
        }
    }
    deps.into_iter().collect()
}

fn parse_cargo_dependencies(text: &str, out: &mut BTreeSet<String>) {
    let mut section = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed.trim_matches(&['[', ']'][..]).to_string();
            continue;
        }
        if !section.contains("dependencies") {
            continue;
        }
        if let Some((name, _)) = trimmed.split_once('=') {
            let name = name.trim();
            if !name.is_empty() && !name.starts_with('#') {
                out.insert(name.to_string());
            }
        }
    }
}

fn parse_package_dependencies(text: &str, out: &mut BTreeSet<String>) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    for key in ["dependencies", "devDependencies", "peerDependencies"] {
        if let Some(map) = value.get(key).and_then(serde_json::Value::as_object) {
            for name in map.keys() {
                out.insert(name.clone());
            }
        }
    }
}

fn parse_requirements(text: &str, out: &mut BTreeSet<String>) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('-') {
            continue;
        }
        let name = line
            .split(|c: char| {
                c == '='
                    || c == '<'
                    || c == '>'
                    || c == '!'
                    || c == '~'
                    || c == '['
                    || c == ';'
                    || c.is_whitespace()
            })
            .next()
            .unwrap_or_default()
            .trim();
        if !name.is_empty() {
            out.insert(name.to_string());
        }
    }
}

fn parse_pyproject(text: &str, out: &mut BTreeSet<String>) {
    let mut in_deps = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_deps = trimmed.contains("dependencies");
            continue;
        }
        if !in_deps {
            continue;
        }
        let quoted = trimmed
            .trim_start_matches('"')
            .trim_end_matches(',')
            .trim_end_matches('"');
        if quoted.is_empty() || quoted.starts_with('#') || quoted.starts_with(']') {
            continue;
        }
        let name = quoted
            .split(|c: char| {
                c == '='
                    || c == '<'
                    || c == '>'
                    || c == '!'
                    || c == '~'
                    || c == '['
                    || c == ';'
                    || c.is_whitespace()
            })
            .next()
            .unwrap_or_default()
            .trim();
        if !name.is_empty() {
            out.insert(name.to_string());
        }
    }
}

fn parse_go_mod(text: &str, out: &mut BTreeSet<String>) {
    let mut in_require = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("require (") {
            in_require = true;
            continue;
        }
        if in_require && trimmed == ")" {
            in_require = false;
            continue;
        }
        let candidate = if in_require {
            Some(trimmed)
        } else {
            trimmed.strip_prefix("require ")
        };
        if let Some(candidate) = candidate {
            if let Some(name) = candidate.split_whitespace().next() {
                if !name.is_empty() && !name.starts_with("//") {
                    out.insert(name.to_string());
                }
            }
        }
    }
}

fn detect_frameworks(deps: &[String]) -> Vec<String> {
    const FRAMEWORKS: &[(&str, &str)] = &[
        ("react", "React"),
        ("react-dom", "React"),
        ("next", "Next.js"),
        ("nuxt", "Nuxt"),
        ("vue", "Vue"),
        ("svelte", "Svelte"),
        ("@angular/core", "Angular"),
        ("express", "Express"),
        ("fastify", "Fastify"),
        ("@nestjs/core", "NestJS"),
        ("electron", "Electron"),
        ("react-native", "React Native"),
        ("tailwindcss", "Tailwind CSS"),
        ("vitest", "Vitest"),
        ("jest", "Jest"),
        ("bun-types", "Bun"),
        ("axum", "Axum"),
        ("actix-web", "Actix Web"),
        ("rocket", "Rocket"),
        ("tokio", "Tokio"),
        ("tauri", "Tauri"),
        ("clap", "Clap"),
        ("serde", "Serde"),
        ("django", "Django"),
        ("flask", "Flask"),
        ("fastapi", "FastAPI"),
        ("pytest", "pytest"),
        ("numpy", "NumPy"),
        ("pandas", "pandas"),
        ("github.com/gin-gonic/gin", "Gin"),
        ("github.com/labstack/echo", "Echo"),
        ("github.com/gofiber/fiber", "Fiber"),
        ("github.com/spf13/cobra", "Cobra"),
    ];
    let lower: BTreeSet<String> = deps.iter().map(|d| d.to_lowercase()).collect();
    let mut out = BTreeSet::new();
    for (needle, name) in FRAMEWORKS {
        if lower.contains(&needle.to_lowercase()) {
            out.insert(name.to_string());
        }
    }
    out.into_iter().collect()
}

fn detect_build_systems(root: &Path) -> Vec<String> {
    let candidates = [
        ("Cargo.toml", "cargo"),
        ("package.json", "node"),
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
        ("go.mod", "go"),
        ("pyproject.toml", "python"),
        ("setup.py", "python"),
        ("requirements.txt", "pip"),
        ("Makefile", "make"),
        ("CMakeLists.txt", "cmake"),
        ("build.gradle", "gradle"),
        ("build.gradle.kts", "gradle"),
        ("pom.xml", "maven"),
        ("build.zig", "zig"),
        ("Package.swift", "swiftpm"),
    ];
    let mut out = BTreeSet::new();
    for (file, name) in candidates {
        if root.join(file).is_file() {
            out.insert(name.to_string());
        }
    }
    out.into_iter().collect()
}

fn detect_package_managers(root: &Path) -> Vec<String> {
    let candidates = [
        ("Cargo.lock", "cargo"),
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
        ("package-lock.json", "npm"),
        ("pnpm-lock.yaml", "pnpm"),
        ("yarn.lock", "yarn"),
        ("go.sum", "go modules"),
        ("poetry.lock", "poetry"),
        ("uv.lock", "uv"),
        ("Pipfile.lock", "pipenv"),
        ("Gemfile.lock", "bundler"),
    ];
    let mut out = BTreeSet::new();
    for (file, name) in candidates {
        if root.join(file).is_file() {
            out.insert(name.to_string());
        }
    }
    out.into_iter().collect()
}

fn detect_entry_points(root: &Path, files: &[PathBuf]) -> Vec<String> {
    let mut out = BTreeSet::new();
    let candidates = [
        "src/main.rs",
        "src/lib.rs",
        "main.rs",
        "src/index.ts",
        "src/index.tsx",
        "src/index.js",
        "index.ts",
        "index.js",
        "main.py",
        "app.py",
        "__main__.py",
        "manage.py",
        "main.go",
        "cmd/main.go",
    ];
    for candidate in candidates {
        if root.join(candidate).is_file() {
            out.insert(candidate.to_string());
        }
    }
    if let Ok(text) = std::fs::read_to_string(root.join("package.json")) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(main) = value.get("main").and_then(serde_json::Value::as_str) {
                if root.join(main).is_file() {
                    out.insert(main.to_string());
                }
            }
            if let Some(bin) = value.get("bin") {
                match bin {
                    serde_json::Value::String(path) => {
                        if root.join(path).is_file() {
                            out.insert(path.clone());
                        }
                    }
                    serde_json::Value::Object(map) => {
                        for path in map.values().filter_map(serde_json::Value::as_str) {
                            if root.join(path).is_file() {
                                out.insert(path.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    // Nested workspace crates and packages.
    for rel in files {
        let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let parent = rel.parent().and_then(|p| p.to_str()).unwrap_or_default();
        let nested = parent.contains("src/") || parent.ends_with("src");
        if nested
            && matches!(
                name,
                "main.rs"
                    | "lib.rs"
                    | "index.ts"
                    | "index.tsx"
                    | "index.js"
                    | "bin.ts"
                    | "main.py"
                    | "app.py"
                    | "main.go"
            )
            && !is_test_file(rel)
        {
            out.insert(rel.to_string_lossy().to_string());
        }
    }

    // Go commands under cmd/*/main.go.
    let cmd = root.join("cmd");
    if let Ok(entries) = std::fs::read_dir(&cmd) {
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            if rel.join("main.go").is_file() {
                out.insert(rel.join("main.go").to_string_lossy().to_string());
            }
        }
    }
    out.into_iter().take(30).collect()
}

fn detect_test_roots(root: &Path, source_files: &[PathBuf]) -> Vec<String> {
    let mut out = BTreeSet::new();
    for dir in ["tests", "test", "__tests__", "spec", "src/test"] {
        if root.join(dir).is_dir() {
            out.insert(dir.to_string());
        }
    }
    for file in source_files {
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if is_test_file(Path::new(name)) {
            if let Some(parent) = file.parent() {
                let parent = parent.to_string_lossy();
                if !parent.is_empty() {
                    out.insert(parent.to_string());
                }
            }
        }
    }
    out.into_iter().collect()
}

fn detect_config_files(root: &Path) -> Vec<String> {
    let candidates = [
        "harmus.md",
        "AGENTS.md",
        ".harmus/settings.json",
        ".harmusignore",
        "Cargo.toml",
        "package.json",
        "tsconfig.json",
        "pyproject.toml",
        "requirements.txt",
        "go.mod",
        "Makefile",
        "CMakeLists.txt",
        "Dockerfile",
        "rust-toolchain.toml",
        "bunfig.toml",
        ".github/workflows",
    ];
    let mut out = BTreeSet::new();
    for candidate in candidates {
        if root.join(candidate).exists() {
            out.insert(candidate.to_string());
        }
    }
    out.into_iter().collect()
}

/// Whether a file name looks like a test file.
pub fn is_test_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let lower = name.to_lowercase();
    if lower.ends_with("_test.rs")
        || lower.ends_with("_tests.rs")
        || lower.starts_with("test_")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".test.tsx")
        || lower.ends_with(".test.js")
        || lower.ends_with(".spec.ts")
        || lower.ends_with(".spec.js")
        || lower.ends_with("_test.py")
        || lower.ends_with("_test.go")
    {
        return true;
    }
    path.components().any(|c| {
        let part = c.as_os_str().to_string_lossy().to_lowercase();
        part == "tests" || part == "test" || part == "__tests__" || part == "spec"
    })
}

/// One directed import edge between local files.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DepEdge {
    pub from: String,
    pub to: String,
}

/// The local import graph.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DepGraph {
    pub nodes: Vec<String>,
    pub edges: Vec<DepEdge>,
}

/// What a set of changes may affect.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Impact {
    pub changed: Vec<String>,
    pub dependents: Vec<String>,
    pub tests: Vec<String>,
    pub depth: usize,
}

impl Impact {
    pub fn render(&self) -> String {
        let mut out = format!("Impact for {} changed file(s)\n", self.changed.len());
        for path in &self.changed {
            out.push_str(&format!("  changed: {path}\n"));
        }
        if self.dependents.is_empty() {
            out.push_str("  dependents: none found\n");
        } else {
            out.push_str(&format!("  dependents (depth {}):\n", self.depth));
            for path in self.dependents.iter().take(60) {
                out.push_str(&format!("    {path}\n"));
            }
        }
        if self.tests.is_empty() {
            out.push_str("  relevant tests: none identified\n");
        } else {
            out.push_str("  relevant tests:\n");
            for path in self.tests.iter().take(40) {
                out.push_str(&format!("    {path}\n"));
            }
        }
        out
    }
}

/// Build the local import graph, bounded to a reasonable number of files.
pub fn dependency_graph(root: &Path) -> DepGraph {
    let files: Vec<PathBuf> = crate::ignore::walk_files(root)
        .into_iter()
        .filter(|p| is_source(p))
        .take(MAX_GRAPH_FILES)
        .collect();
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut seen = HashSet::new();
    for rel in &files {
        let node = rel.to_string_lossy().replace('\\', "/");
        nodes.push(node.clone());
        let abs = root.join(rel);
        if abs
            .metadata()
            .map(|m| m.len() > MAX_FILE_BYTES)
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&abs) else {
            continue;
        };
        for target in imports_for(rel, &text) {
            let Some(resolved) = resolve_import(root, rel, &target) else {
                continue;
            };
            let to = resolved.to_string_lossy().replace('\\', "/");
            if to == node {
                continue;
            }
            if seen.insert((node.clone(), to.clone())) {
                edges.push(DepEdge {
                    from: node.clone(),
                    to,
                });
            }
        }
    }
    DepGraph { nodes, edges }
}

pub(crate) fn imports_for(path: &Path, text: &str) -> Vec<String> {
    match language_name(path) {
        "rust" => rust_imports(path, text),
        "typescript" | "javascript" => js_imports(text),
        "python" => python_imports(text),
        "go" => go_imports(text),
        _ => Vec::new(),
    }
}

fn rust_imports(path: &Path, text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("mod ") {
            let name = rest.trim_end_matches(';').trim();
            if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                out.push(format!("mod:{name}"));
            }
        }
        if let Some(rest) = trimmed.strip_prefix("use ") {
            let path = rest.split(';').next().unwrap_or(rest).trim();
            if path.starts_with("crate::")
                || path.starts_with("super::")
                || path.starts_with("self::")
            {
                out.push(format!("use:{path}"));
            }
        }
    }
    let _ = path;
    out
}

fn js_imports(text: &str) -> Vec<String> {
    static FROM: OnceLock<Regex> = OnceLock::new();
    static REQUIRE: OnceLock<Regex> = OnceLock::new();
    let from = FROM.get_or_init(|| {
        Regex::new(r#"(?:from|import)\s*\(?\s*["']([^"']+)["']"#).expect("valid regex")
    });
    let require = REQUIRE
        .get_or_init(|| Regex::new(r#"require\s*\(\s*["']([^"']+)["']"#).expect("valid regex"));
    let mut out = Vec::new();
    for caps in from.captures_iter(text) {
        out.push(caps[1].to_string());
    }
    for caps in require.captures_iter(text) {
        out.push(caps[1].to_string());
    }
    out
}

fn python_imports(text: &str) -> Vec<String> {
    static FROM: OnceLock<Regex> = OnceLock::new();
    static IMPORT: OnceLock<Regex> = OnceLock::new();
    let from =
        FROM.get_or_init(|| Regex::new(r"^\s*from\s+(\.*[\w.]*)\s+import").expect("valid regex"));
    let import = IMPORT.get_or_init(|| Regex::new(r"^\s*import\s+([\w.]+)").expect("valid regex"));
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(caps) = from.captures(line) {
            out.push(format!("py:{}", &caps[1]));
        } else if let Some(caps) = import.captures(line) {
            out.push(format!("py:{}", &caps[1]));
        }
    }
    out
}

fn go_imports(text: &str) -> Vec<String> {
    static QUOTED: OnceLock<Regex> = OnceLock::new();
    let quoted = QUOTED.get_or_init(|| Regex::new(r#""([A-Za-z0-9_./-]+)""#).expect("valid regex"));
    let mut out = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "import (" {
            in_block = true;
            continue;
        }
        if in_block && trimmed == ")" {
            in_block = false;
            continue;
        }
        let candidate = if in_block {
            Some(trimmed)
        } else {
            trimmed.strip_prefix("import ")
        };
        if let Some(candidate) = candidate {
            if let Some(caps) = quoted.captures(candidate) {
                out.push(format!("go:{}", &caps[1]));
            }
        }
    }
    out
}

pub(crate) fn resolve_import(root: &Path, from: &Path, target: &str) -> Option<PathBuf> {
    let from_dir = from.parent().unwrap_or(Path::new(""));
    let candidates: Vec<PathBuf> = if let Some(name) = target.strip_prefix("mod:") {
        vec![
            from_dir.join(format!("{name}.rs")),
            from_dir.join(name).join("mod.rs"),
        ]
    } else if let Some(path) = target.strip_prefix("use:") {
        let mut parts = path.split("::").collect::<Vec<_>>();
        while parts
            .first()
            .is_some_and(|p| matches!(*p, "crate" | "super" | "self"))
        {
            parts.remove(0);
        }
        if parts.is_empty() {
            return None;
        }
        let mut base = PathBuf::from("src");
        for part in &parts[..parts.len() - 1] {
            base.push(part);
        }
        let last = parts[parts.len() - 1];
        let mut out = vec![
            base.join(format!("{last}.rs")),
            base.join(last).join("mod.rs"),
            base.join(format!("{last}.ts")),
        ];
        // `use crate::foo::Bar` may refer to an item in foo.rs.
        if parts.len() >= 2 {
            let module = &parts[..parts.len() - 1];
            let mut mod_path = PathBuf::from("src");
            for part in module {
                mod_path.push(part);
            }
            out.push(mod_path.with_extension("rs"));
        }
        out
    } else if let Some(module) = target.strip_prefix("py:") {
        let mut base = from_dir.to_path_buf();
        let mut module = module;
        while let Some(rest) = module.strip_prefix('.') {
            base.pop();
            module = rest;
        }
        if module.is_empty() {
            return None;
        }
        let path = module.replace('.', "/");
        vec![
            base.join(format!("{path}.py")),
            base.join(&path).join("__init__.py"),
        ]
    } else if let Some(module) = target.strip_prefix("go:") {
        let go_mod = std::fs::read_to_string(root.join("go.mod")).unwrap_or_default();
        let prefix = go_mod
            .lines()
            .find_map(|l| l.trim().strip_prefix("module "))
            .map(str::trim)
            .unwrap_or_default();
        if !prefix.is_empty() {
            if let Some(rest) = module.strip_prefix(prefix) {
                let rest = rest.trim_start_matches('/');
                if rest.is_empty() {
                    return None;
                }
                return Some(PathBuf::from(rest).join("main.go"));
            }
        }
        return None;
    } else if target.starts_with('.') {
        let joined = crate::security::normalize(&from_dir.join(target));
        let mut out = vec![joined.clone()];
        for ext in ["ts", "tsx", "js", "jsx", "mjs", "cjs"] {
            out.push(joined.with_extension(ext));
        }
        for ext in ["ts", "tsx", "js", "jsx"] {
            out.push(joined.join(format!("index.{ext}")));
        }
        out
    } else if target.starts_with("@/") {
        let joined = PathBuf::from("src").join(target.trim_start_matches("@/"));
        let mut out = vec![joined.clone()];
        for ext in ["ts", "tsx", "js", "jsx"] {
            out.push(joined.with_extension(ext));
        }
        out
    } else {
        return None;
    };

    candidates
        .into_iter()
        .find(|candidate| root.join(candidate).is_file())
}

/// Reverse-dependency and relevant-test analysis for changed files.
pub fn impact(root: &Path, changed: &[String], depth: usize) -> Impact {
    let graph = dependency_graph(root);
    let normalize = |p: &str| -> String {
        let path = Path::new(p);
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        };
        abs.strip_prefix(root)
            .unwrap_or(&abs)
            .to_string_lossy()
            .replace('\\', "/")
    };
    let changed_set: HashSet<String> = changed.iter().map(|p| normalize(p)).collect();
    let mut reverse: HashMap<String, Vec<String>> = HashMap::new();
    for edge in &graph.edges {
        reverse
            .entry(edge.to.clone())
            .or_default()
            .push(edge.from.clone());
    }
    let mut dependents = BTreeSet::new();
    let mut frontier: VecDeque<(String, usize)> =
        changed_set.iter().map(|p| (p.clone(), 0usize)).collect();
    let mut visited = changed_set.clone();
    while let Some((node, level)) = frontier.pop_front() {
        if level >= depth {
            continue;
        }
        for parent in reverse.get(&node).cloned().unwrap_or_default() {
            if visited.insert(parent.clone()) {
                dependents.insert(parent.clone());
                frontier.push_back((parent, level + 1));
            }
        }
    }

    let mut tests = BTreeSet::new();
    let all_test_files: Vec<String> = graph
        .nodes
        .iter()
        .filter(|n| is_test_file(Path::new(n)))
        .cloned()
        .collect();
    for test in &all_test_files {
        if dependents.contains(test) || changed_set.contains(test) {
            tests.insert(test.clone());
        }
    }
    // Name-based fallback: foo.rs -> foo_test.rs, foo.test.ts, test_foo.py.
    for changed_path in &changed_set {
        let stem = Path::new(changed_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_lowercase();
        if stem.is_empty() {
            continue;
        }
        for test in &all_test_files {
            let test_stem = Path::new(test)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_lowercase();
            if test_stem.contains(&stem) || stem.contains(&test_stem) {
                tests.insert(test.clone());
            }
        }
    }

    Impact {
        changed: changed_set.into_iter().collect(),
        dependents: dependents.into_iter().collect(),
        tests: tests.into_iter().collect(),
        depth,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harmus-repo-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\n\n[dependencies]\nserde = \"1\"\naxum = \"0.7\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("package.json"),
            "{\"dependencies\":{\"react\":\"18\"},\"devDependencies\":{\"vitest\":\"1\"}}",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("crates/core")).unwrap();
        std::fs::write(
            dir.join("crates/core/Cargo.toml"),
            "[package]\nname = \"core\"\n\n[dependencies]\ntokio = \"1\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("crates/core/src")).unwrap();
        std::fs::write(dir.join("crates/core/src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            dir.join("src/main.rs"),
            "mod lib_mod;\nuse crate::lib_mod::run;\nfn main(){ run(); }\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/lib_mod.rs"), "pub fn run() {}\n").unwrap();
        std::fs::write(dir.join("src/util.ts"), "export function helper() {}\n").unwrap();
        std::fs::write(
            dir.join("src/app.ts"),
            "import { helper } from \"./util\";\nexport function start(){ helper(); }\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("tests/app.test.ts"),
            "import { start } from \"../src/app\";\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn detects_languages_frameworks_and_tooling() {
        let dir = project();
        let ov = overview(&dir);
        assert!(ov.languages.iter().any(|l| l.name == "rust"));
        assert!(ov.languages.iter().any(|l| l.name == "typescript"));
        assert!(ov.frameworks.contains(&"Axum".to_string()));
        assert!(ov.frameworks.contains(&"React".to_string()));
        assert!(ov.build_systems.contains(&"cargo".to_string()));
        assert!(ov.entry_points.contains(&"src/main.rs".to_string()));
        assert!(ov
            .entry_points
            .contains(&"crates/core/src/main.rs".to_string()));
        assert!(ov.test_roots.contains(&"tests".to_string()));
        assert!(ov.dependencies.contains(&"serde".to_string()));
        assert!(ov.dependencies.contains(&"tokio".to_string()));
        assert!(ov.summary_line().contains("rust"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn builds_dependency_graph_and_impact() {
        let dir = project();
        let graph = dependency_graph(&dir);
        assert!(graph
            .edges
            .iter()
            .any(|e| e.from == "src/main.rs" && e.to == "src/lib_mod.rs"));
        assert!(graph
            .edges
            .iter()
            .any(|e| e.from == "src/app.ts" && e.to == "src/util.ts"));

        let first = impact(&dir, &["src/util.ts".into()], 2);
        assert!(first.dependents.contains(&"src/app.ts".to_string()));
        assert!(first.tests.contains(&"tests/app.test.ts".to_string()));
        assert!(first.render().contains("src/app.ts"));

        let second = impact(&dir, &["src/lib_mod.rs".into()], 2);
        assert!(second.dependents.contains(&"src/main.rs".to_string()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn identifies_test_files() {
        assert!(is_test_file(Path::new("tests/a.rs")));
        assert!(is_test_file(Path::new("src/a_test.rs")));
        assert!(is_test_file(Path::new("src/a.test.ts")));
        assert!(is_test_file(Path::new("pkg/test_a.py")));
        assert!(!is_test_file(Path::new("src/a.rs")));
    }
}
