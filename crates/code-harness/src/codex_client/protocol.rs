//! Codex `app-server` JSON-RPC 2.0 request builders and notification parsers.

use crate::{
    relay::codex_mcp_server_config,
    types::{HarnessToolCall, MAX_UNTRUSTED_TEXT_BYTES, RelayConnectionInfo, clip_untrusted_text},
};
use serde_json::{Map, Value, json};
use std::path::Path;

pub fn initialize_params() -> Value {
    json!({
        "clientInfo": {
            "name": "cockpit-code",
            "title": "cockpit-code",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": {
            "experimentalApi": true,
            "optOutNotificationMethods": ["turn/diff/updated"],
        }
    })
}

pub fn thread_start_params(
    cwd: &Path,
    relay: Option<&RelayConnectionInfo>,
    model: Option<&str>,
    toolless: bool,
    read_only_scope: bool,
) -> Value {
    let mut params = Map::new();
    params.insert("cwd".into(), json!(cwd.to_string_lossy()));
    if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
        params.insert("model".into(), json!(m));
    }
    if toolless {
        params.insert("ephemeral".into(), json!(true));
        params.insert("approvalPolicy".into(), json!("untrusted"));
        params.insert("approvalsReviewer".into(), json!("user"));
        params.insert("sandbox".into(), json!("read-only"));
        params.insert(
            "developerInstructions".into(),
            json!(
                "You are running in a tool-less text-only auxiliary session. You have no tools. Do not run commands, read or write files, search the web, or call MCP servers. Answer directly in plain text."
            ),
        );
        let mut cfg = Map::new();
        cfg.insert("mcp_servers".into(), json!({}));
        cfg.insert("web_search".into(), json!("disabled"));
        cfg.insert(
            "features".into(),
            json!({
                "shell_tool": false,
                "unified_exec": false,
                "view_image": false,
                "sleep_tool": false,
                "apps": false,
                "web_search_request": false,
            }),
        );
        params.insert("config".into(), Value::Object(cfg));
    } else {
        let mut cfg = Map::new();
        if let Some(info) = relay {
            let (key, val) = codex_mcp_server_config(info);
            cfg.insert(key, val);
        }
        if read_only_scope {
            params.insert("sandbox".into(), json!("read-only"));
            cfg.insert(
                "features".into(),
                json!({
                    "shell_tool": false,
                    "unified_exec": false,
                }),
            );
        }
        if !cfg.is_empty() {
            params.insert("config".into(), Value::Object(cfg));
        }
    }
    Value::Object(params)
}

/// Strictest ask-everything turn configuration: `approvalPolicy: "untrusted"`
/// and `approvalsReviewer: "user"` so cockpit-code is always the judge.
/// Tool-less auxiliary sessions and read-only (`scope: []`) children force
/// `sandboxPolicy: { "type": "readOnly", "networkAccess": false }`.
pub fn turn_start_params(
    thread_id: &str,
    text: &str,
    toolless: bool,
    read_only_scope: bool,
    effort: Option<&str>,
) -> Value {
    let sandbox = if toolless || read_only_scope {
        json!({ "type": "readOnly", "networkAccess": false })
    } else {
        json!({ "type": "workspaceWrite" })
    };
    let mut params = Map::new();
    params.insert("threadId".into(), json!(thread_id));
    params.insert("input".into(), json!([{ "type": "text", "text": text }]));
    params.insert("approvalPolicy".into(), json!("untrusted"));
    params.insert("approvalsReviewer".into(), json!("user"));
    params.insert("sandboxPolicy".into(), sandbox);
    if let Some(e) = effort.filter(|s| !s.trim().is_empty()) {
        params.insert("effort".into(), json!(e));
    }
    Value::Object(params)
}

pub fn turn_steer_params(thread_id: &str, expected_turn_id: &str, text: &str) -> Value {
    json!({
        "threadId": thread_id,
        "expectedTurnId": expected_turn_id,
        "input": [{ "type": "text", "text": text }],
    })
}

pub fn turn_interrupt_params(thread_id: &str, turn_id: &str) -> Value {
    json!({
        "threadId": thread_id,
        "turnId": turn_id,
    })
}

