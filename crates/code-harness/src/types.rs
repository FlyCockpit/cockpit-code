//! Shared value types for external harness drivers, events, and errors.

use code_config::HarnessKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fmt, path::PathBuf};
use thiserror::Error;

/// Unique MCP server name passed to harnesses so it never collides with user config.
pub const RELAY_SERVER_NAME: &str = "cockpit-code-mcp";

/// Maximum UTF-8 bytes kept for any single untrusted text block or tool output from a harness.
pub const MAX_UNTRUSTED_TEXT_BYTES: usize = 256 * 1024;

/// Maximum UTF-8 bytes retained in a harness's rolling stderr diagnostic tail.
pub const MAX_STDERR_TAIL_BYTES: usize = 32 * 1024;

#[derive(Debug, Error)]
pub enum HarnessError {
    #[error("harness '{0}' is disabled in configuration")]
    Disabled(String),
    #[error("harness binary not found: {0}")]
    BinaryNotFound(String),
    #[error("adapter installation required: {0}")]
    AdapterUnavailable(String),
    #[error("adapter verification failed: {0}")]
    AdapterVerification(String),
    #[error("harness startup failed: {0}")]
    Startup(String),
    #[error("harness protocol error: {0}")]
    Protocol(String),
    #[error("harness process exited unexpectedly: {0}")]
    Exited(String),
    #[error("harness operation timed out: {0}")]
    Timeout(String),
    #[error("harness operation cancelled")]
    Cancelled,
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("path policy violation: {0}")]
    PathViolation(String),
    #[error("relay error: {0}")]
    Relay(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, HarnessError>;

/// Opaque per-session relay bearer token; redacted in `Debug` and `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct RelayToken(String);

impl RelayToken {
    pub fn new(raw: String) -> Self {
        Self(raw)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RelayToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RelayToken([redacted])")
    }
}

impl fmt::Display for RelayToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Loopback MCP relay endpoint and per-session credential for one harness child.
#[derive(Clone, Debug)]
pub struct RelayConnectionInfo {
    url: String,
    token: RelayToken,
    server_name: String,
}

impl RelayConnectionInfo {
    pub fn new(url: String, token: RelayToken) -> Self {
        Self {
            url,
            token,
            server_name: RELAY_SERVER_NAME.to_owned(),
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn token(&self) -> &RelayToken {
        &self.token
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn authorization_header(&self) -> String {
        format!("Bearer {}", self.token.expose())
    }
}

/// How steering messages reach an active harness turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerMode {
    /// ACP `_session/steering` mid-turn injection (e.g. `claude-agent-acp`).
    AcpSteering,
    /// Concurrent `session/prompt` mid-turn steering (e.g. `agy >= 1.5`).
    AcpConcurrentPrompt,
    /// Native Codex `turn/steer` RPC.
    CodexTurnSteer,
    /// No mid-turn inject; queued and sent when the current turn finishes.
    EndOfTurnQueue,
}

impl SteerMode {
    /// Only protocols with a confirmed synchronous steer RPC (`_session/steering`
    /// or `turn/steer`) are admitted to external-root live mid-turn steering.
    pub fn supports_confirmed_live_steer(self) -> bool {
        matches!(self, Self::AcpSteering | Self::CodexTurnSteer)
    }
}

/// Outcome of a steer request on a harness session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerOutcome {
    /// Delivered into the active turn immediately.
    InjectedMidTurn,
    /// Queued locally until the current turn finishes.
    QueuedForEndOfTurn,
    /// Session has no active turn; caller should start a new turn via `prompt`.
    Idle,
}

/// Negotiated capabilities reported after connecting to a harness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessCapabilities {
    harness: String,
    agent_name: String,
    agent_version: Option<String>,
    steer_mode: SteerMode,
    supports_http_mcp: bool,
    supports_client_fs_read: bool,
    supports_client_fs_write: bool,
}

impl HarnessCapabilities {
    pub fn new(
        harness: impl Into<String>,
        agent_name: String,
        agent_version: Option<String>,
        steer_mode: SteerMode,
        supports_http_mcp: bool,
        supports_client_fs_read: bool,
        supports_client_fs_write: bool,
    ) -> Self {
        Self {
            harness: harness.into(),
            agent_name,
            agent_version,
            steer_mode,
            supports_http_mcp,
            supports_client_fs_read,
            supports_client_fs_write,
        }
    }

    pub fn harness_name(&self) -> &str {
        &self.harness
    }

    pub fn kind(&self) -> Option<HarnessKind> {
        HarnessKind::parse(&self.harness)
    }

    pub fn agent_name(&self) -> &str {
        &self.agent_name
    }

    pub fn agent_version(&self) -> Option<&str> {
        self.agent_version.as_deref()
    }

    pub fn steer_mode(&self) -> SteerMode {
        self.steer_mode
    }

    pub fn supports_confirmed_live_steer(&self) -> bool {
        self.steer_mode.supports_confirmed_live_steer()
    }

    pub fn supports_http_mcp(&self) -> bool {
        self.supports_http_mcp
    }

    pub fn supports_client_fs_read(&self) -> bool {
        self.supports_client_fs_read
    }

    pub fn supports_client_fs_write(&self) -> bool {
        self.supports_client_fs_write
    }
}

/// Tool call update observed from an external harness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessToolCall {
    tool_call_id: String,
    title: String,
    kind: String,
    status: String,
    gated: bool,
    raw_input: Option<Value>,
}

