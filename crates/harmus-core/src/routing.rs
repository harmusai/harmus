//! Model routing for specialized agents.
//!
//! A role resolves to a [`Route`]: a primary model, optional fallbacks, the
//! capability record for that model, and the effective limits. Routing is
//! explicit — a role never silently switches to a model that cannot do the
//! job:
//!
//! - if a role uses tools and the model does not support tool calling, routing
//!   fails with an actionable error instead of dispatching the task;
//! - if the context window is smaller than the configured output budget, the
//!   route is refused;
//! - fallbacks are only used when the primary provider returns an error, and
//!   the switch is recorded so a report can show it happened.
//!
//! Token usage is always accounted per task. Cost is only reported when the
//! provider supplies it; no price table is invented here.

use crate::config::{Config, ResolvedModel, TaskKind};
use crate::providers::{ChatRequest, Provider};
use crate::subagent::AgentRole;
use crate::types::{AssistantTurn, ModelCapabilities, ModelInfo, StreamEvent, Usage};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// A resolved routing decision for one role.
#[derive(Debug, Clone)]
pub struct Route {
    pub role: AgentRole,
    pub primary: ResolvedModel,
    pub fallbacks: Vec<ResolvedModel>,
    pub capabilities: ModelCapabilities,
    /// Task kind the role maps to, for reporting.
    pub task_kind: TaskKind,
    /// True when the role is a write role and therefore needs tool calling.
    pub needs_tools: bool,
}

impl Route {
    pub fn model_id(&self) -> String {
        self.primary.id()
    }

    pub fn fallback_ids(&self) -> Vec<String> {
        self.fallbacks.iter().map(ResolvedModel::id).collect()
    }

    /// Instantiate the provider chain for this route.
    pub fn provider(&self) -> Box<dyn Provider> {
        let mut chain: Vec<Box<dyn Provider>> = vec![crate::agent::provider_for(&self.primary)];
        for fallback in &self.fallbacks {
            chain.push(crate::agent::provider_for(fallback));
        }
        if chain.len() == 1 {
            return chain.pop().expect("one provider");
        }
        Box::new(FailoverProvider::new(chain))
    }
}

/// The task kind a role routes through.
pub fn task_kind_for(role: AgentRole) -> TaskKind {
    match role {
        AgentRole::Planning | AgentRole::Architecture => TaskKind::Planning,
        AgentRole::Review | AgentRole::Security => TaskKind::Review,
        AgentRole::Research => TaskKind::Planning,
        AgentRole::Coding
        | AgentRole::Frontend
        | AgentRole::Backend
        | AgentRole::Testing
        | AgentRole::Debugging
        | AgentRole::Documentation => TaskKind::Implementation,
    }
}

/// Resolve the route for a role, enforcing capability requirements.
///
/// `session_model` is the model the session runs on; a role without an
/// explicit model inherits it, so a single-model setup keeps working.
pub fn resolve_route(
    config: &Config,
    role: AgentRole,
    session_model: Option<&str>,
) -> Result<Route, String> {
    let profile = crate::subagent::RoleProfile::for_config(config, role);
    let task_kind = task_kind_for(role);
    let requested = profile
        .model
        .clone()
        .or_else(|| config.routing.for_task(task_kind).map(str::to_string))
        .or_else(|| session_model.map(str::to_string))
        .or_else(|| config.model.clone());
    let primary = config
        .resolve_model(requested.as_deref())
        .map_err(|error| format!("cannot route the {} agent: {error}", role.as_str()))?;
    let capabilities = config.capabilities_for(&primary);
    let needs_tools = !profile.tools.is_empty() || role.writes_files();
    check_capabilities(role, &primary, &capabilities, config, needs_tools)?;

    let mut fallbacks = Vec::new();
    for id in &profile.fallbacks {
        let resolved = match config.resolve_model(Some(id)) {
            Ok(resolved) => resolved,
            Err(error) => {
                return Err(format!(
                    "the fallback model `{id}` for {} cannot be resolved: {error}",
                    role.as_str()
                ))
            }
        };
        let caps = config.capabilities_for(&resolved);
        check_capabilities(role, &resolved, &caps, config, needs_tools)?;
        if resolved.id() != primary.id() {
            fallbacks.push(resolved);
        }
    }
    Ok(Route {
        role,
        primary,
        fallbacks,
        capabilities,
        task_kind,
        needs_tools,
    })
}

/// Resolve a route only when the configuration asked for one.
///
/// `None` means "use the provider the caller already built" (normally the
/// session model). That keeps a single-model setup unchanged while still
/// validating every explicitly assigned role model.
pub fn explicit_route(
    config: &Config,
    role: AgentRole,
    session_model: Option<&str>,
) -> Result<Option<Route>, String> {
    let profile = crate::subagent::RoleProfile::for_config(config, role);
    let configured = profile.model.is_some()
        || config.routing.for_task(task_kind_for(role)).is_some()
        || !profile.fallbacks.is_empty();
    if !configured {
        return Ok(None);
    }
    resolve_route(config, role, session_model).map(Some)
}

