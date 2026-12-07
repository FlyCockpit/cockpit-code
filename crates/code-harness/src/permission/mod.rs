//! Permission bridge between external harnesses (ACP `session/request_permission`
//! and Codex `item/*/requestApproval` + `mcpServer/elicitation/request`) and
//! cockpit-code's unified permission gate across all four modes, plus tracking
//! of actions that executed without asking ("not gated").

mod not_gated;
pub use not_gated::{InputDigest, NotGatedTracker, canonical_json_digest, content_sha256};

use crate::types::{
    HarnessDenial, NotGatedAction, RelayToken, clip_untrusted_text, redact_token, redact_token_json,
};
use async_trait::async_trait;
use code_config::{HarnessKind, PermissionMode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    future::Future,
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};
use tokio_util::sync::CancellationToken;

struct TrackFirstPoll<F> {
    inner: F,
    entered: Arc<AtomicBool>,
}

impl<F: Future + Unpin> Future for TrackFirstPoll<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.entered.store(true, Ordering::Release);
        Pin::new(&mut self.inner).poll(cx)
    }
}

const MAX_SUMMARY_BYTES: usize = 8 * 1024;
const MAX_TURN_DENIALS: usize = 64;
const MAX_DENIAL_REASON_BYTES: usize = 1024;
/// Hard ceiling on executable command length accepted for authorization (256 KiB).
/// Commands larger than this are rejected (fail closed) rather than truncated so
/// trailing malicious shell payload can never bypass policy inspection.
pub const MAX_COMMAND_AUTH_BYTES: usize = 256 * 1024;

/// High-level category of a harness action requesting permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessActionKind {
    Read,
    Edit,
    Execute,
    Search,
    Fetch,
    Mcp,
    Permissions,
    Other,
}

impl HarnessActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Execute => "execute",
            Self::Search => "search",
            Self::Fetch => "fetch",
            Self::Mcp => "mcp",
            Self::Permissions => "permissions",
            Self::Other => "other",
        }
    }

    pub fn from_acp_kind(raw: Option<&str>) -> Self {
        match raw.unwrap_or("").to_ascii_lowercase().as_str() {
            "read" => Self::Read,
            "edit" | "write" | "delete" | "move" => Self::Edit,
            "execute" | "shell" | "command" => Self::Execute,
            "search" => Self::Search,
            "fetch" => Self::Fetch,
            "mcp" => Self::Mcp,
            "permissions" => Self::Permissions,
            _ => Self::Other,
        }
    }
}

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

/// Normalized action request forwarded to cockpit-code's permission gate.
#[derive(Clone, Debug)]
pub struct HarnessActionRequest {
    harness: String,
    tool_call_id: String,
    kind: HarnessActionKind,
    title: String,
    command: Option<String>,
    paths: Vec<String>,
    raw_input: Option<Value>,
}

impl HarnessActionRequest {
    pub fn new(
        harness: impl Into<String>,
        tool_call_id: impl Into<String>,
        kind: HarnessActionKind,
        title: impl Into<String>,
    ) -> Self {
        Self {
            harness: harness.into(),
            tool_call_id: tool_call_id.into(),
            kind,
            title: clip_untrusted_text(&title.into(), MAX_SUMMARY_BYTES),
            command: None,
            paths: Vec::new(),
            raw_input: None,
        }
    }

    pub fn with_command(mut self, command: Option<String>) -> Self {
        // Preserve the full command for policy evaluation (never silently clip
        // security semantics; `PermissionBridge::decide` fails closed if it
        // exceeds `MAX_COMMAND_AUTH_BYTES`).
        self.command = command;
        self
    }

    pub fn is_command_oversized(&self) -> bool {
        self.command
            .as_ref()
            .is_some_and(|c| c.len() > MAX_COMMAND_AUTH_BYTES)
    }

    pub fn with_paths(mut self, paths: Vec<String>) -> Self {
        self.paths = paths;
        self
    }

    pub fn with_raw_input(mut self, raw_input: Option<Value>) -> Self {
        self.raw_input = raw_input;
        self
    }

