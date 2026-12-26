//! Model Context Protocol (MCP) client support.
//!
//! Only explicitly configured servers are ever started. Each server runs as a
//! child process speaking JSON-RPC 2.0 over stdio:
//!
//! 1. `initialize` / `notifications/initialized`,
//! 2. `tools/list` for discovery,
//! 3. `tools/call` for invocation.
//!
//! The client is deliberately strict:
//!
//! - a tool name is qualified as `mcp__<server>__<tool>` so it can never shadow
//!   a built-in tool;
//! - the declared input schema is validated locally before the call, so a
//!   malformed argument never reaches the server;
//! - `allowTools` / `denyTools` gate every call, and servers ask for approval
//!   by default because an external tool is by definition outside the agent's
//!   sandbox;
//! - every request has a timeout, and a non-JSON line from the server is
//!   skipped rather than parsed as a response;
//! - tool output is redacted before it is shown to the model.
//!
//! Discovery failures are reported per server and never abort the other
//! servers or the agent turn.

use crate::agent::ExternalTool;
use crate::config::{Config, McpServerSettings};
use crate::security::{ApprovalReason, ApprovalRequest};
use crate::tools::{ExternalTools, ToolResult};
use crate::types::ToolSpec;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// MCP protocol revision this client speaks.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// One discovered MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolInfo {
    pub server: String,
    /// Tool name as the server declares it.
    pub name: String,
    /// Name offered to the model: `mcp__<server>__<tool>`.
    pub qualified: String,
    pub description: String,
    pub schema: Value,
}

/// Qualify a server tool name for the model.
pub fn qualify(server: &str, tool: &str) -> String {
    format!("mcp__{server}__{tool}")
}

/// Split a qualified name back into `(server, tool)`.
pub fn parse_qualified(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    (!server.is_empty() && !tool.is_empty()).then_some((server, tool))
}

/// Approval callback shared by the RPC layer and the TUI.
pub type ApprovalGateFn = dyn Fn(&ApprovalRequest) -> bool + Send + Sync;
pub type ApprovalGate = Arc<ApprovalGateFn>;
/// A borrowed approval callback.
pub type ApprovalGateRef<'a> = &'a ApprovalGateFn;

