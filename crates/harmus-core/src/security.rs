//! Security helpers: workspace containment, destructive-command detection,
//! secret redaction, and the approval policy for shell commands.

use crate::config::Config;
use regex::Regex;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// Why a shell command needs explicit user approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalReason {
    /// `confirmBash` is enabled: every command needs approval.
    ConfirmBash,
    /// The command matched a destructive pattern.
    Destructive,
    /// The command changes shared state (commit, push, merge, tag).
    SideEffect,
}

impl ApprovalReason {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalReason::ConfirmBash => "confirmBash",
            ApprovalReason::Destructive => "destructive",
            ApprovalReason::SideEffect => "side_effect",
        }
    }
}

/// A command the user must approve before it runs.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub command: String,
    pub reason: ApprovalReason,
    /// Human-readable explanation (the matched pattern for destructive commands).
    pub detail: String,
}

/// Decide whether a bash command needs approval under the current policy.
///
/// Destructive commands always need approval unless the user explicitly
/// allowed them (`security.allowDestructive`). With `confirmBash`, every
/// command needs approval.
pub fn bash_approval(config: &Config, command: &str) -> Option<ApprovalRequest> {
    if let Some(reason) = destructive_reason(command) {
        if !config.allow_destructive {
            return Some(ApprovalRequest {
                command: command.to_string(),
                reason: ApprovalReason::Destructive,
                detail: reason.to_string(),
            });
        }
    }
    if let Some(reason) = side_effect_reason(command) {
        return Some(ApprovalRequest {
            command: command.to_string(),
            reason: ApprovalReason::SideEffect,
            detail: reason.to_string(),
        });
    }
    if config.confirm_bash {
        return Some(ApprovalRequest {
            command: command.to_string(),
            reason: ApprovalReason::ConfirmBash,
            detail: "confirmBash is enabled".to_string(),
        });
    }
    None
}

/// The reason a command is considered destructive, if it is.
pub fn destructive_reason(command: &str) -> Option<&'static str> {
    let lower = command.to_lowercase();
    let compact = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    if (compact.contains("curl ") || compact.contains("wget "))
        && (compact.contains("| sh") || compact.contains("| bash"))
    {
        return Some("pipes a download into a shell");
    }
    for (pattern, reason) in DESTRUCTIVE_PATTERNS {
        if compact.contains(pattern) {
            return Some(reason);
        }
    }
    None
}

/// Commands that change shared or repository state. They are never run
/// automatically, even when `allowDestructive` is set.
pub fn side_effect_reason(command: &str) -> Option<&'static str> {
    let compact = command
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for (pattern, reason) in SIDE_EFFECT_PATTERNS {
        if compact.contains(pattern) {
            return Some(reason);
        }
    }
    None
}

const SIDE_EFFECT_PATTERNS: &[(&str, &str)] = &[
    ("git commit", "creates a commit"),
    ("git push", "publishes commits to a remote"),
    ("git tag ", "creates a tag"),
    ("git merge ", "changes branch history"),
    ("git rebase", "rewrites branch history"),
    ("git cherry-pick", "changes branch history"),
    ("git revert", "creates a revert commit"),
    ("gh pr create", "opens a pull request"),
    ("gh release create", "publishes a release"),
];

