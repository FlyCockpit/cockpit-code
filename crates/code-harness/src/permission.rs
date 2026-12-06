//! Permission bridge between external harnesses (ACP `session/request_permission`
//! and Codex `item/*/requestApproval` + `mcpServer/elicitation/request`) and
//! cockpit-code's unified permission gate across all four modes, plus tracking
//! of actions that executed without asking ("not gated").

use crate::types::{
    NotGatedAction, RelayToken, clip_untrusted_text, redact_token, redact_token_json,
};
use async_trait::async_trait;
use code_config::{HarnessKind, PermissionMode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashSet, VecDeque},
    sync::Mutex,
};
use tokio_util::sync::CancellationToken;

const MAX_SUMMARY_BYTES: usize = 8 * 1024;
/// Hard ceiling on executable command length accepted for authorization (256 KiB).
/// Commands larger than this are rejected (fail closed) rather than truncated so
/// trailing malicious shell payload can never bypass policy inspection.
pub const MAX_COMMAND_AUTH_BYTES: usize = 256 * 1024;
const MAX_TRACKED_TOOL_CALLS: usize = 4096;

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
            for key in ["cwd", "workdir", "workingDirectory", "working_directory"] {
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
}

impl PermissionBridge {
    pub fn new(gate: std::sync::Arc<dyn HarnessGate>) -> Self {
        Self {
            gate,
            tracker: NotGatedTracker::new(),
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

    /// Evaluate a normalized harness action request under the active permission mode.
    /// Races policy evaluation against `cancel` and rechecks cancellation before
    /// returning any allowing decision so a late approval after cancel is never granted.
    pub async fn decide(
        &self,
        req: &HarnessActionRequest,
        cancel: &CancellationToken,
    ) -> GateDecision {
        self.tracker.mark_gated(req.tool_call_id());
        if cancel.is_cancelled() {
            return GateDecision::Cancel;
        }
        if req.is_command_oversized() {
            self.gate.on_early_reject(req, cancel).await;
            return GateDecision::Reject(format!(
                "command exceeds maximum authorization size ({MAX_COMMAND_AUTH_BYTES} bytes)"
            ));
        }
        let decision = tokio::select! {
            biased;
            _ = cancel.cancelled() => GateDecision::Cancel,
            res = self.evaluate_mode(req, cancel) => res,
        };
        if cancel.is_cancelled() && decision.is_allowed() {
            GateDecision::Cancel
        } else {
            decision
        }
    }

    async fn evaluate_mode(
        &self,
        req: &HarnessActionRequest,
        cancel: &CancellationToken,
    ) -> GateDecision {
        let mode = self.gate.mode();
        if let Some(reason) = self.gate.requires_protected_approval(req) {
            return match mode {
                PermissionMode::Unattended => GateDecision::Reject(reason),
                _ => self.gate.ask_user(req, Some(&reason), cancel).await,
            };
        }
        match mode {
            PermissionMode::Yolo => GateDecision::AllowOnce,
            PermissionMode::Manual => self.gate.ask_user(req, None, cancel).await,
            PermissionMode::Auto => match self.gate.review_action(req, cancel).await {
                SafetyVerdict::Safe => GateDecision::AllowOnce,
                SafetyVerdict::Unsafe(reason) => GateDecision::Reject(reason),
                SafetyVerdict::Unsure(reason) => {
                    self.gate.ask_user(req, Some(&reason), cancel).await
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
            GateDecision::Reject(_) => {
                find_kind("reject_once").or_else(|| find_kind("reject_always"))
            }
            GateDecision::Cancel => None,
        }
    }
}

/// Bounded FIFO set keeping memory capped under unbounded harness tool streams.
#[derive(Default)]
struct BoundedIdSet {
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl BoundedIdSet {
    fn insert(&mut self, id: String) -> bool {
        if !self.set.insert(id.clone()) {
            return false;
        }
        self.order.push_back(id);
        while self.order.len() > MAX_TRACKED_TOOL_CALLS {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            }
        }
        true
    }

    fn contains(&self, id: &str) -> bool {
        self.set.contains(id)
    }
}

/// Tracks which harness `tool_call_id`s asked permission through cockpit-code's
/// gate so any action observed in `tool_call` updates without a prior gate
/// request is explicitly surfaced as `"not gated"`.
#[derive(Default)]
pub struct NotGatedTracker {
    gated_ids: Mutex<BoundedIdSet>,
    reported_not_gated: Mutex<BoundedIdSet>,
}

impl NotGatedTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark_gated(&self, tool_call_id: &str) {
        if !tool_call_id.is_empty() {
            self.gated_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(tool_call_id.to_owned());
        }
    }

    pub fn is_gated(&self, tool_call_id: &str) -> bool {
        self.gated_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(tool_call_id)
    }

    /// Observe a tool call update; if it started/completed without asking our
    /// gate, returns a [`NotGatedAction`] once per `tool_call_id`.
    pub fn observe_tool_call(
        &self,
        tool_call_id: &str,
        title: &str,
        kind: &str,
        status: &str,
    ) -> Option<NotGatedAction> {
        if tool_call_id.is_empty() {
            return None;
        }
        // Only flag once execution is actually running or finished (not while still
        // pending a permission prompt that may arrive right after the initial update).
        let executed = matches!(
            status.to_ascii_lowercase().as_str(),
            "in_progress" | "completed" | "failed" | "running" | "done"
        );
        if !executed || self.is_gated(tool_call_id) {
            return None;
        }
        let mut reported = self
            .reported_not_gated
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !reported.insert(tool_call_id.to_owned()) {
            return None;
        }
        Some(NotGatedAction::new(
            tool_call_id.to_owned(),
            clip_untrusted_text(title, MAX_SUMMARY_BYTES),
            kind.to_owned(),
            "executed by harness without requesting cockpit-code approval".into(),
        ))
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
    fn not_gated_tracker_flags_only_ungated_executions_once() {
        let tracker = NotGatedTracker::new();
        tracker.mark_gated("tc-gated");
        assert!(
            tracker
                .observe_tool_call("tc-gated", "Read a", "read", "completed")
                .is_none()
        );
        // Pending call is not flagged yet.
        assert!(
            tracker
                .observe_tool_call("tc-raw", "Read b", "read", "pending")
                .is_none()
        );
        // Running/completed ungated call is flagged once.
        let flagged = tracker
            .observe_tool_call("tc-raw", "Read b", "read", "completed")
            .expect("should flag ungated call");
        assert_eq!(flagged.tool_call_id(), "tc-raw");
        assert!(
            tracker
                .observe_tool_call("tc-raw", "Read b", "read", "completed")
                .is_none()
        );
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