    pub fn harness(&self) -> &str {
        &self.harness
    }

    pub fn harness_kind(&self) -> Option<HarnessKind> {
        HarnessKind::parse(&self.harness)
    }

    pub fn tool_call_id(&self) -> &str {
        &self.tool_call_id
    }

    pub fn kind(&self) -> HarnessActionKind {
        self.kind
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn command(&self) -> Option<&str> {
        self.command.as_deref()
    }

    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    pub fn raw_input(&self) -> Option<&Value> {
        self.raw_input.as_ref()
    }

    /// Prepare a request for engine authorization without leaking the active
    /// relay bearer token into journaled `PreparedOperation` records or UI prompts.
    /// Rejects fail-closed if execution-critical fields (`command`, `paths`, or
    /// any `raw_input` working-directory alias) literally contain the bearer token,
    /// and redacts the token from display and auxiliary metadata.
    pub fn sanitize_for_gate(
        &self,
        secret: Option<&RelayToken>,
    ) -> std::result::Result<Self, &'static str> {
        let Some(tok) = secret.filter(|t| !t.expose().is_empty()) else {
            return Ok(self.clone());
        };
        let needle = tok.expose();
        if self.command.as_deref().is_some_and(|c| c.contains(needle))
            || self.paths.iter().any(|p| p.contains(needle))
        {
            return Err("refused action request containing relay bearer token");
        }
        if let Some(raw_obj) = self.raw_input.as_ref().and_then(Value::as_object) {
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
        if self.kind == HarnessActionKind::Permissions
            && self
                .raw_input
                .as_ref()
                .is_some_and(|v| json_contains_token(v, needle))
        {
            return Err("refused permissions request containing relay bearer token");
        }
        Ok(Self {
            harness: self.harness.clone(),
            tool_call_id: redact_token(&self.tool_call_id, Some(tok)),
            kind: self.kind,
            title: redact_token(&self.title, Some(tok)),
            command: self.command.clone(),
            paths: self.paths.clone(),
            raw_input: self
                .raw_input
                .clone()
                .map(|v| redact_token_json(v, Some(tok))),
        })
    }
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

/// Safety reviewer verdict for an external harness action in `auto`/`unattended`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SafetyVerdict {
    Safe,
    Unsure(String),
    Unsafe(String),
}

/// Final gate decision returned to the harness driver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateDecision {
    AllowOnce,
    AllowAlways,
    Reject(String),
    Cancel,
}

impl GateDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowAlways)
    }
}

/// Engine-supplied permission backend evaluated under the session's active mode.
#[async_trait]
pub trait HarnessGate: Send + Sync {
    /// Current permission mode of the owning cockpit-code session.
    fn mode(&self) -> PermissionMode;

    /// Whether this action requires explicit human/policy approval even in `yolo`
    /// (for example, protected credential paths or outside-workspace writes).
    fn requires_protected_approval(&self, _req: &HarnessActionRequest) -> Option<String> {
        None
    }

    /// Ask the safety sidecar in `auto` / `unattended` mode.
    async fn review_action(
        &self,
        req: &HarnessActionRequest,
        cancel: &CancellationToken,
    ) -> SafetyVerdict;

    /// Ask the human user in `manual` or when `auto` is unsure.
    async fn ask_user(
        &self,
        req: &HarnessActionRequest,
        reason: Option<&str>,
        cancel: &CancellationToken,
    ) -> GateDecision;

    /// Optional notification hook invoked when `PermissionBridge::decide` rejects
    /// an action early (e.g., oversized command) before mode evaluation. Default
    /// is a no-op so normal permission modes keep `asked == 0, reviewed == 0`;
    /// tool-less gates override this to abort the auxiliary session immediately.
    async fn on_early_reject(&self, _req: &HarnessActionRequest, _cancel: &CancellationToken) {}
}

