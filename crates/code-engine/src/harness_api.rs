//! Dependency-free integration boundary between `code-engine` and an external
//! harness runtime implementation (provided by `code-harness`).
//!
//! Keeping this module a pure leaf (importing only `code_config` and std/serde/
//! tokio primitives) avoids crate and module cycles while letting `code-engine`
//! drive external harnesses as first-class children in the agent tree.

use async_trait::async_trait;
use code_config::{ConfigStore, HarnessKind, HarnessOverride, ResolvedHarnessConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// Semantic action category for an external harness permission request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalActionKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Fetch,
    Mcp,
    Permissions,
    Other,
}

/// Permission request originating from an external harness child.
#[derive(Clone, Debug)]
pub struct ExternalActionRequest {
    pub harness: String,
    pub tool_call_id: String,
    pub action_kind: ExternalActionKind,
    pub title: String,
    pub command: Option<String>,
    pub paths: Vec<String>,
    pub raw_input: Option<Value>,
}

/// Decision returned by cockpit-code's permission gate for an external action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalGateDecision {
    AllowOnce,
    AllowAlways,
    Reject(String),
    Cancel,
}

/// Descriptor for a shared MCP tool exposed over the loopback relay.
#[derive(Clone, Debug)]
pub struct SharedMcpDescriptor {
    pub server: String,
    pub tool: String,
    pub description: String,
    pub input_schema: Value,
}

/// Prompt details shown to the user before downloading a pinned adapter binary.
#[derive(Clone, Debug)]
pub struct AdapterDownloadPrompt {
    pub version: String,
    pub platform: String,
    pub url: String,
    pub sha256: String,
}

/// Live events emitted by a running external harness child.
#[derive(Clone, Debug)]
pub enum ExternalHarnessEvent {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    ToolCall {
        tool_call_id: String,
        title: String,
        kind: String,
        status: String,
        gated: bool,
        raw_input: Option<Value>,
        raw_output: Option<Value>,
        content: Option<String>,
        locations: Vec<String>,
        meta_tool_name: Option<String>,
    },
    NotGated {
        tool_call_id: String,
        title: String,
        kind: String,
    },
    PermissionDecision {
        tool_call_id: String,
        title: String,
        kind: String,
        decision: String,
        reason: Option<String>,
        command: Option<String>,
        paths: Vec<String>,
    },
    Usage {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cache_read_tokens: Option<u64>,
        cache_write_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
        context_used: Option<u64>,
        context_window: Option<u64>,
        cost_usd: Option<f64>,
    },
    Notice {
        message: String,
    },
    Error {
        message: String,
    },
    TurnCompleted {
        stop_reason: String,
    },
}

/// One permission denial observed during an external harness turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalHarnessDenial {
    pub tool_call_id: String,
    pub title: String,
    pub kind: String,
    pub reason: String,
}

/// Outcome of one completed external harness turn.
#[derive(Clone, Debug)]
pub struct ExternalHarnessTurnResult {
    pub stop_reason: String,
    pub text: String,
    /// `(tool_call_id, title, kind)` of actions observed without a permission request.
    pub not_gated: Vec<(String, String, String)>,
    /// Permission denials recorded during this turn (used for bounded denial-recovery).
    pub denials: Vec<ExternalHarnessDenial>,
}

/// Outcome of steering an external harness child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalHarnessSteerResult {
    InjectedMidTurn,
    QueuedForEndOfTurn,
    Idle,
}

/// Pre-dispatch readiness of an active external harness root turn for confirmed
/// live mid-turn steering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveSteerReadiness {
    /// Handle supports confirmed live steering and the active turn is ready to
    /// accept a steer RPC right now.
    Ready,
    /// Active turn is still initializing (e.g. Codex `turn/start` has not yet
    /// returned an authoritative `turn.id`); caller should await
    /// [`ExternalHarnessHandle::wait_live_steer_ready`] with zero wire bytes sent.
    TurnStarting,
    /// Handle does not support confirmed live mid-turn steering (or latched off).
    Unsupported,
    /// Handle is idle, draining, cancelled, or closed (zero wire bytes sent).
    Unavailable,
}

