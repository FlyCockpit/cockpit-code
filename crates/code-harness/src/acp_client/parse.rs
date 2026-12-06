//! Permissive ACP v1 JSON-RPC frame parsers for external harnesses.
//!
//! Real harnesses emit vendor extensions (`_x.ai/*`, `_claude/*`, `_meta.*`,
//! duplicate snake_case capability fields, and custom `sessionUpdate` types).
//! Everything here decodes permissively and caps untrusted strings.

use crate::{
    permission::{AcpPermissionOption, HarnessActionKind, HarnessActionRequest},
    spec::{advertise_fs_write, send_http_mcp_without_capability},
    types::{
        HarnessCapabilities, HarnessToolCall, MAX_UNTRUSTED_TEXT_BYTES, SteerMode,
        clip_untrusted_text,
    },
};
use code_config::HarnessKind;
use serde_json::Value;

/// Parsed result of an ACP `initialize` response.
#[derive(Clone, Debug)]
pub struct InitInfo {
    capabilities: HarnessCapabilities,
    raw_http_mcp: bool,
}

impl InitInfo {
    pub fn capabilities(&self) -> &HarnessCapabilities {
        &self.capabilities
    }

    pub fn should_send_http_mcp(&self, kind: HarnessKind) -> bool {
        self.raw_http_mcp || send_http_mcp_without_capability(kind)
    }
}

