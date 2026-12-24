//! Symbol lookup: definition and reference search across the workspace,
//! using per-language definition patterns. Regex-based, dependency-free,
//! and ignore-aware.

use regex::Regex;
use std::path::Path;
use std::sync::OnceLock;

/// A symbol match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolHit {
    pub path: String,
    pub line: u64,
    pub kind: &'static str,
    pub text: String,
}

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

struct Language {
    extensions: &'static [&'static str],
    definitions: &'static [&'static str],
}

const LANGUAGES: &[Language] = &[
    Language {
        extensions: &["rs"],
        definitions: &[
            r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?fn\s+(?P<name>[A-Za-z_]\w*)",
            r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum|trait|type|mod|union)\s+(?P<name>[A-Za-z_]\w*)",
            r"^\s*macro_rules!\s*(?P<name>[A-Za-z_]\w*)",
        ],
    },
    Language {
        extensions: &["ts", "tsx", "js", "jsx", "mjs", "cjs"],
        definitions: &[
            r"^\s*(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:async\s+)?function\s*\*?\s*(?P<name>[A-Za-z_$][\w$]*)",
            r"^\s*(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:class|interface|type|enum|namespace)\s+(?P<name>[A-Za-z_$][\w$]*)",
            r"^\s*(?:export\s+)?(?:const|let|var)\s+(?P<name>[A-Za-z_$][\w$]*)",
            r"^\s*(?:(?:public|private|protected|static|async|readonly|get|set)\s+)*(?P<name>[A-Za-z_$][\w$]*)\s*\(",
        ],
    },
    Language {
        extensions: &["py", "pyi"],
        definitions: &[
            r"^\s*(?:async\s+)?def\s+(?P<name>[A-Za-z_]\w*)",
            r"^\s*class\s+(?P<name>[A-Za-z_]\w*)",
        ],
    },
    Language {
        extensions: &["go"],
        definitions: &[
            r"^\s*func\s+(?:\([^)]*\)\s*)?(?P<name>[A-Za-z_]\w*)",
            r"^\s*type\s+(?P<name>[A-Za-z_]\w*)",
        ],
    },
    Language {
        extensions: &[
            "java", "kt", "kts", "cs", "swift", "scala", "c", "h", "cc", "cpp", "hpp", "m", "mm",
        ],
        definitions: &[
            r"^\s*(?:(?:public|private|protected|internal|static|final|abstract|sealed|data|open|override|inline|virtual|async|export|constexpr|extern)\s+)*(?:class|struct|interface|enum|record|type|trait|protocol)\s+(?P<name>[A-Za-z_]\w*)",
            r"^\s*(?:(?:public|private|protected|internal|static|final|abstract|open|override|inline|virtual|async)\s+)*[A-Za-z_][\w:<>,\[\]\*&?]*\s+(?P<name>[A-Za-z_]\w*)\s*\([^;]*$",
        ],
    },
    Language {
        extensions: &["rb"],
        definitions: &[r"^\s*(?:def|class|module)\s+(?P<name>[A-Za-z_]\w*[?!]?)"],
    },
    Language {
        extensions: &["php"],
        definitions: &[
            r"^\s*(?:public\s+|private\s+|protected\s+|static\s+)*function\s+(?P<name>[A-Za-z_]\w*)",
        ],
    },
];

/// Patterns compiled once per (language, pattern) pair.
fn compiled() -> &'static Vec<(usize, Vec<Regex>)> {
    static COMPILED: OnceLock<Vec<(usize, Vec<Regex>)>> = OnceLock::new();
    COMPILED.get_or_init(|| {
        LANGUAGES
            .iter()
            .enumerate()
            .map(|(i, lang)| {
                (
                    i,
                    lang.definitions
                        .iter()
                        .filter_map(|p| Regex::new(p).ok())
                        .collect(),
                )
            })
            .collect()
    })
}

fn language_for(path: &Path) -> Option<usize> {
    let ext = path.extension()?.to_str()?.to_lowercase();
    LANGUAGES
        .iter()
        .position(|l| l.extensions.contains(&ext.as_str()))
}