/// Structured outcome of a confirmed live mid-turn steer attempt (`_session/steering`
/// or `turn/steer`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveSteerOutcome {
    /// Harness synchronously acknowledged mid-turn steer delivery.
    Accepted,
    /// Zero wire bytes were written because the turn is still starting.
    TurnStarting,
    /// Zero remote execution is guaranteed (pre-dispatch idle/draining/cancelled/
    /// unsupported, explicit `{"accepted": false}`, or JSON-RPC `-32600`/`-32601`/`-32602`).
    DefiniteRefusal {
        reason: String,
        latch_session_off: bool,
    },
    /// Wire bytes may have reached the harness or the error is ambiguous (timeout,
    /// transport EOF/closed, `-32603`, or unknown server error). Caller must fail
    /// closed, cancel root + all children, retire the handle, and never auto-replay.
    Indeterminate { reason: String },
}

/// Parameters required to start one external harness child session.
#[derive(Clone)]
pub struct ExternalHarnessLaunchParams {
    pub harness: String,
    pub resolved_config: ResolvedHarnessConfig,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub session_id: String,
    pub agent_id: String,
    pub cwd: PathBuf,
    pub depth: usize,
    pub max_depth: Option<usize>,
    pub allow_user_queue: bool,
    pub allow_agents: bool,
    pub allow_client_fs: bool,
    /// When `true`, launches an isolated tool-less auxiliary session:
    /// no MCP relay, no client-fs capabilities, and fail-closed rejection of
    /// every permission or filesystem request.
    pub toolless: bool,
    /// When `true`, this child was launched with read-only write scope (`scope: []`):
    /// launch the harness with write and shell tools blocked at the harness layer
    /// (Copilot `--deny-tool`/`--excluded-tools`, Codex `readOnly` sandbox,
    /// Claude/OpenCode write+shell deny, `writeTextFile: false`).
    pub read_only_scope: bool,
    pub enabled_harnesses: Vec<String>,
    pub config: ConfigStore,
    pub shared_mcp_servers: Vec<String>,
}

/// One model discovered from an external harness probe or static config hints.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalHarnessModelInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub is_default: bool,
}

/// Startup capability probe status for one external harness.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalHarnessCapability {
    pub harness: String,
    pub checked_at_unix: u64,
    pub installed: bool,
    pub logged_in: bool,
    #[serde(default)]
    pub models: Vec<ExternalHarnessModelInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub config_fingerprint: String,
}

/// User-confirmable ACP Registry install preview returned before installing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalRegistryPreview {
    pub agent_id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub distribution: String,
    pub archive_url: Option<String>,
    pub package: Option<String>,
    pub sha256: Option<String>,
    pub binary_cmd: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub summary: String,
}

/// Engine-side callbacks invoked by the external harness runtime for gating,
/// filesystem authorization, shared MCP relay tools, user actions, subagents,
/// adapter download confirmation, and live transcript events.
#[async_trait]
pub trait ExternalHarnessCallbacks: Send + Sync {
    async fn authorize_action(
        &self,
        agent_id: &str,
        cwd: &Path,
        req: ExternalActionRequest,
        cancel: &CancellationToken,
    ) -> ExternalGateDecision;

