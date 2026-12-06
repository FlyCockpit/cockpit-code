//! Translates Codex `app-server` server-initiated approval requests into
//! cockpit-code's [`PermissionBridge`] and builds the exact Codex reply.

use crate::{
    permission::{GateDecision, HarnessActionKind, HarnessActionRequest, PermissionBridge},
    types::RelayToken,
};
use code_acp::rpc::RpcError;
use code_config::HarnessKind;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// Handle any of Codex's four server-initiated approval RPC methods.
pub async fn handle_approval_request(
    method: &str,
    params: &Value,
    bridge: &PermissionBridge,
    secret: Option<&RelayToken>,
    cancel: &CancellationToken,
) -> std::result::Result<Value, RpcError> {
    match method {
        "item/commandExecution/requestApproval" => {
            let item_id = item_id_from(params);
            bridge.mark_gated(&item_id);
            let command = params
                .get("command")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let title = command
                .as_deref()
                .map(|c| format!("Run {c}"))
                .unwrap_or_else(|| "Codex command execution".into());
            let req = HarnessActionRequest::new(
                HarnessKind::Codex,
                item_id,
                HarnessActionKind::Execute,
                title,
            )
            .with_command(command)
            .with_raw_input(Some(params.clone()));
            let decision = match req.sanitize_for_gate(secret) {
                Ok(clean) => bridge.decide(&clean, cancel).await,
                Err(reason) => GateDecision::Reject(reason.to_owned()),
            };
            // Never return `acceptForSession` so cockpit-code remains sole judge.
            let reply = if decision.is_allowed() {
                "accept"
            } else {
                "decline"
            };
            Ok(json!({ "decision": reply }))
        }
        "item/fileChange/requestApproval" => {
            let item_id = item_id_from(params);
            bridge.mark_gated(&item_id);
            let paths = extract_file_change_paths(params);
            let title = if paths.is_empty() {
                "Codex file change".to_owned()
            } else {
                format!("Edit {}", paths.join(", "))
            };
            let req = HarnessActionRequest::new(
                HarnessKind::Codex,
                item_id,
                HarnessActionKind::Edit,
                title,
            )
            .with_paths(paths)
            .with_raw_input(Some(params.clone()));
            let decision = match req.sanitize_for_gate(secret) {
                Ok(clean) => bridge.decide(&clean, cancel).await,
                Err(reason) => GateDecision::Reject(reason.to_owned()),
            };
            let reply = if decision.is_allowed() {
                "accept"
            } else {
                "decline"
            };
            Ok(json!({ "decision": reply }))
        }
        "item/permissions/requestApproval" => {
            let item_id = item_id_from(params);
            bridge.mark_gated(&item_id);
            let requested = params
                .get("permissions")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("Codex permission request");
            let req = HarnessActionRequest::new(
                HarnessKind::Codex,
                item_id,
                HarnessActionKind::Permissions,
                reason,
            )
            .with_raw_input(Some(params.clone()));
            let decision = match req.sanitize_for_gate(secret) {
                Ok(clean) => bridge.decide(&clean, cancel).await,
                Err(reason) => GateDecision::Reject(reason.to_owned()),
            };
            if decision.is_allowed() {
                Ok(json!({ "permissions": requested, "scope": "turn" }))
            } else {
                Ok(json!({ "permissions": {}, "scope": "turn" }))
            }
        }
        "mcpServer/elicitation/request" => {
            let server = params
                .get("serverName")
                .and_then(Value::as_str)
                .unwrap_or("mcp");
            let message = params
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("MCP elicitation request");
            let id = params
                .get("elicitationId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("mcp-elicitation:{server}"));
            bridge.mark_gated(&id);
            let req = HarnessActionRequest::new(
                HarnessKind::Codex,
                id,
                HarnessActionKind::Mcp,
                format!("MCP {server}: {message}"),
            )
            .with_raw_input(Some(params.clone()));
            let decision = match req.sanitize_for_gate(secret) {
                Ok(clean) => bridge.decide(&clean, cancel).await,
                Err(reason) => GateDecision::Reject(reason.to_owned()),
            };
            let action = match decision {
                GateDecision::AllowOnce | GateDecision::AllowAlways => "accept",
                GateDecision::Reject(_) => "decline",
                GateDecision::Cancel => "cancel",
            };
            Ok(json!({ "action": action }))
        }
        other => Err(RpcError::new(
            code_acp::rpc::METHOD_NOT_FOUND,
            format!("unsupported Codex client method: {other}"),
        )),
    }
}

fn item_id_from(params: &Value) -> String {
    params
        .get("itemId")
        .or_else(|| params.get("approvalId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn extract_file_change_paths(params: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(changes) = params.get("changes").and_then(Value::as_array) {
        for ch in changes {
            if let Some(p) = ch.get("path").and_then(Value::as_str) {
                out.push(p.to_owned());
            }
        }
    }
    if out.is_empty()
        && let Some(p) = params.get("path").and_then(Value::as_str)
    {
        out.push(p.to_owned());
    }
    out
}
