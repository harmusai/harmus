//! Configuration: global `~/.harmus/config.json`, project `.harmus/settings.json`,
//! environment overrides, and model resolution across all provider types
//! (API providers, local runtimes, and custom OpenAI-compatible endpoints).

use crate::providers::{self, anthropic, google, openai_compat, Provider};
use crate::types::ProviderKind;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Per-provider settings from config files.
#[derive(Debug, Clone, Default)]
pub struct ProviderProfile {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub kind: Option<String>,
    /// `native` advertises tools to the model; `none` sends no tools.
    pub tool_mode: Option<String>,
    pub timeout_secs: Option<u64>,
    /// Context window override for this provider's models.
    pub context_window: Option<u64>,
}

/// A provider definition after config + env resolution.
#[derive(Debug, Clone)]
pub struct ProviderDef {
    pub id: String,
    pub kind: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub builtin: bool,
    pub tool_mode: String,
    pub timeout_secs: u64,
}

impl ProviderDef {
    pub fn tools_enabled(&self) -> bool {
        !matches!(
            self.tool_mode.trim().to_lowercase().as_str(),
            "none" | "off" | "disabled" | "false"
        )
    }
}

/// Verification policy: what to run after a turn that changed files.
#[derive(Debug, Clone)]
pub struct VerifySettings {
    /// Run verification automatically when a turn changed files.
    pub auto: bool,
    /// Commands that override auto-detection for verification.
    pub commands: Vec<String>,
    /// Commands that override auto-detection for the `test` tool.
    pub test_commands: Vec<String>,
    /// Per-command timeout.
    pub timeout_secs: u64,
}

impl Default for VerifySettings {
    fn default() -> Self {
        VerifySettings {
            auto: true,
            commands: Vec::new(),
            test_commands: Vec::new(),
            timeout_secs: 300,
        }
    }
}

/// A role that can be routed to a different model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    Planning,
    Implementation,
    Review,
    Summarization,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskKind::Planning => "planning",
            TaskKind::Implementation => "implementation",
            TaskKind::Review => "review",
            TaskKind::Summarization => "summarization",
        }
    }
}

/// Optional per-task model assignments. Unset roles fall back to the
/// session/default model, so a single-model configuration stays valid.
#[derive(Debug, Clone, Default)]
pub struct RoutingSettings {
    pub planning: Option<String>,
    pub implementation: Option<String>,
    pub review: Option<String>,
    pub summarization: Option<String>,
}

