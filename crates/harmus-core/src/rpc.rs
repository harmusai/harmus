//! JSON-RPC 2.0 server over stdio (one JSON object per line).
//!
//! The TypeScript host (the `harmus` CLI, built on Bun) drives the core
//! through this protocol: it creates and resumes sessions, streams events,
//! answers approval prompts, cancels turns, and executes plugin tools.

use crate::agent::{run_planning_turn, run_turn, AgentEvent, AgentHooks, ExternalTool};
use crate::config::{instantiate, Config, TaskKind};
use crate::context::{load_context_files, load_context_report};
use crate::orchestrator as orchestration;
use crate::security::ApprovalRequest;
use crate::session::{self, Session};
use crate::system::build_system_prompt_for;
use crate::tools::ToolResult;
use crate::types::{ToolCall, ToolSpec};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const EXTERNAL_TOOL_TIMEOUT: Duration = Duration::from_secs(300);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

pub struct RpcState {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Pending core→client requests (external tools and approvals).
    pending: Mutex<HashMap<u64, mpsc::Sender<Value>>>,
    /// Sessions with a turn in flight.
    running: Mutex<HashSet<String>>,
    out: Arc<Mutex<std::io::Stdout>>,
    next_id: AtomicU64,
    shutdown: Arc<AtomicBool>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// Live MCP connections, one per session, reused across turns.
    mcp: Mutex<HashMap<String, Arc<crate::mcp::McpRegistry>>>,
}

impl RpcState {
    fn write(&self, v: &Value) {
        let mut out = self.out.lock().unwrap();
        let _ = writeln!(out, "{v}");
        let _ = out.flush();
    }

    fn notify_event(&self, session_id: &str, event: AgentEvent) {
        self.write(&json!({
            "jsonrpc": "2.0",
            "method": "harmus/event",
            "params": { "sessionId": session_id, "event": event.to_json() }
        }));
    }

    /// Send a core→client request and wait for the response.
    /// The MCP registry for a session, started on first use and reused for
    /// later turns so external servers are not respawned per message.
    fn mcp_registry(
        &self,
        session_id: &str,
        config: &Config,
    ) -> Option<Arc<crate::mcp::McpRegistry>> {
        if !config.mcp.enabled {
            return None;
        }
        let mut registries = self.mcp.lock().unwrap();
        Some(Arc::clone(
            registries.entry(session_id.to_string()).or_insert_with(|| {
                Arc::new(crate::mcp::McpRegistry::from_config(
                    config,
                    &config.project_root,
                ))
            }),
        ))
    }

    fn shutdown_mcp(&self) {
        let registries = {
            let mut guard = self.mcp.lock().unwrap();
            std::mem::take(&mut *guard)
        };
        for registry in registries.values() {
            registry.shutdown();
        }
    }

    fn request_client(&self, method: &str, params: Value, timeout: Duration) -> Option<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        match rx.recv_timeout(timeout) {
            Ok(response) => response.get("result").cloned(),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                None
            }
        }
    }
}

/// Side table of external tool definitions per session.
fn external_specs() -> &'static Mutex<HashMap<String, Vec<ExternalTool>>> {
    static SPECS: OnceLock<Mutex<HashMap<String, Vec<ExternalTool>>>> = OnceLock::new();
    SPECS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Run the stdio JSON-RPC server. Returns process exit code.
pub fn serve() -> i32 {
    let state = Arc::new(RpcState {
        sessions: Mutex::new(HashMap::new()),
        pending: Mutex::new(HashMap::new()),
        running: Mutex::new(HashSet::new()),
        out: Arc::new(Mutex::new(std::io::stdout())),
        next_id: AtomicU64::new(1),
        shutdown: Arc::new(AtomicBool::new(false)),
        threads: Mutex::new(Vec::new()),
        mcp: Mutex::new(HashMap::new()),
    });

    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        line.clear();
        match stdin.lock().read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                state.write(&json!({
                    "jsonrpc": "2.0", "id": Value::Null,
                    "error": { "code": -32700, "message": "parse error" }
                }));
                continue;
            }
        };

        // Response to a core→client request.
        if msg.get("method").is_none() && msg.get("id").map(|i| !i.is_null()).unwrap_or(false) {
            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                if let Some(tx) = state.pending.lock().unwrap().remove(&id) {
                    let _ = tx.send(msg);
                }
            }
            continue;
        }

        // Notification (method, no id): ignored.
        if msg.get("id").map(Value::is_null).unwrap_or(true) && msg.get("method").is_some() {
            continue;
        }

        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let state2 = Arc::clone(&state);

        let handle = std::thread::spawn(move || {
            let result = handle_request(&state2, &method, &params);
            let response = match result {
                Ok(v) => json!({ "jsonrpc": "2.0", "id": id, "result": v }),
                Err(msg) => {
                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": msg } })
                }
            };
            state2.write(&response);
        });
        {
            let mut ts = state.threads.lock().unwrap();
            ts.retain(|t| !t.is_finished());
            ts.push(handle);
        }

        if state.shutdown.load(Ordering::Relaxed) {
            break;
        }
    }
    let workers: Vec<_> = state.threads.lock().unwrap().drain(..).collect();
    for w in workers {
        let _ = w.join();
    }
    0
}

fn param_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

fn cwd_of(params: &Value) -> std::path::PathBuf {
    let cwd = param_str(params, "cwd")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    crate::util::absolute(&cwd)
}

