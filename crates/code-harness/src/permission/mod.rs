//! Permission bridge between external harnesses (ACP `session/request_permission`
//! and Codex `item/*/requestApproval` + `mcpServer/elicitation/request`) and
//! cockpit-code's session permission policy, plus tracking
//! of actions that executed without asking ("not gated").

mod not_gated;
pub use not_gated::{InputDigest, NotGatedTracker, canonical_json_digest, content_sha256};

use crate::types::{
    HarnessEventSink, NotGatedAction, RelayToken, clip_untrusted_text, redact_token,
    redact_token_json,
};
use async_trait::async_trait;
pub use code_engine::harness_api::ExternalGateDecision as GateDecision;
use code_engine::harness_api::{
    ExternalActionKind, ExternalActionRequest, ExternalHarnessDenial, ExternalHarnessEvent,
};
use serde_json::Value;
use std::{path::Path, sync::Mutex};
use tokio_util::sync::CancellationToken;

pub(crate) const MAX_SUMMARY_BYTES: usize = 8 * 1024;
const MAX_TURN_DENIALS: usize = 64;
const MAX_DENIAL_REASON_BYTES: usize = 1024;
/// Hard ceiling on executable command length accepted for authorization (256 KiB).
/// Commands larger than this are rejected (fail closed) rather than truncated so
/// trailing malicious shell payload can never bypass policy inspection.
pub const MAX_COMMAND_AUTH_BYTES: usize = 256 * 1024;

/// One ACP permission option presented by the harness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcpPermissionOption {
    option_id: String,
    kind: String,
    name: String,
}

impl AcpPermissionOption {
    pub fn new(option_id: String, kind: String, name: String) -> Self {
        Self {
            option_id,
            kind,
            name,
        }
    }

    pub fn option_id(&self) -> &str {
        &self.option_id
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Prepare a request for engine authorization without leaking the active
/// relay bearer token into journaled `PreparedOperation` records or UI prompts.
/// Rejects fail-closed if execution-critical fields (`command`, `paths`, or
/// any `raw_input` working-directory alias) literally contain the bearer token,
/// and redacts the token from display and auxiliary metadata.
fn sanitize_for_gate(
    req: &ExternalActionRequest,
    secret: Option<&RelayToken>,
) -> std::result::Result<ExternalActionRequest, &'static str> {
    let Some(tok) = secret.filter(|t| !t.expose().is_empty()) else {
        return Ok(req.clone());
    };
    let needle = tok.expose();
    if req.command.as_deref().is_some_and(|c| c.contains(needle))
        || req.paths.iter().any(|p| p.contains(needle))
    {
        return Err("refused action request containing relay bearer token");
    }
    if let Some(raw_obj) = req.raw_input.as_ref().and_then(Value::as_object) {
        for key in [
            "cwd",
            "workdir",
            "workingDirectory",
            "working_directory",
            "directory",
            "dir",
        ] {
            if let Some(val) = raw_obj.get(key)
                && val.as_str().is_some_and(|s| s.contains(needle))
            {
                return Err("refused action request with token-bearing working directory");
            }
        }
    }
    if req.action_kind == ExternalActionKind::Permissions
        && req
            .raw_input
            .as_ref()
            .is_some_and(|v| json_contains_token(v, needle))
    {
        return Err("refused permissions request containing relay bearer token");
    }
    Ok(ExternalActionRequest {
        harness: req.harness.clone(),
        tool_call_id: redact_token(&req.tool_call_id, Some(tok)),
        action_kind: req.action_kind,
        title: redact_token(&req.title, Some(tok)),
        command: req.command.clone(),
        paths: req.paths.clone(),
        raw_input: req
            .raw_input
            .clone()
            .map(|v| redact_token_json(v, Some(tok))),
    })
}

fn json_contains_token(val: &Value, needle: &str) -> bool {
    match val {
        Value::String(s) => s.contains(needle),
        Value::Array(arr) => arr.iter().any(|v| json_contains_token(v, needle)),
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.contains(needle) || json_contains_token(v, needle)),
        _ => false,
    }
}

/// Authorizes an action through the owning session's permission policy.
#[async_trait]
pub trait HarnessGate: Send + Sync {
    async fn authorize(
        &self,
        req: &ExternalActionRequest,
        cancel: &CancellationToken,
    ) -> GateDecision;