pub fn parse_thread_id(result: &Value) -> Option<String> {
    result
        .get("thread")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .or_else(|| result.get("threadId").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub fn parse_turn_id(value: &Value) -> Option<String> {
    value
        .get("turn")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .or_else(|| value.get("turnId").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub fn extract_approval_item_id(params: &Value) -> Option<String> {
    params
        .get("itemId")
        .or_else(|| params.get("approvalId"))
        .or_else(|| params.get("elicitationId"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            params
                .get("serverName")
                .and_then(Value::as_str)
                .map(|s| format!("mcp-elicitation:{s}"))
        })
}

/// Decoded inbound notification from `codex app-server`.
#[derive(Clone, Debug)]
pub enum CodexNotification {
    TurnStarted {
        turn_id: String,
    },
    TurnCompleted {
        turn_id: String,
        status: String,
    },
    TextDelta {
        turn_id: String,
        text: String,
    },
    ThinkingDelta {
        turn_id: String,
        text: String,
    },
    ToolItem {
        turn_id: String,
        call: HarnessToolCall,
    },
    Notice(String),
    Ignored,
}

pub fn parse_notification(
    method: &str,
    params: &Value,
    is_gated: impl Fn(&str) -> bool,
) -> CodexNotification {
    match method {
        "turn/started" => parse_turn_id(params)
            .map(|turn_id| CodexNotification::TurnStarted { turn_id })
            .unwrap_or(CodexNotification::Ignored),
        "turn/completed" => {
            let Some(turn_id) = parse_turn_id(params) else {
                return CodexNotification::Ignored;
            };
            let status = params
                .get("turn")
                .and_then(|t| t.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            CodexNotification::TurnCompleted { turn_id, status }
        }
        "item/agentMessage/delta" | "item/agent_message/delta" => {
            let Some(turn_id) = parse_turn_id(params) else {
                return CodexNotification::Ignored;
            };
            params
                .get("delta")
                .and_then(Value::as_str)
                .map(|d| CodexNotification::TextDelta {
                    turn_id,
                    text: clip_untrusted_text(d, MAX_UNTRUSTED_TEXT_BYTES),
                })
                .unwrap_or(CodexNotification::Ignored)
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            let Some(turn_id) = parse_turn_id(params) else {
                return CodexNotification::Ignored;
            };
            params
                .get("delta")
                .and_then(Value::as_str)
                .map(|d| CodexNotification::ThinkingDelta {
                    turn_id,
                    text: clip_untrusted_text(d, MAX_UNTRUSTED_TEXT_BYTES),
                })
                .unwrap_or(CodexNotification::Ignored)
        }
        "item/started" | "item/completed" => {
            let Some(turn_id) = parse_turn_id(params) else {
                return CodexNotification::Ignored;
            };
            let Some(item) = params.get("item") else {
                return CodexNotification::Ignored;
            };
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            if !matches!(
                item_type,
                "commandExecution" | "fileChange" | "mcpToolCall" | "webSearch"
            ) {
                return CodexNotification::Ignored;
            }
            let item_id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            // Codex emits `item/started` *before* `item/*/requestApproval`, so
            // treat `item/started` as `"pending"` and only evaluate NotGated on
            // `item/completed` to avoid false positives on gated calls.
            let status = if method == "item/completed" {
                item.get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("completed")
            } else {
                "pending"
            };
            let (kind, title) = match item_type {
                "commandExecution" => (
                    "execute",
                    item.get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("Run command")
                        .to_owned(),
                ),
                "fileChange" => ("edit", "File change".to_owned()),
                "mcpToolCall" => {
                    let server = item.get("server").and_then(Value::as_str).unwrap_or("mcp");
                    let tool = item.get("tool").and_then(Value::as_str).unwrap_or("tool");
                    ("mcp", format!("MCP {server}.{tool}"))
                }
                _ => ("fetch", "Web search".to_owned()),
            };
            let gated = is_gated(&item_id);
            CodexNotification::ToolItem {
                turn_id,
                call: HarnessToolCall::new(
                    item_id,
                    clip_untrusted_text(&title, MAX_UNTRUSTED_TEXT_BYTES),
                    kind.into(),
                    status.into(),
                    gated,
                    Some(item.clone()),
                ),
            }
        }
        "mcpServer/startupFailed" => {
            let msg = params
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("MCP server startup failed");
            CodexNotification::Notice(clip_untrusted_text(msg, MAX_UNTRUSTED_TEXT_BYTES))
        }
        _ => CodexNotification::Ignored,
    }
}