impl RoutingSettings {
    pub fn for_task(&self, kind: TaskKind) -> Option<&str> {
        match kind {
            TaskKind::Planning => self.planning.as_deref(),
            TaskKind::Implementation => self.implementation.as_deref(),
            TaskKind::Review => self.review.as_deref(),
            TaskKind::Summarization => self.summarization.as_deref(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.planning.is_none()
            && self.implementation.is_none()
            && self.review.is_none()
            && self.summarization.is_none()
    }
}

/// Per-role overrides for a specialized agent. Every field is optional: an
/// unset field keeps the role's default, so a partial configuration stays
/// valid. Tool overrides can only *narrow* a role's tool set; they can never
/// grant a write tool to a read-only role.
#[derive(Debug, Clone, Default)]
pub struct AgentRoleSettings {
    /// Model for this role (`provider/model`).
    pub model: Option<String>,
    /// Models tried, in order, when the primary provider fails.
    pub fallbacks: Vec<String>,
    pub max_steps: Option<u32>,
    pub max_tool_calls: Option<u32>,
    pub timeout_secs: Option<u64>,
    pub token_budget: Option<u64>,
    /// Allowed tool names, intersected with the role's own tool set.
    pub tools: Option<Vec<String>>,
}

/// One configured MCP server. Only servers named here are ever started.
#[derive(Debug, Clone)]
pub struct McpServerSettings {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub enabled: bool,
    /// When non-empty, only these tools may be called.
    pub allow_tools: Vec<String>,
    /// Tools that are never called, even if allowed.
    pub deny_tools: Vec<String>,
    /// Ask before every tool call (default: true).
    pub require_approval: bool,
    pub timeout_secs: u64,
}

impl Default for McpServerSettings {
    fn default() -> Self {
        McpServerSettings {
            name: String::new(),
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            enabled: true,
            allow_tools: Vec::new(),
            deny_tools: Vec::new(),
            require_approval: true,
            timeout_secs: 30,
        }
    }
}

/// Model Context Protocol policy.
#[derive(Debug, Clone, Default)]
pub struct McpSettings {
    /// Master switch. Off by default: starting external processes is opt-in.
    pub enabled: bool,
    pub servers: Vec<McpServerSettings>,
}

/// Isolated workspace policy for multi-agent execution.
#[derive(Debug, Clone)]
pub struct WorkspaceSettings {
    /// Isolation mode for write tasks.
    pub isolation: crate::workspace::IsolationMode,
    /// Allow write tasks to run concurrently in separate workspaces.
    pub parallel_writes: bool,
    /// Keep worktrees after a run (for inspection) instead of removing them.
    pub keep: bool,
    /// Maximum write tasks running at once when parallel writes are enabled.
    pub max_parallel_writes: usize,
}

impl Default for WorkspaceSettings {
    fn default() -> Self {
        WorkspaceSettings {
            isolation: crate::workspace::IsolationMode::Auto,
            parallel_writes: false,
            keep: false,
            max_parallel_writes: 3,
        }
    }
}

/// Subagent delegation policy. Conservative by default.
#[derive(Debug, Clone)]
pub struct SubagentSettings {
    pub enabled: bool,
    pub max_delegations: u32,
    pub max_steps: u32,
    pub allow_implementation: bool,
    /// Maximum read-only subagents that may run at once.
    pub max_parallel: u32,
    /// Wall-clock cap for one subagent.
    pub timeout_secs: u64,
    /// Tool-call cap for one subagent.
    pub max_tool_calls: u32,
    /// Token cap for one subagent.
    pub token_budget: u64,
}

impl Default for SubagentSettings {
    fn default() -> Self {
        SubagentSettings {
            enabled: false,
            max_delegations: 2,
            max_steps: 12,
            allow_implementation: false,
            max_parallel: 2,
            timeout_secs: 300,
            max_tool_calls: 40,
            token_budget: 200_000,
        }
    }
}

/// Skills policy.
#[derive(Debug, Clone)]
pub struct SkillsSettings {
    pub enabled: bool,
    /// Inject a compact skill index into the system prompt.
    pub inject_index: bool,
    /// Allow the agent to propose new skills (written disabled for review).
    pub allow_proposal: bool,
}

impl Default for SkillsSettings {
    fn default() -> Self {
        SkillsSettings {
            enabled: true,
            inject_index: true,
            allow_proposal: true,
        }
    }
}

/// Project memory policy.
#[derive(Debug, Clone)]
pub struct MemorySettings {
    pub enabled: bool,
    /// Inject relevant entries into the system prompt.
    pub inject: bool,
    /// Maximum entries injected.
    pub max_injected: usize,
    /// Allow writes to the global store (`~/.harmus/memory.jsonl`).
    pub allow_global: bool,
}

impl Default for MemorySettings {
    fn default() -> Self {
        MemorySettings {
            enabled: true,
            inject: true,
            max_injected: 12,
            allow_global: true,
        }
    }
}

/// Repository index policy.
#[derive(Debug, Clone)]
pub struct IndexSettings {
    pub enabled: bool,
    /// Maximum files indexed.
    pub max_files: usize,
}

impl Default for IndexSettings {
    fn default() -> Self {
        IndexSettings {
            enabled: true,
            max_files: 5_000,
        }
    }
}

/// Workflow policy.
#[derive(Debug, Clone)]
pub struct WorkflowSettings {
    pub enabled: bool,
    /// Ask before a workflow starts.
    pub require_approval: bool,
}

impl Default for WorkflowSettings {
    fn default() -> Self {
        WorkflowSettings {
            enabled: true,
            require_approval: true,
        }
    }
}

/// Merged runtime configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub model: Option<String>,
    pub default_provider: Option<String>,
    pub providers: BTreeMap<String, ProviderProfile>,
    /// Run `bash` tool calls only after user confirmation (TUI asks).
    pub confirm_bash: bool,
    /// Allow destructive commands without an approval prompt.
    pub allow_destructive: bool,
    /// Allow filesystem tools to reach outside the workspace root.
    pub allow_outside_workspace: bool,
    /// Hard cap on agent turns per request.
    pub max_turns: u32,
    /// Abort when the model repeats the same tool call this many times.
    pub max_repeated_calls: u32,
    /// HTTP timeout for provider requests.
    pub request_timeout_secs: u64,
    /// Default timeout for `bash` tool calls.
    pub bash_timeout_secs: u64,
    /// `max_tokens` sent to providers.
    pub max_output_tokens: u32,
    /// Context window override (tokens); otherwise detected per model.
    pub context_window: Option<u64>,
    /// Compact history when it exceeds this fraction of the context window.
    pub compact_threshold: f64,
    /// Keep at least this many recent messages verbatim when compacting.
    pub compact_keep_recent: usize,
    /// Verification policy.
    pub verify: VerifySettings,
    /// Per-task model routing (planning, implementation, review,
    /// summarization). Empty means one model for everything.
    pub routing: RoutingSettings,
    /// Subagent delegation policy.
    pub subagents: SubagentSettings,
    /// Skills policy.
    pub skills: SkillsSettings,
    /// Project memory policy.
    pub memory: MemorySettings,
    /// Repository index policy.
    pub index: IndexSettings,
    /// Workflow policy.
    pub workflows: WorkflowSettings,
    /// Per-role overrides for specialized agents, keyed by canonical role name.
    pub agents: BTreeMap<String, AgentRoleSettings>,
    /// Model Context Protocol policy.
    pub mcp: McpSettings,
    /// Isolated workspace policy.
    pub workspaces: WorkspaceSettings,
    /// Whether an independent review pass gates integration.
    pub review_gate: crate::review::GatePolicy,
    /// How much runs without approval.
    pub autonomy: crate::security::AutonomyLevel,
    /// Wall-clock cap for one user request (0 disables the deadline).
    pub turn_timeout_secs: u64,
    /// Snapshot files before Harmus changes them.
    pub checkpoints: bool,
    /// Project root (dir containing `.harmus`/`.harmusignore`/`.git`), else cwd.
    pub project_root: PathBuf,
}

pub const DEFAULT_MAX_TURNS: u32 = 48;
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 600;
pub const DEFAULT_BASH_TIMEOUT_SECS: u64 = 120;
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 8192;
pub const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;
pub const DEFAULT_COMPACT_THRESHOLD: f64 = 0.75;
pub const DEFAULT_COMPACT_KEEP_RECENT: usize = 8;
pub const DEFAULT_MAX_REPEATED_CALLS: u32 = 3;
pub const DEFAULT_TURN_TIMEOUT_SECS: u64 = 3600;

impl Default for Config {
    fn default() -> Self {
        Config {
            model: None,
            default_provider: None,
            providers: BTreeMap::new(),
            confirm_bash: false,
            allow_destructive: false,
            allow_outside_workspace: false,
            max_turns: DEFAULT_MAX_TURNS,
            max_repeated_calls: DEFAULT_MAX_REPEATED_CALLS,
            request_timeout_secs: DEFAULT_REQUEST_TIMEOUT_SECS,
            bash_timeout_secs: DEFAULT_BASH_TIMEOUT_SECS,
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            context_window: None,
            compact_threshold: DEFAULT_COMPACT_THRESHOLD,
            compact_keep_recent: DEFAULT_COMPACT_KEEP_RECENT,
            verify: VerifySettings::default(),
            routing: RoutingSettings::default(),
            subagents: SubagentSettings::default(),
            skills: SkillsSettings::default(),
            memory: MemorySettings::default(),
            index: IndexSettings::default(),
            workflows: WorkflowSettings::default(),
            agents: BTreeMap::new(),
            mcp: McpSettings::default(),
            workspaces: WorkspaceSettings::default(),
            review_gate: crate::review::GatePolicy::Advisory,
            autonomy: crate::security::AutonomyLevel::default(),
            turn_timeout_secs: DEFAULT_TURN_TIMEOUT_SECS,
            checkpoints: true,
            project_root: PathBuf::new(),
        }
    }
}

impl Config {
    /// Load and merge: global config, project settings, then env overrides.
    pub fn load(cwd: &Path) -> Config {
        let mut cfg = Config {
            max_turns: DEFAULT_MAX_TURNS,
            max_repeated_calls: DEFAULT_MAX_REPEATED_CALLS,
            request_timeout_secs: DEFAULT_REQUEST_TIMEOUT_SECS,
            bash_timeout_secs: DEFAULT_BASH_TIMEOUT_SECS,
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            compact_threshold: DEFAULT_COMPACT_THRESHOLD,
            compact_keep_recent: DEFAULT_COMPACT_KEEP_RECENT,
            verify: VerifySettings::default(),
            project_root: find_project_root(cwd),
            ..Config::default()
        };

        let global = read_json_file(&crate::util::global_agent_dir().join("config.json"));
        let project = read_json_file(&cfg.project_root.join(".harmus").join("settings.json"));

        apply_settings(&mut cfg, &global);
        apply_settings(&mut cfg, &project);

        if let Some(m) = crate::util::env_prefixed("MODEL") {
            cfg.model = Some(m);
        }
        if let Some(p) = crate::util::env_prefixed("PROVIDER") {
            cfg.default_provider = Some(p);
        }
        if let Some(t) = parse_env_u64("HARMUS_MAX_TURNS") {
            cfg.max_turns = t.min(10_000) as u32;
        }
        if let Some(t) = parse_env_u64("HARMUS_REQUEST_TIMEOUT") {
            cfg.request_timeout_secs = t.clamp(5, 86_400);
        }
        if let Some(t) = parse_env_u64("HARMUS_BASH_TIMEOUT") {
            cfg.bash_timeout_secs = t.clamp(1, 86_400);
        }
        if let Some(t) = parse_env_u64("HARMUS_CONTEXT_WINDOW") {
            cfg.context_window = Some(t.max(1000));
        }
        if let Some(t) = parse_env_u64("HARMUS_TURN_TIMEOUT") {
            cfg.turn_timeout_secs = t.clamp(0, 86_400);
        }
        if let Some(m) = crate::util::env_prefixed("PLANNING_MODEL") {
            cfg.routing.planning = Some(m);
        }
        if let Some(m) = crate::util::env_prefixed("IMPLEMENTATION_MODEL") {
            cfg.routing.implementation = Some(m);
        }
        if let Some(m) = crate::util::env_prefixed("REVIEW_MODEL") {
            cfg.routing.review = Some(m);
        }
        if let Some(m) = crate::util::env_prefixed("SUMMARIZATION_MODEL") {
            cfg.routing.summarization = Some(m);
        }
        if env_flag("HARMUS_SUBAGENTS") {
            cfg.subagents.enabled = true;
        }
        if env_flag("HARMUS_SUBAGENTS_ALLOW_IMPLEMENTATION") {
            cfg.subagents.allow_implementation = true;
        }
        if env_flag("HARMUS_ALLOW_OUTSIDE_WORKSPACE") {
            cfg.allow_outside_workspace = true;
        }
        if env_flag("HARMUS_PARALLEL_WRITES") {
            cfg.workspaces.parallel_writes = true;
        }
        if env_flag("HARMUS_MCP") {
            cfg.mcp.enabled = true;
        }
        if let Some(mode) = crate::util::env_prefixed("WORKSPACE_ISOLATION") {
            if let Some(parsed) = crate::workspace::IsolationMode::parse(&mode) {
                cfg.workspaces.isolation = parsed;
            }
        }
        if env_flag("HARMUS_ALLOW_DESTRUCTIVE") {
            cfg.allow_destructive = true;
        }
        cfg
    }