    /// Gives tool-less sessions a chance to abort after a bridge-level refusal.
    async fn on_early_reject(&self, _req: &ExternalActionRequest, _cancel: &CancellationToken) {}
}

/// Bridges harness approval prompts into engine policy and tracks denied and ungated calls.
pub struct PermissionBridge {
    gate: std::sync::Arc<dyn HarnessGate>,
    tracker: NotGatedTracker,
    turn_denials: Mutex<Vec<ExternalHarnessDenial>>,
}

impl PermissionBridge {
    pub fn new(gate: std::sync::Arc<dyn HarnessGate>) -> Self {
        Self {
            gate,
            tracker: NotGatedTracker::new(),
            turn_denials: Mutex::new(Vec::new()),
        }
    }

    /// Mark `tool_call_id` as gated synchronously before spawning async handlers
    /// so concurrent tool-call notifications cannot falsely flag it as ungated.
    pub fn mark_gated(&self, tool_call_id: &str) {
        self.tracker.mark_gated(tool_call_id);
    }

    pub fn is_gated(&self, tool_call_id: &str) -> bool {
        self.tracker.is_gated(tool_call_id)
    }

    /// Record a verified loopback `cockpit-code-mcp` relay tool invocation for
    /// this turn so accompanying harness `tool_call` notifications with matching
    /// tool name and canonical arguments are not falsely flagged as ungated.
    pub fn record_relay_call(&self, tool_name: &str, args: &Value) {
        self.tracker.record_relay_call(tool_name, args);
    }

    /// Clear turn-scoped attribution credits (`relay_credits`, `client_fs_credits`,
    /// `gated_signatures`, and any stale deferred relay queue) at the start of a
    /// fresh turn so credits from an earlier turn cannot bleed into a later one.
    pub fn clear_turn_credits(&self) {
        self.tracker.clear_turn_credits();
        self.turn_denials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Record a permission denial observed during the active turn (bounded).
    pub fn record_denial(
        &self,
        tool_call_id: impl Into<String>,
        title: impl Into<String>,
        kind: impl Into<String>,
        reason: impl Into<String>,
    ) {
        let mut denials = self.turn_denials.lock().unwrap_or_else(|e| e.into_inner());
        if denials.len() >= MAX_TURN_DENIALS {
            return;
        }
        denials.push(ExternalHarnessDenial {
            tool_call_id: clip_untrusted_text(&tool_call_id.into(), 256),
            title: clip_untrusted_text(&title.into(), MAX_DENIAL_REASON_BYTES),
            kind: clip_untrusted_text(&kind.into(), 64),
            reason: clip_untrusted_text(&reason.into(), MAX_DENIAL_REASON_BYTES),
        });
    }

    /// Drain all permission denials recorded during the active turn.
    pub fn take_turn_denials(&self) -> Vec<ExternalHarnessDenial> {
        let mut denials = self.turn_denials.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *denials)
    }

    /// Record a gated ACP `fs/read_text_file` or `fs/write_text_file` request
    /// ONLY AFTER authorization and execution succeed, binding write credits to
    /// the exact SHA-256 digest of the written content.
    pub fn record_client_fs(
        &self,
        is_write: bool,
        cwd: &Path,
        path: &str,
        content_digest: Option<[u8; 32]>,
    ) {
        self.tracker
            .record_client_fs(is_write, cwd, path, content_digest);
    }

