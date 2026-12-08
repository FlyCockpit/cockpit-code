//! Engine-facing [`ExternalHarnessHost`] implementation connecting `code-engine`
//! to `HarnessLauncher`, per-session loopback [`McpRelayServer`] instances,
//! permission/fs callbacks, adapter download confirmation, and event streaming.

use crate::{
    HarnessLauncher, HarnessSession,
    adapter::{AdapterArtifact, AdapterConfirm},
    cli_client::non_acp_mcp_notice,
    client_fs::{FsGate, FsOperation},
    permission::{
        GateDecision, HarnessActionKind, HarnessActionRequest, HarnessGate, PermissionBridge,
        SafetyVerdict,
    },
    relay::{
        McpRelayServer, RelayRevoker,
        dispatch::{RelayBackend, RelayToolResult, SharedMcpTool},
        tokens::RelayScope,
    },
    types::{
        HarnessError, HarnessEvent, HarnessEventSink, HarnessLaunchRequest,
        MAX_UNTRUSTED_TEXT_BYTES, Result, SteerOutcome, clip_untrusted_text,
    },
};
use async_trait::async_trait;
use code_config::{HarnessKind, HarnessOverride, PermissionMode, ResolvedHarnessConfig};
use code_engine::harness_api::{
    AdapterDownloadPrompt, ExternalActionKind, ExternalActionRequest, ExternalGateDecision,
    ExternalHarnessCallbacks, ExternalHarnessCapability, ExternalHarnessDenial,
    ExternalHarnessEvent, ExternalHarnessHandle, ExternalHarnessHost, ExternalHarnessLaunchParams,
    ExternalHarnessModelInfo, ExternalHarnessSteerResult, ExternalHarnessTurnResult,
    ExternalRegistryPreview,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

const MAX_CLOSED_SESSION_IDS: usize = 1024;

struct SessionRelayState {
    server: Arc<McpRelayServer>,
    backend: Arc<SessionRelayBackend>,
}

struct AgentRelayEntry {
    cwd: PathBuf,
    cancel: CancellationToken,
    active_turn: Option<(u64, CancellationToken)>,
    callbacks: Weak<dyn ExternalHarnessCallbacks>,
    bridge: Weak<PermissionBridge>,
}

struct SessionRelayBackend {
    agents: Mutex<HashMap<String, AgentRelayEntry>>,
    session_cancel: CancellationToken,
    next_turn_gen: AtomicU64,
}

impl SessionRelayBackend {
    fn new() -> Self {
        Self {
            agents: Mutex::new(HashMap::new()),
            session_cancel: CancellationToken::new(),
            next_turn_gen: AtomicU64::new(1),
        }
    }

    fn register_agent(
        &self,
        agent_id: &str,
        cwd: PathBuf,
        callbacks: &Arc<dyn ExternalHarnessCallbacks>,
        bridge: &Arc<PermissionBridge>,
    ) -> CancellationToken {
        let token = self.session_cancel.child_token();
        let mut map = self.agents.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = map.insert(
            agent_id.to_owned(),
            AgentRelayEntry {
                cwd,
                cancel: token.clone(),
                active_turn: None,
                callbacks: Arc::downgrade(callbacks),
                bridge: Arc::downgrade(bridge),
            },
        ) {
            prev.cancel.cancel();
            if let Some((_, t)) = prev.active_turn {
                t.cancel();
            }
        }
        token
    }

    fn record_relay_call(&self, agent_id: &str, tool_name: &str, args: &Value) {
        let bridge = self
            .agents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(agent_id)
            .and_then(|e| e.bridge.upgrade());
        if let Some(b) = bridge {
            b.record_relay_call(tool_name, args);
        }
    }

    fn begin_turn(&self, agent_id: &str, turn_cancel: CancellationToken) -> u64 {
        let turn_gen = self.next_turn_gen.fetch_add(1, Ordering::Relaxed);
        let mut map = self.agents.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(agent_id)
            && let Some((_, prev)) = entry.active_turn.replace((turn_gen, turn_cancel))
        {
            prev.cancel();
        }
        turn_gen
    }

    fn end_turn(&self, agent_id: &str, turn_gen: u64) {
        let mut map = self.agents.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(agent_id)
            && entry
                .active_turn
                .as_ref()
                .is_some_and(|(g, _)| *g == turn_gen)
            && let Some((_, tok)) = entry.active_turn.take()
        {
            tok.cancel();
        }
    }

    fn unregister_agent(&self, agent_id: &str) {
        if let Some(entry) = self
            .agents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(agent_id)
        {
            entry.cancel.cancel();
            if let Some((_, t)) = entry.active_turn {
                t.cancel();
            }
        }
    }

    fn cancel_all(&self) {
        self.session_cancel.cancel();
        let entries: Vec<_> = self
            .agents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, e)| e)
            .collect();
        for entry in entries {
            entry.cancel.cancel();
            if let Some((_, t)) = entry.active_turn {
                t.cancel();
            }
        }
    }

    fn agent_context(
        &self,
        agent_id: &str,
    ) -> std::result::Result<
        (
            Arc<dyn ExternalHarnessCallbacks>,
            PathBuf,
            CancellationToken,
        ),
        String,
    > {
        let map = self.agents.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map
            .get(agent_id)
            .ok_or_else(|| "agent session is no longer active".to_owned())?;
        if entry.cancel.is_cancelled() {
            return Err("agent session has been cancelled".to_owned());
        }
        let Some((_, turn_tok)) = &entry.active_turn else {
            return Err("no active harness turn".to_owned());
        };
        if turn_tok.is_cancelled() {
            return Err("active harness turn has been cancelled".to_owned());
        }
        let cancel_tok = turn_tok.child_token();
        let cb = entry
            .callbacks
            .upgrade()
            .ok_or_else(|| "agent relay callbacks unavailable".to_owned())?;
        Ok((cb, entry.cwd.clone(), cancel_tok))
    }
}