    /// All provider definitions: builtins (with env keys) plus user-defined.
    pub fn provider_defs(&self) -> Vec<ProviderDef> {
        let mut out: Vec<ProviderDef> = Vec::new();
        let api_key = |env: &str, id: &str| -> Option<String> {
            crate::util::env_prefixed(env)
                .or_else(|| self.providers.get(id).and_then(|p| p.api_key.clone()))
        };
        let custom = |id: &str| self.providers.get(id).cloned().unwrap_or_default();
        let mut def = |id: &str, kind: &str, base_url: String, api_key: Option<String>| {
            let profile = custom(id);
            out.push(ProviderDef {
                id: id.into(),
                kind: kind.into(),
                base_url,
                api_key,
                builtin: true,
                tool_mode: profile.tool_mode.unwrap_or_else(|| "native".into()),
                timeout_secs: profile.timeout_secs.unwrap_or(self.request_timeout_secs),
            });
        };

        def(
            "anthropic",
            "anthropic",
            crate::util::env_prefixed("ANTHROPIC_BASE_URL")
                .or_else(|| custom("anthropic").base_url)
                .unwrap_or_else(|| "https://api.anthropic.com".into()),
            api_key("ANTHROPIC_API_KEY", "anthropic"),
        );
        def(
            "openai",
            "openai",
            crate::util::env_prefixed("OPENAI_BASE_URL")
                .or_else(|| custom("openai").base_url)
                .unwrap_or_else(|| "https://api.openai.com/v1".into()),
            api_key("OPENAI_API_KEY", "openai"),
        );
        def(
            "google",
            "google",
            custom("google")
                .base_url
                .unwrap_or_else(|| "https://generativelanguage.googleapis.com".into()),
            api_key("GEMINI_API_KEY", "google")
                .or_else(|| crate::util::env_prefixed("GOOGLE_API_KEY"))
                .or_else(|| custom("google").api_key),
        );
        def(
            "openrouter",
            "openai",
            custom("openrouter")
                .base_url
                .unwrap_or_else(|| "https://openrouter.ai/api/v1".into()),
            api_key("OPENROUTER_API_KEY", "openrouter"),
        );
        def(
            "groq",
            "openai",
            custom("groq")
                .base_url
                .unwrap_or_else(|| "https://api.groq.com/openai/v1".into()),
            api_key("GROQ_API_KEY", "groq"),
        );
        def(
            "deepseek",
            "openai",
            custom("deepseek")
                .base_url
                .unwrap_or_else(|| "https://api.deepseek.com/v1".into()),
            api_key("DEEPSEEK_API_KEY", "deepseek"),
        );
        def(
            "mistral",
            "openai",
            custom("mistral")
                .base_url
                .unwrap_or_else(|| "https://api.mistral.ai/v1".into()),
            api_key("MISTRAL_API_KEY", "mistral"),
        );
        def(
            "xai",
            "openai",
            custom("xai")
                .base_url
                .unwrap_or_else(|| "https://api.x.ai/v1".into()),
            api_key("XAI_API_KEY", "xai"),
        );
        def(
            "together",
            "openai",
            custom("together")
                .base_url
                .unwrap_or_else(|| "https://api.together.xyz/v1".into()),
            api_key("TOGETHER_API_KEY", "together"),
        );
        def(
            "fireworks",
            "openai",
            custom("fireworks")
                .base_url
                .unwrap_or_else(|| "https://api.fireworks.ai/inference/v1".into()),
            api_key("FIREWORKS_API_KEY", "fireworks"),
        );
        def(
            "ollama",
            "openai",
            crate::util::env_prefixed("OLLAMA_HOST")
                .map(normalize_ollama_host)
                .or_else(|| custom("ollama").base_url)
                .unwrap_or_else(|| "http://localhost:11434/v1".into()),
            None,
        );
        def(
            "local",
            "openai",
            crate::util::env_prefixed("LOCAL_BASE_URL")
                .or_else(|| custom("local").base_url)
                .unwrap_or_else(|| "http://localhost:1234/v1".into()),
            custom("local").api_key,
        );

        // User-defined providers from config: any name, OpenAI-compatible by default.
        for (id, profile) in &self.providers {
            if out.iter().any(|d| d.id == *id) {
                continue;
            }
            out.push(ProviderDef {
                id: id.clone(),
                kind: profile.kind.clone().unwrap_or_else(|| "openai".into()),
                base_url: profile.base_url.clone().unwrap_or_default(),
                api_key: profile.api_key.clone(),
                builtin: false,
                tool_mode: profile.tool_mode.clone().unwrap_or_else(|| "native".into()),
                timeout_secs: profile.timeout_secs.unwrap_or(self.request_timeout_secs),
            });
        }
        out
    }