impl HarnessToolCall {
    pub fn new(
        tool_call_id: String,
        title: String,
        kind: String,
        status: String,
        gated: bool,
        raw_input: Option<Value>,
    ) -> Self {
        Self {
            tool_call_id,
            title,
            kind,
            status,
            gated,
            raw_input,
        }
    }

    pub fn tool_call_id(&self) -> &str {
        &self.tool_call_id
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn is_gated(&self) -> bool {
        self.gated
    }

    pub fn raw_input(&self) -> Option<&Value> {
        self.raw_input.as_ref()
    }
}

/// Record emitted when a harness executes an action without asking cockpit-code's gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotGatedAction {
    tool_call_id: String,
    title: String,
    kind: String,
    reason: String,
}

impl NotGatedAction {
    pub fn new(tool_call_id: String, title: String, kind: String, reason: String) -> Self {
        Self {
            tool_call_id,
            title,
            kind,
            reason,
        }
    }

    pub fn tool_call_id(&self) -> &str {
        &self.tool_call_id
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// Usage/context telemetry reported by an external harness.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub context_used: Option<u64>,
    pub context_window: Option<u64>,
    pub cost_usd: Option<f64>,
}

/// Structured streaming events emitted by a running external harness session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessEvent {
    TextDelta { text: String },
    ThinkingDelta { text: String },
    ToolCall(HarnessToolCall),
    NotGated(NotGatedAction),
    ModeChanged { mode: String },
    Usage(HarnessUsage),
    Notice { message: String },
    TurnCompleted { stop_reason: String },
    Error { message: String },
}

/// Result of completing one harness turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnOutcome {
    stop_reason: String,
    text: String,
    not_gated: Vec<NotGatedAction>,
}

impl TurnOutcome {
    pub fn new(stop_reason: String, text: String, not_gated: Vec<NotGatedAction>) -> Self {
        Self {
            stop_reason,
            text,
            not_gated,
        }
    }

    pub fn stop_reason(&self) -> &str {
        &self.stop_reason
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn not_gated(&self) -> &[NotGatedAction] {
        &self.not_gated
    }
}

/// Common launch parameters for starting a harness child session.
#[derive(Clone, Debug)]
pub struct HarnessLaunchRequest {
    harness: String,
    cwd: PathBuf,
    relay: Option<RelayConnectionInfo>,
    startup_timeout_secs: Option<u64>,
    model: Option<String>,
    effort: Option<String>,
    toolless: bool,
    read_only_scope: bool,
}

impl HarnessLaunchRequest {
    pub fn new(kind: HarnessKind, cwd: PathBuf) -> Self {
        Self::for_name(kind.as_str(), cwd)
    }

    pub fn for_name(harness: impl Into<String>, cwd: PathBuf) -> Self {
        Self {
            harness: harness.into().trim().to_ascii_lowercase(),
            cwd,
            relay: None,
            startup_timeout_secs: None,
            model: None,
            effort: None,
            toolless: false,
            read_only_scope: false,
        }
    }

    pub fn with_relay(mut self, relay: Option<RelayConnectionInfo>) -> Self {
        self.relay = relay;
        self
    }