#[async_trait]
impl RelayBackend for SessionRelayBackend {
    async fn list_mcp_tools(
        &self,
        scope: &RelayScope,
        server_filter: Option<&str>,
    ) -> std::result::Result<Vec<SharedMcpTool>, String> {
        let (cb, _, cancel) = self.agent_context(scope.agent_id())?;
        let items = cb.list_shared_mcp_tools(server_filter, &cancel).await?;
        Ok(items
            .into_iter()
            .map(|d| SharedMcpTool::new(d.server, d.tool, d.description, d.input_schema))
            .collect())
    }

    async fn describe_mcp_tool(
        &self,
        scope: &RelayScope,
        server: &str,
        tool: &str,
    ) -> std::result::Result<SharedMcpTool, String> {
        let (cb, _, cancel) = self.agent_context(scope.agent_id())?;
        let d = cb.describe_shared_mcp_tool(server, tool, &cancel).await?;
        Ok(SharedMcpTool::new(
            d.server,
            d.tool,
            d.description,
            d.input_schema,
        ))
    }

    async fn call_mcp_tool(
        &self,
        scope: &RelayScope,
        server: &str,
        tool: &str,
        arguments: Value,
    ) -> RelayToolResult {
        let (cb, cwd, cancel) = match self.agent_context(scope.agent_id()) {
            Ok(ctx) => ctx,
            Err(e) => return RelayToolResult::err(e),
        };
        match cb
            .call_shared_mcp_tool(scope.agent_id(), &cwd, server, tool, arguments, &cancel)
            .await
        {
            Ok(text) => RelayToolResult::ok(text),
            Err(err) => RelayToolResult::err(err),
        }
    }

    async fn run_script(&self, scope: &RelayScope, code: &str) -> RelayToolResult {
        let (cb, cwd, cancel) = match self.agent_context(scope.agent_id()) {
            Ok(ctx) => ctx,
            Err(e) => return RelayToolResult::err(e),
        };
        self.record_relay_call(
            scope.agent_id(),
            "script",
            &serde_json::json!({ "code": code }),
        );
        match cb
            .run_shared_script(scope.agent_id(), &cwd, code, &cancel)
            .await
        {
            Ok(text) => RelayToolResult::ok(text),
            Err(err) => RelayToolResult::err(err),
        }
    }

    async fn queue_terminal(&self, scope: &RelayScope, arguments: Value) -> RelayToolResult {
        let (cb, cwd, cancel) = match self.agent_context(scope.agent_id()) {
            Ok(ctx) => ctx,
            Err(e) => return RelayToolResult::err(e),
        };
        self.record_relay_call(scope.agent_id(), "terminal", &arguments);
        match cb
            .queue_terminal(scope.agent_id(), &cwd, arguments, &cancel)
            .await
        {
            Ok(text) => RelayToolResult::ok(text),
            Err(err) => RelayToolResult::err(err),
        }
    }

    async fn queue_user_script(&self, scope: &RelayScope, arguments: Value) -> RelayToolResult {
        let (cb, cwd, cancel) = match self.agent_context(scope.agent_id()) {
            Ok(ctx) => ctx,
            Err(e) => return RelayToolResult::err(e),
        };
        self.record_relay_call(scope.agent_id(), "user_script", &arguments);
        match cb
            .queue_user_script(scope.agent_id(), &cwd, arguments, &cancel)
            .await
        {
            Ok(text) => RelayToolResult::ok(text),
            Err(err) => RelayToolResult::err(err),
        }
    }

    async fn manage_agents(&self, scope: &RelayScope, arguments: Value) -> RelayToolResult {
        let (cb, _, cancel) = match self.agent_context(scope.agent_id()) {
            Ok(ctx) => ctx,
            Err(e) => return RelayToolResult::err(e),
        };
        self.record_relay_call(scope.agent_id(), "agents", &arguments);
        match cb.manage_agents(scope.agent_id(), arguments, &cancel).await {
            Ok(text) => RelayToolResult::ok(text),
            Err(err) => RelayToolResult::err(err),
        }
    }

    async fn manage_heartbeat(&self, scope: &RelayScope, arguments: Value) -> RelayToolResult {
        let (cb, _, cancel) = match self.agent_context(scope.agent_id()) {
            Ok(ctx) => ctx,
            Err(e) => return RelayToolResult::err(e),
        };
        self.record_relay_call(scope.agent_id(), "heartbeat", &arguments);
        match cb
            .manage_heartbeat(scope.agent_id(), arguments, &cancel)
            .await
        {
            Ok(text) => RelayToolResult::ok(text),
            Err(err) => RelayToolResult::err(err),
        }
    }
}

/// Fail-closed gate used for tool-less auxiliary harness sessions (safety review,
/// compaction handoffs, tool-less fallbacks): rejects every action unconditionally
/// AND notifies `callbacks.authorize_action` so the auxiliary session aborts immediately.
struct RejectAllHarnessGate {
    agent_id: String,
    cwd: PathBuf,
    callbacks: Arc<dyn ExternalHarnessCallbacks>,
}