    #[allow(clippy::too_many_arguments)]
    async fn authorize_fs(
        &self,
        agent_id: &str,
        cwd: &Path,
        write: bool,
        path: &Path,
        before_bytes: Option<&[u8]>,
        write_content: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(), String>;

    /// Execute the final blocking client-fs write publication step inside the
    /// engine's shared per-path commit barrier and journal write-scope recheck.
    fn commit_fs_write(
        &self,
        _agent_id: &str,
        _path: &Path,
        action: Box<dyn FnOnce() -> Result<(), String> + Send + '_>,
    ) -> Result<(), String> {
        action()
    }

    async fn list_shared_mcp_tools(
        &self,
        server_filter: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Vec<SharedMcpDescriptor>, String>;

    async fn describe_shared_mcp_tool(
        &self,
        server: &str,
        tool: &str,
        cancel: &CancellationToken,
    ) -> Result<SharedMcpDescriptor, String>;

    async fn call_shared_mcp_tool(
        &self,
        agent_id: &str,
        cwd: &Path,
        server: &str,
        tool: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<String, String>;

    async fn run_shared_script(
        &self,
        agent_id: &str,
        cwd: &Path,
        code: &str,
        cancel: &CancellationToken,
    ) -> Result<String, String>;

    async fn queue_terminal(
        &self,
        agent_id: &str,
        cwd: &Path,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<String, String>;

    async fn queue_user_script(
        &self,
        agent_id: &str,
        cwd: &Path,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<String, String>;

    async fn manage_agents(
        &self,
        caller_agent_id: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<String, String>;

    async fn manage_heartbeat(
        &self,
        _agent_id: &str,
        _arguments: Value,
        _cancel: &CancellationToken,
    ) -> Result<String, String> {
        Err("heartbeat tool is not configured for this harness session".into())
    }

    async fn confirm_adapter_download(
        &self,
        agent_id: &str,
        prompt: AdapterDownloadPrompt,
        cancel: &CancellationToken,
    ) -> Result<bool, String>;

    async fn confirm_npx_fallback(
        &self,
        agent_id: &str,
        package: &str,
        cancel: &CancellationToken,
    ) -> Result<bool, String>;

    fn on_event(&self, agent_id: &str, event: ExternalHarnessEvent);

    /// Invoked whenever a harness turn terminates (including clean EOF, RPC
    /// errors, cancellation, or handle teardown) so buffered replay-only
    /// transcript segments are always persisted.
    fn on_turn_finished(&self, _agent_id: &str) {}

    /// Flush any buffered replay-only transcript segments mid-turn and execute
    /// `action` while holding the transcript buffer lock so journal commits
    /// (such as an accepted live steer `User`) strictly serialize after any
    /// preceding harness segments.
    fn on_flush_transcript_and_run(&self, _agent_id: &str, action: Box<dyn FnOnce() + Send + '_>) {
        action();
    }
}

/// Live handle to one spawned external harness child process/session.
#[async_trait]
pub trait ExternalHarnessHandle: Send + Sync {
    fn harness_name(&self) -> &str;

    fn model_name(&self) -> Option<&str> {
        None
    }

    fn effort_name(&self) -> Option<&str> {
        None
    }

    fn kind(&self) -> Option<HarnessKind> {
        HarnessKind::parse(self.harness_name())
    }

    /// Flush any buffered replay-only thinking/prose segments for this agent
    /// and execute `action` atomically under the transcript lock (used to
    /// serialize accepted live steer commits behind preceding harness output).
    fn flush_transcript_and_run(&self, action: Box<dyn FnOnce() + Send + '_>) {
        action();
    }

    async fn prompt(
        &self,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<ExternalHarnessTurnResult, String>;

    async fn steer(&self, text: &str) -> Result<ExternalHarnessSteerResult, String>;

    /// Whether this live harness session supports confirmed synchronous mid-turn
    /// steering (`_session/steering` or Codex `turn/steer`).
    fn supports_confirmed_live_steer(&self) -> bool {
        false
    }

    /// Whether this live harness session supports concurrent-prompt mid-turn
    /// steering (`SteerMode::AcpConcurrentPrompt`, which injects a concurrent
    /// `session/prompt` directly and never buffers into an internal ACP queue).
    fn supports_concurrent_prompt_steer(&self) -> bool {
        false
    }

    /// Inspect current pre-dispatch readiness for confirmed live steering without
    /// writing any wire bytes.
    fn live_steer_readiness(&self) -> LiveSteerReadiness {
        LiveSteerReadiness::Unsupported
    }

    /// Wait deterministically (via `Notify`, zero polling/sleeps) until
    /// [`Self::live_steer_readiness`] transitions out of [`LiveSteerReadiness::TurnStarting`].
    async fn wait_live_steer_ready(&self) {}

    /// Attempt confirmed live mid-turn steering with an idempotency key `steer_id`.
    /// Never falls back to an internal end-of-turn queue.
    async fn steer_live(&self, _text: &str, _steer_id: &str) -> LiveSteerOutcome {
        LiveSteerOutcome::DefiniteRefusal {
            reason: "harness does not support confirmed mid-turn steering".into(),
            latch_session_off: true,
        }
    }

    /// Clear any queued end-of-turn steers (used when entering drain mode).
    fn clear_queued_steers(&self) {}

    async fn cancel_turn(&self);

    /// Drain any pending `[not gated]` audit records buffered in the transport
    /// session for lossless engine reconciliation on error/cancellation paths.
    fn take_pending_not_gated(&self) -> Vec<(String, String, String)> {
        Vec::new()
    }

    async fn interrupt_and_send(
        &self,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<ExternalHarnessTurnResult, String>;

    async fn shutdown(&self);
}

/// Factory/manager injected into a `code_engine::Session` so it can spawn,
/// probe, install, and clean up external harnesses without creating a crate cycle.
#[async_trait]
pub trait ExternalHarnessHost: Send + Sync {
    async fn spawn_harness(
        &self,
        params: ExternalHarnessLaunchParams,
        callbacks: Arc<dyn ExternalHarnessCallbacks>,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn ExternalHarnessHandle>, String>;

    async fn shutdown_session(&self, session_id: &str);

    fn load_cached_capabilities(
        &self,
        _cache_dir: &Path,
    ) -> BTreeMap<String, ExternalHarnessCapability> {
        BTreeMap::new()
    }

    fn save_cached_capabilities(
        &self,
        _cache_dir: &Path,
        _entries: &BTreeMap<String, ExternalHarnessCapability>,
    ) {
    }

    fn config_fingerprint(&self, resolved: &ResolvedHarnessConfig) -> String {
        format!("{}:{}", resolved.name(), resolved.startup_timeout_secs())
    }

    async fn probe_harness(
        &self,
        resolved: ResolvedHarnessConfig,
        _data_dir: PathBuf,
        _cwd: PathBuf,
        _timeout: Duration,
        _cancel: &CancellationToken,
    ) -> ExternalHarnessCapability {
        ExternalHarnessCapability {
            harness: resolved.name().to_owned(),
            installed: false,
            logged_in: false,
            error: Some("harness host does not support probing".into()),
            ..ExternalHarnessCapability::default()
        }
    }

    async fn resolve_registry_agent(
        &self,
        _agent_id: &str,
    ) -> Result<ExternalRegistryPreview, String> {
        Err("ACP registry installation is unavailable in this host".into())
    }

    async fn install_registry_agent(
        &self,
        _data_dir: &Path,
        _preview: &ExternalRegistryPreview,
    ) -> Result<HarnessOverride, String> {
        Err("ACP registry installation is unavailable in this host".into())
    }
}

/// Queued next-turn message for an external harness child.
pub(crate) struct QueuedHarnessMessage {
    pub(crate) text: String,
    pub(crate) source_queue_item_id: Option<String>,
    /// Optional `(heartbeat_id, goal_generation)` validated under the journal
    /// lock immediately before starting a heartbeat check-in turn.
    pub(crate) heartbeat_meta: Option<(String, u64)>,
}

struct TurnQueueState {
    active: bool,
    closed: bool,
    drain_after_turn: bool,
    live_steer_disabled: bool,
    turn_cancel: Option<CancellationToken>,
    turn_heartbeat_epoch: Option<u64>,
    pending_interrupt: Option<QueuedHarnessMessage>,
    next_turn: std::collections::VecDeque<QueuedHarnessMessage>,
}

/// Result of atomically attempting to claim an idle harness or hand a batch to
/// an already-active turn runner under `TurnQueueState`.
pub(crate) enum BatchAdmission {
    Closed,
    EnqueuedToActive,
    Claimed(QueuedHarnessMessage),
}

/// Result of atomically attempting to install an interrupt replacement turn.
pub(crate) enum InterruptAdmission {
    Closed(QueuedHarnessMessage),
    Idle(QueuedHarnessMessage),
    Queued,
}

/// Bounded FIFO deduplication cache for `[not gated]` `tool_call_id`s, shared
/// between `ExternalHarnessEntry` and `EngineHarnessCallbacks` so dedup state
/// lives for the exact lifetime of the child and its event pump (never evicted
/// early and never leaked).
#[derive(Default)]
pub(crate) struct NotGatedDedup {
    seen: std::collections::HashSet<String>,
    order: std::collections::VecDeque<String>,
}

impl NotGatedDedup {
    const MAX_ENTRIES: usize = 2048;

    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn insert(&mut self, tool_call_id: &str) -> bool {
        if self.seen.contains(tool_call_id) {
            return false;
        }
        if self.order.len() >= Self::MAX_ENTRIES
            && let Some(oldest) = self.order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        let owned = tool_call_id.to_owned();
        self.seen.insert(owned.clone());
        self.order.push_back(owned);
        true
    }
}

pub(crate) struct DeactivateOutcome {
    pub(crate) draining: bool,
    pub(crate) arrived: Vec<QueuedHarnessMessage>,
}

/// Per-node live external harness entry coordinating single-runner turn
/// ownership, scoped per-turn interrupt cancellation, atomic `NextTurn` /
/// `Interrupt` queueing, and lifecycle-bound `[not gated]` deduplication.
pub(crate) struct ExternalHarnessEntry {
    handle: Arc<dyn ExternalHarnessHandle>,
    state: std::sync::Mutex<TurnQueueState>,
    not_gated_dedup: Arc<std::sync::Mutex<NotGatedDedup>>,
}

impl ExternalHarnessEntry {
    fn new(
        handle: Arc<dyn ExternalHarnessHandle>,
        not_gated_dedup: Arc<std::sync::Mutex<NotGatedDedup>>,
    ) -> Self {
        Self {
            handle,
            state: std::sync::Mutex::new(TurnQueueState {
                active: false,
                closed: false,
                drain_after_turn: false,
                live_steer_disabled: false,
                turn_cancel: None,
                turn_heartbeat_epoch: None,
                pending_interrupt: None,
                next_turn: std::collections::VecDeque::new(),
            }),
            not_gated_dedup,
        }
    }

    pub(crate) fn mark_not_gated_recorded(&self, tool_call_id: &str) -> bool {
        self.not_gated_dedup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tool_call_id)
    }

    pub(crate) fn handle(&self) -> Arc<dyn ExternalHarnessHandle> {
        Arc::clone(&self.handle)
    }

    /// Atomically claim turn ownership if the harness is idle, open, and not draining.
    pub(crate) fn try_begin_turn(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.active || st.closed || st.drain_after_turn {
            return false;
        }
        st.active = true;
        true
    }

    pub(crate) fn is_active(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active && !st.closed
    }

    pub(crate) fn is_closed(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.closed
    }

    pub(crate) fn is_draining(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.drain_after_turn && !st.closed
    }

    pub(crate) fn is_live_steer_disabled(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.live_steer_disabled
    }

    pub(crate) fn latch_live_steer_disabled(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.live_steer_disabled = true;
    }

    /// Synchronously cancel this entry's active per-turn token (if any).
    pub(crate) fn cancel_active_turn(&self) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tok) = &st.turn_cancel {
            tok.cancel();
        }
    }

    pub(crate) fn has_pending_interrupt(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending_interrupt.is_some()
    }

    pub(crate) fn has_pending_heartbeat(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.next_turn.iter().any(|m| m.heartbeat_meta.is_some())
            || st
                .pending_interrupt
                .as_ref()
                .is_some_and(|m| m.heartbeat_meta.is_some())
    }

    /// Mark this entry to shut down as soon as its current turn completes (or
    /// immediately if idle). Drops any queued follow-up turns and clears any
    /// transport-buffered end-of-turn steers so they cannot execute after disablement.
    pub(crate) fn mark_drain_after_turn(&self) -> (bool, Vec<QueuedHarnessMessage>) {
        self.handle.clear_queued_steers();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.drain_after_turn = true;
        let mut dropped = Vec::new();
        if let Some(msg) = st.pending_interrupt.take() {
            dropped.push(msg);
        }
        dropped.extend(st.next_turn.drain(..));
        if !st.active {
            st.closed = true;
        }
        (st.active, dropped)
    }

    /// Atomically claim turn ownership for `batch` if idle, enqueue `batch` to
    /// the active runner if active, or refuse if closed/draining — under a single lock.
    pub(crate) fn try_begin_or_enqueue_batch(
        &self,
        mut batch: Vec<QueuedHarnessMessage>,
    ) -> BatchAdmission {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed || st.drain_after_turn {
            return BatchAdmission::Closed;
        }
        if st.active {
            for msg in batch {
                st.next_turn.push_back(msg);
            }
            return BatchAdmission::EnqueuedToActive;
        }
        if batch.is_empty() {
            return BatchAdmission::EnqueuedToActive;
        }
        st.active = true;
        let first = batch.remove(0);
        for msg in batch {
            st.next_turn.push_back(msg);
        }
        BatchAdmission::Claimed(first)
    }

    /// Bind or clear the per-turn cancellation token and goal heartbeat epoch
    /// for relay tool calls executed during the active turn.
    pub(crate) fn set_active_turn_context(
        &self,
        cancel: Option<CancellationToken>,
        heartbeat_epoch: Option<u64>,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref tok) = cancel
            && (st.closed || st.pending_interrupt.is_some())
        {
            tok.cancel();
        }
        st.turn_cancel = cancel;
        st.turn_heartbeat_epoch = heartbeat_epoch;
    }

    /// Return the active turn's `(cancel, heartbeat_epoch)` for relay
    /// `heartbeat` calls, or `None` if no turn is currently active.
    pub(crate) fn active_turn_heartbeat_context(&self) -> Option<(CancellationToken, u64)> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.active || st.closed {
            return None;
        }
        Some((st.turn_cancel.clone()?, st.turn_heartbeat_epoch?))
    }

    /// Install an interrupt replacement message if a turn runner is currently
    /// active and synchronously cancel ONLY the currently executing turn's token.
    /// Any superseded `pending_interrupt` carrying a `source_queue_item_id` is
    /// atomically preserved in `next_turn` under the same lock so it cannot drop.
    pub(crate) fn enqueue_interrupt_if_active(
        &self,
        msg: QueuedHarnessMessage,
    ) -> InterruptAdmission {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed || st.drain_after_turn {
            return InterruptAdmission::Closed(msg);
        }
        if !st.active {
            return InterruptAdmission::Idle(msg);
        }
        if let Some(prev) = st.pending_interrupt.replace(msg)
            && prev.source_queue_item_id.is_some()
        {
            st.next_turn.push_back(prev);
        }
        if let Some(tok) = &st.turn_cancel {
            tok.cancel();
        }
        InterruptAdmission::Queued
    }

    /// Enqueue `msg` for after the active turn if a turn runner is active;
    /// otherwise return `Err(msg)` so the caller starts an idle turn.
    pub(crate) fn enqueue_next_turn_if_active(
        &self,
        msg: QueuedHarnessMessage,
    ) -> Result<(), QueuedHarnessMessage> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.active && !st.closed && !st.drain_after_turn {
            st.next_turn.push_back(msg);
            Ok(())
        } else {
            Err(msg)
        }
    }

    /// Re-enqueue an unacknowledged message while the runner is active.
    pub(crate) fn requeue_while_active(&self, msg: QueuedHarnessMessage) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.active && !st.closed && !st.drain_after_turn {
            st.next_turn.push_back(msg);
        }
    }

    /// Pop the next message (`(msg, is_interrupt)`) while keeping `active = true`.
    pub(crate) fn take_next_while_running(&self) -> Option<(QueuedHarnessMessage, bool)> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed || st.drain_after_turn {
            return None;
        }
        if let Some(msg) = st.pending_interrupt.take() {
            return Some((msg, true));
        }
        st.next_turn.pop_front().map(|msg| (msg, false))
    }

    /// Atomically clear `active = false` after the owning run has published its
    /// terminal result, returning whether the entry entered drain/closed state
    /// and any messages that arrived during finalization.
    pub(crate) fn deactivate_and_take_arrived(&self) -> DeactivateOutcome {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active = false;
        st.turn_cancel = None;
        let draining = st.drain_after_turn || st.closed;
        if draining {
            st.closed = true;
        }
        let mut arrived = Vec::new();
        if let Some(msg) = st.pending_interrupt.take() {
            arrived.push(msg);
        }
        arrived.extend(st.next_turn.drain(..));
        DeactivateOutcome { draining, arrived }
    }

    /// Force-deactivate on cancellation, error, or drop, returning any unrun messages.
    pub(crate) fn force_deactivate(&self) -> Vec<QueuedHarnessMessage> {
        self.deactivate_and_take_arrived().arrived
    }

    /// Permanently close this entry so no new turns or messages can be admitted,
    /// cancelling any active turn token and draining queued messages.
    pub(crate) fn close(&self) -> Vec<QueuedHarnessMessage> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = true;
        st.active = false;
        if let Some(tok) = st.turn_cancel.take() {
            tok.cancel();
        }
        let mut drained = Vec::new();
        if let Some(msg) = st.pending_interrupt.take() {
            drained.push(msg);
        }
        drained.extend(st.next_turn.drain(..));
        drained
    }
}

