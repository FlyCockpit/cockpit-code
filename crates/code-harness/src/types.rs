//! Shared value types for external harness drivers, events, and errors.

use code_config::HarnessKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fmt, path::PathBuf, sync::Arc};
use thiserror::Error;
use tokio::sync::mpsc;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw_output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    locations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    meta_tool_name: Option<String>,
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
            raw_output: None,
            content: None,
            locations: Vec::new(),
            meta_tool_name: None,
        }
    }

    pub fn with_gated(mut self, gated: bool) -> Self {
        self.gated = gated;
        self
    }

    pub fn with_raw_output(mut self, raw_output: Option<Value>) -> Self {
        self.raw_output = raw_output;
        self
    }

    pub fn with_content(mut self, content: Option<String>) -> Self {
        self.content = content;
        self
    }

    pub fn with_locations(mut self, locations: Vec<String>) -> Self {
        self.locations = locations;
        self
    }

    pub fn with_meta_tool_name(mut self, meta_tool_name: Option<String>) -> Self {
        self.meta_tool_name = meta_tool_name;
        self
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

    pub fn raw_output(&self) -> Option<&Value> {
        self.raw_output.as_ref()
    }

    pub fn content(&self) -> Option<&str> {
        self.content.as_deref()
    }

    pub fn locations(&self) -> &[String] {
        &self.locations
    }

    pub fn meta_tool_name(&self) -> Option<&str> {
        self.meta_tool_name.as_deref()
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
///
/// Token counts are optional so context-only updates (such as ACP
/// `usage_update { used, size }`) never fabricate `0` input/output tokens.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// True when `cost_usd` came from a session-cumulative field (`totalCostUsd`
    /// / `total_cost_usd`) rather than a per-turn charge; session trackers
    /// convert cumulative values into per-turn deltas before emitting.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_is_cumulative: bool,
}

impl HarnessUsage {
    /// True when at least one token counter was explicitly reported.
    pub(crate) fn has_token_usage(&self) -> bool {
        self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cache_read_tokens.is_some()
            || self.cache_write_tokens.is_some()
            || self.reasoning_tokens.is_some()
    }

    /// True when at least one token or USD cost metric was explicitly reported.
    pub fn has_reported_usage(&self) -> bool {
        self.has_token_usage() || self.cost_usd.is_some()
    }

    fn first_u64(obj: &Value, keys: &[&str]) -> Option<u64> {
        keys.iter()
            .find_map(|k| obj.get(*k).and_then(Value::as_u64))
    }

    /// Returns `(cost_usd, is_cumulative)` for finite non-negative USD amounts.
    pub(crate) fn parse_cost_usd_with_kind(obj: &Value) -> Option<(f64, bool)> {
        let from_cost = obj.get("cost").and_then(|c| {
            if let Some(amt) = c.get("amount").and_then(Value::as_f64) {
                let currency_ok = c
                    .get("currency")
                    .and_then(Value::as_str)
                    .is_none_or(|cur| cur.trim().eq_ignore_ascii_case("usd"));
                currency_ok.then_some((amt, false))
            } else {
                c.as_f64().map(|v| (v, false))
            }
        });
        let (raw, is_cumulative) = from_cost
            .or_else(|| {
                obj.get("costUsd")
                    .and_then(Value::as_f64)
                    .map(|v| (v, false))
            })
            .or_else(|| {
                obj.get("cost_usd")
                    .and_then(Value::as_f64)
                    .map(|v| (v, false))
            })
            .or_else(|| {
                obj.get("totalCostUsd")
                    .and_then(Value::as_f64)
                    .map(|v| (v, true))
            })
            .or_else(|| {
                obj.get("total_cost_usd")
                    .and_then(Value::as_f64)
                    .map(|v| (v, true))
            })?;
        (raw.is_finite() && raw >= 0.0).then_some((raw, is_cumulative))
    }

    /// Parse an ACP `usage_update` or generic usage JSON object without
    /// fabricating `0` for omitted token fields.
    pub(crate) fn from_json_object(obj: &Value) -> Option<Self> {
        if !obj.is_object() {
            return None;
        }
        let parsed_cost = Self::parse_cost_usd_with_kind(obj);
        let usage = Self {
            input_tokens: Self::first_u64(
                obj,
                &[
                    "inputTokens",
                    "input_tokens",
                    "promptTokens",
                    "prompt_tokens",
                ],
            ),
            output_tokens: Self::first_u64(
                obj,
                &[
                    "outputTokens",
                    "output_tokens",
                    "completionTokens",
                    "completion_tokens",
                ],
            ),
            cache_read_tokens: Self::first_u64(
                obj,
                &[
                    "cachedReadTokens",
                    "cacheReadTokens",
                    "cache_read_tokens",
                    "cache_read_input_tokens",
                    "cachedInputTokens",
                    "cached_input_tokens",
                ],
            ),
            cache_write_tokens: Self::first_u64(
                obj,
                &[
                    "cachedWriteTokens",
                    "cacheWriteTokens",
                    "cache_write_tokens",
                    "cache_creation_input_tokens",
                ],
            ),
            reasoning_tokens: Self::first_u64(
                obj,
                &[
                    "thoughtTokens",
                    "reasoningTokens",
                    "reasoning_tokens",
                    "reasoningOutputTokens",
                    "reasoning_output_tokens",
                ],
            ),
            context_used: Self::first_u64(obj, &["used", "contextUsed", "context_used"]),
            context_window: Self::first_u64(
                obj,
                &[
                    "size",
                    "contextWindow",
                    "context_window",
                    "modelContextWindow",
                    "model_context_window",
                ],
            ),
            cost_usd: parsed_cost.map(|(c, _)| c),
            cost_is_cumulative: parsed_cost.is_some_and(|(_, cum)| cum),
        };
        (usage.has_reported_usage()
            || usage.context_used.is_some()
            || usage.context_window.is_some())
        .then_some(usage)
    }

    /// Extract optional per-turn usage telemetry from an ACP `session/prompt`
    /// `PromptResponse` (`result.usage`, `result._meta.usage`, or
    /// `result._meta.claudeCode.usage`).
    pub(crate) fn from_acp_prompt_response(res: &Value) -> Option<Self> {
        let meta = res.get("_meta");
        let primary = res
            .get("usage")
            .and_then(Self::from_json_object)
            .or_else(|| {
                meta.and_then(|m| m.get("usage"))
                    .and_then(Self::from_json_object)
            })
            .or_else(|| {
                meta.and_then(|m| m.get("claudeCode"))
                    .and_then(|c| c.get("usage"))
                    .and_then(Self::from_json_object)
            });
        match primary {
            Some(mut u) => {
                if u.cost_usd.is_none()
                    && let Some((c, cum)) = meta
                        .and_then(Self::parse_cost_usd_with_kind)
                        .or_else(|| {
                            meta.and_then(|m| m.get("claudeCode"))
                                .and_then(Self::parse_cost_usd_with_kind)
                        })
                        .or_else(|| Self::parse_cost_usd_with_kind(res))
                {
                    u.cost_usd = Some(c);
                    u.cost_is_cumulative = cum;
                }
                Some(u)
            }
            None => meta
                .and_then(Self::from_json_object)
                .or_else(|| {
                    meta.and_then(|m| m.get("claudeCode"))
                        .and_then(Self::from_json_object)
                })
                .or_else(|| {
                    Self::parse_cost_usd_with_kind(res).map(|(cost_usd, cost_is_cumulative)| Self {
                        cost_usd: Some(cost_usd),
                        cost_is_cumulative,
                        ..Self::default()
                    })
                }),
        }
    }
}

/// One permission denial recorded during an external harness turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessDenial {
    pub tool_call_id: String,
    pub title: String,
    pub kind: String,
    pub reason: String,
}