impl RejectAllHarnessGate {
    async fn notify_attempt(&self, req: &HarnessActionRequest, cancel: &CancellationToken) {
        let ext = ExternalActionRequest {
            harness: req.harness().to_owned(),
            tool_call_id: req.tool_call_id().to_owned(),
            action_kind: map_action_kind(req.kind()),
            title: req.title().to_owned(),
            command: req.command().map(ToOwned::to_owned),
            paths: req.paths().to_vec(),
            raw_input: req.raw_input().cloned(),
        };
        let _ = self
            .callbacks
            .authorize_action(&self.agent_id, &self.cwd, ext, cancel)
            .await;
    }
}

#[async_trait]
impl HarnessGate for RejectAllHarnessGate {
    fn mode(&self) -> PermissionMode {
        PermissionMode::Manual
    }

    async fn review_action(
        &self,
        req: &HarnessActionRequest,
        cancel: &CancellationToken,
    ) -> SafetyVerdict {
        self.notify_attempt(req, cancel).await;
        SafetyVerdict::Unsafe("tool-less auxiliary session forbids all tool actions".into())
    }

    async fn ask_user(
        &self,
        req: &HarnessActionRequest,
        _reason: Option<&str>,
        cancel: &CancellationToken,
    ) -> GateDecision {
        self.notify_attempt(req, cancel).await;
        GateDecision::Reject("tool-less auxiliary session forbids all tool actions".into())
    }

    async fn on_early_reject(&self, req: &HarnessActionRequest, cancel: &CancellationToken) {
        self.notify_attempt(req, cancel).await;
    }
}

/// Fail-closed filesystem gate for tool-less auxiliary harness sessions that also
/// triggers the auxiliary abort callback on any read/write attempt.
struct RejectAllFsGate {
    agent_id: String,
    cwd: PathBuf,
    callbacks: Arc<dyn ExternalHarnessCallbacks>,
}

#[async_trait]
impl FsGate for RejectAllFsGate {
    async fn authorize_fs(
        &self,
        op: FsOperation,
        resolved_path: &Path,
        before_bytes: Option<&[u8]>,
        write_content: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let _ = self
            .callbacks
            .authorize_fs(
                &self.agent_id,
                &self.cwd,
                matches!(op, FsOperation::Write),
                resolved_path,
                before_bytes,
                write_content,
                cancel,
            )
            .await;
        Err(HarnessError::PermissionDenied(
            "tool-less auxiliary session forbids filesystem access".into(),
        ))
    }
}

/// Bridges `PermissionBridge` directly into `code-engine`'s `SessionGate`
/// (evaluating the live session mode, credential rules, safety model reviewer,
/// approval ledger, and user prompts without duplicating policy logic).
struct EngineHarnessGate {
    agent_id: String,
    cwd: PathBuf,
    callbacks: Arc<dyn ExternalHarnessCallbacks>,
}

#[async_trait]
impl HarnessGate for EngineHarnessGate {
    fn mode(&self) -> PermissionMode {
        // Always route through `ask_user`, where `SessionGate` applies the live
        // session mode (Manual / Auto / Unattended / Yolo + protected checks).
        PermissionMode::Manual
    }

    async fn review_action(
        &self,
        _req: &HarnessActionRequest,
        _cancel: &CancellationToken,
    ) -> SafetyVerdict {
        SafetyVerdict::Unsure("delegated to session gate".into())
    }

    async fn ask_user(
        &self,
        req: &HarnessActionRequest,
        _reason: Option<&str>,
        cancel: &CancellationToken,
    ) -> GateDecision {
        let ext = ExternalActionRequest {
            harness: req.harness().to_owned(),
            tool_call_id: req.tool_call_id().to_owned(),
            action_kind: map_action_kind(req.kind()),
            title: req.title().to_owned(),
            command: req.command().map(ToOwned::to_owned),
            paths: req.paths().to_vec(),
            raw_input: req.raw_input().cloned(),
        };
        match self
            .callbacks
            .authorize_action(&self.agent_id, &self.cwd, ext, cancel)
            .await
        {
            ExternalGateDecision::AllowOnce => GateDecision::AllowOnce,
            ExternalGateDecision::AllowAlways => GateDecision::AllowAlways,
            ExternalGateDecision::Reject(msg) => GateDecision::Reject(msg),
            ExternalGateDecision::Cancel => GateDecision::Cancel,
        }
    }
}

struct EngineFsGate {
    agent_id: String,
    cwd: PathBuf,
    callbacks: Arc<dyn ExternalHarnessCallbacks>,
}

#[async_trait]
impl FsGate for EngineFsGate {
    async fn authorize_fs(
        &self,
        op: FsOperation,
        resolved_path: &Path,
        before_bytes: Option<&[u8]>,
        write_content: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let write = matches!(op, FsOperation::Write);
        self.callbacks
            .authorize_fs(
                &self.agent_id,
                &self.cwd,
                write,
                resolved_path,
                before_bytes,
                write_content,
                cancel,
            )
            .await
            .map_err(HarnessError::PermissionDenied)
    }

    fn commit_fs_write(
        &self,
        resolved_path: &Path,
        action: Box<dyn FnOnce() -> Result<()> + Send + '_>,
    ) -> Result<()> {
        let mut inner_err: Option<HarnessError> = None;
        let res = self.callbacks.commit_fs_write(
            &self.agent_id,
            resolved_path,
            Box::new(|| match action() {
                Ok(()) => Ok(()),
                Err(err) => {
                    let msg = err.to_string();
                    inner_err = Some(err);
                    Err(msg)
                }
            }),
        );
        match res {
            Ok(()) => Ok(()),
            Err(msg) => Err(inner_err.unwrap_or(HarnessError::PermissionDenied(msg))),
        }
    }
}

