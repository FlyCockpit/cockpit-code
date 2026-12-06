//! Dependency-free integration boundary between `code-engine` and an external
//! harness runtime implementation (provided by `code-harness`).
//!
//! Keeping this module a pure leaf (importing only `code_config` and std/serde/
//! tokio primitives) avoids crate and module cycles while letting `code-engine`
//! drive external harnesses as first-class children in the agent tree.

use async_trait::async_trait;
use code_config::{ConfigStore, HarnessKind};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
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
    pub harness: HarnessKind,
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
    },
    NotGated {
        tool_call_id: String,
        title: String,
        kind: String,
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

/// Outcome of one completed external harness turn.
#[derive(Clone, Debug)]
pub struct ExternalHarnessTurnResult {
    pub stop_reason: String,
    pub text: String,
    /// `(tool_call_id, title, kind)` of actions observed without a permission request.
    pub not_gated: Vec<(String, String, String)>,
}

/// Outcome of steering an external harness child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalHarnessSteerResult {
    InjectedMidTurn,
    QueuedForEndOfTurn,
    Idle,
}

/// Parameters required to start one external harness child session.
#[derive(Clone)]
pub struct ExternalHarnessLaunchParams {
    pub kind: HarnessKind,
    pub session_id: String,
    pub agent_id: String,
    pub cwd: PathBuf,
    pub depth: usize,
    pub max_depth: Option<usize>,
    pub allow_user_queue: bool,
    pub config: ConfigStore,
    pub shared_mcp_servers: Vec<String>,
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
}

/// Live handle to one spawned external harness child process/session.
#[async_trait]
pub trait ExternalHarnessHandle: Send + Sync {
    fn kind(&self) -> HarnessKind;

    async fn prompt(
        &self,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<ExternalHarnessTurnResult, String>;

    async fn steer(&self, text: &str) -> Result<ExternalHarnessSteerResult, String>;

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

/// Factory/manager injected into a `code_engine::Session` so it can spawn and
/// clean up external harness children without creating a crate cycle.
#[async_trait]
pub trait ExternalHarnessHost: Send + Sync {
    async fn spawn_harness(
        &self,
        params: ExternalHarnessLaunchParams,
        callbacks: Arc<dyn ExternalHarnessCallbacks>,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn ExternalHarnessHandle>, String>;

    async fn shutdown_session(&self, session_id: &str);
}

/// Queued next-turn message for an external harness child.
pub(crate) struct QueuedHarnessMessage {
    pub(crate) text: String,
    pub(crate) source_queue_item_id: Option<String>,
}

struct TurnQueueState {
    active: bool,
    closed: bool,
    turn_cancel: Option<CancellationToken>,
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
                turn_cancel: None,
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

    /// Atomically claim turn ownership if the harness is idle and open.
    pub(crate) fn try_begin_turn(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.active || st.closed {
            return false;
        }
        st.active = true;
        true
    }

    pub(crate) fn is_active(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active && !st.closed
    }

    /// Atomically claim turn ownership for `batch` if idle, enqueue `batch` to
    /// the active runner if active, or refuse if closed — under a single lock.
    pub(crate) fn try_begin_or_enqueue_batch(
        &self,
        mut batch: Vec<QueuedHarnessMessage>,
    ) -> BatchAdmission {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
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

    /// Bind or clear the cancellation token for the single currently executing
    /// `handle.prompt(...)` call. If an interrupt or close arrived before binding,
    /// cancels the token immediately so no interrupt signal is missed.
    pub(crate) fn set_active_turn_cancel(&self, cancel: Option<CancellationToken>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref tok) = cancel
            && (st.closed || st.pending_interrupt.is_some())
        {
            tok.cancel();
        }
        st.turn_cancel = cancel;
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
        if st.closed {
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
        if st.active && !st.closed {
            st.next_turn.push_back(msg);
            Ok(())
        } else {
            Err(msg)
        }
    }

    /// Re-enqueue an unacknowledged message while the runner is active.
    pub(crate) fn requeue_while_active(&self, msg: QueuedHarnessMessage) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.active && !st.closed {
            st.next_turn.push_back(msg);
        }
    }

    /// Pop the next message (`(msg, is_interrupt)`) while keeping `active = true`.
    pub(crate) fn take_next_while_running(&self) -> Option<(QueuedHarnessMessage, bool)> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return None;
        }
        if let Some(msg) = st.pending_interrupt.take() {
            return Some((msg, true));
        }
        st.next_turn.pop_front().map(|msg| (msg, false))
    }

    /// Atomically clear `active = false` after the owning run has published its
    /// terminal result, returning any messages that arrived during finalization.
    pub(crate) fn deactivate_and_take_arrived(&self) -> Vec<QueuedHarnessMessage> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active = false;
        st.turn_cancel = None;
        let mut arrived = Vec::new();
        if let Some(msg) = st.pending_interrupt.take() {
            arrived.push(msg);
        }
        arrived.extend(st.next_turn.drain(..));
        arrived
    }

    /// Force-deactivate on cancellation, error, or drop, returning any unrun messages.
    pub(crate) fn force_deactivate(&self) -> Vec<QueuedHarnessMessage> {
        self.deactivate_and_take_arrived()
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

/// Encapsulated per-session registry of live external harness handles.
#[derive(Default)]
pub(crate) struct ExternalHarnessRegistry {
    entries: std::sync::Mutex<std::collections::HashMap<String, Arc<ExternalHarnessEntry>>>,
    relay_used: std::sync::atomic::AtomicBool,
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

    pub(crate) fn has_any(&self) -> bool {
        !self.entries.lock().unwrap().is_empty()
    }

    pub(crate) fn cancel_all(&self) {
        let handles: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .values()
            .map(|e| e.handle())
            .collect();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            for handle in handles {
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