    pub fn with_startup_timeout_secs(mut self, secs: u64) -> Self {
        self.startup_timeout_secs = Some(secs);
        self
    }

    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }

    pub fn with_effort(mut self, effort: Option<String>) -> Self {
        self.effort = effort;
        self
    }

    pub fn with_toolless(mut self, toolless: bool) -> Self {
        self.toolless = toolless;
        self
    }

    pub fn is_toolless(&self) -> bool {
        self.toolless
    }

    pub fn with_read_only_scope(mut self, read_only_scope: bool) -> Self {
        self.read_only_scope = read_only_scope;
        self
    }

    pub fn is_read_only_scope(&self) -> bool {
        self.read_only_scope
    }

    pub fn harness_name(&self) -> &str {
        &self.harness
    }

    pub fn kind(&self) -> Option<HarnessKind> {
        HarnessKind::parse(&self.harness)
    }

    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    pub fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    pub fn cwd(&self) -> &PathBuf {
        &self.cwd
    }

    pub fn relay(&self) -> Option<&RelayConnectionInfo> {
        self.relay.as_ref()
    }

    pub fn startup_timeout_override(&self) -> Option<u64> {
        self.startup_timeout_secs
    }

    pub fn startup_timeout_secs(&self) -> u64 {
        self.startup_timeout_secs
            .unwrap_or(code_config::harnesses::DEFAULT_STARTUP_TIMEOUT_SECS)
    }
}

/// Clip untrusted UTF-8 text to `max_bytes` on a character boundary.
pub fn clip_untrusted_text(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [truncated]", &raw[..end])
}

/// Strip a known secret token from diagnostic output if it ever appears.
pub fn redact_token(text: &str, token: Option<&RelayToken>) -> String {
    match token {
        Some(secret) if !secret.expose().is_empty() => text.replace(secret.expose(), "[redacted]"),
        _ => text.to_owned(),
    }
}

/// Recursively redact a known relay secret token across all string leaves of a JSON value.
pub fn redact_token_json(val: Value, token: Option<&RelayToken>) -> Value {
    let Some(secret) = token.filter(|t| !t.expose().is_empty()) else {
        return val;
    };
    match val {
        Value::String(s) => Value::String(s.replace(secret.expose(), "[redacted]")),
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .map(|v| redact_token_json(v, Some(secret)))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| {
                    (
                        redact_token(&k, Some(secret)),
                        redact_token_json(v, Some(secret)),
                    )
                })
                .collect(),
        ),
        other => other,
    }
}

/// Streaming redactor and per-turn byte-budget enforcer for live harness deltas.
/// Handles tokens split across chunk boundaries and caps aggregate downstream
/// emission to `max_bytes`, emitting a single truncation marker once exceeded.
pub struct StreamFilter {
    secret: Option<String>,
    max_bytes: usize,
    emitted: usize,
    truncated: bool,
    carry: String,
}

impl StreamFilter {
    pub fn new(token: Option<&RelayToken>, max_bytes: usize) -> Self {
        let secret = token
            .map(|t| t.expose().to_owned())
            .filter(|s| !s.is_empty());
        Self {
            secret,
            max_bytes,
            emitted: 0,
            truncated: false,
            carry: String::new(),
        }
    }

    pub fn reset(&mut self) {
        self.emitted = 0;
        self.truncated = false;
        self.carry.clear();
    }

    /// Process one incoming delta. Returns `(safe_chunk_to_emit, newly_truncated)`.
    pub fn push(&mut self, chunk: &str) -> (String, bool) {
        if self.truncated || chunk.is_empty() {
            return (String::new(), false);
        }
        let emit_ready = if let Some(secret) = &self.secret {
            self.carry.push_str(chunk);
            let scrubbed = self.carry.replace(secret, "[redacted]");
            let keep = secret.len().saturating_sub(1);
            if scrubbed.len() <= keep {
                self.carry = scrubbed;
                return (String::new(), false);
            }
            let mut split = scrubbed.len() - keep;
            while split > 0 && !scrubbed.is_char_boundary(split) {
                split -= 1;
            }
            let ready = scrubbed[..split].to_owned();
            self.carry = scrubbed[split..].to_owned();
            ready
        } else {
            chunk.to_owned()
        };
        self.apply_budget(emit_ready)
    }