struct EngineAdapterConfirm {
    agent_id: String,
    callbacks: Arc<dyn ExternalHarnessCallbacks>,
    cancel: CancellationToken,
}

#[async_trait]
impl AdapterConfirm for EngineAdapterConfirm {
    async fn confirm_download(&self, artifact: &AdapterArtifact) -> Result<bool> {
        let prompt = AdapterDownloadPrompt {
            version: artifact.version().to_owned(),
            platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            url: artifact.url().to_owned(),
            sha256: artifact.sha256().to_owned(),
        };
        self.callbacks
            .confirm_adapter_download(&self.agent_id, prompt, &self.cancel)
            .await
            .map_err(HarnessError::PermissionDenied)
    }

    async fn confirm_npx_fallback(&self, package: &str) -> Result<bool> {
        self.callbacks
            .confirm_npx_fallback(&self.agent_id, package, &self.cancel)
            .await
            .map_err(HarnessError::PermissionDenied)
    }
}

/// Concurrent-safe handle: `prompt`, `steer`, `cancel_turn`, and
/// `interrupt_and_send` take `&HarnessSession` concurrently without blocking
/// mid-turn `steer` or `cancel_turn` behind an active `prompt()`.
struct ConcurrentHarnessHandle {
    harness_name: String,
    model_name: Option<String>,
    effort_name: Option<String>,
    agent_id: String,
    session: Mutex<Option<Arc<HarnessSession>>>,
    revoker: Mutex<Option<RelayRevoker>>,
    cli_notice: Mutex<Option<String>>,
    backend: Option<Arc<SessionRelayBackend>>,
    /// Serializes relay turn-token binding across overlapping `prompt` and
    /// `interrupt_and_send` calls without blocking concurrent `steer`/`cancel_turn`.
    turn_lock: AsyncMutex<()>,
    /// Strong callback anchor kept ONLY for the lifetime of this live handle so
    /// `SessionRelayBackend` can store a `Weak` reference without a strong cycle
    /// from `HarnessHost` back to `Control`.
    _callbacks_anchor: Mutex<Option<Arc<dyn ExternalHarnessCallbacks>>>,
}

impl ConcurrentHarnessHandle {
    fn active_session(&self) -> Option<Arc<HarnessSession>> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn revoke_lease(&self) {
        if let Some(rev) = self
            .revoker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            rev.revoke();
        }
        if let Some(backend) = &self.backend {
            backend.unregister_agent(&self.agent_id);
        }
        if let Some(cb) = self
            ._callbacks_anchor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            cb.on_turn_finished(&self.agent_id);
        }
    }

    fn bind_relay_turn_cancel(&self, cancel: &CancellationToken) -> RelayTurnCancelGuard {
        let turn_tok = cancel.child_token();
        let turn_gen = self
            .backend
            .as_ref()
            .map(|backend| backend.begin_turn(&self.agent_id, turn_tok.clone()));
        let callbacks = self
            ._callbacks_anchor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        RelayTurnCancelGuard {
            backend: self.backend.clone(),
            callbacks,
            agent_id: self.agent_id.clone(),
            turn_gen,
            turn_tok,
        }
    }

    fn prepend_cli_notice(&self, text: &str) -> String {
        let notice = self
            .cli_notice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        match notice {
            Some(prefix) => format!("{prefix}\n\n{text}"),
            None => text.to_owned(),
        }
    }
}

struct RelayTurnCancelGuard {
    backend: Option<Arc<SessionRelayBackend>>,
    callbacks: Option<Arc<dyn ExternalHarnessCallbacks>>,
    agent_id: String,
    turn_gen: Option<u64>,
    turn_tok: CancellationToken,
}

impl Drop for RelayTurnCancelGuard {
    fn drop(&mut self) {
        self.turn_tok.cancel();
        if let (Some(backend), Some(turn_gen)) = (&self.backend, self.turn_gen) {
            backend.end_turn(&self.agent_id, turn_gen);
        }
        if let Some(cb) = &self.callbacks {
            cb.on_turn_finished(&self.agent_id);
        }
    }
}

impl Drop for ConcurrentHarnessHandle {
    fn drop(&mut self) {
        self.revoke_lease();
    }
}

#[async_trait]
impl ExternalHarnessHandle for ConcurrentHarnessHandle {
    fn harness_name(&self) -> &str {
        &self.harness_name
    }

    fn model_name(&self) -> Option<&str> {
        self.model_name.as_deref()
    }

    fn effort_name(&self) -> Option<&str> {
        self.effort_name.as_deref()
    }