/// Validate `input` against the subset of JSON Schema MCP servers use for tool
/// arguments: object type, required keys, primitive types, and enums.
pub fn validate_schema(schema: &Value, input: &Value) -> Result<(), String> {
    let Some(object) = schema.as_object() else {
        return Ok(());
    };
    let wants_object = object.get("type").and_then(Value::as_str) == Some("object")
        || object.contains_key("properties");
    if wants_object && !input.is_object() {
        return Err("arguments must be a JSON object".into());
    }
    if let Some(required) = object.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            let present = input.get(key).map(|v| !v.is_null()).unwrap_or(false);
            if !present {
                return Err(format!("missing required argument `{key}`"));
            }
        }
    }
    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        for (key, spec) in properties {
            let Some(value) = input.get(key) else {
                continue;
            };
            if value.is_null() {
                continue;
            }
            if let Some(expected) = spec.get("type").and_then(Value::as_str) {
                let ok = match expected {
                    "string" => value.is_string(),
                    "number" => value.is_number(),
                    "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
                    "boolean" => value.is_boolean(),
                    "array" => value.is_array(),
                    "object" => value.is_object(),
                    _ => true,
                };
                if !ok {
                    return Err(format!("argument `{key}` must be a {expected}"));
                }
            }
            if let Some(allowed) = spec.get("enum").and_then(Value::as_array) {
                if !allowed.contains(value) {
                    return Err(format!(
                        "argument `{key}` must be one of {}",
                        allowed
                            .iter()
                            .map(|v| v.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            }
        }
    }
    Ok(())
}

/// A stdio JSON-RPC connection to one MCP server.
pub struct StdioClient {
    #[allow(dead_code)]
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<String>,
    next_id: u64,
    timeout: Duration,
    stderr_log: Arc<Mutex<String>>,
    path: PathBuf,
    finished: Arc<AtomicBool>,
}

impl StdioClient {
    /// Start a server process. `root` is the workspace root, used when the
    /// server configuration does not set its own working directory.
    pub fn spawn(settings: &McpServerSettings, root: &Path) -> Result<StdioClient, String> {
        if settings.command.trim().is_empty() {
            return Err("mcp: server has no command".into());
        }
        let cwd = settings
            .cwd
            .as_ref()
            .map(|cwd| root.join(cwd))
            .unwrap_or_else(|| root.to_path_buf());
        let mut command = Command::new(&settings.command);
        command
            .args(&settings.args)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GIT_TERMINAL_PROMPT", "0");
        for (key, value) in &settings.env {
            command.env(key, value);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("mcp: cannot start `{}`: {e}", settings.command))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "mcp: server stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "mcp: server stdout unavailable".to_string())?;
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let stderr_log = Arc::new(Mutex::new(String::new()));
        if let Some(stderr) = child.stderr.take() {
            let log = Arc::clone(&stderr_log);
            std::thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    let mut guard = log.lock().unwrap();
                    if guard.len() < 8192 {
                        guard.push_str(&line);
                        guard.push('\n');
                    }
                }
            });
        }
        Ok(StdioClient {
            child,
            stdin,
            rx,
            next_id: 1,
            timeout: Duration::from_secs(settings.timeout_secs.clamp(1, 3600)),
            stderr_log,
            path: cwd,
            finished: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn stderr_hint(&self) -> String {
        let guard = self.stderr_log.lock().unwrap();
        crate::util::truncate_str(guard.trim(), 400)
    }

    pub fn cwd(&self) -> &Path {
        &self.path
    }

    fn write_line(&mut self, value: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(value).map_err(|e| format!("mcp: {e}"))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("mcp: cannot write to the server: {e}"))
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.write_line(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    /// Send a request and wait for the matching response id.
    pub fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_line(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "mcp: `{method}` timed out after {}s",
                    self.timeout.as_secs()
                ));
            }
            match self.rx.recv_timeout(remaining) {
                Ok(line) => {
                    let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                        // Server logging on stdout: not a protocol message.
                        continue;
                    };
                    if value.get("id").and_then(Value::as_u64) != Some(id) {
                        continue;
                    }
                    if let Some(error) = value.get("error") {
                        let message = error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("server error");
                        return Err(format!("mcp: {method} failed: {message}"));
                    }
                    return Ok(value.get("result").cloned().unwrap_or(Value::Null));
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "mcp: `{method}` timed out after {}s",
                        self.timeout.as_secs()
                    ))
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let hint = self.stderr_hint();
                    return Err(if hint.is_empty() {
                        format!("mcp: the server exited during `{method}`")
                    } else {
                        format!("mcp: the server exited during `{method}`: {hint}")
                    });
                }
            }
        }
    }

    /// Protocol handshake.
    pub fn initialize(&mut self, client_name: &str) -> Result<Value, String> {
        let result = self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "roots": { "listChanged": false }, "tools": {} },
                "clientInfo": { "name": client_name, "version": crate::VERSION },
            }),
        )?;
        self.notify("notifications/initialized", json!({}))?;
        Ok(result)
    }

    pub fn list_tools(&mut self, server: &str) -> Result<Vec<McpToolInfo>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut params = json!({});
            if let Some(token) = &cursor {
                params["cursor"] = json!(token);
            }
            let result = self.request("tools/list", params)?;
            let Some(tools) = result.get("tools").and_then(Value::as_array) else {
                return Err("mcp: tools/list returned no `tools` array".into());
            };
            for tool in tools {
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let schema = tool
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                out.push(McpToolInfo {
                    server: server.to_string(),
                    name: name.to_string(),
                    qualified: qualify(server, name),
                    description,
                    schema,
                });
            }
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// Invoke a tool and return its concatenated text content.
    pub fn call_tool(&mut self, name: &str, arguments: Value) -> Result<String, String> {
        let result = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )?;
        let mut text = String::new();
        if let Some(content) = result.get("content").and_then(Value::as_array) {
            for block in content {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(value) = block.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(value);
                        }
                    }
                    Some(other) => {
                        text.push_str(&format!("[{other} content omitted]"));
                    }
                    None => {}
                }
            }
        } else if let Some(value) = result.get("structuredContent") {
            text.push_str(&value.to_string());
        }
        if text.trim().is_empty() {
            text.push_str("(the tool returned no text content)");
        }
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(text);
        }
        Ok(text)
    }

    /// Ask the server to stop, then reap the process.
    pub fn shutdown(&mut self) {
        if self.finished.swap(true, Ordering::Relaxed) {
            return;
        }
        let _ = self.notify("notifications/cancelled", json!({}));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for StdioClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// One configured server, connected lazily.
pub struct McpServerHandle {
    settings: McpServerSettings,
    client: Mutex<Option<StdioClient>>,
    tools: Mutex<Vec<McpToolInfo>>,
    root: PathBuf,
}

impl std::fmt::Debug for McpServerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerHandle")
            .field("name", &self.settings.name)
            .finish()
    }
}