/// Bridges harness approval prompts through [`HarnessGate`] according to mode policy:
/// - `manual`: always asks the user.
/// - `auto`: runs safety review; safe -> allow, unsafe -> reject, unsure -> ask user.
/// - `unattended`: runs safety review; safe -> allow, unsure/unsafe -> reject (never blocks on human).
/// - `yolo`: allows unless protected policy triggers, in which case asks (or denies if unattended).
pub struct PermissionBridge {
    gate: std::sync::Arc<dyn HarnessGate>,
    tracker: NotGatedTracker,
    turn_denials: Mutex<Vec<HarnessDenial>>,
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
        denials.push(HarnessDenial {
            tool_call_id: clip_untrusted_text(&tool_call_id.into(), 256),
            title: clip_untrusted_text(&title.into(), MAX_DENIAL_REASON_BYTES),
            kind: clip_untrusted_text(&kind.into(), 64),
            reason: clip_untrusted_text(&reason.into(), MAX_DENIAL_REASON_BYTES),
        });
    }

    /// Drain all permission denials recorded during the active turn.
    pub fn take_turn_denials(&self) -> Vec<HarnessDenial> {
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

    pub fn observe_tool_call(
        &self,
        tool_call_id: &str,
        title: &str,
        kind: &str,
        status: &str,
    ) -> Option<NotGatedAction> {
        self.tracker
            .observe_tool_call(tool_call_id, title, kind, status)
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

    /// Evaluate a normalized harness action request under the active permission mode.
    /// Races policy evaluation against `cancel` and rechecks cancellation before
    /// returning any allowing decision so a late approval after cancel is never granted.
    pub async fn decide(
        &self,
        req: &HarnessActionRequest,
        cancel: &CancellationToken,
    ) -> GateDecision {
        self.decide_with_audit(req, cancel).await.0
    }

    /// Variant of [`Self::decide`] that also returns `reached_ask_user`:
    /// `true` iff `HarnessGate::ask_user` was polled (meaning the engine's
    /// `authorize_action` RAII commit guard owns exactly-once permission
    /// journaling even if cancelled mid-flight), or `false` if this bridge
    /// returned early before polling `ask_user`.
    pub(crate) async fn decide_with_audit(
        &self,
        req: &HarnessActionRequest,
        cancel: &CancellationToken,
    ) -> (GateDecision, bool) {
        self.tracker.mark_gated(req.tool_call_id());
        if cancel.is_cancelled() {
            return (GateDecision::Cancel, false);
        }
        if req.is_command_oversized() {
            self.gate.on_early_reject(req, cancel).await;
            let reason = format!(
                "command exceeds maximum authorization size ({MAX_COMMAND_AUTH_BYTES} bytes)"
            );
            self.record_denial(
                req.tool_call_id(),
                req.title(),
                req.kind().as_str(),
                reason.clone(),
            );
            return (GateDecision::Reject(reason), false);
        }
        let entered_ask_user = Arc::new(AtomicBool::new(false));
        let decision = tokio::select! {
            biased;
            _ = cancel.cancelled() => GateDecision::Cancel,
            res = self.evaluate_mode(req, cancel, &entered_ask_user) => res,
        };
        let reached_ask_user = entered_ask_user.load(Ordering::Acquire);
        let decision = if cancel.is_cancelled() && decision.is_allowed() {
            GateDecision::Cancel
        } else {
            decision
        };
        if let GateDecision::Reject(ref reason) = decision {
            self.record_denial(
                req.tool_call_id(),
                req.title(),
                req.kind().as_str(),
                reason.clone(),
            );
        }
        (decision, reached_ask_user)
    }

    async fn ask_user_tracked(
        &self,
        req: &HarnessActionRequest,
        reason: Option<&str>,
        cancel: &CancellationToken,
        entered_ask_user: &Arc<AtomicBool>,
    ) -> GateDecision {
        TrackFirstPoll {
            inner: self.gate.ask_user(req, reason, cancel),
            entered: Arc::clone(entered_ask_user),
        }
        .await
    }

    async fn evaluate_mode(
        &self,
        req: &HarnessActionRequest,
        cancel: &CancellationToken,
        entered_ask_user: &Arc<AtomicBool>,
    ) -> GateDecision {
        let mode = self.gate.mode();
        if let Some(reason) = self.gate.requires_protected_approval(req) {
            return match mode {
                PermissionMode::Unattended => GateDecision::Reject(reason),
                _ => {
                    self.ask_user_tracked(req, Some(&reason), cancel, entered_ask_user)
                        .await
                }
            };
        }
        match mode {
            PermissionMode::Yolo => GateDecision::AllowOnce,
            PermissionMode::Manual => {
                self.ask_user_tracked(req, None, cancel, entered_ask_user)
                    .await
            }
            PermissionMode::Auto => match self.gate.review_action(req, cancel).await {
                SafetyVerdict::Safe => GateDecision::AllowOnce,
                SafetyVerdict::Unsafe(reason) => GateDecision::Reject(reason),
                SafetyVerdict::Unsure(reason) => {
                    self.ask_user_tracked(req, Some(&reason), cancel, entered_ask_user)
                        .await
                }
            },
            PermissionMode::Unattended => match self.gate.review_action(req, cancel).await {
                SafetyVerdict::Safe => GateDecision::AllowOnce,
                SafetyVerdict::Unsure(reason) | SafetyVerdict::Unsafe(reason) => {
                    GateDecision::Reject(reason)
                }
            },
        }
    }

    /// Map a [`GateDecision`] to the best matching ACP `optionId` (or `None` -> cancelled).
    ///
    /// Never grants `allow_always` to the harness so cockpit-code remains the
    /// sole authority on subsequent actions; if `allow_once` is unavailable,
    /// returns `None` (`cancelled`) instead of escalating to permanent approval.
    pub fn pick_acp_option(
        decision: &GateDecision,
        options: &[AcpPermissionOption],
    ) -> Option<String> {
        Self::pick_acp_option_with_hint(decision, options, None)
    }

    /// Variant of [`Self::pick_acp_option`] honoring an optional per-harness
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
        mode: PermissionMode,
        verdict: SafetyVerdict,
        user_decision: GateDecision,
        protected: Option<String>,
        asked: AtomicUsize,
        reviewed: AtomicUsize,
    }

    #[async_trait]
    impl HarnessGate for MockGate {
        fn mode(&self) -> PermissionMode {
            self.mode
        }
        fn requires_protected_approval(&self, _req: &HarnessActionRequest) -> Option<String> {
            self.protected.clone()
        }
        async fn review_action(
            &self,
            _req: &HarnessActionRequest,
            _cancel: &CancellationToken,
        ) -> SafetyVerdict {
            self.reviewed.fetch_add(1, Ordering::SeqCst);
            self.verdict.clone()
        }
        async fn ask_user(
            &self,
            _req: &HarnessActionRequest,
            _reason: Option<&str>,
            _cancel: &CancellationToken,
        ) -> GateDecision {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.user_decision.clone()
        }
    }

    fn sample_req() -> HarnessActionRequest {
        HarnessActionRequest::new("claude", "tc-1", HarnessActionKind::Execute, "Run ls")
    }

    #[tokio::test]
    async fn mode_matrix_matches_owner_policy() {
        let cancel = CancellationToken::new();

        // Manual asks user, does not call safety reviewer.
        let manual_gate = Arc::new(MockGate {
            mode: PermissionMode::Manual,
            verdict: SafetyVerdict::Safe,
            user_decision: GateDecision::AllowOnce,
            protected: None,
            asked: AtomicUsize::new(0),
            reviewed: AtomicUsize::new(0),
        });
        let bridge = PermissionBridge::new(manual_gate.clone());
        assert_eq!(
            bridge.decide(&sample_req(), &cancel).await,
            GateDecision::AllowOnce
        );
        assert_eq!(manual_gate.asked.load(Ordering::SeqCst), 1);
        assert_eq!(manual_gate.reviewed.load(Ordering::SeqCst), 0);

        // Auto + unsure asks user.
        let auto_unsure = Arc::new(MockGate {
            mode: PermissionMode::Auto,
            verdict: SafetyVerdict::Unsure("needs review".into()),
            user_decision: GateDecision::Reject("nope".into()),
            protected: None,
            asked: AtomicUsize::new(0),
            reviewed: AtomicUsize::new(0),
        });
        let bridge = PermissionBridge::new(auto_unsure.clone());
        assert_eq!(
            bridge.decide(&sample_req(), &cancel).await,
            GateDecision::Reject("nope".into())
        );
        assert_eq!(auto_unsure.reviewed.load(Ordering::SeqCst), 1);
        assert_eq!(auto_unsure.asked.load(Ordering::SeqCst), 1);

        // Unattended + unsure denies without asking user.
        let unattended_unsure = Arc::new(MockGate {
            mode: PermissionMode::Unattended,
            verdict: SafetyVerdict::Unsure("unsure".into()),
            user_decision: GateDecision::AllowOnce,
            protected: None,
            asked: AtomicUsize::new(0),
            reviewed: AtomicUsize::new(0),
        });
        let bridge = PermissionBridge::new(unattended_unsure.clone());
        assert_eq!(
            bridge.decide(&sample_req(), &cancel).await,
            GateDecision::Reject("unsure".into())
        );
        assert_eq!(unattended_unsure.asked.load(Ordering::SeqCst), 0);

        // Yolo allows without asking or reviewing, unless protected.
        let yolo = Arc::new(MockGate {
            mode: PermissionMode::Yolo,
            verdict: SafetyVerdict::Unsafe("bad".into()),
            user_decision: GateDecision::Reject("denied".into()),
            protected: None,
            asked: AtomicUsize::new(0),
            reviewed: AtomicUsize::new(0),
        });
        let bridge = PermissionBridge::new(yolo.clone());
        assert_eq!(
            bridge.decide(&sample_req(), &cancel).await,
            GateDecision::AllowOnce
        );
        assert_eq!(yolo.asked.load(Ordering::SeqCst), 0);
        assert_eq!(yolo.reviewed.load(Ordering::SeqCst), 0);

        // Protected path asks even in yolo.
        let yolo_protected = Arc::new(MockGate {
            mode: PermissionMode::Yolo,
            verdict: SafetyVerdict::Safe,
            user_decision: GateDecision::Reject("cred file".into()),
            protected: Some("credential path".into()),
            asked: AtomicUsize::new(0),
            reviewed: AtomicUsize::new(0),
        });
        let bridge = PermissionBridge::new(yolo_protected.clone());
        assert_eq!(
            bridge.decide(&sample_req(), &cancel).await,
            GateDecision::Reject("cred file".into())
        );
        assert_eq!(yolo_protected.asked.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn acp_option_picker_prefers_allow_once_over_allow_always() {
        let opts = vec![
            AcpPermissionOption::new("opt-always".into(), "allow_always".into(), "Always".into()),
            AcpPermissionOption::new("opt-once".into(), "allow_once".into(), "Once".into()),
            AcpPermissionOption::new("opt-rej".into(), "reject_once".into(), "Reject".into()),
        ];
        assert_eq!(
            PermissionBridge::pick_acp_option(&GateDecision::AllowAlways, &opts).as_deref(),
            Some("opt-once")
        );
        assert_eq!(
            PermissionBridge::pick_acp_option(&GateDecision::Reject("no".into()), &opts).as_deref(),
            Some("opt-rej")
        );
        assert_eq!(
            PermissionBridge::pick_acp_option(&GateDecision::Cancel, &opts),
            None
        );
        // Never fall back to allow_always when allow_once is absent.
        let always_only = vec![AcpPermissionOption::new(
            "opt-always".into(),
            "allow_always".into(),
            "Always".into(),
        )];
        assert_eq!(
            PermissionBridge::pick_acp_option(&GateDecision::AllowOnce, &always_only),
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
            PermissionBridge::pick_acp_option(
                &GateDecision::Reject("blocked".into()),
                &reject_always_only,
            ),
            None
        );
    }

    #[tokio::test]
    async fn long_commands_are_not_truncated_and_oversized_commands_fail_closed() {
        let cancel = CancellationToken::new();
        // A 12 KiB command (above 8 KiB display summary cap) preserves its full tail.
        let padding = "#".repeat(10 * 1024);
        let long_cmd = format!("echo ok\n{padding}\nrm -rf /");
        let req =
            HarnessActionRequest::new("claude", "tc-long", HarnessActionKind::Execute, "run long")
                .with_command(Some(long_cmd.clone()));
        assert_eq!(req.command(), Some(long_cmd.as_str()));
        assert!(!req.is_command_oversized());

        // Commands above MAX_COMMAND_AUTH_BYTES are rejected fail-closed before calling gate.
        let huge_cmd = "a".repeat(MAX_COMMAND_AUTH_BYTES + 1);
        let huge_req =
            HarnessActionRequest::new("claude", "tc-huge", HarnessActionKind::Execute, "run huge")
                .with_command(Some(huge_cmd));
        assert!(huge_req.is_command_oversized());

        let yolo = Arc::new(MockGate {
            mode: PermissionMode::Yolo,
            verdict: SafetyVerdict::Safe,
            user_decision: GateDecision::AllowOnce,
            protected: None,
            asked: AtomicUsize::new(0),
            reviewed: AtomicUsize::new(0),
        });
        let bridge = PermissionBridge::new(yolo.clone());
        let decision = bridge.decide(&huge_req, &cancel).await;
        assert!(matches!(decision, GateDecision::Reject(_)));
        assert_eq!(yolo.asked.load(Ordering::SeqCst), 0);
        assert_eq!(yolo.reviewed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn sanitize_for_gate_rejects_secret_in_command_or_paths_and_redacts_metadata() {
        let tok = RelayToken::new("relay-secret-xyz".into());

        let bad_cmd =
            HarnessActionRequest::new("claude", "tc-1", HarnessActionKind::Execute, "run")
                .with_command(Some("echo relay-secret-xyz".into()));
        assert!(bad_cmd.sanitize_for_gate(Some(&tok)).is_err());

        let bad_path = HarnessActionRequest::new("claude", "tc-2", HarnessActionKind::Read, "read")
            .with_paths(vec!["dir/relay-secret-xyz.txt".into()]);
        assert!(bad_path.sanitize_for_gate(Some(&tok)).is_err());

        let bad_cwd =
            HarnessActionRequest::new("claude", "tc-3", HarnessActionKind::Execute, "run")
                .with_command(Some("ls".into()))
                .with_raw_input(Some(serde_json::json!({
                    "cwd": "/tmp/relay-secret-xyz"
                })));
        assert!(bad_cwd.sanitize_for_gate(Some(&tok)).is_err());

        let bad_perms =
            HarnessActionRequest::new("codex", "tc-4", HarnessActionKind::Permissions, "grant")
                .with_raw_input(Some(serde_json::json!({
                    "permissions": { "fileSystem": { "write": ["/tmp/relay-secret-xyz"] } }
                })));
        assert!(bad_perms.sanitize_for_gate(Some(&tok)).is_err());

        let meta_leak = HarnessActionRequest::new(
            "claude",
            "tc-relay-secret-xyz",
            HarnessActionKind::Execute,
            "Run relay-secret-xyz",
        )
        .with_command(Some("ls -la".into()))
        .with_raw_input(Some(serde_json::json!({
            "relay-secret-xyz": "val relay-secret-xyz"
        })));
        let clean = meta_leak.sanitize_for_gate(Some(&tok)).unwrap();
        assert!(!clean.tool_call_id().contains("relay-secret-xyz"));
        assert!(!clean.title().contains("relay-secret-xyz"));
        assert_eq!(clean.command(), Some("ls -la"));
        assert!(
            !clean
                .raw_input()
                .unwrap()
                .to_string()
                .contains("relay-secret-xyz")
        );
    }
}