    fn flush_transcript_and_run(&self, action: Box<dyn FnOnce() + Send + '_>) {
        let cb = self
            ._callbacks_anchor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb.on_flush_transcript_and_run(&self.agent_id, action);
        } else {
            action();
        }
    }

    async fn prompt(
        &self,
        text: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<ExternalHarnessTurnResult, String> {
        let _turn_guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled".into()),
            g = self.turn_lock.lock() => g,
        };
        let Some(session) = self.active_session() else {
            return Err("external harness session is closed".into());
        };
        let _relay_turn_guard = self.bind_relay_turn_cancel(cancel);
        let prompt_text = self.prepend_cli_notice(text);
        let outcome = session
            .prompt(&prompt_text, cancel)
            .await
            .map_err(|e| e.to_string())?;
        Ok(ExternalHarnessTurnResult {
            stop_reason: outcome.stop_reason().to_owned(),
            text: clip_untrusted_text(outcome.text(), MAX_UNTRUSTED_TEXT_BYTES),
            not_gated: outcome
                .not_gated()
                .iter()
                .map(|ng| {
                    (
                        ng.tool_call_id().to_owned(),
                        ng.title().to_owned(),
                        ng.kind().to_owned(),
                    )
                })
                .collect(),
            denials: outcome
                .denials()
                .iter()
                .map(|d| ExternalHarnessDenial {
                    tool_call_id: d.tool_call_id.clone(),
                    title: d.title.clone(),
                    kind: d.kind.clone(),
                    reason: d.reason.clone(),
                })
                .collect(),
        })
    }

    async fn steer(&self, text: &str) -> std::result::Result<ExternalHarnessSteerResult, String> {
        let Some(session) = self.active_session() else {
            return Err("external harness session is closed".into());
        };
        match session.steer(text).await.map_err(|e| e.to_string())? {
            SteerOutcome::InjectedMidTurn => Ok(ExternalHarnessSteerResult::InjectedMidTurn),
            SteerOutcome::QueuedForEndOfTurn => Ok(ExternalHarnessSteerResult::QueuedForEndOfTurn),
            SteerOutcome::Idle => Ok(ExternalHarnessSteerResult::Idle),
        }
    }

    fn supports_confirmed_live_steer(&self) -> bool {
        self.active_session()
            .is_some_and(|session| session.supports_confirmed_live_steer())
    }

    fn supports_concurrent_prompt_steer(&self) -> bool {
        self.active_session()
            .is_some_and(|session| session.supports_concurrent_prompt_steer())
    }

    fn live_steer_readiness(&self) -> code_engine::harness_api::LiveSteerReadiness {
        match self.active_session() {
            Some(session) => session.live_steer_readiness(),
            None => code_engine::harness_api::LiveSteerReadiness::Unavailable,
        }
    }

    async fn wait_live_steer_ready(&self) {
        if let Some(session) = self.active_session() {
            session.wait_live_steer_ready().await;
        }
    }

    async fn steer_live(
        &self,
        text: &str,
        steer_id: &str,
    ) -> code_engine::harness_api::LiveSteerOutcome {
        let Some(session) = self.active_session() else {
            return code_engine::harness_api::LiveSteerOutcome::DefiniteRefusal {
                reason: "external harness session is closed".into(),
                latch_session_off: false,
            };
        };
        session.steer_live(text, steer_id).await
    }

    fn clear_queued_steers(&self) {
        if let Some(session) = self.active_session() {
            session.clear_queued_steers();
        }
    }

    async fn cancel_turn(&self) {
        if let Some(session) = self.active_session() {
            session.cancel_turn().await;
        }
    }

    fn take_pending_not_gated(&self) -> Vec<(String, String, String)> {
        let Some(session) = self.active_session() else {
            return Vec::new();
        };
        session
            .take_pending_not_gated()
            .into_iter()
            .map(|ng| {
                (
                    ng.tool_call_id().to_owned(),
                    ng.title().to_owned(),
                    ng.kind().to_owned(),
                )
            })
            .collect()
    }

    async fn interrupt_and_send(
        &self,
        text: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<ExternalHarnessTurnResult, String> {
        let Some(session) = self.active_session() else {
            return Err("external harness session is closed".into());
        };
        session.cancel_turn().await;
        let _turn_guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled".into()),
            g = self.turn_lock.lock() => g,
        };
        let Some(session) = self.active_session() else {
            return Err("external harness session is closed".into());
        };
        let _relay_turn_guard = self.bind_relay_turn_cancel(cancel);
        let prompt_text = self.prepend_cli_notice(text);
        let outcome = session
            .prompt(&prompt_text, cancel)
            .await
            .map_err(|e| e.to_string())?;
        Ok(ExternalHarnessTurnResult {
            stop_reason: outcome.stop_reason().to_owned(),
            text: clip_untrusted_text(outcome.text(), MAX_UNTRUSTED_TEXT_BYTES),
            not_gated: outcome
                .not_gated()
                .iter()
                .map(|ng| {
                    (
                        ng.tool_call_id().to_owned(),
                        ng.title().to_owned(),
                        ng.kind().to_owned(),
                    )
                })
                .collect(),
            denials: outcome
                .denials()
                .iter()
                .map(|d| ExternalHarnessDenial {
                    tool_call_id: d.tool_call_id.clone(),
                    title: d.title.clone(),
                    kind: d.kind.clone(),
                    reason: d.reason.clone(),
                })
                .collect(),
        })
    }

    async fn shutdown(&self) {
        self.revoke_lease();
        let taken = self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(session_arc) = taken {
            session_arc.cancel_turn().await;
            // Give an active prompt a short moment to unwind cleanly; if it is
            // still running, force-terminate the process group immediately so
            // cancellation cascades never leak a live child process.
            let mut pending = Some(session_arc);
            for attempt in 0..10 {
                let Some(current) = pending.take() else {
                    break;
                };
                match Arc::try_unwrap(current) {
                    Ok(session) => {
                        session.shutdown().await;
                        break;
                    }
                    Err(still) => {
                        if attempt == 3 {
                            still.terminate().await;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        pending = Some(still);
                    }
                }
            }
            if let Some(still) = pending {
                still.terminate().await;
            }
        }
    }
}

/// Process-wide external harness host managing per-session MCP relays and
/// launching external harnesses via [`HarnessLauncher`].
struct RelayRegistry {
    active: HashMap<String, SessionRelayState>,
    closed_set: HashSet<String>,
    closed_order: VecDeque<String>,
}