impl McpServerHandle {
    pub fn new(settings: McpServerSettings, root: &Path) -> McpServerHandle {
        McpServerHandle {
            settings,
            client: Mutex::new(None),
            tools: Mutex::new(Vec::new()),
            root: root.to_path_buf(),
        }
    }

    pub fn name(&self) -> &str {
        &self.settings.name
    }

    pub fn settings(&self) -> &McpServerSettings {
        &self.settings
    }

    /// Whether a tool name is permitted by configuration. An `allowTools` list
    /// that is non-empty is exclusive; `denyTools` always wins.
    pub fn permitted(&self, tool: &str) -> bool {
        if self.settings.deny_tools.iter().any(|denied| denied == tool) {
            return false;
        }
        if self.settings.allow_tools.is_empty() {
            return true;
        }
        self.settings
            .allow_tools
            .iter()
            .any(|allowed| allowed == tool)
    }

    fn with_client<T>(
        &self,
        action: impl FnOnce(&mut StdioClient) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut guard = self.client.lock().unwrap();
        if guard.is_none() {
            let mut client = StdioClient::spawn(&self.settings, &self.root)?;
            client.initialize("harmus")?;
            *guard = Some(client);
        }
        action(guard.as_mut().expect("client"))
    }

    /// Discover the server's tools, caching them after the first call.
    pub fn discover(&self) -> Result<Vec<McpToolInfo>, String> {
        if let Some(cached) = {
            let tools = self.tools.lock().unwrap();
            (!tools.is_empty()).then(|| tools.clone())
        } {
            return Ok(cached);
        }
        let name = self.settings.name.clone();
        let tools = self.with_client(|client| client.list_tools(&name))?;
        *self.tools.lock().unwrap() = tools.clone();
        Ok(tools)
    }

    pub fn call(&self, tool: &str, arguments: Value) -> Result<String, String> {
        if !self.permitted(tool) {
            return Err(format!(
                "mcp: tool `{tool}` on server `{}` is denied by allowTools/denyTools",
                self.settings.name
            ));
        }
        self.with_client(|client| client.call_tool(tool, arguments))
    }

    pub fn shutdown(&self) {
        if let Some(client) = self.client.lock().unwrap().as_mut() {
            client.shutdown();
        }
    }
}

/// Discovery failure for one server.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatus {
    pub server: String,
    pub ok: bool,
    pub tools: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// The set of configured MCP servers.
pub struct McpRegistry {
    servers: Vec<McpServerHandle>,
    enabled: bool,
    /// Ask before every call, unless a server opts out.
    approval: bool,
}

impl std::fmt::Debug for McpRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpRegistry")
            .field("enabled", &self.enabled)
            .field("servers", &self.servers.len())
            .finish()
    }
}

impl McpRegistry {
    /// Build a registry from configuration. Disabled MCP support yields an
    /// empty registry; a disabled server is skipped.
    pub fn from_config(config: &Config, root: &Path) -> McpRegistry {
        let servers = if config.mcp.enabled {
            config
                .mcp
                .servers
                .iter()
                .filter(|server| server.enabled)
                .map(|server| McpServerHandle::new(server.clone(), root))
                .collect()
        } else {
            Vec::new()
        };
        McpRegistry {
            servers,
            enabled: config.mcp.enabled,
            approval: true,
        }
    }