fn check_capabilities(
    role: AgentRole,
    resolved: &ResolvedModel,
    capabilities: &ModelCapabilities,
    config: &Config,
    needs_tools: bool,
) -> Result<(), String> {
    if needs_tools && !capabilities.tools {
        return Err(format!(
            "the model `{}` does not support tool calling, which the {} agent requires; assign a tool-capable model with `agents.{}.model`",
            resolved.id(),
            role.as_str(),
            role.as_str()
        ));
    }
    if let Some(window) = capabilities.context {
        if window <= config.max_output_tokens as u64 {
            return Err(format!(
                "the model `{}` has a {window}-token context window, too small for a {}-token output budget; lower maxOutputTokens or choose another model",
                resolved.id(),
                config.max_output_tokens
            ));
        }
    }
    Ok(())
}

/// A provider chain that falls back on provider errors.
///
/// Fallback happens only for an error returned by the provider, never for a
/// cancellation, and never silently: the number of switches and the provider
/// that answered are recorded.
pub struct FailoverProvider {
    providers: Vec<Box<dyn Provider>>,
    switches: AtomicUsize,
    last: std::sync::Mutex<String>,
}

impl FailoverProvider {
    pub fn new(providers: Vec<Box<dyn Provider>>) -> FailoverProvider {
        let last = providers
            .first()
            .map(|provider| provider.id().to_string())
            .unwrap_or_default();
        FailoverProvider {
            providers,
            switches: AtomicUsize::new(0),
            last: std::sync::Mutex::new(last),
        }
    }

    /// How many times the chain moved to a fallback.
    pub fn switches(&self) -> usize {
        self.switches.load(Ordering::Relaxed)
    }

    /// Provider that produced the last answer.
    pub fn last_provider(&self) -> String {
        self.last.lock().unwrap().clone()
    }
}

impl Provider for FailoverProvider {
    fn id(&self) -> &str {
        self.providers
            .first()
            .map(|provider| provider.id())
            .unwrap_or("failover")
    }

    fn api_base(&self) -> &str {
        self.providers
            .first()
            .map(|provider| provider.api_base())
            .unwrap_or("")
    }

    fn list_models(&self) -> Result<Vec<ModelInfo>, String> {
        match self.providers.first() {
            Some(provider) => provider.list_models(),
            None => Ok(Vec::new()),
        }
    }

    fn chat(
        &self,
        req: &ChatRequest<'_>,
        emit: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<AssistantTurn, String> {
        let mut errors: Vec<String> = Vec::new();
        for (index, provider) in self.providers.iter().enumerate() {
            if index > 0 {
                self.switches.fetch_add(1, Ordering::Relaxed);
            }
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            match provider.chat(req, emit, cancel) {
                Ok(turn) => {
                    *self.last.lock().unwrap() = provider.id().to_string();
                    if index > 0 {
                        // Tell the caller through the event stream that the
                        // answer came from a fallback, so a report can show it.
                        emit(StreamEvent::Notice(format!(
                            "provider `{}` failed; answered by fallback `{}`",
                            self.providers[0].id(),
                            provider.id()
                        )));
                    }
                    return Ok(turn);
                }
                Err(error) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(error);
                    }
                    errors.push(format!("{}: {error}", provider.id()));
                }
            }
        }
        Err(format!(
            "every provider in the route failed: {}",
            errors.join("; ")
        ))
    }
}