    /// Flush any buffered tail at the end of a turn.
    pub fn flush(&mut self) -> (String, bool) {
        if self.truncated || self.carry.is_empty() {
            self.carry.clear();
            return (String::new(), false);
        }
        let tail = std::mem::take(&mut self.carry);
        let scrubbed = match &self.secret {
            Some(secret) => tail.replace(secret, "[redacted]"),
            None => tail,
        };
        self.apply_budget(scrubbed)
    }

    fn apply_budget(&mut self, text: String) -> (String, bool) {
        if text.is_empty() || self.truncated {
            return (String::new(), false);
        }
        let remaining = self.max_bytes.saturating_sub(self.emitted);
        if text.len() <= remaining {
            self.emitted += text.len();
            return (text, false);
        }
        let mut end = remaining;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        self.emitted = self.max_bytes;
        self.truncated = true;
        self.carry.clear();
        (text[..end].to_owned(), true)
    }
}

/// Per-turn untrusted output sink encapsulating token redaction (including
/// split-chunk tokens across deltas) and aggregate live-streaming byte budgets
/// for both text and thinking streams.
pub struct TurnOutputSink {
    secret: Option<RelayToken>,
    text_buf: String,
    text_filter: StreamFilter,
    thinking_filter: StreamFilter,
}

impl TurnOutputSink {
    pub fn new(secret: Option<RelayToken>) -> Self {
        let text_filter = StreamFilter::new(secret.as_ref(), MAX_UNTRUSTED_TEXT_BYTES);
        let thinking_filter = StreamFilter::new(secret.as_ref(), MAX_UNTRUSTED_TEXT_BYTES);
        Self {
            secret,
            text_buf: String::new(),
            text_filter,
            thinking_filter,
        }
    }

    pub fn reset(&mut self) {
        self.text_buf.clear();
        self.text_filter.reset();
        self.thinking_filter.reset();
    }

    pub fn push_text(&mut self, chunk: &str) -> (String, bool) {
        let (safe, truncated) = self.text_filter.push(chunk);
        if !safe.is_empty() {
            self.text_buf.push_str(&safe);
        }
        if truncated {
            self.text_buf.push_str("… [truncated]");
        }
        (safe, truncated)
    }

    pub fn push_thinking(&mut self, chunk: &str) -> (String, bool) {
        self.thinking_filter.push(chunk)
    }

    /// Flush remaining buffered tails at turn end and take accumulated text.
    /// Returns `(full_text, final_text_delta, final_thinking_delta, any_truncated)`.
    pub fn finish_turn(&mut self) -> (String, String, String, bool) {
        let (t_tail, t_trunc) = self.text_filter.flush();
        if !t_tail.is_empty() {
            self.text_buf.push_str(&t_tail);
        }
        if t_trunc {
            self.text_buf.push_str("… [truncated]");
        }
        let (th_tail, th_trunc) = self.thinking_filter.flush();
        let full = std::mem::take(&mut self.text_buf);
        let full = redact_token(&full, self.secret.as_ref());
        (full, t_tail, th_tail, t_trunc || th_trunc)
    }

    pub fn redact_str(&self, raw: &str) -> String {
        redact_token(raw, self.secret.as_ref())
    }

    pub fn redact_tool_call(&self, tc: HarnessToolCall) -> HarnessToolCall {
        HarnessToolCall::new(
            self.redact_str(tc.tool_call_id()),
            self.redact_str(tc.title()),
            self.redact_str(tc.kind()),
            self.redact_str(tc.status()),
            tc.is_gated(),
            tc.raw_input()
                .cloned()
                .map(|v| redact_token_json(v, self.secret.as_ref())),
        )
    }

    pub fn redact_not_gated(&self, ng: NotGatedAction) -> NotGatedAction {
        NotGatedAction::new(
            self.redact_str(ng.tool_call_id()),
            self.redact_str(ng.title()),
            self.redact_str(ng.kind()),
            self.redact_str(ng.reason()),
        )
    }
}

/// Bounded per-turn buffer for `[not gated]` actions with explicit overflow
/// accounting so actions beyond the per-turn cap never disappear silently.
#[derive(Default)]
pub struct TurnNotGatedBuffer {
    items: Vec<NotGatedAction>,
    overflow: usize,
    turn_seq: u64,
}