    /// The context window used for compaction and usage reporting.
    pub fn context_window_for(&self, resolved: &ResolvedModel) -> u64 {
        if let Some(window) = self.context_window {
            return window;
        }
        if let Some(window) = self
            .providers
            .get(&resolved.def.id)
            .and_then(|p| p.context_window)
        {
            return window;
        }
        let known =
            providers::catalog_models(&resolved.def.id, &resolved.def.base_url, resolved.kind());
        if let Some(model) = known
            .iter()
            .find(|m| m.model == resolved.model || m.id == resolved.id())
        {
            if let Some(window) = model.context {
                return window;
            }
        }
        DEFAULT_CONTEXT_WINDOW
    }

    pub fn provider_def(&self, id: &str) -> Option<ProviderDef> {
        self.provider_defs().into_iter().find(|d| d.id == id)
    }

    /// Default model for a provider id, when nothing is configured.
    pub fn default_model_for(provider: &str) -> &'static str {
        match provider {
            "anthropic" => "claude-sonnet-4-5-20250929",
            "openai" => "gpt-5.1",
            "google" => "gemini-2.5-pro",
            "openrouter" => "openrouter/auto",
            "groq" => "llama-3.3-70b-versatile",
            "deepseek" => "deepseek-chat",
            "mistral" => "mistral-large-latest",
            "xai" => "grok-4",
            "together" => "meta-llama/Llama-3.3-70B-Instruct-Turbo",
            "fireworks" => "accounts/fireworks/models/llama-v3p3-70b-instruct",
            _ => "",
        }
    }

