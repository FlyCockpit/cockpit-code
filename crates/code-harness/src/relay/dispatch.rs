//! MCP JSON-RPC 2.0 dispatcher for the loopback relay (`cockpit-code-mcp`).
//!
//! Exposes `script`, `terminal`, `user_script`, and `agents` over standard MCP
//! `tools/list` + `tools/call`, plus `cockpit/mcp_list`, `cockpit/mcp_describe`,
//! and `cockpit/mcp_call` for the `cockpit-code mcp` CLI.

use crate::{
    relay::tokens::RelayScope,
    types::{MAX_UNTRUSTED_TEXT_BYTES, RELAY_SERVER_NAME, clip_untrusted_text},
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

/// Metadata for one shared MCP tool returned by `cockpit/mcp_list` / `describe`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedMcpTool {
    server: String,
    name: String,
    description: String,
    input_schema: Value,
}

impl SharedMcpTool {
    pub fn new(
        server: impl Into<String>,
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            server: server.into(),
            name: name.into(),
            description: description.into(),
            input_schema,
        }
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn input_schema(&self) -> &Value {
        &self.input_schema
    }
}

/// Tool call outcome returned by a [`RelayBackend`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayToolResult {
    text: String,
    is_error: bool,
}

impl RelayToolResult {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            text: clip_untrusted_text(&text.into(), MAX_UNTRUSTED_TEXT_BYTES),
            is_error: false,
        }
    }

    pub fn err(text: impl Into<String>) -> Self {
        Self {
            text: clip_untrusted_text(&text.into(), MAX_UNTRUSTED_TEXT_BYTES),
            is_error: true,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_error(&self) -> bool {
        self.is_error
    }

    fn to_mcp_value(&self) -> Value {
        json!({
            "content": [{ "type": "text", "text": self.text }],
            "isError": self.is_error,
        })
    }
}

/// Engine-backed handler invoked by the MCP relay after authentication and scope checks.
#[async_trait]
pub trait RelayBackend: Send + Sync {
    async fn list_mcp_tools(
        &self,
        scope: &RelayScope,
        server_filter: Option<&str>,
    ) -> std::result::Result<Vec<SharedMcpTool>, String>;

    async fn describe_mcp_tool(
        &self,
        scope: &RelayScope,
        server: &str,
        tool: &str,
    ) -> std::result::Result<SharedMcpTool, String>;

    async fn call_mcp_tool(
        &self,
        scope: &RelayScope,
        server: &str,
        tool: &str,
        arguments: Value,
    ) -> RelayToolResult;

    async fn run_script(&self, scope: &RelayScope, code: &str) -> RelayToolResult;

    async fn queue_terminal(&self, scope: &RelayScope, arguments: Value) -> RelayToolResult;

    async fn queue_user_script(&self, scope: &RelayScope, arguments: Value) -> RelayToolResult;

    async fn manage_agents(&self, scope: &RelayScope, arguments: Value) -> RelayToolResult;

    async fn manage_heartbeat(&self, _scope: &RelayScope, _arguments: Value) -> RelayToolResult {
        RelayToolResult::err("heartbeat tool is not supported by this relay backend")
    }
}

/// Dispatch one authenticated JSON-RPC 2.0 frame.
/// Returns `Ok(None)` for notifications (HTTP 202) and `Ok(Some(json_response))` for requests.
pub async fn dispatch_rpc(
    backend: &Arc<dyn RelayBackend>,
    scope: &RelayScope,
    frame: &Value,
) -> Option<Value> {
    let method = frame.get("method").and_then(Value::as_str);
    let id = frame.get("id").filter(|v| !v.is_null()).cloned();

    // JSON-RPC notification (no `id` or `notifications/*`): accept without response body.
    let id = id?;
    let Some(method) = method else {
        return Some(rpc_error(
            &id,
            -32600,
            "invalid JSON-RPC request: missing method",
        ));
    };
    let params = frame.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "server/discover" => Some(rpc_ok(
            &id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "serverInfo": {
                    "name": RELAY_SERVER_NAME,
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "capabilities": { "tools": {} },
            }),
        )),
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(MCP_PROTOCOL_VERSION);
            let version = match requested {
                "2024-11-05" | "2025-03-26" | "2025-06-18" => requested,
                _ => MCP_PROTOCOL_VERSION,
            };
            Some(rpc_ok(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": {
                        "name": RELAY_SERVER_NAME,
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
            ))
        }
        "ping" => Some(rpc_ok(&id, json!({}))),
        "tools/list" => Some(rpc_ok(&id, json!({ "tools": tool_definitions(scope) }))),
        "tools/call" => {
            let result = handle_tool_call(backend, scope, &params).await;
            Some(rpc_ok(&id, result.to_mcp_value()))
        }
        "cockpit/mcp_list" => Some(handle_cli_list(backend, scope, &id, &params).await),
        "cockpit/mcp_describe" => Some(handle_cli_describe(backend, scope, &id, &params).await),
        "cockpit/mcp_call" => Some(handle_cli_call(backend, scope, &id, &params).await),
        _ => Some(rpc_error(
            &id,
            -32601,
            &format!("method not found: {method}"),
        )),
    }
}