impl TurnNotGatedBuffer {
    pub const MAX_ITEMS: usize = 256;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.overflow = 0;
    }

    pub fn record(&mut self, action: NotGatedAction) {
        if self.items.len() < Self::MAX_ITEMS {
            self.items.push(action);
        } else {
            self.overflow = self.overflow.saturating_add(1);
        }
    }

    pub fn drain(&mut self) -> Vec<NotGatedAction> {
        let mut out = std::mem::take(&mut self.items);
        let overflow = std::mem::take(&mut self.overflow);
        if overflow > 0 {
            self.turn_seq = self.turn_seq.saturating_add(1);
            let seq = self.turn_seq;
            out.push(NotGatedAction::new(
                format!("not-gated-overflow-t{seq}-{overflow}"),
                format!("{overflow} additional ungated action(s) exceeded per-turn audit cap"),
                "other".to_owned(),
                "per-turn audit cap exceeded".to_owned(),
            ));
        }
        out
    }
}

#[cfg(test)]
mod redaction_and_buffer_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redaction_scrubs_json_keys_tool_metadata_and_not_gated_fields() {
        let tok = RelayToken::new("secret-tok-999".to_owned());
        let v = json!({
            "key_secret-tok-999": { "inner": "val_secret-tok-999" }
        });
        let scrubbed = redact_token_json(v, Some(&tok));
        let rendered = scrubbed.to_string();
        assert!(
            !rendered.contains("secret-tok-999"),
            "leaked in json: {rendered}"
        );
        assert!(rendered.contains("key_[redacted]"));
        assert!(rendered.contains("val_[redacted]"));

        let sink = TurnOutputSink::new(Some(tok));
        let tc = sink.redact_tool_call(HarnessToolCall::new(
            "id-secret-tok-999".into(),
            "title-secret-tok-999".into(),
            "kind-secret-tok-999".into(),
            "status-secret-tok-999".into(),
            false,
            Some(json!({ "secret-tok-999": "secret-tok-999" })),
        ));
        assert!(!tc.tool_call_id().contains("secret-tok-999"));
        assert!(!tc.title().contains("secret-tok-999"));
        assert!(!tc.kind().contains("secret-tok-999"));
        assert!(!tc.status().contains("secret-tok-999"));
        assert!(
            !tc.raw_input()
                .unwrap()
                .to_string()
                .contains("secret-tok-999")
        );

        let ng = sink.redact_not_gated(NotGatedAction::new(
            "ng-secret-tok-999".into(),
            "t-secret-tok-999".into(),
            "k-secret-tok-999".into(),
            "r-secret-tok-999".into(),
        ));
        assert!(!ng.tool_call_id().contains("secret-tok-999"));
        assert!(!ng.title().contains("secret-tok-999"));
        assert!(!ng.kind().contains("secret-tok-999"));
        assert!(!ng.reason().contains("secret-tok-999"));
    }

    #[test]
    fn turn_not_gated_buffer_emits_overflow_record_above_cap() {
        let mut buf = TurnNotGatedBuffer::new();
        for i in 0..(TurnNotGatedBuffer::MAX_ITEMS + 3) {
            buf.record(NotGatedAction::new(
                format!("tc-{i}"),
                format!("action {i}"),
                "execute".into(),
                "ungated".into(),
            ));
        }
        let drained = buf.drain();
        assert_eq!(drained.len(), TurnNotGatedBuffer::MAX_ITEMS + 1);
        let last1 = drained.last().unwrap();
        assert!(last1.tool_call_id().contains("overflow-t1-3"));
        assert!(last1.title().contains("3 additional ungated"));

        // A second turn overflowing by the same count gets a distinct turn-scoped ID.
        for i in 0..(TurnNotGatedBuffer::MAX_ITEMS + 3) {
            buf.record(NotGatedAction::new(
                format!("tc2-{i}"),
                format!("action {i}"),
                "execute".into(),
                "ungated".into(),
            ));
        }
        let drained2 = buf.drain();
        let last2 = drained2.last().unwrap();
        assert!(last2.tool_call_id().contains("overflow-t2-3"));
        assert_ne!(last1.tool_call_id(), last2.tool_call_id());
    }
}