    /// Auto-detect the first usable provider: env API keys first, then a
    /// reachable local runtime.
    pub fn autodetect_provider(&self) -> Option<ProviderDef> {
        for env_name in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "OPENROUTER_API_KEY",
            "GROQ_API_KEY",
            "DEEPSEEK_API_KEY",
            "MISTRAL_API_KEY",
            "XAI_API_KEY",
            "TOGETHER_API_KEY",
            "FIREWORKS_API_KEY",
        ] {
            if crate::util::env_prefixed(env_name).is_some() {
                let id = match env_name {
                    "ANTHROPIC_API_KEY" => "anthropic",
                    "OPENAI_API_KEY" => "openai",
                    "GEMINI_API_KEY" => "google",
                    "OPENROUTER_API_KEY" => "openrouter",
                    "GROQ_API_KEY" => "groq",
                    "DEEPSEEK_API_KEY" => "deepseek",
                    "MISTRAL_API_KEY" => "mistral",
                    "XAI_API_KEY" => "xai",
                    "TOGETHER_API_KEY" => "together",
                    _ => "fireworks",
                };
                if let Some(def) = self.provider_def(id) {
                    return Some(def);
                }
            }
        }
        // Local runtimes.
        for id in ["ollama", "local"] {
            if let Some(def) = self.provider_def(id) {
                if providers::probe_local(&def.base_url) {
                    return Some(def);
                }
            }
        }
        None
    }

    /// Resolve a model id into a concrete provider + model name.
    /// Accepts `provider/model`, a bare model name (resolved through the
    /// default/autodetected provider), or a configured default.
    pub fn resolve_model(&self, requested: Option<&str>) -> Result<ResolvedModel, String> {
        let raw = requested
            .map(|s| s.to_string())
            .or_else(|| self.model.clone());

        let def = match raw {
            Some(r) if r.starts_with("mock/") => {
                // The offline test provider is always available.
                ResolvedModel {
                    def: ProviderDef {
                        id: "mock".into(),
                        kind: "mock".into(),
                        base_url: "mock://local".into(),
                        api_key: None,
                        builtin: true,
                        tool_mode: "native".into(),
                        timeout_secs: self.request_timeout_secs,
                    },
                    model: r.trim_start_matches("mock/").to_string(),
                }
            }
            Some(r) if r.contains('/') => {
                let (provider, model) = r.split_once('/').unwrap();
                let def = self
                    .provider_def(provider)
                    .ok_or_else(|| format!("unknown provider `{provider}` — add it under providers in ~/.harmus/config.json or .harmus/settings.json"))?;
                // Provider-qualified id: keep the remainder verbatim (e.g. openrouter vendor/model).
                ResolvedModel {
                    def,
                    model: model.to_string(),
                }
            }
            Some(r) => {
                // Bare model name: try it against the default provider, then
                // autodetected.
                let candidates: Vec<ProviderDef> = self
                    .default_provider
                    .as_deref()
                    .and_then(|p| self.provider_def(p))
                    .into_iter()
                    .chain(self.autodetect_provider())
                    .collect();
                let def = candidates
                    .first()
                    .cloned()
                    .ok_or_else(|| "no provider configured: set a model with `harmus models set <provider/model>` or export an API key".to_string())?;
                ResolvedModel { def, model: r }
            }
            None => {
                let def = self
                    .default_provider
                    .as_deref()
                    .and_then(|p| self.provider_def(p))
                    .or_else(|| self.autodetect_provider())
                    .ok_or_else(|| {
                        "no model configured: run `harmus models` to pick one, or export an API key"
                            .to_string()
                    })?;
                let model = Config::default_model_for(&def.id).to_string();
                if model.is_empty() {
                    return Err(format!(
                        "no default model for provider `{}` — set one explicitly, e.g. `{}/<model>`",
                        def.id, def.id
                    ));
                }
                ResolvedModel { def, model }
            }
        };
        Ok(def)
    }

    /// Resolve the model for a task role, falling back to the session model.
    pub fn resolve_task_model(
        &self,
        kind: TaskKind,
        fallback: Option<&str>,
    ) -> Result<ResolvedModel, String> {
        let requested = self
            .routing
            .for_task(kind)
            .map(str::to_string)
            .or_else(|| fallback.map(str::to_string))
            .or_else(|| self.model.clone());
        self.resolve_model(requested.as_deref())
    }

    /// Capabilities for a resolved model. These are inferred from the
    /// provider kind and the model name; they are deliberately conservative.
    pub fn capabilities_for(&self, resolved: &ResolvedModel) -> crate::types::ModelCapabilities {
        let provider = resolved.def.id.as_str();
        let model = resolved.model.to_lowercase();
        let structured = matches!(provider, "openai" | "anthropic" | "google")
            || model.contains("gpt-4")
            || model.contains("gpt-5")
            || model.contains("claude")
            || model.contains("gemini");
        let vision = model.contains("gpt-4o")
            || model.contains("gpt-5")
            || model.contains("claude")
            || model.contains("gemini")
            || model.contains("vision")
            || model.contains("llava")
            || model.contains("qwen2-vl");
        crate::types::ModelCapabilities {
            tools: resolved.def.tools_enabled(),
            streaming: true,
            structured_output: structured,
            vision,
            context: Some(self.context_window_for(resolved)),
        }
    }
}

/// A provider definition with the chosen model name.
#[derive(Debug, Clone)]
pub struct ResolvedModel {
    pub def: ProviderDef,
    pub model: String,
}

impl ResolvedModel {
    pub fn id(&self) -> String {
        format!("{}/{}", self.def.id, self.model)
    }
    pub fn kind(&self) -> ProviderKind {
        let local_id = self.def.id == "ollama" || self.def.id == "local" || !self.def.builtin;
        let local_url = self.def.base_url.starts_with("http://localhost")
            || self.def.base_url.starts_with("http://127.");
        if local_id && local_url {
            return ProviderKind::Local;
        }
        ProviderKind::Api
    }
}

/// A live provider instance bound to a resolved model.
pub fn instantiate(resolved: &ResolvedModel) -> Box<dyn Provider> {
    let def = &resolved.def;
    let timeout = std::time::Duration::from_secs(def.timeout_secs.clamp(5, 86_400));
    match def.kind.as_str() {
        "anthropic" => Box::new(anthropic::AnthropicProvider::new(
            def.base_url.clone(),
            def.api_key.clone(),
            resolved.model.clone(),
            timeout,
            def.tools_enabled(),
        )),
        "google" => Box::new(google::GoogleProvider::new(
            def.base_url.clone(),
            def.api_key.clone(),
            resolved.model.clone(),
            timeout,
            def.tools_enabled(),
        )),
        _ => Box::new(openai_compat::OpenAiCompatibleProvider::new(
            def.id.clone(),
            def.base_url.clone(),
            def.api_key.clone(),
            resolved.model.clone(),
            timeout,
            def.tools_enabled(),
        )),
    }
}

fn normalize_ollama_host(host: String) -> String {
    // OLLAMA_HOST is host:port without scheme; the OpenAI-compatible endpoint is /v1.
    let host = if host.starts_with("http://") || host.starts_with("https://") {
        host.trim_end_matches('/').to_string()
    } else {
        format!("http://{host}")
    };
    if host.ends_with("/v1") {
        host
    } else {
        format!("{host}/v1")
    }
}