    pub fn empty() -> McpRegistry {
        McpRegistry {
            servers: Vec::new(),
            enabled: false,
            approval: true,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn server_names(&self) -> Vec<String> {
        self.servers.iter().map(|s| s.name().to_string()).collect()
    }

    /// Discover tools from every server. Per-server failures are returned in
    /// the status list; a failing server never stops the others.
    pub fn discover(&self) -> (Vec<McpToolInfo>, Vec<McpServerStatus>) {
        let mut tools = Vec::new();
        let mut status = Vec::new();
        for server in &self.servers {
            match server.discover() {
                Ok(found) => {
                    status.push(McpServerStatus {
                        server: server.name().to_string(),
                        ok: true,
                        tools: found.len(),
                        error: String::new(),
                    });
                    tools.extend(found);
                }
                Err(error) => status.push(McpServerStatus {
                    server: server.name().to_string(),
                    ok: false,
                    tools: 0,
                    error,
                }),
            }
        }
        (tools, status)
    }

    /// Model-facing tool specs for every discovered tool.
    pub fn specs(&self) -> Result<Vec<ExternalTool>, String> {
        let (tools, status) = self.discover();
        if tools.is_empty() {
            if let Some(failure) = status.iter().find(|s| !s.ok) {
                return Err(failure.error.clone());
            }
        }
        Ok(tools
            .into_iter()
            // A denied tool is never offered: the model cannot call what the
            // policy already refuses, so it should not see it either.
            .filter(|tool| self.permitted(&tool.server, &tool.name))
            .map(|tool| ExternalTool {
                spec: ToolSpec {
                    name: tool.qualified.clone(),
                    description: format!(
                        "[mcp:{}] {}",
                        tool.server,
                        if tool.description.is_empty() {
                            tool.name.clone()
                        } else {
                            tool.description.clone()
                        }
                    ),
                    input_schema: tool.schema.clone(),
                },
            })
            .collect())
    }

    /// Whether policy allows `tool` on `server`.
    pub fn permitted(&self, server: &str, tool: &str) -> bool {
        self.servers
            .iter()
            .find(|handle| handle.name() == server)
            .map(|handle| handle.permitted(tool))
            .unwrap_or(false)
    }

    /// Whether `qualified` names a discovered tool on a configured server.
    pub fn has_tool(&self, qualified: &str) -> bool {
        let Some((server_name, tool_name)) = parse_qualified(qualified) else {
            return false;
        };
        self.servers
            .iter()
            .filter(|server| server.name() == server_name)
            .any(|server| {
                server
                    .tools
                    .lock()
                    .map(|tools| tools.iter().any(|tool| tool.name == tool_name))
                    .unwrap_or(false)
            })
    }

    /// Call a qualified tool. Permission, schema, and approval are checked
    /// before the server is contacted.
    pub fn call(
        &self,
        qualified: &str,
        arguments: &Value,
        approve: Option<&(dyn Fn(&ApprovalRequest) -> bool + Send + Sync)>,
    ) -> ToolResult {
        let Some((server_name, tool_name)) = parse_qualified(qualified) else {
            return ToolResult::err(format!(
                "mcp: `{qualified}` is not a qualified MCP tool name"
            ));
        };
        let Some(server) = self
            .servers
            .iter()
            .find(|server| server.name() == server_name)
        else {
            return ToolResult::err(format!(
                "mcp: server `{server_name}` is not configured (configured: {})",
                self.server_names().join(", ")
            ));
        };
        if !server.permitted(tool_name) {
            return ToolResult::err(format!(
                "mcp: tool `{tool_name}` on `{server_name}` is denied by allowTools/denyTools"
            ));
        }
        let schema = {
            let known = server.tools.lock().unwrap().clone();
            known
                .into_iter()
                .find(|tool| tool.name == tool_name)
                .map(|tool| tool.schema)
        };
        if let Some(schema) = schema {
            if let Err(error) = validate_schema(&schema, arguments) {
                return ToolResult::err(format!("mcp: {tool_name}: {error}"));
            }
        }
        if server.settings.require_approval && self.approval {
            let request = ApprovalRequest {
                command: format!("mcp {server_name}/{tool_name}"),
                reason: ApprovalReason::SideEffect,
                detail: crate::util::truncate_str(&arguments.to_string(), 300),
            };
            let approved = approve.map(|gate| gate(&request)).unwrap_or(false);
            if !approved {
                return ToolResult::err(format!(
                    "mcp: the user declined `{server_name}/{tool_name}`"
                ));
            }
        }
        match server.call(tool_name, arguments.clone()) {
            Ok(text) => ToolResult::ok(crate::security::redact_secrets(&text)),
            Err(error) => ToolResult::err(crate::security::redact_secrets(&error)),
        }
    }

    pub fn shutdown(&self) {
        for server in &self.servers {
            server.shutdown();
        }
    }

    /// Build the `ExternalTools` handle the agent loop and subagents use.
    /// This keeps MCP on the existing external-tool path instead of adding a
    /// second execution architecture.
    pub fn external_tools(
        registry: Arc<McpRegistry>,
        approve: Option<ApprovalGate>,
    ) -> Result<Arc<ExternalTools>, String> {
        let specs = registry.specs()?;
        let call_registry = Arc::clone(&registry);
        let execute: Box<crate::tools::ExternalExecutor> = Box::new(move |call| {
            let approve_ref = approve
                .as_ref()
                .map(|gate| gate.as_ref() as &ApprovalGateFn);
            call_registry.call(&call.name, &call.input, approve_ref)
        });
        Ok(Arc::new(ExternalTools { specs, execute }))
    }
}

impl Drop for McpRegistry {
    fn drop(&mut self) {
        for server in &self.servers {
            server.shutdown();
        }
    }
}

/// A compact table for `harmus mcp` and the TUI.
pub fn render_status(
    tools: &[McpToolInfo],
    status: &[McpServerStatus],
    registry: Option<&McpRegistry>,
) -> String {
    if status.is_empty() {
        return "MCP: no servers configured (set `mcp.enabled` and `mcp.servers`)".into();
    }
    let mut out = String::new();
    for server in status {
        if server.ok {
            out.push_str(&format!("{}: {} tool(s)\n", server.server, server.tools));
        } else {
            out.push_str(&format!(
                "{}: unavailable — {}\n",
                server.server, server.error
            ));
        }
    }
    let mut denied = false;
    for tool in tools {
        let blocked = registry
            .map(|registry| !registry.permitted(&tool.server, &tool.name))
            .unwrap_or(false);
        denied |= blocked;
        let label = if blocked {
            format!("{} [denied]", tool.qualified)
        } else {
            tool.qualified.clone()
        };
        out.push_str(&format!(
            "  {:<28} {}\n",
            label,
            crate::util::truncate_str(&tool.description.replace('\n', " "), 80)
        ));
    }
    if denied {
        out.push_str("  denied tools are never offered to the model.\n");
    }
    out
}

/// Group tools by server, for JSON reporting.
pub fn tools_by_server(tools: &[McpToolInfo]) -> BTreeMap<String, Vec<McpToolInfo>> {
    let mut out: BTreeMap<String, Vec<McpToolInfo>> = BTreeMap::new();
    for tool in tools {
        out.entry(tool.server.clone())
            .or_default()
            .push(tool.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, McpServerSettings};

    fn server(name: &str, command: &str) -> McpServerSettings {
        McpServerSettings {
            name: name.into(),
            command: command.into(),
            require_approval: false,
            ..McpServerSettings::default()
        }
    }

    #[test]
    fn qualifies_and_parses_tool_names() {
        assert_eq!(qualify("fs", "read_file"), "mcp__fs__read_file");
        assert_eq!(
            parse_qualified("mcp__fs__read_file"),
            Some(("fs", "read_file"))
        );
        assert_eq!(parse_qualified("read"), None);
        assert_eq!(parse_qualified("mcp__"), None);
    }

    #[test]
    fn validates_required_and_typed_arguments() {
        let schema = json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": { "type": "string" },
                "limit": { "type": "integer" },
                "mode": { "type": "string", "enum": ["read", "write"] }
            }
        });
        assert!(validate_schema(&schema, &json!({"path": "a.txt"})).is_ok());
        assert!(validate_schema(&schema, &json!({})).is_err());
        assert!(validate_schema(&schema, &json!({"path": 3})).is_err());
        assert!(validate_schema(&schema, &json!({"path": "a", "limit": "x"})).is_err());
        assert!(validate_schema(&schema, &json!({"path": "a", "mode": "delete"})).is_err());
        assert!(validate_schema(&json!({}), &json!("not an object")).is_ok());
        assert!(validate_schema(&json!({"type": "object"}), &json!([])).is_err());
    }