impl RelayRegistry {
    fn new() -> Self {
        Self {
            active: HashMap::new(),
            closed_set: HashSet::new(),
            closed_order: VecDeque::new(),
        }
    }

    fn is_closed(&self, key: &str) -> bool {
        self.closed_set.contains(key)
    }

    fn get(&self, key: &str) -> Option<&SessionRelayState> {
        self.active.get(key)
    }

    fn insert(&mut self, key: String, state: SessionRelayState) {
        self.active.insert(key, state);
    }

    fn mark_closed_and_remove(&mut self, key: String) -> Option<SessionRelayState> {
        if self.closed_set.insert(key.clone()) {
            self.closed_order.push_back(key.clone());
            while self.closed_order.len() > MAX_CLOSED_SESSION_IDS {
                if let Some(old) = self.closed_order.pop_front() {
                    self.closed_set.remove(&old);
                }
            }
        }
        self.active.remove(&key)
    }
}

pub struct HarnessHost {
    relays: AsyncMutex<RelayRegistry>,
}

impl HarnessHost {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            relays: AsyncMutex::new(RelayRegistry::new()),
        })
    }

    async fn ensure_relay(
        &self,
        session_key: &str,
    ) -> std::result::Result<(Arc<McpRelayServer>, Arc<SessionRelayBackend>), String> {
        let mut reg = self.relays.lock().await;
        if reg.is_closed(session_key) {
            return Err("session has already shut down".into());
        }
        if let Some(existing) = reg.get(session_key) {
            return Ok((Arc::clone(&existing.server), Arc::clone(&existing.backend)));
        }
        let backend = Arc::new(SessionRelayBackend::new());
        let server = Arc::new(
            McpRelayServer::start(Arc::clone(&backend) as Arc<dyn RelayBackend>)
                .await
                .map_err(|e| format!("failed to start loopback MCP relay: {e}"))?,
        );
        reg.insert(
            session_key.to_owned(),
            SessionRelayState {
                server: Arc::clone(&server),
                backend: Arc::clone(&backend),
            },
        );
        Ok((server, backend))
    }
}

#[async_trait]
impl ExternalHarnessHost for HarnessHost {
    async fn spawn_harness(
        &self,
        params: ExternalHarnessLaunchParams,
        callbacks: Arc<dyn ExternalHarnessCallbacks>,
        cancel: &CancellationToken,
    ) -> std::result::Result<Arc<dyn ExternalHarnessHandle>, String> {
        if cancel.is_cancelled() {
            return Err("cancelled before launching external harness".into());
        }
        let cfg = params.config.config();
        let resolved_cfg = if params.toolless {
            params.resolved_config.with_write_text_file(false)
        } else {
            params.resolved_config.clone()
        };
        if !resolved_cfg.is_enabled() {
            return Err(format!("external harness '{}' is disabled", params.harness));
        }

        struct SpawnCleanupGuard {
            backend: Option<Arc<SessionRelayBackend>>,
            agent_id: String,
            revoker: Option<RelayRevoker>,
            armed: bool,
        }
        impl Drop for SpawnCleanupGuard {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                if let Some(rev) = self.revoker.take() {
                    rev.revoke();
                }
                if let Some(backend) = &self.backend {
                    backend.unregister_agent(&self.agent_id);
                }
            }
        }
        let mut spawn_guard = SpawnCleanupGuard {
            backend: None,
            agent_id: params.agent_id.clone(),
            revoker: None,
            armed: true,
        };

        let gate: Arc<dyn HarnessGate> = if params.toolless {
            Arc::new(RejectAllHarnessGate {
                agent_id: params.agent_id.clone(),
                cwd: params.cwd.clone(),
                callbacks: Arc::clone(&callbacks),
            })
        } else {
            Arc::new(EngineHarnessGate {
                agent_id: params.agent_id.clone(),
                cwd: params.cwd.clone(),
                callbacks: Arc::clone(&callbacks),
            })
        };
        let bridge = Arc::new(PermissionBridge::new(gate));
        let fs_gate: Arc<dyn FsGate> = if params.toolless {
            Arc::new(RejectAllFsGate {
                agent_id: params.agent_id.clone(),
                cwd: params.cwd.clone(),
                callbacks: Arc::clone(&callbacks),
            })
        } else {
            Arc::new(EngineFsGate {
                agent_id: params.agent_id.clone(),
                cwd: params.cwd.clone(),
                callbacks: Arc::clone(&callbacks),
            })
        };

        let mcp_sharing_enabled = !params.toolless && cfg.is_mcp_sharing_enabled();
        let (relay_backend, lease) = if params.toolless {
            (None, None)
        } else {
            let (relay_server, relay_backend) = self.ensure_relay(&params.session_id).await?;
            let _agent_relay_cancel = relay_backend.register_agent(
                &params.agent_id,
                params.cwd.clone(),
                &callbacks,
                &bridge,
            );
            spawn_guard.backend = Some(Arc::clone(&relay_backend));

            let scope = RelayScope::new(
                params.session_id.clone(),
                params.agent_id.clone(),
                params.depth,
            )
            .with_max_depth(params.max_depth)
            .with_allow_user_queue(params.allow_user_queue)
            .with_allow_agents(params.allow_agents)
            .with_mcp_sharing(
                mcp_sharing_enabled,
                params.shared_mcp_servers.iter().cloned(),
            )
            .with_enabled_harness_names(params.enabled_harnesses.iter().cloned());

            let lease = relay_server
                .issue_lease(scope)
                .map_err(|e| format!("failed to issue relay token: {e}"))?;
            spawn_guard.revoker = Some(lease.revoker());
            (Some(relay_backend), Some(lease))
        };
        let confirm = EngineAdapterConfirm {
            agent_id: params.agent_id.clone(),
            callbacks: Arc::clone(&callbacks),
            cancel: cancel.clone(),
        };