/// Token accounting per role for one orchestration run.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleUsage {
    pub role: String,
    pub model: String,
    #[serde(default)]
    pub tasks: usize,
    #[serde(default)]
    pub fallbacks: usize,
    #[serde(default)]
    pub usage: Usage,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentRoleSettings;
    use crate::types::ModelInfo;

    fn config_with(role: AgentRole, settings: AgentRoleSettings) -> Config {
        let mut config = Config::default();
        config.agents.insert(role.as_str().to_string(), settings);
        config
    }

    #[test]
    fn role_route_uses_the_configured_model() {
        let config = config_with(
            AgentRole::Coding,
            AgentRoleSettings {
                model: Some("mock/coder".into()),
                ..AgentRoleSettings::default()
            },
        );
        let route = resolve_route(&config, AgentRole::Coding, Some("mock/echo")).unwrap();
        assert_eq!(route.model_id(), "mock/coder");
        assert_eq!(route.fallbacks.len(), 0);
    }

    #[test]
    fn role_route_inherits_the_session_model() {
        let config = Config::default();
        let route = resolve_route(&config, AgentRole::Research, Some("mock/echo")).unwrap();
        assert_eq!(route.model_id(), "mock/echo");
    }

    #[test]
    fn a_tool_less_model_is_refused_for_write_roles() {
        let mut config = Config::default();
        config
            .providers
            .entry("notools".into())
            .or_default()
            .tool_mode = Some("disabled".into());
        config.providers.get_mut("notools").unwrap().base_url =
            Some("http://localhost:9/v1".into());
        let error = resolve_route(&config, AgentRole::Coding, Some("notools/model")).unwrap_err();
        assert!(error.contains("does not support tool calling"), "{error}");
        // A read-only role still needs its inspection tools.
        let error = resolve_route(&config, AgentRole::Research, Some("notools/model")).unwrap_err();
        assert!(error.contains("does not support tool calling"), "{error}");
    }

    #[test]
    fn a_tiny_context_window_is_refused() {
        let mut config = Config {
            max_output_tokens: 8192,
            ..Config::default()
        };
        config
            .providers
            .entry("tiny".into())
            .or_default()
            .context_window = Some(4096);
        config.providers.get_mut("tiny").unwrap().base_url = Some("http://localhost:9/v1".into());
        let error = resolve_route(&config, AgentRole::Research, Some("tiny/m")).unwrap_err();
        assert!(error.contains("context window"), "{error}");
    }

    #[test]
    fn fallbacks_are_resolved_and_deduplicated() {
        let config = config_with(
            AgentRole::Review,
            AgentRoleSettings {
                model: Some("mock/review".into()),
                fallbacks: vec!["mock/backup".into(), "mock/review".into()],
                ..AgentRoleSettings::default()
            },
        );
        let route = resolve_route(&config, AgentRole::Review, None).unwrap();
        assert_eq!(route.model_id(), "mock/review");
        assert_eq!(route.fallback_ids(), vec!["mock/backup".to_string()]);
    }

    struct Failing;
    impl Provider for Failing {
        fn id(&self) -> &str {
            "failing"
        }
        fn api_base(&self) -> &str {
            "mock://failing"
        }
        fn list_models(&self) -> Result<Vec<ModelInfo>, String> {
            Ok(vec![])
        }
        fn chat(
            &self,
            _req: &ChatRequest<'_>,
            _emit: &mut dyn FnMut(StreamEvent),
            _cancel: &AtomicBool,
        ) -> Result<AssistantTurn, String> {
            Err("502 bad gateway".into())
        }
    }

    struct Working;
    impl Provider for Working {
        fn id(&self) -> &str {
            "working"
        }
        fn api_base(&self) -> &str {
            "mock://working"
        }
        fn list_models(&self) -> Result<Vec<ModelInfo>, String> {
            Ok(vec![])
        }
        fn chat(
            &self,
            _req: &ChatRequest<'_>,
            _emit: &mut dyn FnMut(StreamEvent),
            _cancel: &AtomicBool,
        ) -> Result<AssistantTurn, String> {
            Ok(AssistantTurn {
                text: "from fallback".into(),
                ..AssistantTurn::default()
            })
        }
    }

    #[test]
    fn failover_provider_switches_and_records_it() {
        let provider = FailoverProvider::new(vec![Box::new(Failing), Box::new(Working)]);
        let mut events = Vec::new();
        let cancel = AtomicBool::new(false);
        let request = ChatRequest {
            messages: &[],
            system: "",
            tools: &[],
            max_tokens: 16,
        };
        let turn = provider
            .chat(&request, &mut |event| events.push(event), &cancel)
            .unwrap();
        assert_eq!(turn.text, "from fallback");
        assert_eq!(provider.switches(), 1);
        assert_eq!(provider.last_provider(), "working");
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Notice(text) if text.contains("fallback")
        )));
    }

    #[test]
    fn failover_provider_reports_every_error() {
        let provider = FailoverProvider::new(vec![Box::new(Failing), Box::new(Failing)]);
        let cancel = AtomicBool::new(false);
        let request = ChatRequest {
            messages: &[],
            system: "",
            tools: &[],
            max_tokens: 16,
        };
        let error = provider.chat(&request, &mut |_| {}, &cancel).unwrap_err();
        assert!(error.contains("502"), "{error}");
    }

    #[test]
    fn cancellation_does_not_trigger_failover() {
        let provider = FailoverProvider::new(vec![Box::new(Failing), Box::new(Working)]);
        let cancel = AtomicBool::new(true);
        let request = ChatRequest {
            messages: &[],
            system: "",
            tools: &[],
            max_tokens: 16,
        };
        assert!(provider.chat(&request, &mut |_| {}, &cancel).is_err());
        assert_eq!(provider.switches(), 0);
    }
}
