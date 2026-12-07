//! Translates Codex `app-server` server-initiated approval requests into
//! cockpit-code's [`PermissionBridge`] and builds the exact Codex reply.

use crate::{
    permission::{GateDecision, HarnessActionKind, HarnessActionRequest, PermissionBridge},
    types::{
        HarnessEvent, HarnessEventSink, HarnessPermissionDecision, RelayToken, clip_untrusted_text,
        redact_token,
    },
};
use code_acp::rpc::RpcError;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

async fn evaluate_codex_request(
    req: &HarnessActionRequest,
    bridge: &PermissionBridge,
    events_tx: &HarnessEventSink,
    secret: Option<&RelayToken>,
    cancel: &CancellationToken,
) -> GateDecision {
    match req.sanitize_for_gate(secret) {
        Ok(clean) => {
            let oversized = clean.is_command_oversized();
            let (decision, reached_gate) = bridge.decide_with_audit(&clean, cancel).await;
            if !reached_gate {
                let (dec_str, reason) = match &decision {
                    GateDecision::AllowOnce | GateDecision::AllowAlways => ("allow", None),
                    GateDecision::Reject(r) => ("reject", Some(clip_untrusted_text(r, 1024))),
                    GateDecision::Cancel => ("cancel", None),
                };
                events_tx.emit(HarnessEvent::PermissionDecision(
                    HarnessPermissionDecision {
                        tool_call_id: clean.tool_call_id().to_owned(),
                        title: clean.title().to_owned(),
                        kind: clean.kind().as_str().to_owned(),
                        decision: dec_str.into(),
                        reason,
                        command: if oversized {
                            None
                        } else {
                            clean.command().map(|c| clip_untrusted_text(c, 4096))
                        },
                        paths: clean.paths().iter().take(16).cloned().collect(),
                    },
                ));
            }
            decision
        }
        Err(reason) => {
            let clean_id = redact_token(req.tool_call_id(), secret);
            let clean_title = redact_token(req.title(), secret);
            bridge.record_denial(&clean_id, &clean_title, req.kind().as_str(), reason);
            events_tx.emit(HarnessEvent::PermissionDecision(
                HarnessPermissionDecision {
                    tool_call_id: clean_id,
                    title: clean_title,
                    kind: req.kind().as_str().to_owned(),
                    decision: "reject".into(),
                    reason: Some(reason.to_owned()),
                    command: None,
                    paths: Vec::new(),
                },
            ));
            GateDecision::Reject(reason.to_owned())
        }
    }
}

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
            let req =
                HarnessActionRequest::new("codex", item_id, HarnessActionKind::Execute, title)
                    .with_command(command)
                    .with_raw_input(Some(params.clone()));
            let decision = evaluate_codex_request(&req, bridge, events_tx, secret, cancel).await;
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
            let req = HarnessActionRequest::new("codex", item_id, HarnessActionKind::Edit, title)
                .with_paths(paths)
                .with_raw_input(Some(params.clone()));
            let decision = evaluate_codex_request(&req, bridge, events_tx, secret, cancel).await;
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
            let req =
                HarnessActionRequest::new("codex", item_id, HarnessActionKind::Permissions, reason)
                    .with_raw_input(Some(params.clone()));
            let decision = evaluate_codex_request(&req, bridge, events_tx, secret, cancel).await;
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
                "codex",
                id,
                HarnessActionKind::Mcp,
                format!("MCP {server}: {message}"),
            )
            .with_raw_input(Some(params.clone()));
            let decision = evaluate_codex_request(&req, bridge, events_tx, secret, cancel).await;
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
    use crate::permission::{HarnessGate, SafetyVerdict};
    use async_trait::async_trait;
    use code_config::PermissionMode;
    use std::sync::{Arc, Mutex};

    struct FixedGate(GateDecision);

    #[async_trait]
    impl HarnessGate for FixedGate {
        fn mode(&self) -> PermissionMode {
            PermissionMode::Manual
        }
        async fn review_action(
            &self,
            _req: &HarnessActionRequest,
            _cancel: &CancellationToken,
        ) -> SafetyVerdict {
            SafetyVerdict::Unsure("manual".into())
        }
        async fn ask_user(
            &self,
            _req: &HarnessActionRequest,
            _reason: Option<&str>,
            _cancel: &CancellationToken,
        ) -> GateDecision {
            self.0.clone()
        }
    }

    #[tokio::test]
    async fn codex_approval_maps_cancel_distinct_from_decline_and_records_sanitize_denial() {
        let cancel = CancellationToken::new();
        let events: Arc<Mutex<Vec<HarnessEvent>>> = Arc::new(Mutex::new(Vec::new()));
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
            HarnessEvent::PermissionDecision(p) if p.decision == "reject" && p.tool_call_id == "c2"
        )));
    }
}