/// Decode `initialize` response result permissively.
pub fn parse_initialize_result(kind: HarnessKind, result: &Value) -> InitInfo {
    let agent_info = result.get("agentInfo").or_else(|| result.get("agent_info"));
    let agent_name = agent_info
        .and_then(|v| v.get("name"))
        .and_then(Value::as_str)
        .unwrap_or(kind.as_str())
        .to_owned();
    let agent_version = agent_info
        .and_then(|v| v.get("version"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let caps = result
        .get("agentCapabilities")
        .or_else(|| result.get("agent_capabilities"));
    let raw_http_mcp = caps
        .and_then(|c| {
            c.get("mcpCapabilities")
                .or_else(|| c.get("mcp_capabilities"))
        })
        .and_then(|m| m.get("http"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let supports_acp_steering = result
        .get("_meta")
        .and_then(|m| m.get("steering"))
        .and_then(|s| s.get("supported"))
        .and_then(Value::as_bool)
        .or_else(|| {
            caps.and_then(|c| c.get("_meta"))
                .and_then(|m| m.get("steering"))
                .and_then(|s| s.get("supported"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);

    let steer_mode = if supports_acp_steering {
        SteerMode::AcpSteering
    } else if matches!(kind, HarnessKind::Agy) {
        SteerMode::AcpConcurrentPrompt
    } else {
        SteerMode::EndOfTurnQueue
    };

    let capabilities = HarnessCapabilities::new(
        kind,
        agent_name,
        agent_version,
        steer_mode,
        raw_http_mcp || send_http_mcp_without_capability(kind),
        true,
        advertise_fs_write(kind),
    );
    InitInfo {
        capabilities,
        raw_http_mcp,
    }
}

/// Parsed fields from ACP `session/new` response.
#[derive(Clone, Debug)]
pub struct NewSessionInfo {
    session_id: String,
    current_mode: Option<String>,
    available_modes: Vec<String>,
}

impl NewSessionInfo {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn current_mode(&self) -> Option<&str> {
        self.current_mode.as_deref()
    }

    pub fn has_mode(&self, mode: &str) -> bool {
        self.available_modes.iter().any(|m| m == mode)
    }
}

pub fn parse_new_session_result(result: &Value) -> Option<NewSessionInfo> {
    let session_id = result
        .get("sessionId")
        .or_else(|| result.get("session_id"))
        .and_then(Value::as_str)?
        .to_owned();
    let modes = result.get("modes");
    let current_mode = modes
        .and_then(|m| m.get("currentModeId").or_else(|| m.get("current_mode_id")))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let available_modes = modes
        .and_then(|m| m.get("availableModes").or_else(|| m.get("available_modes")))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Some(NewSessionInfo {
        session_id,
        current_mode,
        available_modes,
    })
}

/// Decoded ACP `session/request_permission` payload.
#[derive(Clone, Debug)]
pub struct ParsedPermissionRequest {
    request: HarnessActionRequest,
    options: Vec<AcpPermissionOption>,
}

impl ParsedPermissionRequest {
    pub fn request(&self) -> &HarnessActionRequest {
        &self.request
    }

    pub fn options(&self) -> &[AcpPermissionOption] {
        &self.options
    }
}

pub fn parse_permission_request(
    kind: HarnessKind,
    params: &Value,
) -> Option<ParsedPermissionRequest> {
    let tool_call = params.get("toolCall").or_else(|| params.get("tool_call"))?;
    let tool_call_id = tool_call
        .get("toolCallId")
        .or_else(|| tool_call.get("tool_call_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let title = tool_call
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("External harness tool call")
        .to_owned();
    let action_kind =
        HarnessActionKind::from_acp_kind(tool_call.get("kind").and_then(Value::as_str));
    let raw_input = tool_call
        .get("rawInput")
        .or_else(|| tool_call.get("raw_input"))
        .cloned();
    let command = raw_input.as_ref().and_then(|v| {
        v.get("command")
            .or_else(|| v.get("cmd"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    });
    let mut paths: Vec<String> = tool_call
        .get("locations")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|loc| {
                    loc.get("path")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    if paths.is_empty()
        && let Some(p) = raw_input
            .as_ref()
            .and_then(|v| v.get("path").or_else(|| v.get("file_path")))
            .and_then(Value::as_str)
    {
        paths.push(p.to_owned());
    }

    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|opt| {
                    let option_id = opt
                        .get("optionId")
                        .or_else(|| opt.get("option_id"))
                        .and_then(Value::as_str)?
                        .to_owned();
                    let opt_kind = opt
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("allow_once")
                        .to_owned();
                    let name = opt
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&option_id)
                        .to_owned();
                    Some(AcpPermissionOption::new(option_id, opt_kind, name))
                })
                .collect()
        })
        .unwrap_or_default();

    let request = HarnessActionRequest::new(kind, tool_call_id, action_kind, title)
        .with_command(command)
        .with_paths(paths)
        .with_raw_input(raw_input);
    Some(ParsedPermissionRequest { request, options })
}

/// Decoded variant of an ACP `session/update` notification.
#[derive(Clone, Debug)]
pub enum ParsedSessionUpdate {
    TextDelta(String),
    ThinkingDelta(String),
    ToolCall(HarnessToolCall),
    ModeChanged(String),
    Notice(String),
    Ignored,
}

pub fn parse_session_update(
    params: &Value,
    is_gated: impl Fn(&str) -> bool,
) -> ParsedSessionUpdate {
    let Some(update) = params.get("update") else {
        return ParsedSessionUpdate::Ignored;
    };
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .and_then(Value::as_str)
        .unwrap_or("");

    match kind {
        "agent_message_chunk" => extract_content_text(update)
            .map(|t| {
                ParsedSessionUpdate::TextDelta(clip_untrusted_text(&t, MAX_UNTRUSTED_TEXT_BYTES))
            })
            .unwrap_or(ParsedSessionUpdate::Ignored),
        "agent_thought_chunk" => extract_content_text(update)
            .map(|t| {
                ParsedSessionUpdate::ThinkingDelta(clip_untrusted_text(
                    &t,
                    MAX_UNTRUSTED_TEXT_BYTES,
                ))
            })
            .unwrap_or(ParsedSessionUpdate::Ignored),
        "tool_call" | "tool_call_update" => {
            let id = update
                .get("toolCallId")
                .or_else(|| update.get("tool_call_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("tool call")
                .to_owned();
            let tool_kind = update
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("other")
                .to_owned();
            let default_status = if kind == "tool_call" {
                "pending"
            } else {
                "in_progress"
            };
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or(default_status)
                .to_owned();
            let raw_input = update
                .get("rawInput")
                .or_else(|| update.get("raw_input"))
                .cloned();
            let gated = is_gated(&id);
            ParsedSessionUpdate::ToolCall(HarnessToolCall::new(
                id,
                clip_untrusted_text(&title, MAX_UNTRUSTED_TEXT_BYTES),
                tool_kind,
                status,
                gated,
                raw_input,
            ))
        }
        "current_mode_update" => update
            .get("currentModeId")
            .or_else(|| update.get("current_mode_id"))
            .and_then(Value::as_str)
            .map(|m| ParsedSessionUpdate::ModeChanged(m.to_owned()))
            .unwrap_or(ParsedSessionUpdate::Ignored),
        _ => {
            // Surface sideload / warning notices if present in `_meta.notice`.
            if let Some(msg) = update
                .get("_meta")
                .and_then(|m| m.get("notice"))
                .and_then(Value::as_str)
            {
                ParsedSessionUpdate::Notice(clip_untrusted_text(msg, MAX_UNTRUSTED_TEXT_BYTES))
            } else {
                ParsedSessionUpdate::Ignored
            }
        }
    }
}

fn extract_content_text(update: &Value) -> Option<String> {
    let content = update.get("content")?;
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return Some(text.to_owned());
    }
    if let Some(arr) = content.as_array() {
        let joined: String = arr
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_agy_and_claude_capabilities_permissively() {
        let agy_init = json!({
            "protocolVersion": 1,
            "agentInfo": { "name": "Antigravity ACP Server", "version": "1.5.25" },
            "agentCapabilities": { "loadSession": true, "load_session": true }
        });
        let info = parse_initialize_result(HarnessKind::Agy, &agy_init);
        assert!(info.should_send_http_mcp(HarnessKind::Agy));
        assert_eq!(
            info.capabilities().steer_mode(),
            SteerMode::AcpConcurrentPrompt
        );
        assert!(!info.capabilities().supports_client_fs_write());

        let claude_init = json!({
            "protocolVersion": 1,
            "agentInfo": { "name": "@agentclientprotocol/claude-agent-acp", "version": "0.115.0" },
            "agentCapabilities": { "mcpCapabilities": { "http": true } },
            "_meta": { "steering": { "supported": true } }
        });
        let info = parse_initialize_result(HarnessKind::Claude, &claude_init);
        assert!(info.should_send_http_mcp(HarnessKind::Claude));
        assert_eq!(info.capabilities().steer_mode(), SteerMode::AcpSteering);
        assert!(info.capabilities().supports_client_fs_write());
    }
}