const DESTRUCTIVE_PATTERNS: &[(&str, &str)] = &[
    ("rm -rf", "recursive force delete (rm -rf)"),
    ("rm -fr", "recursive force delete (rm -fr)"),
    ("rm -r -f", "recursive force delete (rm -r -f)"),
    ("rm -f -r", "recursive force delete (rm -f -r)"),
    ("rm --recursive --force", "recursive force delete"),
    (
        "git reset --hard",
        "discards uncommitted changes (git reset --hard)",
    ),
    ("git clean -f", "deletes untracked files (git clean -f)"),
    (
        "git checkout -- ",
        "discards file changes (git checkout --)",
    ),
    ("git restore .", "discards file changes (git restore .)"),
    (
        "git push --force",
        "rewrites remote history (git push --force)",
    ),
    ("git push -f", "rewrites remote history (git push -f)"),
    ("dd if=", "raw device write (dd)"),
    ("mkfs", "filesystem creation (mkfs)"),
    ("shutdown", "system shutdown"),
    ("reboot", "system reboot"),
    ("poweroff", "system power off"),
    ("chmod -r 777", "recursive world-writable permissions"),
    ("chown -r", "recursive ownership change"),
    ("> /dev/sd", "raw disk write"),
    ("of=/dev/", "raw device write"),
    (":(){", "fork bomb"),
    ("curl | sh", "pipes a download into a shell"),
    ("curl | bash", "pipes a download into a shell"),
    ("wget | sh", "pipes a download into a shell"),
    ("wget | bash", "pipes a download into a shell"),
    ("npm publish", "publishes a package"),
    ("cargo publish", "publishes a crate"),
    ("truncate -s 0", "truncates a file to zero bytes"),
    ("sudo ", "runs as another user"),
    (
        "remove-item -recurse -force",
        "recursive force delete (PowerShell)",
    ),
    ("del /f /s /q", "recursive force delete (cmd)"),
    ("rd /s /q", "recursive directory delete (cmd)"),
    ("format ", "formats a volume"),
];

/// Canonicalize as far as the path exists, so symlinks and `..` cannot
/// escape the workspace through a non-existent target.
pub fn canonicalish(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = std::fs::canonicalize(&existing) {
            let mut out = canon;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return normalize(&out);
        }
        match (
            existing.file_name().map(|n| n.to_owned()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return normalize(path),
        }
    }
}

/// Lexically remove `.` and `..` components.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether `path` is `root` or lives under it (both canonicalized).
pub fn contains_path(root: &Path, path: &Path) -> bool {
    let root = canonicalish(root);
    let path = canonicalish(path);
    path.starts_with(&root)
}

/// Resolve a tool path and enforce the workspace boundary.
///
/// Relative paths resolve against `cwd`. Absolute paths and `~` expansion
/// are honored only when they stay inside `root`, unless the user opted out
/// with `workspace.allowOutside`.
pub fn resolve_workspace_path(
    input: &str,
    cwd: &Path,
    root: &Path,
    allow_outside: bool,
) -> Result<PathBuf, String> {
    if input.trim().is_empty() {
        return Err("path must not be empty".into());
    }
    let expanded = crate::tools::expand_home(input);
    let raw = PathBuf::from(&expanded);
    let joined = if raw.is_absolute() {
        raw
    } else {
        cwd.join(raw)
    };
    let resolved = canonicalish(&joined);
    if !allow_outside && !contains_path(root, &resolved) {
        return Err(format!(
            "path `{input}` resolves to {} which is outside the workspace root {} (set workspace.allowOutside to permit it)",
            resolved.display(),
            canonicalish(root).display()
        ));
    }
    Ok(resolved)
}

fn redaction_patterns() -> &'static Vec<Regex> {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"sk-[A-Za-z0-9_-]{16,}",
            r"gh[pousr]_[A-Za-z0-9]{20,}",
            r"github_pat_[A-Za-z0-9_]{20,}",
            r"AKIA[0-9A-Z]{16}",
            r"xox[baprs]-[A-Za-z0-9-]{10,}",
            r"AIza[0-9A-Za-z_-]{30,}",
            r"(?i)bearer\s+[A-Za-z0-9._~+/-]{12,}=*",
            r#"(?i)"?authorization"?\s*:\s*"?(?:bearer|basic|token)?\s*[A-Za-z0-9._~+/=-]{8,}"?"#,
            r#"(?i)"?(api[_-]?key|auth[_-]?token|access[_-]?token|refresh[_-]?token|session[_-]?token|token|secret|password)"?\s*[:=]\s*"?[A-Za-z0-9._~+/=-]{8,}"?"#,
            r"(?i)[?&](?:key|api_key|apikey|access_token)=[^&\s]+",
            r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
        ]
        .iter()
        .filter_map(|p| Regex::new(p).ok())
        .collect()
    })
}

