//! Translates Codex `app-server` server-initiated approval requests into
//! cockpit-code's [`PermissionBridge`] and builds the exact Codex reply.

use crate::{
    permission::{GateDecision, MAX_SUMMARY_BYTES, PermissionBridge},
    types::{HarnessEventSink, RelayToken, clip_untrusted_text},
};
use code_acp::rpc::RpcError;
use code_engine::harness_api::{ExternalActionKind, ExternalActionRequest};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn codex_decision_str(decision: &GateDecision) -> &'static str {
    // Never return `acceptForSession` so cockpit-code remains sole judge.
    match decision {
        GateDecision::AllowOnce | GateDecision::AllowAlways => "accept",
        GateDecision::Reject(_) => "decline",
        GateDecision::Cancel => "cancel",
    }
}

/// Handle any of Codex's four server-initiated approval RPC methods.
pub async fn handle_approval_request(
    method: &str,
    params: &Value,
    bridge: &PermissionBridge,
    events_tx: &HarnessEventSink,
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
            let req = ExternalActionRequest {
                harness: "codex".into(),
                tool_call_id: item_id,
                action_kind: ExternalActionKind::Execute,
                title: clip_untrusted_text(&title, MAX_SUMMARY_BYTES),
                command,
                paths: vec![],
                raw_input: Some(params.clone()),
            };
            let decision = bridge.decide(&req, events_tx, secret, cancel).await;
            Ok(json!({ "decision": codex_decision_str(&decision) }))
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
            let req = ExternalActionRequest {
                harness: "codex".into(),
                tool_call_id: item_id,
                action_kind: ExternalActionKind::Edit,
                title: clip_untrusted_text(&title, MAX_SUMMARY_BYTES),
                command: None,
                paths,
                raw_input: Some(params.clone()),
            };
            let decision = bridge.decide(&req, events_tx, secret, cancel).await;
            Ok(json!({ "decision": codex_decision_str(&decision) }))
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
            let req = ExternalActionRequest {
                harness: "codex".into(),
                tool_call_id: item_id,
                action_kind: ExternalActionKind::Permissions,
                title: clip_untrusted_text(reason, MAX_SUMMARY_BYTES),
                command: None,
                paths: vec![],
                raw_input: Some(params.clone()),
            };
            let decision = bridge.decide(&req, events_tx, secret, cancel).await;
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
            let req = ExternalActionRequest {
                harness: "codex".into(),
                tool_call_id: id,
                action_kind: ExternalActionKind::Mcp,
                title: clip_untrusted_text(&format!("MCP {server}: {message}"), MAX_SUMMARY_BYTES),
                command: None,
                paths: vec![],
                raw_input: Some(params.clone()),
            };
            let decision = bridge.decide(&req, events_tx, secret, cancel).await;
            Ok(json!({ "action": codex_decision_str(&decision) }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::HarnessGate;
    use async_trait::async_trait;
    use code_engine::harness_api::ExternalHarnessEvent;
    use std::sync::{Arc, Mutex};

    struct FixedGate(GateDecision);

    #[async_trait]
    impl HarnessGate for FixedGate {
        async fn authorize(
            &self,
            _req: &ExternalActionRequest,
            _cancel: &CancellationToken,
        ) -> GateDecision {
            self.0.clone()
        }
    }

    #[tokio::test]
    async fn codex_approval_maps_cancel_distinct_from_decline_and_records_sanitize_denial() {
        let cancel = CancellationToken::new();
        let events: Arc<Mutex<Vec<ExternalHarnessEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_capture = Arc::clone(&events);
        let sink = HarnessEventSink::direct(move |ev| {
            events_capture.lock().unwrap().push(ev);
        });

        let cancel_bridge = PermissionBridge::new(Arc::new(FixedGate(GateDecision::Cancel)));
        let cmd_reply = handle_approval_request(
            "item/commandExecution/requestApproval",
            &json!({ "itemId": "c1", "command": "ls" }),
            &cancel_bridge,
            &sink,
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(cmd_reply["decision"], "cancel");
        let fc_reply = handle_approval_request(
            "item/fileChange/requestApproval",
            &json!({ "itemId": "f1", "changes": [{ "path": "a.txt" }] }),
            &cancel_bridge,
            &sink,
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(fc_reply["decision"], "cancel");

        let tok = RelayToken::new("relay-secret-codex-99".into());
        let allow_bridge = PermissionBridge::new(Arc::new(FixedGate(GateDecision::AllowOnce)));
        let leak_reply = handle_approval_request(
            "item/commandExecution/requestApproval",
            &json!({ "itemId": "c2", "command": "echo relay-secret-codex-99" }),
            &allow_bridge,
            &sink,
            Some(&tok),
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(leak_reply["decision"], "decline");
        assert_eq!(allow_bridge.take_turn_denials().len(), 1);
        let evs = events.lock().unwrap();
        assert!(evs.iter().any(|e| matches!(
            e,
            ExternalHarnessEvent::PermissionDecision { decision, tool_call_id, .. } if decision == "reject" && tool_call_id == "c2"
        )));
    }
}