fn external_tools_from_params(params: &Value) -> Result<Vec<ExternalTool>, String> {
    let mut external: Vec<ExternalTool> = Vec::new();
    if let Some(tools) = params.get("tools").and_then(Value::as_array) {
        for t in tools {
            let name = t.get("name").and_then(Value::as_str).unwrap_or_default();
            if name.is_empty() {
                return Err("external tool requires a name".into());
            }
            if crate::tools::is_builtin(name) {
                return Err(format!(
                    "external tool name `{name}` collides with a built-in tool"
                ));
            }
            external.push(ExternalTool {
                spec: ToolSpec {
                    name: name.to_string(),
                    description: t
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("A plugin tool.")
                        .to_string(),
                    input_schema: t
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({ "type": "object" })),
                },
            });
        }
    }
    Ok(external)
}

fn session_json(session: &Session) -> Value {
    let usage = session.usage_snapshot();
    let tokens = crate::compact::history_tokens(&session.messages(), &session.system_prompt);
    let window = session.context_window();
    json!({
        "id": session.id,
        "path": session.path.to_string_lossy(),
        "model": session.model_id(),
        "name": session.name(),
        "cwd": session.cwd.to_string_lossy(),
        "root": session.root.to_string_lossy(),
        "messages": session.message_count(),
        "usage": usage,
        "estimatedTokens": tokens,
        "contextWindow": window,
        "contextPercent": if window > 0 { (tokens as f64 / window as f64 * 100.0).min(999.0) } else { 0.0 },
        "plan": session.plan().map(|p| p.to_json()),
        "taskSummary": session.task_summary(),
        "tasks": session.task_list(),
        "currentTask": session.current_task(),
        "changes": session.changes(),
        "verification": session.verification(),
        "checkpointError": session.checkpoint_error(),
        "paused": session.is_paused(),
        "pausedMs": session.paused_ms(),
        "orchestration": session.orchestration_state(),
    })
}

fn session_by_id(state: &Arc<RpcState>, id: &str) -> Result<Arc<Session>, String> {
    state
        .sessions
        .lock()
        .unwrap()
        .get(id)
        .cloned()
        .ok_or_else(|| format!("unknown session {id}"))
}