/// An idle external harness handle paired with its agent ID for shutdown draining.
pub(crate) type IdleHarnessEntry = (String, Arc<dyn ExternalHarnessHandle>);

/// Encapsulated per-session registry of live external harness handles.
#[derive(Default)]
pub(crate) struct ExternalHarnessRegistry {
    entries: std::sync::Mutex<std::collections::HashMap<String, Arc<ExternalHarnessEntry>>>,
    relay_used: std::sync::atomic::AtomicBool,
    auxiliary_notices: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

impl ExternalHarnessRegistry {
    pub(crate) fn mark_relay_used(&self) {
        self.relay_used
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn is_relay_used(&self) -> bool {
        self.relay_used.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn clear_relay_used(&self) {
        self.relay_used
            .store(false, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn mark_auxiliary_notice(&self, key: &str) -> bool {
        self.auxiliary_notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_owned())
    }

    pub(crate) fn register_active(
        &self,
        id: String,
        handle: Arc<dyn ExternalHarnessHandle>,
        not_gated_dedup: Arc<std::sync::Mutex<NotGatedDedup>>,
    ) -> Arc<ExternalHarnessEntry> {
        let entry = Arc::new(ExternalHarnessEntry {
            handle,
            state: std::sync::Mutex::new(TurnQueueState {
                active: true,
                closed: false,
                drain_after_turn: false,
                live_steer_disabled: false,
                turn_cancel: None,
                turn_heartbeat_epoch: None,
                pending_interrupt: None,
                next_turn: std::collections::VecDeque::new(),
            }),
            not_gated_dedup,
        });
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, Arc::clone(&entry));
        entry
    }

    #[allow(dead_code)]
    pub(crate) fn register(
        &self,
        id: String,
        handle: Arc<dyn ExternalHarnessHandle>,
        not_gated_dedup: Arc<std::sync::Mutex<NotGatedDedup>>,
    ) -> Arc<ExternalHarnessEntry> {
        let entry = Arc::new(ExternalHarnessEntry::new(handle, not_gated_dedup));
        self.entries.lock().unwrap().insert(id, Arc::clone(&entry));
        entry
    }

    pub(crate) fn get(&self, id: &str) -> Option<Arc<dyn ExternalHarnessHandle>> {
        self.entries.lock().unwrap().get(id).map(|e| e.handle())
    }

    pub(crate) fn get_entry(&self, id: &str) -> Option<Arc<ExternalHarnessEntry>> {
        self.entries.lock().unwrap().get(id).cloned()
    }

    pub(crate) fn take(&self, id: &str) -> Option<Arc<dyn ExternalHarnessHandle>> {
        self.entries.lock().unwrap().remove(id).map(|e| {
            let _ = e.close();
            e.handle()
        })
    }

    /// Atomically remove `id` ONLY if the slot still holds `expected` (`Arc::ptr_eq`),
    /// preventing a stale mismatch/disable drain from removing a concurrently
    /// registered newer handle.
    pub(crate) fn take_if_entry(
        &self,
        id: &str,
        expected: &Arc<ExternalHarnessEntry>,
    ) -> Option<Arc<dyn ExternalHarnessHandle>> {
        let mut map = self.entries.lock().unwrap();
        if !map.get(id).is_some_and(|e| Arc::ptr_eq(e, expected)) {
            return None;
        }
        map.remove(id).map(|e| {
            let _ = e.close();
            e.handle()
        })
    }

    pub(crate) fn has_any(&self) -> bool {
        !self.entries.lock().unwrap().is_empty()
    }

    /// Count active or live children per harness name, plus draining agent IDs.
    pub(crate) fn live_summary(
        &self,
    ) -> (BTreeMap<String, usize>, std::collections::BTreeSet<String>) {
        let map = self.entries.lock().unwrap();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut draining = std::collections::BTreeSet::new();
        for (agent_id, entry) in map.iter() {
            *counts
                .entry(entry.handle().harness_name().to_owned())
                .or_insert(0) += 1;
            if entry.is_draining() {
                draining.insert(agent_id.clone());
            }
        }
        (counts, draining)
    }

    pub(crate) fn is_agent_draining(&self, agent_id: &str) -> bool {
        self.entries
            .lock()
            .unwrap()
            .get(agent_id)
            .is_some_and(|e| e.is_draining())
    }

    /// Mark all live children for `harness_filter` (`None` = all harnesses) to
    /// drain after their current turn; idle children are removed immediately so
    /// the caller can shut them down asynchronously.
    /// Returns `(idle_entries_to_shutdown, draining_agent_ids, fallback_agent_ids)`.
    pub(crate) fn mark_draining(
        &self,
        harness_filter: Option<&str>,
    ) -> (Vec<IdleHarnessEntry>, Vec<String>, Vec<String>) {
        let filter_norm = harness_filter.map(|s| s.trim().to_ascii_lowercase());
        let mut map = self.entries.lock().unwrap();
        let mut idle_ids = Vec::new();
        let mut draining_ids = Vec::new();
        let mut fallback_ids = Vec::new();

        for (agent_id, entry) in map.iter() {
            if let Some(ref target) = filter_norm
                && !entry.handle().harness_name().eq_ignore_ascii_case(target)
            {
                continue;
            }
            let (is_active, dropped) = entry.mark_drain_after_turn();
            if dropped.iter().any(|m| m.source_queue_item_id.is_some()) {
                fallback_ids.push(agent_id.clone());
            }
            if is_active {
                draining_ids.push(agent_id.clone());
            } else {
                idle_ids.push(agent_id.clone());
            }
        }

        let mut idle_entries = Vec::with_capacity(idle_ids.len());
        for id in idle_ids {
            if let Some(entry) = map.remove(&id) {
                idle_entries.push((id, entry.handle()));
            }
        }
        (idle_entries, draining_ids, fallback_ids)
    }

    pub(crate) fn cancel_all(&self) {
        let entries: Vec<_> = self.entries.lock().unwrap().values().cloned().collect();
        for entry in &entries {
            entry.cancel_active_turn();
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            for entry in entries {
                let handle = entry.handle();
                rt.spawn(async move {
                    handle.cancel_turn().await;
                });
            }
        }
    }

    /// Synchronously cancel active turn tokens for all non-root external
    /// harness children and send each one `cancel_turn()`.
    pub(crate) fn cancel_all_children(&self) {
        let entries: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| id.as_str() != "root")
            .map(|(_, e)| Arc::clone(e))
            .collect();
        for entry in &entries {
            entry.cancel_active_turn();
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            for entry in entries {
                let handle = entry.handle();
                rt.spawn(async move {
                    handle.cancel_turn().await;
                });
            }
        }
    }

    pub(crate) async fn shutdown_all(&self) {
        let handles: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .drain()
            .map(|(_, e)| {
                let _ = e.close();
                e.handle()
            })
            .collect();
        for handle in handles {
            handle.shutdown().await;
        }
    }
}