/// Find the project root: nearest ancestor of `cwd` with `.harmus` or
/// `.harmusignore`; fall back to a `.git`-containing ancestor; then cwd.
pub fn find_project_root(cwd: &Path) -> PathBuf {
    let abs = crate::util::absolute(cwd);
    let mut dir: Option<&Path> = Some(abs.as_path());
    while let Some(d) = dir {
        if d.join(".harmus").is_dir() || d.join(".harmusignore").is_file() {
            return d.to_path_buf();
        }
        dir = d.parent();
    }
    let mut dir: Option<&Path> = Some(abs.as_path());
    while let Some(d) = dir {
        if d.join(".git").exists() {
            return d.to_path_buf();
        }
        dir = d.parent();
    }
    abs
}

fn read_json_file(path: &Path) -> Value {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| json!({})),
        Err(_) => json!({}),
    }
}

fn apply_settings(cfg: &mut Config, v: &Value) {
    let obj = v.as_object().cloned().unwrap_or_else(Map::new);
    if let Some(m) = obj.get("model").and_then(Value::as_str) {
        cfg.model = Some(m.to_string());
    }
    if let Some(p) = obj.get("defaultProvider").and_then(Value::as_str) {
        cfg.default_provider = Some(p.to_string());
    }
    if let Some(b) = obj.get("confirmBash").and_then(Value::as_bool) {
        cfg.confirm_bash = b;
    }
    if let Some(t) = obj.get("maxTurns").and_then(Value::as_u64) {
        cfg.max_turns = t.min(10_000) as u32;
    }
    if let Some(n) = obj.get("maxRepeatedCalls").and_then(Value::as_u64) {
        cfg.max_repeated_calls = (n as u32).clamp(1, 100);
    }
    if let Some(t) = obj.get("requestTimeout").and_then(Value::as_u64) {
        cfg.request_timeout_secs = t.clamp(5, 86_400);
    }
    if let Some(t) = obj.get("bashTimeout").and_then(Value::as_u64) {
        cfg.bash_timeout_secs = t.clamp(1, 86_400);
    }
    if let Some(t) = obj.get("maxOutputTokens").and_then(Value::as_u64) {
        cfg.max_output_tokens = (t as u32).clamp(64, 1_000_000);
    }
    if let Some(t) = obj.get("turnTimeout").and_then(Value::as_u64) {
        cfg.turn_timeout_secs = t.clamp(0, 86_400);
    }
    if let Some(b) = obj.get("checkpoints").and_then(Value::as_bool) {
        cfg.checkpoints = b;
    }
    if let Some(routing) = obj.get("routing").and_then(Value::as_object) {
        if let Some(m) = routing.get("planning").and_then(Value::as_str) {
            cfg.routing.planning = Some(m.to_string());
        }
        if let Some(m) = routing.get("implementation").and_then(Value::as_str) {
            cfg.routing.implementation = Some(m.to_string());
        }
        if let Some(m) = routing.get("review").and_then(Value::as_str) {
            cfg.routing.review = Some(m.to_string());
        }
        if let Some(m) = routing.get("summarization").and_then(Value::as_str) {
            cfg.routing.summarization = Some(m.to_string());
        }
    }
    if let Some(subagents) = obj.get("subagents").and_then(Value::as_object) {
        if let Some(b) = subagents.get("enabled").and_then(Value::as_bool) {
            cfg.subagents.enabled = b;
        }
        if let Some(n) = subagents.get("maxDelegations").and_then(Value::as_u64) {
            cfg.subagents.max_delegations = (n as u32).clamp(0, 20);
        }
        if let Some(n) = subagents.get("maxSteps").and_then(Value::as_u64) {
            cfg.subagents.max_steps = (n as u32).clamp(1, 100);
        }
        if let Some(b) = subagents
            .get("allowImplementation")
            .and_then(Value::as_bool)
        {
            cfg.subagents.allow_implementation = b;
        }
        if let Some(n) = subagents.get("maxParallel").and_then(Value::as_u64) {
            cfg.subagents.max_parallel = (n as u32).clamp(1, 8);
        }
        if let Some(n) = subagents.get("timeoutSecs").and_then(Value::as_u64) {
            cfg.subagents.timeout_secs = n.clamp(10, 86_400);
        }
        if let Some(n) = subagents.get("maxToolCalls").and_then(Value::as_u64) {
            cfg.subagents.max_tool_calls = (n as u32).clamp(1, 500);
        }
        if let Some(n) = subagents.get("tokenBudget").and_then(Value::as_u64) {
            cfg.subagents.token_budget = n.clamp(1000, 10_000_000);
        }
    }
    if let Some(autonomy) = obj.get("autonomy").and_then(Value::as_str) {
        if let Some(level) = crate::security::AutonomyLevel::parse(autonomy) {
            cfg.autonomy = level;
        }
    }
    if let Some(skills) = obj.get("skills").and_then(Value::as_object) {
        if let Some(b) = skills.get("enabled").and_then(Value::as_bool) {
            cfg.skills.enabled = b;
        }
        if let Some(b) = skills.get("injectIndex").and_then(Value::as_bool) {
            cfg.skills.inject_index = b;
        }
        if let Some(b) = skills.get("allowProposal").and_then(Value::as_bool) {
            cfg.skills.allow_proposal = b;
        }
    }
    if let Some(memory) = obj.get("memory").and_then(Value::as_object) {
        if let Some(b) = memory.get("enabled").and_then(Value::as_bool) {
            cfg.memory.enabled = b;
        }
        if let Some(b) = memory.get("inject").and_then(Value::as_bool) {
            cfg.memory.inject = b;
        }
        if let Some(n) = memory.get("maxInjected").and_then(Value::as_u64) {
            cfg.memory.max_injected = (n as usize).clamp(0, 100);
        }
        if let Some(b) = memory.get("allowGlobal").and_then(Value::as_bool) {
            cfg.memory.allow_global = b;
        }
    }
    if let Some(index) = obj.get("index").and_then(Value::as_object) {
        if let Some(b) = index.get("enabled").and_then(Value::as_bool) {
            cfg.index.enabled = b;
        }
        if let Some(n) = index.get("maxFiles").and_then(Value::as_u64) {
            cfg.index.max_files = (n as usize).clamp(100, 200_000);
        }
    }
    if let Some(workflows) = obj.get("workflows").and_then(Value::as_object) {
        if let Some(b) = workflows.get("enabled").and_then(Value::as_bool) {
            cfg.workflows.enabled = b;
        }
        if let Some(b) = workflows.get("requireApproval").and_then(Value::as_bool) {
            cfg.workflows.require_approval = b;
        }
    }
    if let Some(b) = obj.get("allowDestructive").and_then(Value::as_bool) {
        cfg.allow_destructive = b;
    }
    if let Some(b) = obj.get("allowOutsideWorkspace").and_then(Value::as_bool) {
        cfg.allow_outside_workspace = b;
    }
    if let Some(security) = obj.get("security").and_then(Value::as_object) {
        if let Some(b) = security.get("allowDestructive").and_then(Value::as_bool) {
            cfg.allow_destructive = b;
        }
        if let Some(level) = security.get("autonomy").and_then(Value::as_str) {
            if let Some(parsed) = crate::security::AutonomyLevel::parse(level) {
                cfg.autonomy = parsed;
            }
        }
    }
    if let Some(workspace) = obj.get("workspace").and_then(Value::as_object) {
        if let Some(b) = workspace.get("allowOutside").and_then(Value::as_bool) {
            cfg.allow_outside_workspace = b;
        }
    }
    if let Some(context) = obj.get("context").and_then(Value::as_object) {
        if let Some(w) = context.get("window").and_then(Value::as_u64) {
            cfg.context_window = Some(w.max(1000));
        }
        if let Some(t) = context.get("compactThreshold").and_then(Value::as_f64) {
            cfg.compact_threshold = t.clamp(0.2, 0.98);
        }
        if let Some(k) = context.get("compactKeepRecent").and_then(Value::as_u64) {
            cfg.compact_keep_recent = (k as usize).clamp(2, 200);
        }
    }
    if let Some(verify) = obj.get("verify").and_then(Value::as_object) {
        if let Some(b) = verify.get("auto").and_then(Value::as_bool) {
            cfg.verify.auto = b;
        }
        if let Some(cmds) = verify.get("commands").and_then(Value::as_array) {
            cfg.verify.commands = cmds
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
        }
        if let Some(cmds) = verify.get("testCommands").and_then(Value::as_array) {
            cfg.verify.test_commands = cmds
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
        }
        if let Some(t) = verify.get("timeoutSecs").and_then(Value::as_u64) {
            cfg.verify.timeout_secs = t.clamp(10, 86_400);
        }
    }
    if let Some(agents) = obj.get("agents").and_then(Value::as_object) {
        for (name, value) in agents {
            let Some(role) = crate::subagent::AgentRole::parse(name) else {
                continue;
            };
            let entry = cfg.agents.entry(role.as_str().to_string()).or_default();
            if let Some(model) = value.get("model").and_then(Value::as_str) {
                entry.model = Some(model.trim().to_string());
            }
            if let Some(fallbacks) = value.get("fallbacks").and_then(Value::as_array) {
                entry.fallbacks = fallbacks
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            if let Some(n) = value.get("maxSteps").and_then(Value::as_u64) {
                entry.max_steps = Some((n as u32).clamp(1, 200));
            }
            if let Some(n) = value.get("maxToolCalls").and_then(Value::as_u64) {
                entry.max_tool_calls = Some((n as u32).clamp(1, 1000));
            }
            if let Some(n) = value.get("timeoutSecs").and_then(Value::as_u64) {
                entry.timeout_secs = Some(n.clamp(10, 86_400));
            }
            if let Some(n) = value.get("tokenBudget").and_then(Value::as_u64) {
                entry.token_budget = Some(n.clamp(1000, 50_000_000));
            }
            if let Some(tools) = value.get("tools").and_then(Value::as_array) {
                entry.tools = Some(
                    tools
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                );
            }
        }
    }
    if let Some(workspaces) = obj.get("workspaces").and_then(Value::as_object) {
        if let Some(mode) = workspaces.get("isolation").and_then(Value::as_str) {
            if let Some(parsed) = crate::workspace::IsolationMode::parse(mode) {
                cfg.workspaces.isolation = parsed;
            }
        }
        if let Some(b) = workspaces.get("parallelWrites").and_then(Value::as_bool) {
            cfg.workspaces.parallel_writes = b;
        }
        if let Some(b) = workspaces.get("keep").and_then(Value::as_bool) {
            cfg.workspaces.keep = b;
        }
        if let Some(n) = workspaces.get("maxParallelWrites").and_then(Value::as_u64) {
            cfg.workspaces.max_parallel_writes = (n as usize).clamp(1, 8);
        }
    }
    if let Some(review) = obj.get("review").and_then(Value::as_object) {
        let raw = review
            .get("gate")
            .or_else(|| review.get("reviewGate"))
            .and_then(Value::as_str);
        if let Some(policy) = raw.and_then(crate::review::GatePolicy::parse) {
            cfg.review_gate = policy;
        }
    }
    if let Some(mcp) = obj.get("mcp") {
        if let Some(b) = mcp.get("enabled").and_then(Value::as_bool) {
            cfg.mcp.enabled = b;
        }
        if let Some(servers) = mcp.get("servers").and_then(Value::as_object) {
            for (name, value) in servers {
                let mut server = McpServerSettings {
                    name: name.clone(),
                    ..McpServerSettings::default()
                };
                if let Some(command) = value.get("command").and_then(Value::as_str) {
                    server.command = command.trim().to_string();
                }
                if let Some(args) = value.get("args").and_then(Value::as_array) {
                    server.args = args
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                }
                if let Some(env) = value.get("env").and_then(Value::as_object) {
                    for (key, val) in env {
                        if let Some(val) = val.as_str() {
                            server.env.insert(key.clone(), val.to_string());
                        }
                    }
                }
                if let Some(cwd) = value.get("cwd").and_then(Value::as_str) {
                    server.cwd = Some(cwd.to_string());
                }
                if let Some(b) = value.get("enabled").and_then(Value::as_bool) {
                    server.enabled = b;
                }
                if let Some(tools) = value.get("allowTools").and_then(Value::as_array) {
                    server.allow_tools = tools
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                }
                if let Some(tools) = value.get("denyTools").and_then(Value::as_array) {
                    server.deny_tools = tools
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                }
                if let Some(b) = value.get("requireApproval").and_then(Value::as_bool) {
                    server.require_approval = b;
                }
                if let Some(n) = value.get("timeoutSecs").and_then(Value::as_u64) {
                    server.timeout_secs = n.clamp(1, 3600);
                }
                if server.command.is_empty() {
                    continue;
                }
                cfg.mcp.servers.push(server);
            }
        }
    }
    if let Some(providers) = obj.get("providers").and_then(Value::as_object) {
        for (id, pv) in providers {
            let profile = cfg.providers.entry(id.clone()).or_default();
            if let Some(u) = pv.get("baseUrl").and_then(Value::as_str) {
                profile.base_url = Some(u.to_string());
            }
            if let Some(k) = pv.get("apiKey").and_then(Value::as_str) {
                profile.api_key = Some(k.to_string());
            }
            if let Some(k) = pv.get("kind").and_then(Value::as_str) {
                profile.kind = Some(k.to_string());
            }
            if let Some(m) = pv.get("toolMode").and_then(Value::as_str) {
                profile.tool_mode = Some(m.to_string());
            }
            if let Some(t) = pv.get("timeoutSecs").and_then(Value::as_u64) {
                profile.timeout_secs = Some(t.clamp(5, 86_400));
            }
            if let Some(w) = pv.get("contextWindow").and_then(Value::as_u64) {
                profile.context_window = Some(w.max(1000));
            }
        }
    }
}

fn parse_env_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| {
            matches!(
                v.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_qualified_model() {
        let cfg = Config::default();
        let m = cfg
            .resolve_model(Some("anthropic/claude-sonnet-4-5-20250929"))
            .unwrap();
        assert_eq!(m.def.id, "anthropic");
        assert_eq!(m.model, "claude-sonnet-4-5-20250929");
    }

    #[test]
    fn resolve_openrouter_slashes_kept() {
        let cfg = Config::default();
        let m = cfg
            .resolve_model(Some("openrouter/anthropic/claude-sonnet-4-5"))
            .unwrap();
        assert_eq!(m.def.id, "openrouter");
        assert_eq!(m.model, "anthropic/claude-sonnet-4-5");
    }

    #[test]
    fn multi_agent_settings_are_parsed_with_bounds() {
        let json = serde_json::json!({
            "subagents": { "enabled": true, "maxParallel": 99, "timeoutSecs": 1 },
            "agents": {
                "coding": { "model": "mock/code", "maxSteps": 500, "tokenBudget": 10 },
                "review": { "model": "mock/review", "tools": ["read", "grep"] },
                "not-a-role": { "model": "mock/x" }
            },
            "workspaces": { "isolation": "worktree", "parallelWrites": true, "maxParallelWrites": 99 },
            "review": { "gate": "blocking" },
            "mcp": {
                "enabled": true,
                "servers": {
                    "fs": { "command": "mcp-fs", "args": ["--root", "."], "denyTools": ["delete"], "requireApproval": false },
                    "broken": { "args": [] }
                }
            }
        });
        let mut cfg = Config::default();
        apply_settings(&mut cfg, &json);

        assert_eq!(cfg.subagents.max_parallel, 8, "clamped");
        assert_eq!(cfg.subagents.timeout_secs, 10, "clamped");
        let coding = cfg.agents.get("coding").expect("coding overrides");
        assert_eq!(coding.model.as_deref(), Some("mock/code"));
        assert_eq!(coding.max_steps, Some(200), "clamped");
        assert_eq!(coding.token_budget, Some(1000), "clamped");
        assert!(!cfg.agents.contains_key("not-a-role"));
        assert_eq!(
            cfg.agents["review"].tools.as_deref(),
            Some(&["read".to_string(), "grep".to_string()][..])
        );

        assert_eq!(cfg.workspaces.max_parallel_writes, 8, "clamped");
        assert!(cfg.workspaces.parallel_writes);
        assert_eq!(cfg.workspaces.isolation.as_str(), "worktree");
        assert_eq!(cfg.review_gate.as_str(), "blocking");

        assert_eq!(
            cfg.mcp.servers.len(),
            1,
            "a server without a command is skipped"
        );
        let server = &cfg.mcp.servers[0];
        assert_eq!(server.name, "fs");
        assert_eq!(server.deny_tools, vec!["delete".to_string()]);
        assert!(!server.require_approval);
        assert_eq!(server.args, vec!["--root".to_string(), ".".to_string()]);
    }

    #[test]
    fn routing_selects_the_task_model_and_falls_back() {
        let mut cfg = Config::default();
        cfg.routing.planning = Some("mock/plan".into());
        cfg.routing.review = Some("mock/echo".into());
        let planning = cfg
            .resolve_task_model(TaskKind::Planning, Some("mock/tools"))
            .unwrap();
        assert_eq!(planning.id(), "mock/plan");
        let review = cfg
            .resolve_task_model(TaskKind::Review, Some("mock/tools"))
            .unwrap();
        assert_eq!(review.id(), "mock/echo");
        let implementation = cfg
            .resolve_task_model(TaskKind::Implementation, Some("mock/tools"))
            .unwrap();
        assert_eq!(implementation.id(), "mock/tools");
    }

    #[test]
    fn project_root_detects_harmus_dir() {
        let dir = std::env::temp_dir().join(format!("harmus-test-{}", crate::util::short_id()));
        std::fs::create_dir_all(dir.join(".harmus")).unwrap();
        assert_eq!(find_project_root(&dir), dir);
        // Nested dir still resolves to root.
        std::fs::create_dir_all(dir.join("sub/sub")).unwrap();
        assert_eq!(find_project_root(&dir.join("sub/sub")), dir);
    }
}