fn handle_request(state: &Arc<RpcState>, method: &str, params: &Value) -> Result<Value, String> {
    match method {
        "initialize" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let model = config
                .resolve_model(None)
                .map(|m| m.id())
                .unwrap_or_else(|e| format!("unresolved: {e}"));
            Ok(json!({
                "protocol": 1,
                "version": crate::VERSION,
                "product": crate::PRODUCT,
                "vendor": crate::VENDOR,
                "agentDir": crate::AGENT_DIR,
                "globalDir": crate::util::global_agent_dir().to_string_lossy(),
                "model": model,
                "capabilities": ["plan", "resume", "compact", "verify", "git", "approvals", "review", "checkpoints", "tasks", "workflows", "skills", "memory", "repo", "routing", "subagents", "agents", "workspaces", "integration", "artifacts", "mcp"],
            }))
        }
        "ping" => Ok(json!("pong")),
        "shutdown" => {
            state.shutdown.store(true, Ordering::Relaxed);
            state.shutdown_mcp();
            Ok(json!("bye"))
        }
        "models.list" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let mut all: Vec<Value> = Vec::new();
            for def in config.provider_defs() {
                if let Some(p) = param_str(params, "provider") {
                    if p != def.id {
                        continue;
                    }
                }
                let resolved = crate::config::ResolvedModel {
                    def: def.clone(),
                    model: String::new(),
                };
                let provider = instantiate(&resolved);
                if let Ok(models) = provider.list_models() {
                    for m in models.into_iter().filter(|m| !m.model.is_empty()).take(200) {
                        let mut value = serde_json::to_value(&m).unwrap_or_else(|_| json!({}));
                        value["tools"] = json!(def.tools_enabled());
                        all.push(value);
                    }
                }
            }
            if let Some(mock) = crate::providers::mock::try_instantiate_mock("mock/echo") {
                if let Ok(models) = mock.list_models() {
                    for m in models {
                        let mut value = serde_json::to_value(&m).unwrap_or_else(|_| json!({}));
                        value["tools"] = json!(true);
                        all.push(value);
                    }
                }
            }
            if let Some(query) = param_str(params, "query") {
                let q = query.to_lowercase();
                all.retain(|m| {
                    m.get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(&q)
                        || m.get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_lowercase()
                            .contains(&q)
                });
            }
            all.sort_by(|a, b| {
                let key = |v: &Value| {
                    (
                        v.get("provider")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        v.get("model")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    )
                };
                key(a).cmp(&key(b))
            });
            Ok(json!({ "models": all }))
        }
        "model.resolve" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let resolved = config.resolve_model(param_str(params, "model"))?;
            Ok(json!({
                "id": resolved.id(),
                "provider": resolved.def.id,
                "model": resolved.model,
                "kind": resolved.kind(),
                "baseUrl": resolved.def.base_url,
                "contextWindow": config.context_window_for(&resolved),
                "tools": resolved.def.tools_enabled(),
                "toolMode": resolved.def.tool_mode,
                "maxOutputTokens": config.max_output_tokens,
                "timeoutSecs": resolved.def.timeout_secs,
                "capabilities": config.capabilities_for(&resolved),
            }))
        }
        "model.info" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let resolved = config.resolve_model(param_str(params, "model"))?;
            Ok(json!({
                "id": resolved.id(),
                "provider": resolved.def.id,
                "model": resolved.model,
                "kind": resolved.kind(),
                "contextWindow": config.context_window_for(&resolved),
                "tools": resolved.def.tools_enabled(),
                "streaming": true,
                "maxOutputTokens": config.max_output_tokens,
                "capabilities": config.capabilities_for(&resolved),
            }))
        }
        "provider.test" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let resolved = config.resolve_model(param_str(params, "model"))?;
            let provider = crate::agent::provider_for(&resolved);
            let started = Instant::now();
            let messages = vec![crate::types::Message::user_text(
                "Reply with the single word OK.",
            )];
            let request = crate::providers::ChatRequest {
                messages: &messages,
                system: "You are a connection test.",
                tools: &[],
                max_tokens: 16,
            };
            let cancel = AtomicBool::new(false);
            let mut emit = |_event: crate::types::StreamEvent| {};
            match provider.chat(&request, &mut emit, &cancel) {
                Ok(turn) => Ok(json!({
                    "ok": true,
                    "model": resolved.id(),
                    "latencyMs": started.elapsed().as_millis() as u64,
                    "text": crate::util::truncate_str(turn.text.trim(), 200),
                    "usage": turn.usage,
                })),
                Err(e) => Ok(json!({
                    "ok": false,
                    "model": resolved.id(),
                    "latencyMs": started.elapsed().as_millis() as u64,
                    "error": crate::security::redact_secrets(&e),
                })),
            }
        }
        "tools.list" => {
            let tools: Vec<Value> = crate::tools::builtin_tools()
                .iter()
                .map(|t| t.spec())
                .map(|s| json!({ "name": s.name, "description": s.description, "inputSchema": s.input_schema }))
                .collect();
            Ok(json!({ "tools": tools }))
        }
        "context.load" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let budget = config
                .resolve_task_model(TaskKind::Implementation, None)
                .ok()
                .map(|resolved| config.context_window_for(&resolved))
                .unwrap_or(0);
            let report = load_context_report(&cwd, budget);
            let files: Vec<Value> = report
                .files
                .iter()
                .map(|f| {
                    json!({
                        "path": f.path.to_string_lossy(),
                        "role": f.role,
                        "bytes": f.bytes(),
                        "tokens": f.tokens(),
                    })
                })
                .collect();
            let omitted: Vec<Value> = report
                .omitted
                .iter()
                .map(|o| {
                    json!({
                        "path": o.path.to_string_lossy(),
                        "role": o.role,
                        "reason": o.reason,
                    })
                })
                .collect();
            Ok(json!({
                "files": files,
                "omitted": omitted,
                "totalBytes": report.total_bytes,
                "totalTokens": report.total_tokens,
                "budgetTokens": report.budget_tokens,
                "budgetPercent": report.budget_percent(),
            }))
        }
        "config.get" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let providers: Vec<Value> = config
                .provider_defs()
                .iter()
                .map(|d| {
                    json!({
                        "id": d.id,
                        "kind": d.kind,
                        "baseUrl": d.base_url,
                        "builtin": d.builtin,
                        "hasKey": d.api_key.is_some(),
                        "tools": d.tools_enabled(),
                        "toolMode": d.tool_mode,
                        "timeoutSecs": d.timeout_secs,
                    })
                })
                .collect();
            let profile = crate::verify::detect(&config.project_root, &config.verify);
            Ok(json!({
                "model": config.model,
                "defaultProvider": config.default_provider,
                "confirmBash": config.confirm_bash,
                "allowDestructive": config.allow_destructive,
                "allowOutsideWorkspace": config.allow_outside_workspace,
                "maxTurns": config.max_turns,
                "maxRepeatedCalls": config.max_repeated_calls,
                "requestTimeout": config.request_timeout_secs,
                "bashTimeout": config.bash_timeout_secs,
                "maxOutputTokens": config.max_output_tokens,
                "context": {
                    "window": config.context_window,
                    "compactThreshold": config.compact_threshold,
                    "compactKeepRecent": config.compact_keep_recent,
                },
                "verify": {
                    "auto": config.verify.auto,
                    "commands": config.verify.commands,
                    "testCommands": config.verify.test_commands,
                    "timeoutSecs": config.verify.timeout_secs,
                    "detected": {
                        "kind": profile.kind,
                        "commands": profile.verify_commands,
                        "testCommands": profile.test_commands,
                    },
                },
                "routing": {
                    "planning": config.routing.planning,
                    "implementation": config.routing.implementation,
                    "review": config.routing.review,
                    "summarization": config.routing.summarization,
                },
                "subagents": {
                    "enabled": config.subagents.enabled,
                    "maxDelegations": config.subagents.max_delegations,
                    "maxSteps": config.subagents.max_steps,
                    "maxParallel": config.subagents.max_parallel,
                    "allowImplementation": config.subagents.allow_implementation,
                    "timeoutSecs": config.subagents.timeout_secs,
                },
                "agents": crate::subagent::AgentRole::ALL
                    .iter()
                    .map(|role| {
                        let profile = crate::subagent::RoleProfile::for_config(&config, *role);
                        json!({
                            "role": role.as_str(),
                            "model": profile.model,
                            "fallbacks": profile.fallbacks,
                            "maxSteps": profile.max_steps,
                            "tokenBudget": profile.token_budget,
                            "timeoutSecs": profile.timeout_secs,
                        })
                    })
                    .collect::<Vec<_>>(),
                "workspaces": {
                    "isolation": config.workspaces.isolation.as_str(),
                    "parallelWrites": config.workspaces.parallel_writes,
                    "maxParallelWrites": config.workspaces.max_parallel_writes,
                    "keep": config.workspaces.keep,
                    "available": orchestration::isolation_available(&config.project_root),
                },
                "mcp": {
                    "enabled": config.mcp.enabled,
                    "servers": config
                        .mcp
                        .servers
                        .iter()
                        .map(|server| json!({
                            "name": server.name,
                            "enabled": server.enabled,
                            "requireApproval": server.require_approval,
                        }))
                        .collect::<Vec<_>>(),
                },
                "review": {
                    "gate": config.review_gate.as_str(),
                },
                "security": {
                    "autonomy": config.autonomy.as_str(),
                    "approvals": config.confirm_bash,
                    "redactSecrets": true,
                },
                "checkpoints": config.checkpoints,
                "turnTimeout": config.turn_timeout_secs,
                "projectRoot": config.project_root.to_string_lossy(),
                "providers": providers,
            }))
        }
        "session.create" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let root = config.project_root.clone();
            let resolved = config.resolve_model(param_str(params, "model"))?;
            let context_files = load_context_files(&cwd);
            let ignore_patterns = crate::ignore::harmusignore_patterns(&root);
            let external = external_tools_from_params(params)?;
            let extra_specs: Vec<ToolSpec> = external.iter().map(|t| t.spec.clone()).collect();
            let system_prompt = build_system_prompt_for(
                &config,
                &cwd,
                &context_files,
                &extra_specs,
                &ignore_patterns,
            );

            let session = Arc::new(Session::new(
                cwd,
                root,
                resolved.id(),
                context_files,
                system_prompt,
            ));
            session.set_context_window(config.context_window_for(&resolved));
            session.set_pre_dirty(crate::git::dirty_paths(&session.root));
            if let Some(name) = param_str(params, "name") {
                session.set_name(name);
            }
            external_specs()
                .lock()
                .unwrap()
                .insert(session.id.clone(), external);
            state
                .sessions
                .lock()
                .unwrap()
                .insert(session.id.clone(), session.clone());

            let context_out: Vec<Value> = session
                .context_files
                .iter()
                .map(|f| json!({ "path": f.path.to_string_lossy(), "role": f.role }))
                .collect();
            Ok(json!({
                "sessionId": session.id,
                "model": session.model_id(),
                "name": session.name(),
                "path": session.path.to_string_lossy(),
                "contextWindow": session.context_window(),
                "contextFiles": context_out,
            }))
        }
        "session.resume" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let root = config.project_root.clone();
            let path = match param_str(params, "path") {
                Some(p) => std::path::PathBuf::from(p),
                None => {
                    let id =
                        param_str(params, "id").ok_or("session.resume: provide `id` or `path`")?;
                    session::find_session(&root, id)
                        .ok_or_else(|| format!("no session matching `{id}`"))?
                        .path
                }
            };
            let context_files = load_context_files(&cwd);
            let ignore_patterns = crate::ignore::harmusignore_patterns(&root);
            let external = external_tools_from_params(params)?;
            let extra_specs: Vec<ToolSpec> = external.iter().map(|t| t.spec.clone()).collect();
            let system_prompt = build_system_prompt_for(
                &config,
                &cwd,
                &context_files,
                &extra_specs,
                &ignore_patterns,
            );

            let session = Arc::new(Session::resume(
                &path,
                cwd,
                root,
                context_files,
                system_prompt,
                param_str(params, "model").map(str::to_string),
            )?);
            if let Ok(resolved) = config.resolve_model(Some(&session.model_id())) {
                session.set_context_window(config.context_window_for(&resolved));
            }
            session.set_pre_dirty(crate::git::dirty_paths(&session.root));
            external_specs()
                .lock()
                .unwrap()
                .insert(session.id.clone(), external);
            state
                .sessions
                .lock()
                .unwrap()
                .insert(session.id.clone(), session.clone());
            Ok(json!({
                "sessionId": session.id,
                "session": session_json(&session),
            }))
        }
        "session.send" => {
            let session_id = param_str(params, "sessionId")
                .ok_or("session.send: missing sessionId")?
                .to_string();
            let text = param_str(params, "text")
                .ok_or("session.send: missing text")?
                .to_string();
            let session = session_by_id(state, &session_id)?;
            {
                let mut running = state.running.lock().unwrap();
                if !running.insert(session_id.clone()) {
                    return Err(format!("session {session_id} already has a turn in flight"));
                }
            }
            let result = (|| -> Result<Value, String> {
                let cwd = param_str(params, "cwd")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| session.cwd.clone());
                let mut config = Config::load(&cwd);
                if let Some(verify) = params.get("verify").and_then(Value::as_bool) {
                    config.verify.auto = verify;
                }
                if let Some(turns) = params.get("maxTurns").and_then(Value::as_u64) {
                    config.max_turns = (turns as u32).max(1);
                }
                let mut external = external_specs()
                    .lock()
                    .unwrap()
                    .get(&session_id)
                    .cloned()
                    .unwrap_or_default();
                let resolved = config.resolve_task_model(
                    crate::config::TaskKind::Implementation,
                    Some(&session.model_id()),
                )?;
                session.set_context_window(config.context_window_for(&resolved));
                let provider = crate::agent::provider_for(&resolved);

                let approval_state = Arc::clone(state);
                let approval_sid = session_id.clone();
                let approval_gate: crate::mcp::ApprovalGate =
                    Arc::new(move |request: &ApprovalRequest| -> bool {
                        let result = approval_state.request_client(
                            "harmus/approval",
                            json!({
                                "sessionId": approval_sid,
                                "command": crate::security::redact_command(&request.command),
                                "reason": request.reason.as_str(),
                                "detail": request.detail,
                            }),
                            APPROVAL_TIMEOUT,
                        );
                        result
                            .and_then(|r| r.get("approved").and_then(Value::as_bool))
                            .unwrap_or(false)
                    });

                // MCP tools join the same external-tool path plugins use, so
                // there is one execution architecture and one approval gate.
                let mcp_registry = state.mcp_registry(&session_id, &config);
                if let Some(registry) = &mcp_registry {
                    match registry.specs() {
                        Ok(specs) => external.extend(specs),
                        Err(error) => state.notify_event(
                            &session_id,
                            AgentEvent::Notice {
                                text: format!("MCP tools unavailable: {error}"),
                            },
                        ),
                    }
                }

                let bridge_registry = mcp_registry.clone();
                let bridge_gate = Arc::clone(&approval_gate);
                let external_bridge = (!external.is_empty()).then(|| {
                    let state = Arc::clone(state);
                    let sid = session_id.clone();
                    Box::new(move |call: &ToolCall| -> ToolResult {
                        if let Some(registry) = &bridge_registry {
                            if registry.has_tool(&call.name) {
                                return registry.call(
                                    &call.name,
                                    &call.input,
                                    Some(bridge_gate.as_ref()),
                                );
                            }
                        }
                        let result = state.request_client(
                            "harmus/externalTool",
                            json!({ "sessionId": sid, "name": call.name, "input": call.input }),
                            EXTERNAL_TOOL_TIMEOUT,
                        );
                        match result {
                            Some(result) => ToolResult {
                                output: result
                                    .get("output")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                error: result
                                    .get("error")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            },
                            None => ToolResult::err(format!(
                                "external tool `{}` timed out after {}s",
                                call.name,
                                EXTERNAL_TOOL_TIMEOUT.as_secs()
                            )),
                        }
                    }) as Box<dyn Fn(&ToolCall) -> ToolResult + Send>
                });

                let approval_bridge = {
                    let gate = Arc::clone(&approval_gate);
                    Box::new(move |request: &ApprovalRequest| -> bool { gate(request) })
                        as Box<dyn Fn(&ApprovalRequest) -> bool + Send>
                };

                let notify_state = Arc::clone(state);
                let notify_sid = session_id.clone();
                let mut hooks = AgentHooks {
                    emit: Box::new(move |event: AgentEvent| {
                        notify_state.notify_event(&notify_sid, event);
                    }),
                    external: external_bridge,
                    approve: Some(approval_bridge),
                };

                let outcome = run_turn(
                    &session,
                    provider.as_ref(),
                    &config,
                    &external,
                    &text,
                    &mut hooks,
                );
                let outcome = outcome?;
                Ok(json!({
                    "ok": true,
                    "text": outcome.text,
                    "turns": outcome.turns,
                    "toolCalls": outcome.tool_calls,
                    "failedToolCalls": outcome.failed_tool_calls,
                    "usage": outcome.usage,
                    "verified": outcome.verified,
                    "verification": outcome.verification,
                    "changes": outcome.changes,
                    "plan": outcome.plan.map(|p| p.to_json()),
                    "report": outcome.report,
                    "commands": outcome.commands,
                    "git": outcome.git,
                    "session": session_json(&session),
                }))
            })();
            state.running.lock().unwrap().remove(&session_id);
            result
        }
        "session.plan" => {
            let session_id = param_str(params, "sessionId")
                .ok_or("session.plan: missing sessionId")?
                .to_string();
            let text = param_str(params, "text")
                .ok_or("session.plan: missing text")?
                .to_string();
            let session = session_by_id(state, &session_id)?;
            let cwd = param_str(params, "cwd")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| session.cwd.clone());
            let config = Config::load(&cwd);
            let resolved = config
                .resolve_task_model(crate::config::TaskKind::Planning, Some(&session.model_id()))?;
            session.set_context_window(config.context_window_for(&resolved));
            let provider = crate::agent::provider_for(&resolved);
            let notify_state = Arc::clone(state);
            let notify_sid = session_id.clone();
            let mut hooks = AgentHooks {
                emit: Box::new(move |event: AgentEvent| {
                    notify_state.notify_event(&notify_sid, event);
                }),
                external: None,
                approve: None,
            };
            let plan = run_planning_turn(&session, provider.as_ref(), &config, &text, &mut hooks)?;
            Ok(
                json!({ "plan": plan.to_json(), "rendered": plan.render(), "session": session_json(&session) }),
            )
        }
        "session.cancel" => {
            let session_id =
                param_str(params, "sessionId").ok_or("session.cancel: missing sessionId")?;
            let session = session_by_id(state, session_id)?;
            session.cancel.store(true, Ordering::Relaxed);
            Ok(json!({ "ok": true }))
        }
        "session.pause" => {
            let session_id =
                param_str(params, "sessionId").ok_or("session.pause: missing sessionId")?;
            let session = session_by_id(state, session_id)?;
            session.pause();
            Ok(json!({ "ok": true, "paused": session.is_paused() }))
        }
        "session.resumeRun" | "session.unpause" => {
            let session_id =
                param_str(params, "sessionId").ok_or("session.resumeRun: missing sessionId")?;
            let session = session_by_id(state, session_id)?;
            session.unpause();
            Ok(json!({ "ok": true, "paused": session.is_paused() }))
        }
        "session.taskCancel" => {
            let session_id =
                param_str(params, "sessionId").ok_or("session.taskCancel: missing sessionId")?;
            let task = param_str(params, "task").ok_or("session.taskCancel: missing task")?;
            let session = session_by_id(state, session_id)?;
            let mut plan = session
                .plan()
                .ok_or("session.taskCancel: session has no task graph")?;
            let index = plan
                .find_task(task)
                .ok_or_else(|| format!("session.taskCancel: no task matching `{task}`"))?;
            let id = plan.steps[index].id.clone();
            // Register the flag so a running agent sees the cancellation, then
            // mark the step cancelled.
            session.task_cancel_flag(&id);
            session.cancel_task(&id);
            plan.cancel(index)?;
            session.set_plan(plan.clone());
            Ok(json!({
                "ok": true,
                "plan": plan.to_json(),
                "summary": plan.summary_line(),
            }))
        }
        "session.orchestration" => {
            let session_id =
                param_str(params, "sessionId").ok_or("session.orchestration: missing sessionId")?;
            let session = session_by_id(state, session_id)?;
            Ok(json!({
                "paused": session.is_paused(),
                "pausedMs": session.paused_ms(),
                "state": session.orchestration_state(),
                "plan": session.plan().map(|plan| plan.to_json()),
                "workspaces": orchestration::workspace_status(&session.root),
            }))
        }
        "workspaces.list" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            Ok(json!({
                "available": orchestration::isolation_available(&config.project_root),
                "isolation": config.workspaces.isolation.as_str(),
                "parallelWrites": config.workspaces.parallel_writes,
                "workspaces": orchestration::workspace_status(&config.project_root),
            }))
        }
        "workspaces.clean" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let manager = crate::workspace::WorkspaceManager::new(&config.project_root, false);
            let removed = manager.prune()?;
            Ok(json!({
                "removed": removed
                    .iter()
                    .map(|path| path.to_string_lossy().to_string())
                    .collect::<Vec<_>>(),
            }))
        }
        "mcp.list" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let registry = crate::mcp::McpRegistry::from_config(&config, &config.project_root);
            let (tools, status) = registry.discover();
            let rendered = crate::mcp::render_status(&tools, &status, Some(&registry));
            let denied: Vec<String> = tools
                .iter()
                .filter(|tool| !registry.permitted(&tool.server, &tool.name))
                .map(|tool| tool.qualified.clone())
                .collect();
            registry.shutdown();
            Ok(json!({
                "enabled": config.mcp.enabled,
                "servers": status,
                "tools": tools,
                "denied": denied,
                "status": rendered,
            }))
        }
        "mcp.call" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            if !config.mcp.enabled {
                return Err("mcp.call: MCP is disabled (set mcp.enabled = true)".into());
            }
            let tool = param_str(params, "tool").ok_or("mcp.call: missing tool")?;
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
            let registry = crate::mcp::McpRegistry::from_config(&config, &config.project_root);
            // The RPC caller is an explicit user action, so the approval gate
            // is the RPC request itself; allowTools/denyTools still apply.
            let result = registry.call(tool, &arguments, Some(&|_| true));
            registry.shutdown();
            Ok(json!({ "output": result.output, "error": result.error }))
        }
        "artifacts.list" => {
            let session_id = param_str(params, "sessionId");
            let boards: Vec<Value> = match session_id {
                Some(id) => {
                    let session = session_by_id(state, id)?;
                    let board =
                        crate::artifacts::ArtifactBoard::for_session(&session.root, &session.id);
                    vec![json!({ "session": session.id, "artifacts": board.all() })]
                }
                None => {
                    let cwd = cwd_of(params);
                    let config = Config::load(&cwd);
                    crate::session::list_sessions(&config.project_root)
                        .iter()
                        .map(|meta| {
                            let board = crate::artifacts::ArtifactBoard::for_session(
                                &config.project_root,
                                &meta.id,
                            );
                            json!({ "session": meta.id, "artifacts": board.all() })
                        })
                        .collect()
                }
            };
            Ok(json!({ "sessions": boards }))
        }
        "session.list" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let sessions: Vec<Value> = session::list_sessions(&config.project_root)
                .iter()
                .map(|s| serde_json::to_value(s).unwrap_or_else(|_| json!({})))
                .collect();
            Ok(json!({ "sessions": sessions }))
        }
        "session.load" => {
            let path = param_str(params, "path").ok_or("session.load: missing path")?;
            let transcript = session::load_transcript(std::path::Path::new(path))?;
            let messages: Vec<Value> = transcript
                .messages
                .iter()
                .map(|m| {
                    json!({
                        "role": m.role.to_string(),
                        "content": m.content.iter().map(|b| serde_json::to_value(b).unwrap_or_default()).collect::<Vec<_>>(),
                    })
                })
                .collect();
            Ok(json!({
                "id": transcript.id,
                "model": transcript.model,
                "name": transcript.name,
                "messages": messages,
                "messageCount": transcript.message_count,
                "usage": transcript.usage,
                "plan": transcript.plan.map(|p| p.to_json()),
                "taskSummary": transcript.task_summary,
                "tasks": transcript.tasks,
            }))
        }
        "session.rename" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let id = param_str(params, "id").ok_or("session.rename: missing id")?;
            let name = param_str(params, "name").ok_or("session.rename: missing name")?;
            let summary = session::rename_session(&config.project_root, id, name)?;
            Ok(json!({ "session": summary }))
        }
        "session.delete" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let id = param_str(params, "id").ok_or("session.delete: missing id")?;
            let summary = session::delete_session(&config.project_root, id)?;
            Ok(json!({ "deleted": summary.id, "path": summary.path.to_string_lossy() }))
        }
        "session.search" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let query = param_str(params, "query").ok_or("session.search: missing query")?;
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .clamp(1, 500) as usize;
            let matches = session::search_sessions(&config.project_root, query, limit);
            Ok(json!({ "matches": matches }))
        }
        "session.summary" => {
            let session_id =
                param_str(params, "sessionId").ok_or("session.summary: missing sessionId")?;
            let text = param_str(params, "text").ok_or("session.summary: missing text")?;
            let session = session_by_id(state, session_id)?;
            session.set_task_summary(text);
            Ok(json!({ "ok": true, "summary": session.task_summary() }))
        }
        "session.stats" => {
            let session_id =
                param_str(params, "sessionId").ok_or("session.stats: missing sessionId")?;
            let session = session_by_id(state, session_id)?;
            Ok(session_json(&session))
        }
        "session.changes" => {
            let session_id =
                param_str(params, "sessionId").ok_or("session.changes: missing sessionId")?;
            let session = session_by_id(state, session_id)?;
            Ok(json!({
                "changes": session.changes(),
                "tasks": session.task_list(),
                "currentTask": session.current_task(),
            }))
        }
        "session.verify" => {
            let session_id =
                param_str(params, "sessionId").ok_or("session.verify: missing sessionId")?;
            let session = session_by_id(state, session_id)?;
            Ok(json!({ "verification": session.verification() }))
        }
        "task.begin" => {
            let session_id =
                param_str(params, "sessionId").ok_or("task.begin: missing sessionId")?;
            let title = param_str(params, "title").unwrap_or("untitled task");
            let session = session_by_id(state, session_id)?;
            let task = session.begin_task(title);
            Ok(json!({ "task": task }))
        }
        "task.end" => {
            let session_id = param_str(params, "sessionId").ok_or("task.end: missing sessionId")?;
            let status = param_str(params, "status").unwrap_or("completed");
            let session = session_by_id(state, session_id)?;
            match session.end_task(status) {
                Some(task) => Ok(json!({ "task": task })),
                None => Err("task.end: no active task".into()),
            }
        }
        "task.list" => {
            let session_id =
                param_str(params, "sessionId").ok_or("task.list: missing sessionId")?;
            let session = session_by_id(state, session_id)?;
            Ok(json!({
                "tasks": session.task_list(),
                "current": session.current_task(),
            }))
        }
        "tasks.list" => {
            let plan = match param_str(params, "sessionId") {
                Some(id) => session_by_id(state, id)?.plan(),
                None => None,
            };
            match plan {
                Some(plan) => Ok(json!({
                    "plan": plan.to_json(),
                    "rendered": plan.render(),
                    "summary": plan.summary_line(),
                })),
                None => Ok(json!({ "plan": null, "rendered": "", "summary": "" })),
            }
        }
        "tasks.show" => {
            let session_id =
                param_str(params, "sessionId").ok_or("tasks.show: missing sessionId")?;
            let task = param_str(params, "task").ok_or("tasks.show: missing task")?;
            let session = session_by_id(state, session_id)?;
            let plan = session
                .plan()
                .ok_or("tasks.show: session has no task graph")?;
            let index = plan
                .find_task(task)
                .ok_or_else(|| format!("tasks.show: no task matching `{task}`"))?;
            let step = &plan.steps[index];
            Ok(json!({
                "task": step,
                "status": plan.effective_status(index).as_str(),
                "blocked": plan.is_blocked(index),
                "ready": plan.is_ready(index),
                "dependsOn": plan.dependencies.iter().filter(|d| d.from == index).map(|d| plan.steps[d.to].id.clone()).collect::<Vec<_>>(),
            }))
        }
        "tasks.cancel" => {
            let session_id =
                param_str(params, "sessionId").ok_or("tasks.cancel: missing sessionId")?;
            let session = session_by_id(state, session_id)?;
            let mut plan = session
                .plan()
                .ok_or("tasks.cancel: session has no task graph")?;
            match param_str(params, "task") {
                Some(task) => {
                    let index = plan
                        .find_task(task)
                        .ok_or_else(|| format!("tasks.cancel: no task matching `{task}`"))?;
                    plan.cancel(index)?;
                }
                None => plan.cancel_all(),
            }
            session.set_plan(plan.clone());
            Ok(json!({ "plan": plan.to_json(), "summary": plan.summary_line() }))
        }
        "tasks.retry" => {
            let session_id =
                param_str(params, "sessionId").ok_or("tasks.retry: missing sessionId")?;
            let task = param_str(params, "task").ok_or("tasks.retry: missing task")?;
            let session = session_by_id(state, session_id)?;
            let mut plan = session
                .plan()
                .ok_or("tasks.retry: session has no task graph")?;
            let index = plan
                .find_task(task)
                .ok_or_else(|| format!("tasks.retry: no task matching `{task}`"))?;
            plan.retry(index)?;
            session.set_plan(plan.clone());
            Ok(json!({ "plan": plan.to_json(), "summary": plan.summary_line() }))
        }
        "workflows.list" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let workflows = crate::workflow::discover(&config.project_root);
            Ok(json!({ "workflows": workflows }))
        }
        "workflows.show" => {
            let name = param_str(params, "name").ok_or("workflows.show: missing name")?;
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let workflow = crate::workflow::find(&config.project_root, name)
                .ok_or_else(|| format!("workflows.show: no workflow named `{name}`"))?;
            Ok(json!({
                "workflow": workflow,
                "rendered": workflow.render(),
                "issues": crate::workflow::validate(&workflow),
            }))
        }
        "agents.list" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            Ok(json!({
                "agents": crate::subagent::AgentRole::ALL.iter().map(|role| {
                    let profile = crate::subagent::RoleProfile::for_config(&config, *role);
                    json!({
                        "role": role.as_str(),
                        "description": role.description(),
                        "readOnly": role.read_only(),
                        "writesFiles": role.writes_files(),
                        "tools": profile.tools,
                        "model": profile.model,
                        "fallbacks": profile.fallbacks,
                        "maxSteps": profile.max_steps,
                        "maxToolCalls": profile.max_tool_calls,
                        "timeoutSecs": profile.timeout_secs,
                        "tokenBudget": profile.token_budget,
                    })
                }).collect::<Vec<_>>(),
                "allowImplementation": config.subagents.allow_implementation,
                "parallelWrites": config.workspaces.parallel_writes,
            }))
        }
        "skills.list" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let catalog = crate::skills::discover(&config.project_root);
            Ok(json!({ "skills": catalog.skills, "issues": catalog.issues }))
        }
        "skills.validate" => {
            let name = param_str(params, "name");
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let catalog = crate::skills::discover(&config.project_root);
            match name {
                Some(name) => {
                    let skill = catalog
                        .find(name)
                        .ok_or_else(|| format!("skills.validate: no skill named `{name}`"))?;
                    Ok(json!({
                        "issues": crate::skills::validate(skill),
                        "blocker": crate::skills::activation_blocker(skill),
                    }))
                }
                None => Ok(json!({
                    "issues": catalog.issues,
                    "skills": catalog.skills.iter().map(|skill| json!({
                        "name": skill.name,
                        "issues": crate::skills::validate(skill),
                    })).collect::<Vec<_>>(),
                })),
            }
        }
        "skills.setStatus" => {
            let name = param_str(params, "name").ok_or("skills.setStatus: missing name")?;
            let status = param_str(params, "status")
                .and_then(crate::skills::SkillStatus::parse)
                .ok_or("skills.setStatus: status must be active, draft, or disabled")?;
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let path = crate::skills::set_status(&config.project_root, name, status)?;
            Ok(json!({ "ok": true, "path": path, "status": status.as_str() }))
        }
        "memory.list" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let store = crate::memory::load(&config.project_root);
            Ok(json!({ "entries": store.entries, "issues": store.issues }))
        }
        "memory.search" => {
            let query = param_str(params, "query").ok_or("memory.search: missing query")?;
            let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            Ok(json!({
                "entries": crate::memory::search(&config.project_root, query, limit),
            }))
        }
        "repo.index" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let force = params
                .get("refresh")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (index, stats) =
                crate::index::refresh(&config.project_root, force, config.index.max_files);
            Ok(json!({
                "stats": stats,
                "files": index.files.len(),
                "edges": index.edges.len(),
                "entryPoints": index.entry_points(),
                "modules": index.modules(),
            }))
        }
        "repo.symbol" => {
            let path = param_str(params, "path").ok_or("repo.symbol: missing path")?;
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let full = config.project_root.join(path);
            let text = std::fs::read_to_string(&full)
                .map_err(|e| format!("repo.symbol: cannot read {}: {e}", full.display()))?;
            Ok(json!({ "definitions": crate::symbols::definitions_in(&full, &text) }))
        }
        "checkpoint.list" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let root = config.project_root;
            let session_id = param_str(params, "sessionId")
                .map(str::to_string)
                .or_else(|| crate::checkpoint::latest_session(&root))
                .ok_or("checkpoint.list: no session id and no checkpoints found")?;
            Ok(json!({
                "sessionId": session_id,
                "entries": crate::checkpoint::list(&root, &session_id),
            }))
        }
        "checkpoint.restore" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let root = config.project_root;
            let session_id = param_str(params, "sessionId")
                .map(str::to_string)
                .or_else(|| crate::checkpoint::latest_session(&root))
                .ok_or("checkpoint.restore: no session id and no checkpoints found")?;
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let report = crate::checkpoint::restore(&root, &session_id, force)?;
            Ok(json!({ "report": report, "rendered": report.render() }))
        }
        "repo.map" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let overview = crate::repo::overview(&config.project_root);
            Ok(json!({ "overview": overview }))
        }
        "repo.impact" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let paths: Vec<String> = params
                .get("paths")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if paths.is_empty() {
                return Err("repo.impact: provide `paths`".into());
            }
            let depth = params
                .get("depth")
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .clamp(1, 8) as usize;
            let impact = crate::repo::impact(&config.project_root, &paths, depth);
            Ok(json!({ "impact": impact, "rendered": impact.render() }))
        }
        "repo.dependencies" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let graph = crate::repo::dependency_graph(&config.project_root);
            let edges: Vec<_> = graph.edges.iter().take(2000).collect();
            Ok(json!({
                "nodes": graph.nodes.iter().take(5000).collect::<Vec<_>>(),
                "edges": edges,
                "truncated": graph.edges.len() > 2000,
            }))
        }
        "review.run" => {
            let cwd = cwd_of(params);
            let config = Config::load(&cwd);
            let staged = params
                .get("staged")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let paths: Vec<String> = params
                .get("paths")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let focus = param_str(params, "focus").unwrap_or("");
            let resolved = config.resolve_task_model(crate::config::TaskKind::Review, None)?;
            let provider = crate::agent::provider_for(&resolved);
            let cancel = AtomicBool::new(false);
            let report = crate::review::review(
                &config.project_root,
                &config,
                provider.as_ref(),
                staged,
                &paths,
                focus,
                &cancel,
            )?;
            Ok(json!({
                "report": report,
                "rendered": report.render(),
                "model": resolved.id(),
            }))
        }
        "git.status" => {
            let cwd = cwd_of(params);
            let entries: Vec<Value> = crate::git::status(&cwd)
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|e| json!({ "code": e.code, "path": e.path, "kind": e.describe() }))
                .collect();
            Ok(json!({
                "repo": crate::git::repo_root(&cwd).map(|p| p.to_string_lossy().to_string()),
                "branch": crate::git::branch(&cwd),
                "entries": entries,
            }))
        }
        "git.diff" => {
            let cwd = cwd_of(params);
            let diff = crate::git::diff(
                &cwd,
                params
                    .get("staged")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                param_str(params, "path"),
                params.get("stat").and_then(Value::as_bool).unwrap_or(false),
            )?;
            Ok(json!({ "diff": crate::util::truncate_str(&diff, 200 * 1024) }))
        }
        "git.summary" => {
            let cwd = cwd_of(params);
            Ok(json!({
                "summary": crate::git::summary(&cwd),
                "branch": crate::git::branch(&cwd),
                "repo": crate::git::repo_root(&cwd).map(|p| p.to_string_lossy().to_string()),
            }))
        }
        _ => Err(format!("unknown method `{method}`")),
    }
}