    #[test]
    fn disabled_configuration_never_starts_a_server() {
        let config = Config::default();
        let registry = McpRegistry::from_config(&config, Path::new("/tmp"));
        assert!(!registry.enabled());
        assert!(registry.is_empty());
        assert!(registry.server_names().is_empty());
    }

    #[test]
    fn configuration_gates_tools() {
        let mut config = Config::default();
        config.mcp.enabled = true;
        let mut settings = server("fs", "true");
        settings.allow_tools = vec!["read_file".into()];
        settings.deny_tools = vec!["write_file".into()];
        config.mcp.servers.push(settings);
        let registry = McpRegistry::from_config(&config, Path::new("/tmp"));
        assert_eq!(registry.server_names(), vec!["fs".to_string()]);
        let handle = &registry.servers[0];
        assert!(handle.permitted("read_file"));
        assert!(!handle.permitted("write_file"));
        assert!(!handle.permitted("delete_file"));
    }

    #[test]
    fn calls_to_unknown_servers_and_declined_approvals_fail_cleanly() {
        let mut config = Config::default();
        config.mcp.enabled = true;
        config.mcp.servers.push(server("fs", "true"));
        let registry = McpRegistry::from_config(&config, Path::new("/tmp"));
        let result = registry.call("mcp__nope__read", &json!({}), None);
        assert!(result.error);
        assert!(
            result.output.contains("not configured"),
            "{}",
            result.output
        );
        let result = registry.call("bogus_name", &json!({}), None);
        assert!(result.error);

        // require_approval defaults to false in this fixture; flip it.
        let mut settings = server("fs2", "true");
        settings.require_approval = true;
        let registry = McpRegistry::from_config(
            &Config {
                mcp: crate::config::McpSettings {
                    enabled: true,
                    servers: vec![settings],
                },
                ..Config::default()
            },
            Path::new("/tmp"),
        );
        let result = registry.call("mcp__fs2__read", &json!({}), None);
        assert!(result.error);
        assert!(result.output.contains("declined"), "{}", result.output);
    }