/// Permission decision emitted on early harness-layer bypasses (such as relay
/// token sanitization or oversized command rejection) that do not reach the
/// engine's `authorize_action` callback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessPermissionDecision {
    pub tool_call_id: String,
    pub title: String,
    pub kind: String,
    pub decision: String,
    pub reason: Option<String>,
    pub command: Option<String>,
    pub paths: Vec<String>,
}

/// Structured streaming events emitted by a running external harness session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessEvent {
    TextDelta { text: String },
    ThinkingDelta { text: String },
    ToolCall(HarnessToolCall),
    NotGated(NotGatedAction),
    PermissionDecision(HarnessPermissionDecision),
    ModeChanged { mode: String },
    Usage(HarnessUsage),
    Notice { message: String },
    TurnCompleted { stop_reason: String },
    Error { message: String },
}

/// Sink for streaming [`HarnessEvent`]s out of a live external harness session.
///
/// Production sessions use [`HarnessEventSink::Direct`] to invoke the engine's
/// lossless callback synchronously in causal order without a bounded intermediate
/// channel or background pump task that could drop bursts or race turn end.
#[derive(Clone)]
pub enum HarnessEventSink {
    Channel(mpsc::Sender<HarnessEvent>),
    Direct(Arc<dyn Fn(HarnessEvent) + Send + Sync>),
}

