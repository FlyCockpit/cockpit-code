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
    Disabled(HarnessKind),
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
    kind: HarnessKind,
    agent_name: String,
    agent_version: Option<String>,
    steer_mode: SteerMode,
    supports_http_mcp: bool,
    supports_client_fs_read: bool,
    supports_client_fs_write: bool,
}

impl HarnessCapabilities {
    pub fn new(
        kind: HarnessKind,
        agent_name: String,
        agent_version: Option<String>,
        steer_mode: SteerMode,
        supports_http_mcp: bool,
        supports_client_fs_read: bool,
        supports_client_fs_write: bool,
    ) -> Self {
        Self {
            kind,
            agent_name,
            agent_version,
            steer_mode,
            supports_http_mcp,
            supports_client_fs_read,
            supports_client_fs_write,
        }
    }

    pub fn kind(&self) -> HarnessKind {
        self.kind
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

/// Structured streaming events emitted by a running external harness session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessEvent {
    TextDelta { text: String },
    ThinkingDelta { text: String },
    ToolCall(HarnessToolCall),
    NotGated(NotGatedAction),
    ModeChanged { mode: String },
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
    kind: HarnessKind,
    cwd: PathBuf,
    relay: Option<RelayConnectionInfo>,
    startup_timeout_secs: Option<u64>,
}

impl HarnessLaunchRequest {
    pub fn new(kind: HarnessKind, cwd: PathBuf) -> Self {
        Self {
            kind,
            cwd,
            relay: None,
            startup_timeout_secs: None,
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

    pub fn kind(&self) -> HarnessKind {
        self.kind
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