        let launcher = HarnessLauncher::new(params.config.directories().data)
            .map_err(|e| format!("failed to initialize harness launcher: {e}"))?;
        let launch_req = HarnessLaunchRequest::for_name(params.harness.clone(), params.cwd.clone())
            .with_model(params.model.clone())
            .with_effort(params.effort.clone())
            .with_toolless(params.toolless)
            .with_read_only_scope(params.read_only_scope);

        let agent_for_events = params.agent_id.clone();
        let cb_for_events = Arc::downgrade(&callbacks);
        let events_tx = HarnessEventSink::direct(move |ev| {
            if let Some(cb) = cb_for_events.upgrade() {
                cb.on_event(&agent_for_events, map_event(ev));
            }
        });

        let spawned = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err("cancelled while launching external harness".into());
            }
            res = launcher.launch_resolved_with_bridge(
                &resolved_cfg,
                &launch_req,
                lease,
                &confirm,
                bridge,
                fs_gate,
                events_tx,
            ) => res,
        };

        let session = spawned.map_err(|err| err.to_string())?;

        let cli_notice = if !params.toolless
            && (!session.capabilities().supports_http_mcp()
                || HarnessKind::parse(&params.harness) == Some(HarnessKind::Agy))
        {
            let shared: Vec<String> = if mcp_sharing_enabled {
                params.shared_mcp_servers.clone()
            } else {
                Vec::new()
            };
            Some(non_acp_mcp_notice(
                &shared,
                params.allow_user_queue,
                params.allow_agents,
            ))
        } else {
            None
        };

        let revoker = spawn_guard.revoker.take();
        spawn_guard.armed = false;

        Ok(Arc::new(ConcurrentHarnessHandle {
            harness_name: params.harness,
            model_name: params.model,
            effort_name: params.effort,
            agent_id: params.agent_id,
            session: Mutex::new(Some(Arc::new(session))),
            revoker: Mutex::new(revoker),
            cli_notice: Mutex::new(cli_notice),
            backend: relay_backend,
            turn_lock: AsyncMutex::new(()),
            _callbacks_anchor: Mutex::new(Some(callbacks)),
        }))
    }

    async fn shutdown_session(&self, session_key: &str) {
        let state = {
            let mut reg = self.relays.lock().await;
            reg.mark_closed_and_remove(session_key.to_owned())
        };
        if let Some(st) = state {
            st.backend.cancel_all();
            st.server.stop();
            if let Ok(server) = Arc::try_unwrap(st.server) {
                server.shutdown().await;
            }
        }
    }

    fn load_cached_capabilities(
        &self,
        cache_dir: &Path,
    ) -> BTreeMap<String, ExternalHarnessCapability> {
        crate::probe::HarnessProbeCache::load(cache_dir)
            .into_iter_records()
            .map(|(k, v)| (k, map_probe_to_engine(v)))
            .collect()
    }

    fn save_cached_capabilities(
        &self,
        cache_dir: &Path,
        entries: &BTreeMap<String, ExternalHarnessCapability>,
    ) {
        let _ = crate::probe::HarnessProbeCache::update_locked(cache_dir, |cache| {
            for rec in entries.values() {
                let incoming = map_engine_to_probe(rec);
                if cache
                    .get(&incoming.harness)
                    .is_some_and(|existing| existing.checked_at_unix > incoming.checked_at_unix)
                {
                    continue;
                }
                cache.upsert(incoming);
            }
        });
    }

    fn config_fingerprint(&self, resolved: &ResolvedHarnessConfig) -> String {
        crate::probe::config_fingerprint(resolved)
    }

    async fn probe_harness(
        &self,
        resolved: ResolvedHarnessConfig,
        data_dir: PathBuf,
        cwd: PathBuf,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> ExternalHarnessCapability {
        let rec = crate::probe::probe_harness(&resolved, &data_dir, &cwd, timeout, cancel).await;
        map_probe_to_engine(rec)
    }

    async fn resolve_registry_agent(
        &self,
        agent_id: &str,
    ) -> std::result::Result<ExternalRegistryPreview, String> {
        let client = crate::registry::RegistryClient::new().map_err(|e| e.to_string())?;
        let plan = client
            .resolve_agent(agent_id)
            .await
            .map_err(|e| e.to_string())?;
        let summary = plan.confirmation_summary();
        Ok(ExternalRegistryPreview {
            agent_id: plan.agent_id,
            name: plan.name,
            version: plan.version,
            description: plan.description,
            distribution: plan.distribution.as_str().to_owned(),
            archive_url: plan.archive_url,
            package: plan.package,
            sha256: plan.sha256,
            binary_cmd: plan.binary_cmd,
            args: plan.args,
            env: plan.env,
            summary,
        })
    }

    async fn install_registry_agent(
        &self,
        data_dir: &Path,
        preview: &ExternalRegistryPreview,
    ) -> std::result::Result<HarnessOverride, String> {
        let dist = match preview.distribution.as_str() {
            "binary" => crate::registry::RegistryDistKind::Binary,
            "npx" => crate::registry::RegistryDistKind::Npx,
            "uvx" => crate::registry::RegistryDistKind::Uvx,
            other => return Err(format!("unsupported registry distribution '{other}'")),
        };
        let plan = crate::registry::ResolvedRegistryInstall {
            agent_id: preview.agent_id.clone(),
            name: preview.name.clone(),
            version: preview.version.clone(),
            description: preview.description.clone(),
            distribution: dist,
            archive_url: preview.archive_url.clone(),
            package: preview.package.clone(),
            sha256: preview.sha256.clone(),
            binary_cmd: preview.binary_cmd.clone(),
            args: preview.args.clone(),
            env: preview.env.clone(),
        };
        let client = crate::registry::RegistryClient::new().map_err(|e| e.to_string())?;
        client
            .install(data_dir, &plan)
            .await
            .map_err(|e| e.to_string())
    }
}