    /// A protocol stub that speaks MCP over stdio. When the test binary is
    /// re-executed with `HARMUS_MCP_STUB` set, this function runs as the
    /// server process instead of a test.
    #[test]
    fn stdio_stub_server() {
        let mode = match std::env::var("HARMUS_MCP_STUB") {
            Ok(mode) => mode,
            Err(_) => return,
        };
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        for line in stdin.lock().lines().map_while(Result::ok) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // Non-JSON noise must be tolerated by the client.
            println!("stub: starting");
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let method = value.get("method").and_then(|m| m.as_str()).unwrap_or("");
            let id = value.get("id").cloned();
            let result = match method {
                "initialize" => json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "stub", "version": "1" },
                }),
                "tools/list" => json!({
                    "tools": [
                        {
                            "name": "echo",
                            "description": "echo back a message",
                            "inputSchema": {
                                "type": "object",
                                "required": ["text"],
                                "properties": { "text": { "type": "string" } }
                            }
                        },
                        {
                            "name": "slow",
                            "description": "never answers in time",
                            "inputSchema": { "type": "object" }
                        }
                    ]
                }),
                "tools/call" => {
                    let name = value
                        .get("params")
                        .and_then(|p| p.get("name"))
                        .and_then(|n| n.as_str())
                        .unwrap_or("");
                    if name == "slow" {
                        if mode == "hang" {
                            std::thread::sleep(Duration::from_secs(30));
                        }
                        json!({ "content": [{ "type": "text", "text": "slow done" }] })
                    } else {
                        let text = value
                            .get("params")
                            .and_then(|p| p.get("arguments"))
                            .and_then(|a| a.get("text"))
                            .and_then(|t| t.as_str())
                            .unwrap_or("");
                        json!({
                            "content": [{ "type": "text", "text": format!("echo: {text}") }]
                        })
                    }
                }
                _ => json!({}),
            };
            if let Some(id) = id {
                let mut out = stdout.lock();
                let _ = writeln!(
                    out,
                    "{}",
                    json!({ "jsonrpc": "2.0", "id": id, "result": result })
                );
                let _ = out.flush();
            }
        }
    }

    fn stub_registry(root: &Path, timeout_secs: u64, mode: &str) -> McpRegistry {
        stub_registry_with(root, timeout_secs, mode, |_| {})
    }

    fn stub_registry_with(
        root: &Path,
        timeout_secs: u64,
        mode: &str,
        tweak: impl FnOnce(&mut McpServerSettings),
    ) -> McpRegistry {
        // The mode travels in the child environment only: a process-wide
        // variable would leak into other tests running in parallel.
        let exe = std::env::current_exe().expect("test binary");
        let mut settings = McpServerSettings {
            name: "stub".into(),
            command: exe.to_string_lossy().to_string(),
            args: vec![
                "--exact".into(),
                "mcp::tests::stdio_stub_server".into(),
                "--nocapture".into(),
            ],
            require_approval: false,
            timeout_secs,
            ..McpServerSettings::default()
        };
        settings.env.insert("HARMUS_MCP_STUB".into(), mode.into());
        tweak(&mut settings);
        let mut config = Config::default();
        config.mcp.enabled = true;
        config.mcp.servers.push(settings);
        McpRegistry::from_config(&config, root)
    }

    #[test]
    fn discovers_and_calls_a_real_stdio_server() {
        let dir = std::env::temp_dir().join(format!("harmus-mcp-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let registry = stub_registry(&dir, 15, "normal");
        let (tools, status) = registry.discover();
        assert_eq!(status.len(), 1, "{status:?}");
        assert!(status[0].ok, "{status:?}");
        assert_eq!(tools.len(), 2, "{tools:?}");
        let echo = tools.iter().find(|tool| tool.name == "echo").unwrap();
        assert_eq!(echo.qualified, "mcp__stub__echo");
        assert_eq!(
            echo.schema.get("type").and_then(Value::as_str),
            Some("object")
        );

        let specs = registry.specs().unwrap();
        assert_eq!(specs.len(), 2);
        assert!(specs[0].spec.description.starts_with("[mcp:stub]"));

        let result = registry.call("mcp__stub__echo", &json!({ "text": "hi" }), None);
        assert!(!result.error, "{}", result.output);
        assert_eq!(result.output, "echo: hi");

        // Schema validation rejects a missing required argument locally.
        let result = registry.call("mcp__stub__echo", &json!({}), None);
        assert!(result.error);
        assert!(result.output.contains("missing required argument"));

        registry.shutdown();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn denied_tools_are_never_offered_to_the_model() {
        let dir = std::env::temp_dir().join(format!("harmus-mcp-deny-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let registry = stub_registry_with(&dir, 15, "normal", |settings| {
            settings.deny_tools = vec!["slow".into()];
        });
        let (tools, status) = registry.discover();
        assert_eq!(tools.len(), 2, "the server still advertises both");
        let specs = registry.specs().unwrap();
        assert_eq!(specs.len(), 1, "only the permitted tool is offered");
        assert_eq!(specs[0].spec.name, "mcp__stub__echo");
        assert!(registry.has_tool("mcp__stub__slow"), "still a real tool");
        assert!(!registry.permitted("stub", "slow"));

        let listing = render_status(&tools, &status, Some(&registry));
        assert!(listing.contains("mcp__stub__slow [denied]"), "{listing}");
        assert!(listing.contains("never offered to the model"), "{listing}");

        // A denied call is refused by policy, not attempted.
        let result = registry.call("mcp__stub__slow", &json!({}), None);
        assert!(result.error, "{}", result.output);
        assert!(result.output.contains("denied"), "{}", result.output);
        registry.shutdown();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_slow_server_times_out_without_hanging_the_run() {
        let dir = std::env::temp_dir().join(format!("harmus-mcp-slow-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let registry = stub_registry(&dir, 1, "hang");
        let start = Instant::now();
        // Discovery itself answers quickly; the slow *tool* must time out.
        let (tools, status) = registry.discover();
        assert!(status[0].ok, "{status:?}");
        assert_eq!(tools.len(), 2);
        let result = registry.call("mcp__stub__slow", &json!({}), None);
        assert!(result.error, "{}", result.output);
        assert!(result.output.contains("timed out"), "{}", result.output);
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "took {:?}",
            start.elapsed()
        );
        registry.shutdown();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn external_tools_reuse_the_agent_tool_path() {
        let dir = std::env::temp_dir().join(format!("harmus-mcp-ext-{}", crate::util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let registry = Arc::new(stub_registry(&dir, 15, "normal"));
        let external = McpRegistry::external_tools(Arc::clone(&registry), None).unwrap();
        assert_eq!(external.specs.len(), 2);
        let call = crate::types::ToolCall::new(
            "c1",
            "mcp__stub__echo",
            json!({ "text": "through the loop" }),
        );
        let result = (external.execute)(&call);
        assert!(!result.error, "{}", result.output);
        assert_eq!(result.output, "echo: through the loop");
        registry.shutdown();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