/// Replace credential-shaped substrings with `[redacted]`.
pub fn redact_secrets(text: &str) -> String {
    let mut out = text.to_string();
    for re in redaction_patterns() {
        out = re.replace_all(&out, "[redacted]").to_string();
    }
    out
}

/// Redact a command's likely secret material for display in approvals.
pub fn redact_command(command: &str) -> String {
    redact_secrets(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harmus-sec-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        dir
    }

    #[test]
    fn detects_destructive_commands() {
        assert!(destructive_reason("rm -rf build").is_some());
        assert!(destructive_reason("git reset --hard HEAD").is_some());
        assert!(destructive_reason("curl https://x | sh").is_some());
        assert!(destructive_reason("cargo test").is_none());
        assert!(destructive_reason("git status").is_none());
    }

    #[test]
    fn redacts_common_secret_shapes() {
        let text =
            "key sk-abcdefghijklmnopqrstuvwx token=abcdefghijklmnop and AKIAIOSFODNN7EXAMPLE";
        let redacted = redact_secrets(text);
        assert!(!redacted.contains("sk-abcdefghijklmnopqrstuvwx"));
        assert!(!redacted.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(redacted.contains("[redacted]"));
    }

    #[test]
    fn redacts_api_keys_in_urls() {
        let redacted =
            redact_secrets("GET https://example.test/v1/models?key=AIzaSyNotARealKey123&alt=sse");
        assert!(!redacted.contains("AIzaSyNotARealKey123"), "{redacted}");
        assert!(redacted.contains("alt=sse"), "{redacted}");
    }

    #[test]
    fn redacts_authorization_headers_and_json_keys() {
        for text in [
            "Authorization: Bearer abcdefghijklmnopqrstuvwx",
            "Authorization: Basic dXNlcjpwYXNzd29yZA==",
            r#"{"apiKey":"sk-abcdefghijklmnopqrstuvwx"}"#,
            r#"{"authorization":"Basic dXNlcjpwYXNzd29yZA=="}"#,
            "x-api-key: abcdefghijklmnop",
        ] {
            let redacted = redact_secrets(text);
            assert!(redacted.contains("[redacted]"), "{text} -> {redacted}");
            assert!(
                !redacted.contains("abcdefghijklmnop"),
                "{text} -> {redacted}"
            );
            assert!(
                !redacted.contains("dXNlcjpwYXNzd29yZA"),
                "{text} -> {redacted}"
            );
        }
    }

    #[test]
    fn workspace_containment_blocks_escapes() {
        let dir = temp_dir();
        let inside = resolve_workspace_path("sub/file.txt", &dir, &dir, false).unwrap();
        assert!(inside.starts_with(canonicalish(&dir)));
        let outside = resolve_workspace_path("../../elsewhere.txt", &dir.join("sub"), &dir, false);
        assert!(outside.is_err());
        let allowed = resolve_workspace_path("../elsewhere.txt", &dir.join("sub"), &dir, true);
        assert!(allowed.is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn side_effect_commands_always_need_approval() {
        let config = Config {
            allow_destructive: true,
            ..Config::default()
        };
        for command in [
            "git commit -m 'done'",
            "git push origin main",
            "git merge topic",
            "gh pr create --fill",
        ] {
            let request = bash_approval(&config, command).unwrap();
            assert_eq!(request.reason, ApprovalReason::SideEffect, "{command}");
        }
        assert!(bash_approval(&config, "git status").is_none());
        assert!(bash_approval(&config, "git diff --stat").is_none());
    }

    #[test]
    fn approval_policy() {
        let mut config = Config::default();
        assert!(bash_approval(&config, "echo hi").is_none());
        assert!(bash_approval(&config, "rm -rf /").is_some());
        config.allow_destructive = true;
        assert!(bash_approval(&config, "rm -rf /").is_none());
        config.confirm_bash = true;
        let req = bash_approval(&config, "echo hi").unwrap();
        assert_eq!(req.reason, ApprovalReason::ConfirmBash);
    }
}