fn map_probe_to_engine(rec: crate::probe::HarnessProbeRecord) -> ExternalHarnessCapability {
    ExternalHarnessCapability {
        harness: rec.harness,
        checked_at_unix: rec.checked_at_unix,
        installed: rec.installed,
        logged_in: rec.logged_in,
        models: rec
            .models
            .into_iter()
            .map(|m| ExternalHarnessModelInfo {
                id: m.id,
                name: m.name,
                description: m.description,
                efforts: m.efforts,
                default_effort: m.default_effort,
                is_default: m.is_default,
            })
            .collect(),
        default_model: rec.default_model,
        agent_name: rec.agent_name,
        agent_version: rec.agent_version,
        steer_mode: rec.steer_mode,
        error: rec.error,
        config_fingerprint: rec.config_fingerprint,
    }
}

fn map_engine_to_probe(rec: &ExternalHarnessCapability) -> crate::probe::HarnessProbeRecord {
    crate::probe::HarnessProbeRecord {
        harness: rec.harness.clone(),
        checked_at_unix: rec.checked_at_unix,
        installed: rec.installed,
        logged_in: rec.logged_in,
        models: rec
            .models
            .iter()
            .map(|m| crate::probe::ProbedHarnessModel {
                id: m.id.clone(),
                name: m.name.clone(),
                description: m.description.clone(),
                efforts: m.efforts.clone(),
                default_effort: m.default_effort.clone(),
                is_default: m.is_default,
            })
            .collect(),
        default_model: rec.default_model.clone(),
        agent_name: rec.agent_name.clone(),
        agent_version: rec.agent_version.clone(),
        steer_mode: rec.steer_mode.clone(),
        error: rec.error.clone(),
        config_fingerprint: rec.config_fingerprint.clone(),
    }
}

fn map_action_kind(kind: HarnessActionKind) -> ExternalActionKind {
    match kind {
        HarnessActionKind::Read => ExternalActionKind::Read,
        HarnessActionKind::Edit => ExternalActionKind::Edit,
        HarnessActionKind::Search => ExternalActionKind::Search,
        HarnessActionKind::Execute => ExternalActionKind::Execute,
        HarnessActionKind::Fetch => ExternalActionKind::Fetch,
        HarnessActionKind::Mcp => ExternalActionKind::Mcp,
        HarnessActionKind::Permissions => ExternalActionKind::Permissions,
        HarnessActionKind::Other => ExternalActionKind::Other,
    }
}

fn map_event(ev: HarnessEvent) -> ExternalHarnessEvent {
    match ev {
        HarnessEvent::TextDelta { text } => ExternalHarnessEvent::TextDelta { text },
        HarnessEvent::ThinkingDelta { text } => ExternalHarnessEvent::ThinkingDelta { text },
        HarnessEvent::ToolCall(tc) => ExternalHarnessEvent::ToolCall {
            tool_call_id: tc.tool_call_id().to_owned(),
            title: tc.title().to_owned(),
            kind: tc.kind().to_owned(),
            status: tc.status().to_owned(),
            gated: tc.is_gated(),
            raw_input: tc.raw_input().cloned(),
            raw_output: tc.raw_output().cloned(),
            content: tc.content().map(ToOwned::to_owned),
            locations: tc.locations().to_vec(),
            meta_tool_name: tc.meta_tool_name().map(ToOwned::to_owned),
        },
        HarnessEvent::NotGated(ng) => ExternalHarnessEvent::NotGated {
            tool_call_id: ng.tool_call_id().to_owned(),
            title: ng.title().to_owned(),
            kind: ng.kind().to_owned(),
        },
        HarnessEvent::PermissionDecision(p) => ExternalHarnessEvent::PermissionDecision {
            tool_call_id: p.tool_call_id,
            title: p.title,
            kind: p.kind,
            decision: p.decision,
            reason: p.reason,
            command: p.command,
            paths: p.paths,
        },
        HarnessEvent::ModeChanged { mode } => ExternalHarnessEvent::Notice {
            message: format!("harness mode changed to {mode}"),
        },
        HarnessEvent::Usage(u) => ExternalHarnessEvent::Usage {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cache_read_tokens: u.cache_read_tokens,
            cache_write_tokens: u.cache_write_tokens,
            reasoning_tokens: u.reasoning_tokens,
            context_used: u.context_used,
            context_window: u.context_window,
            cost_usd: u.cost_usd,
        },
        HarnessEvent::Notice { message } => ExternalHarnessEvent::Notice { message },
        HarnessEvent::Error { message } => ExternalHarnessEvent::Error { message },
        HarnessEvent::TurnCompleted { stop_reason } => {
            ExternalHarnessEvent::TurnCompleted { stop_reason }
        }
    }
}