impl HarnessEventSink {
    pub fn direct<F>(f: F) -> Self
    where
        F: Fn(HarnessEvent) + Send + Sync + 'static,
    {
        Self::Direct(Arc::new(f))
    }

    pub fn emit(&self, event: HarnessEvent) {
        match self {
            Self::Channel(tx) => {
                let _ = tx.try_send(event);
            }
            Self::Direct(cb) => cb(event),
        }
    }
}

impl From<mpsc::Sender<HarnessEvent>> for HarnessEventSink {
    fn from(tx: mpsc::Sender<HarnessEvent>) -> Self {
        Self::Channel(tx)
    }
}

/// Result of completing one harness turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnOutcome {
    stop_reason: String,
    text: String,
    not_gated: Vec<NotGatedAction>,
    denials: Vec<HarnessDenial>,
}

impl TurnOutcome {
    pub fn new(stop_reason: String, text: String, not_gated: Vec<NotGatedAction>) -> Self {
        Self {
            stop_reason,
            text,
            not_gated,
            denials: Vec::new(),
        }
    }

    pub fn with_denials(mut self, denials: Vec<HarnessDenial>) -> Self {
        self.denials = denials;
        self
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

    pub fn denials(&self) -> &[HarnessDenial] {
        &self.denials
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

/// Redact a known secret token BEFORE clipping so truncation can never leave
/// an unmatched secret prefix behind.
pub fn clip_redacted_text(raw: &str, max_bytes: usize, token: Option<&RelayToken>) -> String {
    match token {
        Some(secret) if !secret.expose().is_empty() => {
            let redacted = raw.replace(secret.expose(), "[redacted]");
            clip_untrusted_text(&redacted, max_bytes)
        }
        _ => clip_untrusted_text(raw, max_bytes),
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

/// Build the KMP longest-prefix-suffix table for `pat`.
fn kmp_prefix_table(pat: &[u8]) -> Vec<usize> {
    let mut lps = vec![0usize; pat.len()];
    let mut j = 0usize;
    for i in 1..pat.len() {
        while j > 0 && pat[i] != pat[j] {
            j = lps[j - 1];
        }
        if pat[i] == pat[j] {
            j += 1;
            lps[i] = j;
        }
    }
    lps
}

/// Return the length of the longest proper prefix of `pat` that is also a suffix
/// of `text`. Always strictly less than `pat.len()` (`0` when `pat.len() <= 1`).
fn longest_suffix_prefix(text: &[u8], pat: &[u8], lps: &[usize]) -> usize {
    if pat.len() <= 1 || text.is_empty() {
        return 0;
    }
    let start = text.len().saturating_sub(pat.len() - 1);
    let mut j = 0usize;
    for &b in &text[start..] {
        while j > 0 && b != pat[j] {
            j = lps[j - 1];
        }
        if b == pat[j] {
            j += 1;
            if j == pat.len() {
                j = lps[j - 1];
            }
        }
    }
    j
}

/// Streaming redactor and per-turn byte-budget enforcer for live harness deltas.
/// Uses KMP suffix-prefix matching so normal prose emits immediately without
/// holding back a fixed tail, while still catching secrets split across chunks,
/// and caps aggregate downstream emission to `max_bytes`.
pub struct StreamFilter {
    secret: Option<String>,
    secret_lps: Vec<usize>,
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
        let secret_lps = secret
            .as_deref()
            .map(|s| kmp_prefix_table(s.as_bytes()))
            .unwrap_or_default();
        Self {
            secret,
            secret_lps,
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
        let mut ignored = Vec::new();
        let (safe, _, trunc) = self.push_with_boundaries(chunk, &mut ignored);
        (safe, trunc)
    }

    /// Process one incoming delta while mapping sorted paragraph-boundary byte
    /// offsets (`0..=carry.len()`) through secret redaction and KMP carry
    /// retention. Returns `(safe_chunk_to_emit, breaks_in_safe, newly_truncated)`
    /// and updates `boundaries` with any offsets still inside the retained carry.
    pub(crate) fn push_with_boundaries(
        &mut self,
        chunk: &str,
        boundaries: &mut Vec<usize>,
    ) -> (String, Vec<usize>, bool) {
        if self.truncated || chunk.is_empty() {
            return (String::new(), Vec::new(), false);
        }
        let old_carry_len = self.carry.len();
        let raw_boundaries: Vec<usize> = boundaries
            .iter()
            .copied()
            .filter(|&b| b <= old_carry_len)
            .collect();
        let (emit_ready, mapped_all) = if let Some(secret) = &self.secret {
            self.carry.push_str(chunk);
            let mut out = String::with_capacity(self.carry.len());
            let mut matches: Vec<(usize, usize)> = Vec::new();
            let mut rest = self.carry.as_str();
            let mut src_off = 0usize;
            while let Some(pos) = rest.find(secret.as_str()) {
                let m_start = src_off + pos;
                let m_end = m_start + secret.len();
                matches.push((m_start, m_end));
                out.push_str(&rest[..pos]);
                out.push_str("[redacted]");
                rest = &rest[pos + secret.len()..];
                src_off = m_end;
            }
            // Only the unmatched tail `rest` (never `[redacted]`) is inspected
            // for a trailing proper prefix of `secret`.
            let keep = longest_suffix_prefix(rest.as_bytes(), secret.as_bytes(), &self.secret_lps);
            if keep == 0 {
                out.push_str(rest);
                self.carry.clear();
            } else {
                let mut split = rest.len() - keep;
                while split > 0 && !rest.is_char_boundary(split) {
                    split -= 1;
                }
                out.push_str(&rest[..split]);
                self.carry = rest[split..].to_owned();
            }
            let mapped =
                map_offsets_through_redactions(&raw_boundaries, &matches, "[redacted]".len());
            (out, mapped)
        } else {
            (chunk.to_owned(), raw_boundaries)
        };
        let out_len = emit_ready.len();
        let mut breaks_in_safe = Vec::new();
        let mut next_carry_boundaries = Vec::new();
        for b in mapped_all {
            if b < out_len {
                if breaks_in_safe.last() != Some(&b) {
                    breaks_in_safe.push(b);
                }
            } else {
                let nb = b - out_len;
                if next_carry_boundaries.last() != Some(&nb) {
                    next_carry_boundaries.push(nb);
                }
            }
        }
        let (safe, truncated) = self.apply_budget(emit_ready);
        if truncated {
            next_carry_boundaries.clear();
        }
        breaks_in_safe.retain(|&b| b < safe.len() && safe.is_char_boundary(b));
        breaks_in_safe.dedup();
        *boundaries = next_carry_boundaries;
        (safe, breaks_in_safe, truncated)
    }

    pub(crate) fn carry_len(&self) -> usize {
        self.carry.len()
    }

    /// Flush any buffered tail at the end of a turn.
    pub fn flush(&mut self) -> (String, bool) {
        let mut ignored = Vec::new();
        let (safe, _, trunc) = self.flush_with_boundaries(&mut ignored);
        (safe, trunc)
    }

    /// Flush any buffered tail at turn end while mapping pending paragraph
    /// boundaries into the flushed output.
    pub(crate) fn flush_with_boundaries(
        &mut self,
        boundaries: &mut Vec<usize>,
    ) -> (String, Vec<usize>, bool) {
        if self.truncated || self.carry.is_empty() {
            self.carry.clear();
            boundaries.clear();
            return (String::new(), Vec::new(), false);
        }
        let old_carry_len = self.carry.len();
        let raw_boundaries: Vec<usize> = boundaries
            .drain(..)
            .filter(|&b| b <= old_carry_len)
            .collect();
        let tail = std::mem::take(&mut self.carry);
        let (scrubbed, mapped_all) = match &self.secret {
            Some(secret) => {
                let mut out = String::with_capacity(tail.len());
                let mut matches: Vec<(usize, usize)> = Vec::new();
                let mut rest = tail.as_str();
                let mut src_off = 0usize;
                while let Some(pos) = rest.find(secret.as_str()) {
                    let m_start = src_off + pos;
                    let m_end = m_start + secret.len();
                    matches.push((m_start, m_end));
                    out.push_str(&rest[..pos]);
                    out.push_str("[redacted]");
                    rest = &rest[pos + secret.len()..];
                    src_off = m_end;
                }
                out.push_str(rest);
                let mapped =
                    map_offsets_through_redactions(&raw_boundaries, &matches, "[redacted]".len());
                (out, mapped)
            }
            None => (tail, raw_boundaries),
        };
        let (safe, truncated) = self.apply_budget(scrubbed);
        let mut breaks_in_safe: Vec<usize> = mapped_all
            .into_iter()
            .filter(|&b| b < safe.len() && safe.is_char_boundary(b))
            .collect();
        breaks_in_safe.dedup();
        (safe, breaks_in_safe, truncated)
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

/// Map sorted byte offsets in an unredacted buffer through non-overlapping
/// `[start, end) -> replacement_len` substitutions. Offsets falling inside a
/// redacted match snap to the start of the replacement so surviving plaintext
/// before the match stays pre-boundary while the secret stays whole.
fn map_offsets_through_redactions(
    offsets: &[usize],
    matches: &[(usize, usize)],
    replacement_len: usize,
) -> Vec<usize> {
    let mut out = Vec::with_capacity(offsets.len());
    for &orig in offsets {
        let mut mapped = orig;
        let mut shift: isize = 0;
        for &(m_start, m_end) in matches {
            if orig <= m_start {
                mapped = (orig as isize + shift) as usize;
                break;
            }
            if orig <= m_end {
                mapped = (m_start as isize + shift) as usize;
                break;
            }
            shift += replacement_len as isize - (m_end - m_start) as isize;
            mapped = (orig as isize + shift) as usize;
        }
        if out.last() != Some(&mapped) {
            out.push(mapped);
        }
    }
    out
}

/// Ordered deltas produced by a single [`TurnOutputSink`] transition or turn finish.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnStreamOutputs {
    pub thinking_delta: String,
    pub thinking_truncated: bool,
    pub text_delta: String,
    pub text_truncated: bool,
    /// When true, emit thinking before text (e.g., `Thinking -> Text` transition);
    /// when false, emit text before thinking (e.g., `Text -> Thinking` transition).
    pub thinking_first: bool,
}

impl TurnStreamOutputs {
    /// Emit buffered deltas and truncation notices in causal order to `sink`.
    pub fn emit(self, sink: &HarnessEventSink) {
        let emit_thinking = |delta: String, trunc: bool| {
            if !delta.is_empty() {
                sink.emit(HarnessEvent::ThinkingDelta { text: delta });
            }
            if trunc {
                sink.emit(HarnessEvent::Notice {
                    message: "external harness reasoning truncated at byte limit".into(),
                });
            }
        };
        let emit_text = |delta: String, trunc: bool| {
            if !delta.is_empty() {
                sink.emit(HarnessEvent::TextDelta { text: delta });
            }
            if trunc {
                sink.emit(HarnessEvent::Notice {
                    message: "external harness output truncated at byte limit".into(),
                });
            }
        };
        if self.thinking_first {
            emit_thinking(self.thinking_delta, self.thinking_truncated);
            emit_text(self.text_delta, self.text_truncated);
        } else {
            emit_text(self.text_delta, self.text_truncated);
            emit_thinking(self.thinking_delta, self.thinking_truncated);
        }
    }
}

/// Per-turn untrusted output sink encapsulating token redaction (including
/// split-chunk tokens across deltas and across stream/tool boundaries),
/// chunk-boundary-invariant paragraph separation across tool/thinking
/// boundaries, and aggregate live-streaming byte budgets for both text and
/// thinking streams.
pub struct TurnOutputSink {
    secret: Option<RelayToken>,
    text_buf: String,
    needs_text_break: bool,
    carry_boundaries: Vec<usize>,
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
            needs_text_break: false,
            carry_boundaries: Vec::new(),
            text_filter,
            thinking_filter,
        }
    }

    pub fn reset(&mut self) {
        self.text_buf.clear();
        self.needs_text_break = false;
        self.carry_boundaries.clear();
        self.text_filter.reset();
        self.thinking_filter.reset();
    }

    fn mark_text_boundary(&mut self) {
        let carry_len = self.text_filter.carry_len();
        if self.text_buf.is_empty() && carry_len == 0 {
            return;
        }
        if carry_len == 0 {
            self.needs_text_break = true;
        } else if self.carry_boundaries.last() != Some(&carry_len) {
            self.carry_boundaries.push(carry_len);
        }
    }

    fn append_post_boundary_text(&mut self, safe: &str) {
        if safe.is_empty() {
            return;
        }
        if !self.needs_text_break {
            self.text_buf.push_str(safe);
            return;
        }
        let lead_nl = safe.bytes().take_while(|&b| b == b'\n').count();
        if lead_nl == safe.len() {
            // Pure-newline chunk: preserve it and keep `needs_text_break` pending
            // until prose arrives so `\n` + `\nAfter` matches `\n\nAfter`.
            self.text_buf.push_str(safe);
            return;
        }
        if !self.text_buf.is_empty() {
            let trailing_nl = self
                .text_buf
                .bytes()
                .rev()
                .take_while(|&b| b == b'\n')
                .count();
            let needed = 2usize.saturating_sub(trailing_nl.saturating_add(lead_nl));
            for _ in 0..needed {
                self.text_buf.push('\n');
            }
        }
        self.needs_text_break = false;
        self.text_buf.push_str(safe);
    }

    fn append_segmented_text(&mut self, safe: &str, breaks: &[usize], truncated: bool) {
        if !safe.is_empty() {
            let mut cursor = 0usize;
            for &b in breaks {
                if b > cursor {
                    self.append_post_boundary_text(&safe[cursor..b]);
                    cursor = b;
                }
                if !self.text_buf.is_empty() {
                    self.needs_text_break = true;
                }
            }
            if cursor < safe.len() {
                self.append_post_boundary_text(&safe[cursor..]);
            }
        }
        if truncated {
            self.text_buf.push_str("… [truncated]");
        }
    }

    /// Process a text delta. Does NOT flush `thinking_filter` mid-turn so a
    /// secret split across `Thinking -> Text -> Thinking` can never leak.
    pub fn on_text_chunk(&mut self, chunk: &str) -> TurnStreamOutputs {
        let (text_delta, breaks, text_truncated) = self
            .text_filter
            .push_with_boundaries(chunk, &mut self.carry_boundaries);
        self.append_segmented_text(&text_delta, &breaks, text_truncated);
        TurnStreamOutputs {
            thinking_delta: String::new(),
            thinking_truncated: false,
            text_delta,
            text_truncated,
            thinking_first: true,
        }
    }

    /// Process a thinking delta, marking a paragraph break if prose preceded
    /// this reasoning block without flushing `text_filter`'s secret-prefix carry.
    pub fn on_thinking_chunk(&mut self, chunk: &str) -> TurnStreamOutputs {
        if !chunk.is_empty() {
            self.mark_text_boundary();
        }
        let (thinking_delta, thinking_truncated) = self.thinking_filter.push(chunk);
        TurnStreamOutputs {
            thinking_delta,
            thinking_truncated,
            text_delta: String::new(),
            text_truncated: false,
            thinking_first: false,
        }
    }

    /// Record a tool-call paragraph boundary so post-tool prose separates cleanly
    /// from pre-tool prose in persisted turn text without releasing any pending
    /// secret-prefix carry mid-turn.
    pub fn on_tool_boundary(&mut self) -> TurnStreamOutputs {
        self.mark_text_boundary();
        TurnStreamOutputs::default()
    }

    /// Flush remaining buffered tails at turn end and take accumulated text.
    pub fn finish_turn(&mut self) -> (String, TurnStreamOutputs) {
        let (thinking_delta, thinking_truncated) = self.thinking_filter.flush();
        let (text_delta, breaks, text_truncated) = self
            .text_filter
            .flush_with_boundaries(&mut self.carry_boundaries);
        self.append_segmented_text(&text_delta, &breaks, text_truncated);
        self.needs_text_break = false;
        self.carry_boundaries.clear();
        let full = std::mem::take(&mut self.text_buf);
        let full = redact_token(&full, self.secret.as_ref());
        (
            full,
            TurnStreamOutputs {
                thinking_delta,
                thinking_truncated,
                text_delta,
                text_truncated,
                thinking_first: true,
            },
        )
    }

    pub fn redact_str(&self, raw: &str) -> String {
        redact_token(raw, self.secret.as_ref())
    }

    pub fn redact_tool_call(&self, tc: HarnessToolCall) -> HarnessToolCall {
        let locations = tc.locations().iter().map(|p| self.redact_str(p)).collect();
        let meta_tool_name = tc.meta_tool_name().map(|m| self.redact_str(m));
        let content = tc.content().map(|c| self.redact_str(c));
        let raw_output = tc
            .raw_output()
            .cloned()
            .map(|v| redact_token_json(v, self.secret.as_ref()));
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
        .with_raw_output(raw_output)
        .with_content(content)
        .with_locations(locations)
        .with_meta_tool_name(meta_tool_name)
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
        let tc = sink.redact_tool_call(
            HarnessToolCall::new(
                "id-secret-tok-999".into(),
                "title-secret-tok-999".into(),
                "kind-secret-tok-999".into(),
                "status-secret-tok-999".into(),
                false,
                Some(json!({ "secret-tok-999": "secret-tok-999" })),
            )
            .with_raw_output(Some(json!({ "out_secret-tok-999": "body_secret-tok-999" })))
            .with_content(Some("content secret-tok-999".into()))
            .with_locations(vec!["dir/secret-tok-999.rs".into()])
            .with_meta_tool_name(Some("mcp:secret-tok-999/tool".into())),
        );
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
        assert!(
            !tc.raw_output()
                .unwrap()
                .to_string()
                .contains("secret-tok-999")
        );
        assert!(!tc.content().unwrap().contains("secret-tok-999"));
        assert!(!tc.locations()[0].contains("secret-tok-999"));
        assert!(!tc.meta_tool_name().unwrap().contains("secret-tok-999"));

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

    #[test]
    fn stream_filter_kmp_emits_prose_immediately_and_redacts_split_secrets() {
        // Real relay token shape (43-char base64url).
        let secret = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcdE";
        let tok = RelayToken::new(secret.to_owned());

        // Normal prose with markdown backticks and UTF-8 must emit with ZERO holdback.
        let mut filter = StreamFilter::new(Some(&tok), MAX_UNTRUSTED_TEXT_BYTES);
        let chunks = [
            "Hi! I'm powered by **gemini-4-neon** (model ID: `gemini-4-neon`), ",
            "running in the **GitHub Copilot CLI** harness (`harness:copilot/gemini-4-neon`, hosted via `cockpit-code`).",
            " Check café — done!",
        ];
        let mut live = String::new();
        for c in chunks {
            let (out, trunc) = filter.push(c);
            assert!(!trunc);
            assert_eq!(out, c, "unexpected carry holdback on normal prose");
            live.push_str(&out);
        }
        let (tail, trunc) = filter.flush();
        assert!(!trunc);
        assert!(tail.is_empty(), "normal prose should leave no carry tail");
        assert_eq!(live, chunks.concat());

        // Every single byte split point of the secret must be 100% redacted with zero leak.
        for split in 1..secret.len() {
            let mut f = StreamFilter::new(Some(&tok), MAX_UNTRUSTED_TEXT_BYTES);
            let p1 = format!("prefix {}", &secret[..split]);
            let p2 = format!("{} suffix", &secret[split..]);
            let (o1, t1) = f.push(&p1);
            let (o2, t2) = f.push(&p2);
            let (o3, t3) = f.flush();
            assert!(!t1 && !t2 && !t3);
            let combined = format!("{o1}{o2}{o3}");
            assert_eq!(combined, "prefix [redacted] suffix", "split={split}");
            assert!(!combined.contains(secret));
        }

        // Overlapping prefix secret ("ababa") split byte-by-byte and partial false-start.
        let overlap_tok = RelayToken::new("ababa".to_owned());
        let mut f = StreamFilter::new(Some(&overlap_tok), MAX_UNTRUSTED_TEXT_BYTES);
        let input = "xxababax abab!";
        let mut out = String::new();
        for b in input.bytes() {
            let buf = [b];
            let s = std::str::from_utf8(&buf).unwrap();
            let (chunk, _) = f.push(s);
            out.push_str(&chunk);
        }
        let (tail, _) = f.flush();
        out.push_str(&tail);
        assert_eq!(out, "xx[redacted]x abab!");

        // 1-byte secret and secrets that are substrings of `[redacted]` must never loop or hold carry.
        for raw_sec in ["!", "red", "]"] {
            let tiny_tok = RelayToken::new(raw_sec.to_owned());
            let mut f = StreamFilter::new(Some(&tiny_tok), MAX_UNTRUSTED_TEXT_BYTES);
            let (o1, _) = f.push(&format!("hi{raw_sec}there"));
            let (o2, _) = f.flush();
            assert_eq!(format!("{o1}{o2}"), "hi[redacted]there", "sec={raw_sec}");
        }
    }

    #[test]
    fn turn_output_sink_redacts_secrets_across_boundaries_and_keeps_breaks_chunk_invariant() {
        let secret = "SecretPrefixToken_1234567890";
        let tok = RelayToken::new(secret.to_owned());

        // Finding #1 regression: secret split across tool boundary or thinking transition
        // must NEVER leak in concatenated live TextDelta or ThinkingDelta streams.
        let mut sink = TurnOutputSink::new(Some(tok.clone()));
        let mut live_text = String::new();
        let mut live_thinking = String::new();
        for o in [
            sink.on_text_chunk("before SecretPrefix"),
            sink.on_tool_boundary(),
            sink.on_text_chunk("Token_1234567890 after"),
            sink.on_thinking_chunk("thought SecretPre"),
            sink.on_text_chunk(" mid"),
            sink.on_thinking_chunk("fixToken_1234567890 done"),
        ] {
            live_text.push_str(&o.text_delta);
            live_thinking.push_str(&o.thinking_delta);
        }
        let (full, final_out) = sink.finish_turn();
        live_text.push_str(&final_out.text_delta);
        live_thinking.push_str(&final_out.thinking_delta);
        assert!(
            !live_text.contains(secret),
            "leaked in live text: {live_text}"
        );
        assert!(
            !live_text.contains("SecretPrefix"),
            "half-secret leaked in live text: {live_text}"
        );
        assert!(
            !live_thinking.contains(secret),
            "leaked in live thinking: {live_thinking}"
        );
        assert!(
            !live_thinking.contains("SecretPre"),
            "half-secret leaked in live thinking: {live_thinking}"
        );
        assert!(!full.contains(secret), "leaked in full text: {full}");
        assert!(live_text.contains("[redacted]"));
        assert!(live_thinking.contains("[redacted]"));

        // Finding #2 regression: paragraph break insertion must be invariant across chunk splits.
        let run_case = |chunks: &[&str]| -> String {
            let mut s = TurnOutputSink::new(Some(tok.clone()));
            let _ = s.on_text_chunk("Before");
            let _ = s.on_tool_boundary();
            for c in chunks {
                let _ = s.on_text_chunk(c);
            }
            s.finish_turn().0
        };
        assert_eq!(run_case(&["After"]), "Before\n\nAfter");
        assert_eq!(run_case(&["\nAfter"]), "Before\n\nAfter");
        assert_eq!(run_case(&["\n\nAfter"]), "Before\n\nAfter");
        assert_eq!(run_case(&["\n", "\nAfter"]), "Before\n\nAfter");
        assert_eq!(run_case(&["\n", "\n", "After"]), "Before\n\nAfter");

        // Pre-boundary carry that does NOT complete the secret stays before `\n\n`.
        let mut s2 = TurnOutputSink::new(Some(tok.clone()));
        let _ = s2.on_text_chunk("Hello Sec");
        let _ = s2.on_tool_boundary();
        let _ = s2.on_text_chunk("Next");
        let (full2, _) = s2.finish_turn();
        assert_eq!(full2, "Hello Sec\n\nNext");

        // R3 Finding #1 regression: redaction filling an empty text_buf must clear
        // `needs_text_break` so subsequent chunks do not insert a spurious paragraph.
        let run_empty_redact = |post_chunks: &[&str]| -> String {
            let mut s = TurnOutputSink::new(Some(tok.clone()));
            let _ = s.on_text_chunk("SecretPrefix");
            let _ = s.on_tool_boundary();
            for c in post_chunks {
                let _ = s.on_text_chunk(c);
            }
            s.finish_turn().0
        };
        assert_eq!(
            run_empty_redact(&["Token_1234567890 after", "wards"]),
            "[redacted] afterwards"
        );
        assert_eq!(
            run_empty_redact(&["Token_1234567890 afterwards"]),
            "[redacted] afterwards"
        );

        // R3 Finding #2 regression: overlapping prefix partial carry release
        // (`"AAB"` token with `"Hello AA"` -> boundary -> `"A"` + `"X"` vs `"AX"`).
        let overlap_tok = RelayToken::new("AAB_secret_token".to_owned());
        let run_overlap = |post_chunks: &[&str]| -> String {
            let mut s = TurnOutputSink::new(Some(overlap_tok.clone()));
            let _ = s.on_text_chunk("Hello AA");
            let _ = s.on_tool_boundary();
            for c in post_chunks {
                let _ = s.on_text_chunk(c);
            }
            s.finish_turn().0
        };
        assert_eq!(run_overlap(&["A", "X"]), "Hello AA\n\nAX");
        assert_eq!(run_overlap(&["AX"]), "Hello AA\n\nAX");
        assert_eq!(run_overlap(&["B_secret_token!"]), "Hello \n\n[redacted]!");
        // R4 regression: surviving pre-boundary bytes before a nonzero-offset secret match.
        assert_eq!(
            run_overlap(&["A", "B_secret_token"]),
            "Hello A\n\n[redacted]"
        );
        assert_eq!(run_overlap(&["AB_secret_token"]), "Hello A\n\n[redacted]");

        // R5 regression: consecutive tool boundaries while a secret-prefix sits in carry
        // must preserve every boundary position without flushing the prefix.
        let mut s3 = TurnOutputSink::new(Some(tok));
        let _ = s3.on_text_chunk("Before");
        let _ = s3.on_tool_boundary();
        let _ = s3.on_text_chunk("Sec");
        let _ = s3.on_tool_boundary();
        let _ = s3.on_text_chunk("After");
        assert_eq!(s3.finish_turn().0, "Before\n\nSec\n\nAfter");
    }
}