fn tool_definitions(scope: &RelayScope) -> Vec<Value> {
    let mut tools = vec![json!({
        "name": "script",
        "description": "Run a short Monty Python script against cockpit-code's shared MCP servers (`mcp.SERVER.TOOL(...)`) and read-only discovery/file helpers (`mcp.list()`, `mcp.search()`, `mcp.describe()`, `read(path=...)`, `grep(pattern=...)`, `glob(pattern=...)`). All calls pass cockpit-code's permission gate; credentials never leave cockpit-code.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "code": { "type": "string", "description": "Monty Python source code to execute." }
            },
            "required": ["code"]
        }
    })];

    if scope.allow_user_queue() {
        tools.push(json!({
            "name": "terminal",
            "description": "Queue a shell command for the human user to review and run in cockpit-code. Subject to cockpit-code's mode rules (non-blocking only while unattended).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Explanation shown to the user." },
                    "command": { "type": "string", "description": "Shell command for the user to review and run." },
                    "share": { "type": "string", "enum": ["status", "output"] },
                    "wait": { "type": "string", "enum": ["blocking", "whenever"] }
                },
                "required": ["prompt", "command"]
            }
        }));
        tools.push(json!({
            "name": "user_script",
            "description": "Queue a Monty script with `user.secret`/`user.text`/`user.confirm`/`user.choose` prompts for the human user to review and run. Secrets never leave cockpit-code.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Explanation shown to the user." },
                    "code": { "type": "string", "description": "Monty Python source code." },
                    "share": { "type": "string", "enum": ["status", "output"] },
                    "wait": { "type": "string", "enum": ["blocking", "whenever"] }
                },
                "required": ["prompt", "code"]
            }
        }));
    }

    if scope.allow_agents() {
        tools.push(json!({
            "name": "agents",
            "description": "Start, list, inspect (`show`/`status`), steer (`message`/`steer`), or stop subagents (native cockpit-code agents or enabled external harnesses) under this node in cockpit-code's session tree, respecting max_depth and per-harness settings.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["start", "list", "show", "status", "message", "steer", "stop"] },
                    "harness": { "type": "string", "description": "Optional external harness: agy, claude, codex, copilot, grok, opencode, or a custom harness name." },
                    "agent": { "type": "string", "description": "Native subagent role (build, plan, explore) or external harness name (agy, claude, codex, copilot, grok, opencode, or custom)." },
                    "prompt": { "type": "string" },
                    "text": { "type": "string", "description": "Message text for message/steer actions." },
                    "title": { "type": "string" },
                    "id": { "type": "string", "description": "Target agent id for show/status/stop." },
                    "agentId": { "type": "string", "description": "Alias for id/to." },
                    "to": { "type": "string", "description": "Target agent id (or 'parent') for message/steer." },
                    "reason": { "type": "string", "description": "Reason for stop action." },
                    "background": { "type": "boolean" },
                    "cwd": { "type": "string" }
                },
                "required": ["action"]
            }
        }));
    }

    tools.push(json!({
        "name": "heartbeat",
        "description": "Schedule, list, or stop periodic/one-shot check-ins (`set`, `list`, `stop`) for this agent in cockpit-code. `set` requires `intervalSecs` (300..=86400) and `maxDurationSecs` (>= intervalSecs, <= 604800), with optional `count` (>= 1) and `label`.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["set", "list", "stop"] },
                "id": { "type": "string", "description": "Heartbeat id (required for stop)." },
                "status": { "type": "string", "enum": ["active", "all"], "description": "Filter for list; defaults to active." },
                "intervalSecs": { "type": "integer", "minimum": 300, "maximum": 86400 },
                "maxDurationSecs": { "type": "integer", "minimum": 300, "maximum": 604800 },
                "count": { "type": "integer", "minimum": 1, "maximum": 1000 },
                "label": { "type": "string" }
            },
            "required": ["action"],
            "additionalProperties": false
        }
    }));

    tools
}