    /// Record a 1-shot signature for a gated `session/request_permission` call
    /// so harnesses that emit a different `toolCallId` on permission requests vs
    /// `tool_call` updates (such as Copilot CLI) still correlate accurately without
    /// weakening action identity.
    #[allow(clippy::too_many_arguments)]
    pub fn record_gated_signature(
        &self,
        tool_call_id: &str,
        tool_identity: &str,
        kind: &str,
        command: Option<&str>,
        exec_cwd: Option<&str>,
        cwd: &Path,
        paths: &[String],
        raw_input: Option<&Value>,
    ) {
        self.tracker.record_gated_signature(
            tool_call_id,
            tool_identity,
            kind,
            command,
            exec_cwd,
            cwd,
            paths,
            raw_input,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_tool_call_with_context(
        &self,
        tool_call_id: &str,
        tool_identity: &str,
        title: &str,
        kind: &str,
        status: &str,
        command: Option<&str>,
        exec_cwd: Option<&str>,
        cwd: &Path,
        paths: &[String],
        paths_truncated: bool,
        input_digest: InputDigest,
        write_content_digest: Option<[u8; 32]>,
        relay_tool: Option<&str>,
        relay_args_digest: Option<[u8; 32]>,
    ) -> Option<NotGatedAction> {
        self.tracker.observe_tool_call_with_context(
            tool_call_id,
            tool_identity,
            title,
            kind,
            status,
            command,
            exec_cwd,
            cwd,
            paths,
            paths_truncated,
            input_digest,
            write_content_digest,
            relay_tool,
            relay_args_digest,
        )
    }

    /// Flush any deferred relay-candidate tool calls that never reached a
    /// terminal status or matched a verified relay call before turn end.
    pub fn flush_deferred_not_gated(&self) -> Vec<NotGatedAction> {
        self.tracker.flush_deferred_not_gated()
    }

    /// Authorize the complete sanitized action, with cancellation taking precedence.
    /// Once the engine gate has been polled, its guard owns permission journaling.
    pub(crate) async fn decide(
        &self,
        req: &ExternalActionRequest,
        events: &HarnessEventSink,
        secret: Option<&RelayToken>,
        cancel: &CancellationToken,
    ) -> GateDecision {
        let clean = match sanitize_for_gate(req, secret) {
            Ok(clean) => clean,
            Err(reason) => {
                let tool_call_id = redact_token(&req.tool_call_id, secret);
                let title = redact_token(&req.title, secret);
                let kind = req.action_kind.as_str();
                self.record_denial(&tool_call_id, &title, kind, reason);
                events.emit(ExternalHarnessEvent::PermissionDecision {
                    tool_call_id,
                    title,
                    kind: kind.into(),
                    decision: "reject".into(),
                    reason: Some(reason.into()),
                    command: None,
                    paths: vec![],
                });
                return GateDecision::Reject(reason.into());
            }
        };
        self.tracker.mark_gated(&clean.tool_call_id);
        let oversized = clean
            .command
            .as_ref()
            .is_some_and(|c| c.len() > MAX_COMMAND_AUTH_BYTES);
        let mut reached_gate = false;
        let decision = if cancel.is_cancelled() {
            GateDecision::Cancel
        } else if oversized {
            self.gate.on_early_reject(&clean, cancel).await;
            GateDecision::Reject(format!(
                "command exceeds maximum authorization size ({MAX_COMMAND_AUTH_BYTES} bytes)"
            ))
        } else {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => GateDecision::Cancel,
                decision = async {
                    reached_gate = true;
                    self.gate.authorize(&clean, cancel).await
                } => decision,
            }
        };
        let decision = if cancel.is_cancelled() && decision.is_allowed() {
            GateDecision::Cancel
        } else {
            decision
        };
        let kind = clean.action_kind.as_str();
        if let GateDecision::Reject(ref reason) = decision {
            self.record_denial(&clean.tool_call_id, &clean.title, kind, reason);
        }
        if !reached_gate {
            let (label, reason) = match &decision {
                GateDecision::AllowOnce | GateDecision::AllowAlways => ("allow", None),
                GateDecision::Reject(reason) => ("reject", Some(clip_untrusted_text(reason, 1024))),
                GateDecision::Cancel => ("cancel", None),
            };
            events.emit(ExternalHarnessEvent::PermissionDecision {
                tool_call_id: clean.tool_call_id,
                title: clean.title,
                kind: kind.into(),
                decision: label.into(),
                reason,
                command: if oversized {
                    None
                } else {
                    clean
                        .command
                        .as_deref()
                        .map(|c| clip_untrusted_text(c, 4096))
                },
                paths: clean.paths.into_iter().take(16).collect(),
            });
        }
        decision
    }

    /// Map a [`GateDecision`] to the best matching ACP `optionId` (or `None` -> cancelled).
    ///
    /// Never grants `allow_always` to the harness so cockpit-code remains the
    /// sole authority on subsequent actions; if `allow_once` is unavailable,
    /// returns `None` (`cancelled`) instead of escalating to permanent approval.
    /// Honors an optional per-harness
    /// `askPermissionOption` hint identifying which ACP option means "allow once /
    /// keep asking every time".
    pub fn pick_acp_option_with_hint(
        decision: &GateDecision,
        options: &[AcpPermissionOption],
        ask_option_hint: Option<&str>,
    ) -> Option<String> {
        let find_kind = |target: &str| {
            options
                .iter()
                .find(|o| o.kind().eq_ignore_ascii_case(target))
                .map(|o| o.option_id().to_owned())
        };
        match decision {
            // Never escalate to `allow_always` inside the child harness.
            GateDecision::AllowOnce | GateDecision::AllowAlways => {
                if let Some(hint) = ask_option_hint.map(str::trim).filter(|s| !s.is_empty())
                    && let Some(matched) = options.iter().find(|o| {
                        (o.option_id().eq_ignore_ascii_case(hint)
                            || o.name().eq_ignore_ascii_case(hint))
                            && !o.kind().eq_ignore_ascii_case("allow_always")
                            && !o.kind().to_ascii_lowercase().starts_with("reject")
                    })
                {
                    return Some(matched.option_id().to_owned());
                }
                find_kind("allow_once")
            }
            // Never escalate a one-off rejection to `reject_always` (which
            // could permanently poison the harness session for future allowed
            // calls); if `reject_once` is unavailable, return `None` -> cancelled.
            GateDecision::Reject(_) => find_kind("reject_once"),
            GateDecision::Cancel => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct MockGate {
        cancel_on_authorize: bool,
        authorized: AtomicUsize,
        early_rejects: AtomicUsize,
    }

    #[async_trait]
    impl HarnessGate for MockGate {
        async fn authorize(
            &self,
            _req: &ExternalActionRequest,
            cancel: &CancellationToken,
        ) -> GateDecision {
            self.authorized.fetch_add(1, Ordering::SeqCst);
            if self.cancel_on_authorize {
                cancel.cancel();
            }
            GateDecision::AllowOnce
        }

        async fn on_early_reject(&self, _req: &ExternalActionRequest, _cancel: &CancellationToken) {
            self.early_rejects.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn request(command: Option<String>) -> ExternalActionRequest {
        ExternalActionRequest {
            harness: "claude".into(),
            tool_call_id: "tc-1".into(),
            action_kind: ExternalActionKind::Execute,
            title: "Run command".into(),
            command,
            paths: vec![],
            raw_input: None,
        }
    }

    #[test]
    fn acp_option_picker_prefers_allow_once_over_allow_always() {
        let opts = vec![
            AcpPermissionOption::new("opt-always".into(), "allow_always".into(), "Always".into()),
            AcpPermissionOption::new("opt-once".into(), "allow_once".into(), "Once".into()),
            AcpPermissionOption::new("opt-rej".into(), "reject_once".into(), "Reject".into()),
        ];
        assert_eq!(
            PermissionBridge::pick_acp_option_with_hint(&GateDecision::AllowAlways, &opts, None)
                .as_deref(),
            Some("opt-once")
        );
        assert_eq!(
            PermissionBridge::pick_acp_option_with_hint(
                &GateDecision::Reject("no".into()),
                &opts,
                None
            )
            .as_deref(),
            Some("opt-rej")
        );
        assert_eq!(
            PermissionBridge::pick_acp_option_with_hint(&GateDecision::Cancel, &opts, None),
            None
        );
        // Never fall back to allow_always when allow_once is absent.
        let always_only = vec![AcpPermissionOption::new(
            "opt-always".into(),
            "allow_always".into(),
            "Always".into(),
        )];
        assert_eq!(
            PermissionBridge::pick_acp_option_with_hint(
                &GateDecision::AllowOnce,
                &always_only,
                None
            ),
            None
        );
        // Never fall back to reject_always when reject_once is absent.
        let reject_always_only = vec![
            AcpPermissionOption::new("opt-once".into(), "allow_once".into(), "Allow once".into()),
            AcpPermissionOption::new(
                "opt-rej-always".into(),
                "reject_always".into(),
                "Reject always".into(),
            ),
        ];
        assert_eq!(
            PermissionBridge::pick_acp_option_with_hint(
                &GateDecision::Reject("blocked".into()),
                &reject_always_only,
                None,
            ),
            None
        );
    }

    #[tokio::test]
    async fn long_commands_are_not_truncated_and_oversized_commands_fail_closed() {
        let cancel = CancellationToken::new();
        let gate = Arc::new(MockGate {
            cancel_on_authorize: false,
            authorized: AtomicUsize::new(0),
            early_rejects: AtomicUsize::new(0),
        });
        let bridge = PermissionBridge::new(gate.clone());
        let events = HarnessEventSink::direct(|_| {});
        let long_command = "x".repeat(MAX_COMMAND_AUTH_BYTES);
        let req = request(Some(long_command.clone()));
        assert_eq!(
            sanitize_for_gate(&req, None).unwrap().command,
            Some(long_command)
        );
        assert_eq!(
            bridge.decide(&req, &events, None, &cancel).await,
            GateDecision::AllowOnce
        );

        let huge_req = request(Some("a".repeat(MAX_COMMAND_AUTH_BYTES + 1)));
        let decision = bridge.decide(&huge_req, &events, None, &cancel).await;
        assert!(matches!(decision, GateDecision::Reject(_)));
        assert_eq!(gate.authorized.load(Ordering::SeqCst), 1);
        assert_eq!(gate.early_rejects.load(Ordering::SeqCst), 1);
        assert_eq!(bridge.take_turn_denials().len(), 1);
    }

    #[tokio::test]
    async fn cancellation_during_authorization_cannot_grant_permission() {
        let gate = Arc::new(MockGate {
            cancel_on_authorize: true,
            authorized: AtomicUsize::new(0),
            early_rejects: AtomicUsize::new(0),
        });
        let bridge = PermissionBridge::new(gate.clone());
        let events = HarnessEventSink::direct(|_| panic!("the polled gate owns the audit"));
        assert_eq!(
            bridge
                .decide(&request(None), &events, None, &CancellationToken::new())
                .await,
            GateDecision::Cancel
        );
        assert_eq!(gate.authorized.load(Ordering::SeqCst), 1);
        assert!(bridge.take_turn_denials().is_empty());
    }

    #[test]
    fn sanitize_for_gate_rejects_secret_in_command_or_paths_and_redacts_metadata() {
        let token = RelayToken::new("relay-secret-xyz".into());
        let sanitize = |req| sanitize_for_gate(req, Some(&token));
        let bad_command = request(Some("echo relay-secret-xyz".into()));
        assert!(sanitize(&bad_command).is_err());

        let bad_path = ExternalActionRequest {
            paths: vec!["dir/relay-secret-xyz.txt".into()],
            ..request(None)
        };
        assert!(sanitize(&bad_path).is_err());

        let bad_cwd = ExternalActionRequest {
            raw_input: Some(serde_json::json!({"cwd": "/tmp/relay-secret-xyz"})),
            ..request(Some("ls".into()))
        };
        assert!(sanitize(&bad_cwd).is_err());

        let bad_permissions = ExternalActionRequest {
            action_kind: ExternalActionKind::Permissions,
            raw_input: Some(serde_json::json!({
                "permissions": { "fileSystem": { "write": ["/tmp/relay-secret-xyz"] } }
            })),
            ..request(None)
        };
        assert!(sanitize(&bad_permissions).is_err());

        let metadata = ExternalActionRequest {
            tool_call_id: "tc-relay-secret-xyz".into(),
            title: "Run relay-secret-xyz".into(),
            raw_input: Some(serde_json::json!({"relay-secret-xyz": "val relay-secret-xyz"})),
            ..request(Some("ls -la".into()))
        };
        let clean = sanitize(&metadata).unwrap();
        assert!(!clean.tool_call_id.contains("relay-secret-xyz"));
        assert!(!clean.title.contains("relay-secret-xyz"));
        assert_eq!(clean.command.as_deref(), Some("ls -la"));
        assert!(
            !clean
                .raw_input
                .unwrap()
                .to_string()
                .contains("relay-secret-xyz")
        );
    }
}