/// Definition names in one file, for the repository index.
pub fn definitions_in(path: &Path, text: &str) -> Vec<String> {
    let Some(lang_index) = language_for(path) else {
        return Vec::new();
    };
    let patterns: &[Regex] = compiled()
        .iter()
        .find(|(i, _)| *i == lang_index)
        .map(|(_, p)| p.as_slice())
        .unwrap_or(&[]);
    let mut out = Vec::new();
    for line in text.lines() {
        for pattern in patterns {
            if let Some(captures) = pattern.captures(line) {
                if let Some(name) = captures.name("name") {
                    let name = name.as_str().to_string();
                    if !KEYWORDS.contains(&name.as_str()) && !out.contains(&name) {
                        out.push(name);
                    }
                    break;
                }
            }
        }
    }
    out
}

const KEYWORDS: &[&str] = &[
    "if", "for", "while", "switch", "catch", "return", "function", "match", "loop", "with", "else",
    "new", "typeof", "await", "yield", "throw", "case", "do", "try",
];

/// Search `root` for `query` definitions (and references when requested).
pub fn search(root: &Path, query: &str, references: bool, max: usize) -> Vec<SymbolHit> {
    let mut hits = Vec::new();
    let query = query.trim();
    if query.is_empty() {
        return hits;
    }
    let reference_re = match Regex::new(&format!(r"\b{}\b", regex::escape(query))) {
        Ok(re) => re,
        Err(_) => return hits,
    };
    let files = crate::ignore::walk_files(root);
    for rel in files {
        if hits.len() >= max {
            break;
        }
        let Some(lang_index) = language_for(&rel) else {
            continue;
        };
        let abs = root.join(&rel);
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
        if text.contains('\0') {
            continue;
        }
        let patterns: &[Regex] = compiled()
            .iter()
            .find(|(i, _)| *i == lang_index)
            .map(|(_, p)| p.as_slice())
            .unwrap_or(&[]);
        let path = rel.to_string_lossy().to_string();
        for (index, line) in text.lines().enumerate() {
            if hits.len() >= max {
                break;
            }
            let mut is_definition = false;
            for pattern in patterns {
                if let Some(captures) = pattern.captures(line) {
                    if captures.name("name").map(|m| m.as_str()) == Some(query) {
                        is_definition = true;
                        break;
                    }
                }
            }
            if is_definition {
                hits.push(SymbolHit {
                    path: path.clone(),
                    line: index as u64 + 1,
                    kind: "definition",
                    text: line.trim().chars().take(200).collect(),
                });
                continue;
            }
            if references && reference_re.is_match(line) && !is_keyword_line(line, query) {
                hits.push(SymbolHit {
                    path: path.clone(),
                    line: index as u64 + 1,
                    kind: "reference",
                    text: line.trim().chars().take(200).collect(),
                });
            }
        }
    }
    hits
}

fn is_keyword_line(line: &str, query: &str) -> bool {
    KEYWORDS.contains(&query) && line.trim_start().starts_with(query)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("harmus-sym-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/lib.rs"),
            "pub struct Widget;\nimpl Widget {\n    pub fn render(&self) {}\n}\nfn helper() { render(); }\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/app.ts"),
            "export function render() {}\nclass Widget {}\nconst render = 1;\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn finds_definitions_across_languages() {
        let dir = project();
        let hits = search(&dir, "render", false, 100);
        assert!(hits
            .iter()
            .any(|h| h.path.ends_with("lib.rs") && h.kind == "definition"));
        assert!(hits
            .iter()
            .any(|h| h.path.ends_with("app.ts") && h.kind == "definition"));
        assert!(!hits.iter().any(|h| h.kind == "reference"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_references() {
        let dir = project();
        let hits = search(&dir, "render", true, 100);
        assert!(hits
            .iter()
            .any(|h| h.kind == "reference" && h.text.contains("helper")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn respects_ignore_rules() {
        let dir = project();
        std::fs::create_dir_all(dir.join("vendor")).unwrap();
        std::fs::write(dir.join("vendor/v.rs"), "pub fn render() {}\n").unwrap();
        std::fs::write(dir.join(".harmusignore"), "vendor/\n").unwrap();
        let hits = search(&dir, "render", true, 100);
        assert!(!hits.iter().any(|h| h.path.contains("vendor")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_query_returns_nothing() {
        let dir = project();
        assert!(search(&dir, "  ", true, 10).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