async fn handle_tool_call(
    backend: &Arc<dyn RelayBackend>,
    scope: &RelayScope,
    params: &Value,
) -> RelayToolResult {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return RelayToolResult::err("tools/call missing tool name");
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    match name {
        "script" => {
            let Some(code) = args.get("code").and_then(Value::as_str) else {
                return RelayToolResult::err("script requires string argument 'code'");
            };
            backend.run_script(scope, code).await
        }
        "terminal" => {
            if !scope.allow_user_queue() {
                return RelayToolResult::err(
                    "terminal is unavailable in this session (no interactive frontend or driven over ACP)",
                );
            }
            backend.queue_terminal(scope, args).await
        }
        "user_script" => {
            if !scope.allow_user_queue() {
                return RelayToolResult::err(
                    "user_script is unavailable in this session (no interactive frontend or driven over ACP)",
                );
            }
            backend.queue_user_script(scope, args).await
        }
        "agents" => {
            if !scope.allow_agents() {
                return RelayToolResult::err("agents tool is disabled for this node");
            }
            if let Err(msg) = validate_agents_request(scope, &args) {
                return RelayToolResult::err(msg);
            }
            backend.manage_agents(scope, args).await
        }
        "heartbeat" => backend.manage_heartbeat(scope, args).await,
        other => RelayToolResult::err(format!("unknown relay tool '{other}'")),
    }
}

fn validate_agents_request(scope: &RelayScope, args: &Value) -> std::result::Result<(), String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("start");
    if action == "start" {
        if !scope.can_spawn_child() {
            let max = scope.max_depth().unwrap_or(scope.depth());
            return Err(format!(
                "subagent depth limit reached: node is at depth {} of max_depth {max}; cannot start another child",
                scope.depth()
            ));
        }
        let requested_harness = args
            .get("harness")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .or_else(|| {
                args.get("agent")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !matches!(s.as_str(), "build" | "plan" | "explore"))
            });
        if let Some(harness_name) = requested_harness
            && !scope.is_harness_name_enabled(&harness_name)
        {
            return Err(format!(
                "harness '{harness_name}' is disabled or not configured in cockpit-code settings and cannot be started"
            ));
        }
    }
    Ok(())
}

async fn handle_cli_list(
    backend: &Arc<dyn RelayBackend>,
    scope: &RelayScope,
    id: &Value,
    params: &Value,
) -> Value {
    if !scope.mcp_sharing_enabled() {
        return rpc_ok(id, json!({ "sharingEnabled": false, "tools": [] }));
    }
    let server_filter = params.get("server").and_then(Value::as_str);
    if let Some(server) = server_filter
        && !scope.is_mcp_server_shared(server)
    {
        return rpc_error(
            id,
            -32001,
            &format!("MCP server '{server}' is not shared with child harnesses"),
        );
    }
    match backend.list_mcp_tools(scope, server_filter).await {
        Ok(tools) => {
            let filtered: Vec<SharedMcpTool> = tools
                .into_iter()
                .filter(|t| scope.is_mcp_server_shared(t.server()))
                .collect();
            rpc_ok(id, json!({ "sharingEnabled": true, "tools": filtered }))
        }
        Err(msg) => rpc_error(id, -32000, &msg),
    }
}

async fn handle_cli_describe(
    backend: &Arc<dyn RelayBackend>,
    scope: &RelayScope,
    id: &Value,
    params: &Value,
) -> Value {
    if !scope.mcp_sharing_enabled() {
        return rpc_error(
            id,
            -32001,
            "MCP sharing is disabled in cockpit-code settings",
        );
    }
    let (Some(server), Some(tool)) = (
        params.get("server").and_then(Value::as_str),
        params.get("tool").and_then(Value::as_str),
    ) else {
        return rpc_error(id, -32602, "describe requires 'server' and 'tool'");
    };
    if !scope.is_mcp_server_shared(server) {
        return rpc_error(
            id,
            -32001,
            &format!("MCP server '{server}' is not shared with child harnesses"),
        );
    }
    match backend.describe_mcp_tool(scope, server, tool).await {
        Ok(desc) => rpc_ok(id, serde_json::to_value(desc).unwrap_or(Value::Null)),
        Err(msg) => rpc_error(id, -32000, &msg),
    }
}

async fn handle_cli_call(
    backend: &Arc<dyn RelayBackend>,
    scope: &RelayScope,
    id: &Value,
    params: &Value,
) -> Value {
    if !scope.mcp_sharing_enabled() {
        return rpc_error(
            id,
            -32001,
            "MCP sharing is disabled in cockpit-code settings",
        );
    }
    let (Some(server), Some(tool)) = (
        params.get("server").and_then(Value::as_str),
        params.get("tool").and_then(Value::as_str),
    ) else {
        return rpc_error(id, -32602, "call requires 'server' and 'tool'");
    };
    if !scope.is_mcp_server_shared(server) {
        return rpc_error(
            id,
            -32001,
            &format!("MCP server '{server}' is not shared with child harnesses"),
        );
    }
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let res = backend.call_mcp_tool(scope, server, tool, arguments).await;
    rpc_ok(id, res.to_mcp_value())
}

fn rpc_ok(id: &Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}
