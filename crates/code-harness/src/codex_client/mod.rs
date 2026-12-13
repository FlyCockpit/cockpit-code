//! Native `codex app-server --stdio` client session (second protocol beside ACP).
//!
//! Enforces `approvalPolicy: "untrusted"` + `approvalsReviewer: "user"`, injects
//! `cockpit-code-mcp` per thread over stdin JSON-RPC, requires non-empty matching
//! thread and turn IDs on all turn-scoped approvals and notifications, defers
//! startup frames and approvals until the authoritative `turn/start` response
//! establishes the turn ID, replays buffered frames without reordering, bounds
//! all queues, propagates outbound exhaustion to full session teardown, and
//! fails closed on premature prompt drop or indeterminate cancellation.

pub mod approval;
pub mod protocol;

use crate::{
    codex_client::{
        approval::handle_approval_request,
        protocol::{
            CodexNotification, CodexTokenUsageSnapshot, CodexTokenUsageTracker,
            extract_approval_item_id, initialize_params, parse_notification_with_secret,
            parse_thread_id, parse_turn_id, thread_start_params, turn_interrupt_params,
            turn_start_params, turn_steer_params,
        },
    },
    permission::PermissionBridge,
    process::HarnessProcess,
    relay::RelayRevoker,
    spec::LaunchPlan,
    types::{
        HarnessCapabilities, HarnessError, HarnessEventSink, NotGatedAction, RelayConnectionInfo,
        RelayToken, Result, SteerMode, TurnNotGatedBuffer, TurnOutputSink, redact_token,
    },
};
use code_acp::{
    codec::{CLIENT_MAX_FRAME_BYTES, LineReader},
    rpc::{INVALID_PARAMS, METHOD_NOT_FOUND, Out, RpcError},
};
use code_engine::harness_api::{
    ExternalHarnessEvent, ExternalHarnessSteerResult, ExternalHarnessTurnResult,
};
use code_engine::harness_api::{LiveSteerOutcome, LiveSteerReadiness};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    sync::{Mutex as AsyncMutex, Notify, Semaphore, mpsc, oneshot},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

const MAX_INBOUND_QUEUE: usize = 64;
const MAX_OUTBOUND_QUEUE: usize = 64;
const MAX_OUTBOUND_QUEUED_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONCURRENT_CALLBACKS: usize = 16;
const MAX_ABANDONED_TURN_IDS: usize = 64;
const MAX_BUFFERED_STARTUP_NOTIFS: usize = 64;
const TURN_START_TIMEOUT: Duration = Duration::from_secs(30);

/// Active child session connected to `codex app-server --stdio`.
pub struct CodexSession {
    thread_id: Arc<Mutex<String>>,
    capabilities: HarnessCapabilities,
    out: Arc<Out>,
    process: Arc<AsyncMutex<Option<HarnessProcess>>>,
    stderr_fallback: Arc<Mutex<String>>,
    events_tx: HarnessEventSink,
    turn_mgr: Arc<Mutex<CodexTurnManager>>,
    turn_id_ready: Arc<Notify>,
    notif_lock: Arc<AsyncMutex<()>>,
    turn_not_gated: Arc<Mutex<TurnNotGatedBuffer>>,
    turn_output: Arc<Mutex<TurnOutputSink>>,
    prompt_lock: AsyncMutex<()>,
    reader_task: Option<JoinHandle<()>>,
    writer_task: Option<JoinHandle<()>>,
    session_cancel: CancellationToken,
    secret: Option<RelayToken>,
    revoker: Option<RelayRevoker>,
    bridge: Arc<PermissionBridge>,
    draining: std::sync::atomic::AtomicBool,
    live_steer_disabled: std::sync::atomic::AtomicBool,
    toolless: bool,
    read_only_scope: bool,
    effort: Option<String>,
}

enum ApprovalDecisionCheck {
    Accept(CancellationToken),
    WaitForTurnId(CancellationToken),
    Reject(&'static str),
}

enum SteerTurnLookup {
    Idle,
    Starting,
    Ready(String),
}

enum LiveSteerLookup {
    Idle,
    Cancelling,
    Starting,
    Ready(String),
}

enum TurnCompletedOutcome {
    Completed(String),
    Buffered,
    Ignored,
    BufferOverflow,
}

enum BufferOutcome {
    Accepted,
    Buffered,
    Ignored,
    BufferOverflow,
}

#[derive(Default)]
struct CodexTurnManager {
    active: Option<ActiveTurnState>,
    abandoned_turn_ids: VecDeque<String>,
    usage_tracker: CodexTokenUsageTracker,
}

struct ActiveTurnState {
    turn_id: Option<String>,
    replay_done: bool,
    done_tx: Option<oneshot::Sender<String>>,
    cancel: CancellationToken,
    interrupt_sent: bool,
    buffered: Vec<CodexNotification>,
}

impl CodexTurnManager {
    fn is_abandoned(&self, turn_id: &str) -> bool {
        !turn_id.is_empty() && self.abandoned_turn_ids.iter().any(|t| t == turn_id)
    }

    fn record_token_usage(
        &mut self,
        snap: &CodexTokenUsageSnapshot,
    ) -> Option<crate::types::HarnessUsage> {
        self.usage_tracker.record(snap)
    }

    fn remember_finished(&mut self, turn_id: String) {
        if turn_id.is_empty() || self.is_abandoned(&turn_id) {
            return;
        }
        self.abandoned_turn_ids.push_back(turn_id);
        while self.abandoned_turn_ids.len() > MAX_ABANDONED_TURN_IDS {
            self.abandoned_turn_ids.pop_front();
        }
    }

    fn start_turn(&mut self, done_tx: oneshot::Sender<String>, cancel: CancellationToken) {
        self.active = Some(ActiveTurnState {
            turn_id: None,
            replay_done: false,
            done_tx: Some(done_tx),
            cancel,
            interrupt_sent: false,
            buffered: Vec::new(),
        });
    }

    /// Authoritatively set `turn_id` from the `turn/start` response and return
    /// buffered startup notifications to replay in FIFO order. Approvals stay
    /// deferred until [`Self::mark_replay_done`] runs after replay finishes.
    fn establish_turn_id(&mut self, tid: String) -> Vec<CodexNotification> {
        if let Some(st) = self.active.as_mut() {
            st.turn_id = Some(tid);
            std::mem::take(&mut st.buffered)
        } else {
            Vec::new()
        }
    }

    fn mark_replay_done(&mut self) {
        if let Some(st) = self.active.as_mut() {
            st.replay_done = true;
        }
    }

    fn finish_turn(&mut self) {
        if let Some(st) = self.active.take() {
            st.cancel.cancel();
            if let Some(tid) = st.turn_id {
                self.remember_finished(tid);
            }
        }
    }

    fn close_on_eof(&mut self) {
        if let Some(mut st) = self.active.take() {
            st.cancel.cancel();
            if let Some(tid) = st.turn_id {
                self.remember_finished(tid);
            }
            if let Some(tx) = st.done_tx.take() {
                let _ = tx.send("connection_closed".into());
            }
        }
    }

    fn lookup_for_steer(&self) -> SteerTurnLookup {
        match self.active.as_ref() {
            None => SteerTurnLookup::Idle,
            Some(st) => match st.turn_id.clone() {
                Some(tid) => SteerTurnLookup::Ready(tid),
                None => SteerTurnLookup::Starting,
            },
        }
    }

    fn live_steer_readiness(&self) -> LiveSteerReadiness {
        match self.active.as_ref() {
            None => LiveSteerReadiness::TurnStarting,
            Some(st) if st.cancel.is_cancelled() || st.interrupt_sent => {
                LiveSteerReadiness::Unavailable
            }
            Some(st) if st.turn_id.is_some() => LiveSteerReadiness::Ready,
            Some(_) => LiveSteerReadiness::TurnStarting,
        }
    }

    fn lookup_live_steer(&self) -> LiveSteerLookup {
        match self.active.as_ref() {
            None => LiveSteerLookup::Idle,
            Some(st) if st.cancel.is_cancelled() || st.interrupt_sent => {
                LiveSteerLookup::Cancelling
            }
            Some(st) => match st.turn_id.clone() {
                Some(tid) => LiveSteerLookup::Ready(tid),
                None => LiveSteerLookup::Starting,
            },
        }
    }

    fn cancel_active(&self) {
        if let Some(st) = self.active.as_ref() {
            st.cancel.cancel();
        }
    }

    fn take_interrupt_turn_id(&mut self) -> Option<String> {
        let st = self.active.as_mut()?;
        if st.interrupt_sent {
            return None;
        }
        let tid = st.turn_id.clone()?;
        st.interrupt_sent = true;
        Some(tid)
    }

    fn check_approval(&self, req_turn_id: &str) -> ApprovalDecisionCheck {
        if req_turn_id.is_empty() {
            return ApprovalDecisionCheck::Reject("approval missing turnId");
        }
        if self.is_abandoned(req_turn_id) {
            return ApprovalDecisionCheck::Reject("approval belongs to ended turn");
        }
        let Some(st) = self.active.as_ref() else {
            return ApprovalDecisionCheck::Reject("no active turn for approval");
        };
        if st.cancel.is_cancelled() {
            return ApprovalDecisionCheck::Reject("active turn is cancelled");
        }
        match st.turn_id.as_deref() {
            Some(exp) if exp == req_turn_id && st.replay_done => {
                ApprovalDecisionCheck::Accept(st.cancel.clone())
            }
            Some(exp) if exp == req_turn_id => {
                ApprovalDecisionCheck::WaitForTurnId(st.cancel.clone())
            }
            Some(_) => ApprovalDecisionCheck::Reject("approval turnId does not match active turn"),
            None => ApprovalDecisionCheck::WaitForTurnId(st.cancel.clone()),
        }
    }

    fn handle_turn_completed(&mut self, turn_id: &str, status: String) -> TurnCompletedOutcome {
        if turn_id.is_empty() || self.is_abandoned(turn_id) {
            return TurnCompletedOutcome::Ignored;
        }
        let Some(st) = self.active.as_mut() else {
            return TurnCompletedOutcome::Ignored;
        };
        match st.turn_id.as_deref() {
            Some(expected) if expected == turn_id => {
                // Atomically mark the turn terminal, cancel its operation token,
                // and record its ID in `abandoned_turn_ids` so no subsequent
                // approval or delta for this turn can slip in during scheduling.
                if let Some(mut finished) = self.active.take() {
                    finished.cancel.cancel();
                    if let Some(tid) = finished.turn_id {
                        self.remember_finished(tid);
                    }
                    if let Some(tx) = finished.done_tx.take() {
                        let _ = tx.send(status.clone());
                    }
                }
                TurnCompletedOutcome::Completed(status)
            }
            Some(_) => TurnCompletedOutcome::Ignored,
            None => {
                if st.buffered.len() >= MAX_BUFFERED_STARTUP_NOTIFS {
                    return TurnCompletedOutcome::BufferOverflow;
                }
                st.buffered.push(CodexNotification::TurnCompleted {
                    turn_id: turn_id.to_owned(),
                    status,
                });
                TurnCompletedOutcome::Buffered
            }
        }
    }

    /// Evaluates whether `notif` matches the established active turn ID,
    /// buffers it if `turn/start` has not yet returned, or reports startup
    /// buffer overflow so the caller fails closed.
    fn accept_or_buffer(&mut self, got_turn_id: &str, notif: CodexNotification) -> BufferOutcome {
        if got_turn_id.is_empty() || self.is_abandoned(got_turn_id) {
            return BufferOutcome::Ignored;
        }
        let Some(st) = self.active.as_mut() else {
            return BufferOutcome::Ignored;
        };
        match st.turn_id.as_deref() {
            Some(exp) if exp == got_turn_id => BufferOutcome::Accepted,
            Some(_) => BufferOutcome::Ignored,
            None => {
                if st.buffered.len() >= MAX_BUFFERED_STARTUP_NOTIFS {
                    return BufferOutcome::BufferOverflow;
                }
                st.buffered.push(notif);
                BufferOutcome::Buffered
            }
        }
    }
}

impl CodexSession {
    /// Spawn `codex app-server --stdio`, run `initialize` + `initialized` + `thread/start`.
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        plan: &LaunchPlan,
        cwd: &Path,
        relay: Option<&RelayConnectionInfo>,
        revoker: Option<RelayRevoker>,
        extra_env: &[(&str, &str)],
        startup_timeout: Duration,
        bridge: Arc<PermissionBridge>,
        events_tx: impl Into<HarnessEventSink>,
    ) -> Result<(Self, HarnessCapabilities)> {
        let events_tx = events_tx.into();
        let secret = relay.map(|r| r.token().clone());
        let (process, io) = HarnessProcess::spawn(plan, cwd, extra_env, secret.clone())?;
        let (stdin_std, stdout) = io.into_parts();
        let mut stdin = tokio::process::ChildStdin::from_std(stdin_std).map_err(|e| {
            HarnessError::Startup(format!("failed to register async codex stdin pipe: {e}"))
        })?;
        let process = Arc::new(AsyncMutex::new(Some(process)));
        let stderr_fallback = Arc::new(Mutex::new(String::new()));

        let (write_tx, mut write_rx) = mpsc::channel::<String>(MAX_OUTBOUND_QUEUE);
        let (out_raw, out_budget) = Out::new_bounded(
            write_tx,
            1,
            CLIENT_MAX_FRAME_BYTES,
            MAX_OUTBOUND_QUEUED_BYTES,
        );
        let out = Arc::new(out_raw);
        let session_cancel = CancellationToken::new();
        let thread_id = Arc::new(Mutex::new(String::new()));
        let turn_mgr = Arc::new(Mutex::new(CodexTurnManager::default()));
        let turn_id_ready = Arc::new(Notify::new());
        let notif_lock = Arc::new(AsyncMutex::new(()));
        let turn_not_gated = Arc::new(Mutex::new(TurnNotGatedBuffer::new()));
        let turn_output = Arc::new(Mutex::new(TurnOutputSink::new(secret.clone())));

        let out_for_writer = Arc::clone(&out);
        let cancel_for_writer = session_cancel.clone();
        let revoker_for_writer = revoker.clone();
        let writer_task = tokio::spawn(async move {
            loop {
                if out_for_writer.is_closed() || cancel_for_writer.is_cancelled() {
                    break;
                }
                let line = tokio::select! {
                    biased;
                    _ = cancel_for_writer.cancelled() => break,
                    _ = out_for_writer.wait_closed() => break,
                    next = write_rx.recv() => match next {
                        Some(l) => l,
                        None => break,
                    },
                };
                let len = line.len();
                out_budget.release(len);
                if line.is_empty() || out_for_writer.is_closed() || cancel_for_writer.is_cancelled()
                {
                    break;
                }
                let write_ok = tokio::select! {
                    biased;
                    _ = cancel_for_writer.cancelled() => false,
                    _ = out_for_writer.wait_closed() => false,
                    res = async {
                        stdin.write_all(line.as_bytes()).await?;
                        stdin.write_all(b"\n").await?;
                        stdin.flush().await
                    } => res.is_ok(),
                };
                if !write_ok {
                    break;
                }
            }
            drop(stdin);
            if let Some(rev) = revoker_for_writer {
                rev.revoke();
            }
            cancel_for_writer.cancel();
            out_for_writer.close();
        });

        let (frame_tx, mut frame_rx) =
            mpsc::channel::<std::result::Result<Value, String>>(MAX_INBOUND_QUEUE);
        std::thread::Builder::new()
            .name("codex-app-server-reader".into())
            .spawn(move || {
                let mut reader = LineReader::with_client_limits(stdout);
                loop {
                    match reader.read_frame() {
                        Ok(Some(raw)) => match serde_json::from_str::<Value>(&raw) {
                            Ok(val) if val.is_object() => {
                                if frame_tx.blocking_send(Ok(val)).is_err() {
                                    break;
                                }
                            }
                            Ok(_) => {}
                            Err(err) => {
                                let _ = frame_tx
                                    .blocking_send(Err(format!("invalid JSON frame: {err}")));
                                break;
                            }
                        },
                        Ok(None) => break,
                        Err(err) => {
                            let _ = frame_tx.blocking_send(Err(err.to_string()));
                            break;
                        }
                    }
                }
            })
            .map_err(|e| {
                HarnessError::Startup(format!("failed to start codex reader thread: {e}"))
            })?;

        let ctx = CodexReaderCtx {
            out: Arc::clone(&out),
            bridge: Arc::clone(&bridge),
            events_tx: events_tx.clone(),
            thread_id: Arc::clone(&thread_id),
            turn_mgr: Arc::clone(&turn_mgr),
            turn_id_ready: Arc::clone(&turn_id_ready),
            notif_lock: Arc::clone(&notif_lock),
            turn_not_gated: Arc::clone(&turn_not_gated),
            turn_output: Arc::clone(&turn_output),
            session_cancel: session_cancel.clone(),
            secret: secret.clone(),
            revoker: revoker.clone(),
            callbacks_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_CALLBACKS)),
        };
        let revoker_for_eof = revoker.clone();
        let process_for_eof = Arc::clone(&process);
        let stderr_for_eof = Arc::clone(&stderr_fallback);
        let reader_task = tokio::spawn(async move {
            let mut callbacks: JoinSet<()> = JoinSet::new();
            loop {
                while callbacks.try_join_next().is_some() {}
                let item = tokio::select! {
                    biased;
                    _ = ctx.session_cancel.cancelled() => break,
                    _ = ctx.out.wait_closed() => break,
                    next = frame_rx.recv() => match next {
                        Some(v) => v,
                        None => break,
                    },
                };
                match item {
                    Ok(frame) => dispatch_codex_inbound(&ctx, frame, &mut callbacks).await,
                    Err(msg) => {
                        let clean = redact_token(&msg, ctx.secret.as_ref());
                        ctx.events_tx
                            .emit(ExternalHarnessEvent::Error { message: clean });
                        break;
                    }
                }
            }
            if let Some(rev) = revoker_for_eof {
                rev.revoke();
            }
            ctx.session_cancel.cancel();
            ctx.turn_mgr
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .close_on_eof();
            ctx.turn_id_ready.notify_waiters();
            ctx.out.close();
            // Terminate the child process group immediately on terminal transport
            // closure so blocked stdout/stdin pipes cannot linger while the session
            // object remains alive. Hold the mutex across teardown + fallback store
            // so `stderr_tail()` sees either the live process or the final tail.
            {
                let mut proc_guard = process_for_eof.lock().await;
                if let Some(mut proc) = proc_guard.take() {
                    let tail = tokio::task::spawn_blocking(move || {
                        let _ = proc.shutdown();
                        proc.stderr_tail()
                    })
                    .await
                    .unwrap_or_default();
                    if !tail.is_empty() {
                        *stderr_for_eof.lock().unwrap_or_else(|e| e.into_inner()) = tail;
                    }
                }
            }
            let drain = async { while callbacks.join_next().await.is_some() {} };
            if tokio::time::timeout(Duration::from_secs(2), drain)
                .await
                .is_err()
            {
                callbacks.abort_all();
                while callbacks.join_next().await.is_some() {}
            }
        });

        let steer_mode = if plan.mid_turn_steer_override() == Some(false) {
            SteerMode::EndOfTurnQueue
        } else {
            SteerMode::CodexTurnSteer
        };
        let mut session = Self {
            thread_id,
            capabilities: HarnessCapabilities::new(
                "codex",
                "codex app-server".into(),
                None,
                steer_mode,
                true,
                false,
                false,
            ),
            out,
            process,
            stderr_fallback,
            events_tx,
            turn_mgr,
            turn_id_ready,
            notif_lock,
            turn_not_gated,
            turn_output,
            prompt_lock: AsyncMutex::new(()),
            reader_task: Some(reader_task),
            writer_task: Some(writer_task),
            session_cancel,
            secret,
            revoker,
            bridge,
            draining: std::sync::atomic::AtomicBool::new(false),
            live_steer_disabled: std::sync::atomic::AtomicBool::new(false),
            toolless: plan.is_toolless(),
            read_only_scope: plan.is_read_only_scope(),
            effort: plan.effort().map(ToOwned::to_owned),
        };

        let hs = tokio::time::timeout(startup_timeout, session.handshake(cwd, relay, plan.model()))
            .await;
        match hs {
            Ok(Ok(caps)) => Ok((session, caps)),
            Ok(Err(err)) => {
                let stderr = session.stderr_tail().await;
                session.shutdown().await;
                Err(append_stderr(err, &stderr))
            }
            Err(_) => {
                let stderr = session.stderr_tail().await;
                session.shutdown().await;
                Err(append_stderr(
                    HarnessError::Timeout(format!(
                        "codex app-server handshake exceeded {}s",
                        startup_timeout.as_secs()
                    )),
                    &stderr,
                ))
            }
        }
    }

    async fn handshake(
        &mut self,
        cwd: &Path,
        relay: Option<&RelayConnectionInfo>,
        model: Option<&str>,
    ) -> Result<HarnessCapabilities> {
        let init_res = self.out.request("initialize", initialize_params()).await;
        let user_agent = match init_res {
            Ok(val) => val
                .get("userAgent")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            Err(err) if err.code == -32600 && err.message.contains("Already initialized") => None,
            Err(err) => {
                return Err(HarnessError::Startup(format!(
                    "codex initialize failed: {}",
                    redact_token(&err.message, self.secret.as_ref())
                )));
            }
        };
        let steer_mode = self.capabilities.steer_mode();
        self.capabilities = HarnessCapabilities::new(
            "codex",
            "codex app-server".into(),
            user_agent,
            steer_mode,
            true,
            false,
            false,
        );
        self.out.notify_empty("initialized").map_err(|e| {
            HarnessError::Startup(format!(
                "codex initialized notify failed: {}",
                redact_token(&e.message, self.secret.as_ref())
            ))
        })?;

        let thread_res = self
            .out
            .request(
                "thread/start",
                thread_start_params(cwd, relay, model, self.toolless, self.read_only_scope),
            )
            .await
            .map_err(|e| {
                HarnessError::Startup(format!(
                    "codex thread/start failed: {}",
                    redact_token(&e.message, self.secret.as_ref())
                ))
            })?;
        let tid = parse_thread_id(&thread_res).ok_or_else(|| {
            HarnessError::Protocol("codex thread/start response missing thread.id".into())
        })?;
        *self.thread_id.lock().unwrap_or_else(|e| e.into_inner()) = tid;
        Ok(self.capabilities.clone())
    }

    pub fn thread_id(&self) -> String {
        self.thread_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub async fn stderr_tail(&self) -> String {
        if let Some(proc) = self.process.lock().await.as_ref() {
            return proc.stderr_tail();
        }
        self.stderr_fallback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Drain any pending `[not gated]` audit records accumulated by this session
    /// for lossless engine reconciliation on error or cancellation paths.
    pub fn take_pending_not_gated(&self) -> Vec<NotGatedAction> {
        let deferred = self.bridge.flush_deferred_not_gated();
        let mut to_emit = Vec::new();
        if !deferred.is_empty() {
            let redacted: Vec<NotGatedAction> = {
                let sink = self.turn_output.lock().unwrap_or_else(|e| e.into_inner());
                deferred
                    .into_iter()
                    .map(|ng| sink.redact_not_gated(ng))
                    .collect()
            };
            let mut buf = self
                .turn_not_gated
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for ng in redacted {
                buf.record(ng.clone());
                to_emit.push(ng);
            }
        }
        let drained = self
            .turn_not_gated
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain();
        for ng in to_emit {
            self.events_tx.emit(ng.into_event());
        }
        drained
    }

    /// Run one Codex turn with `approvalPolicy: "untrusted"` and wait for `turn/completed`.
    pub async fn prompt(
        &self,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<ExternalHarnessTurnResult> {
        let _guard = self.prompt_lock.lock().await;
        if cancel.is_cancelled() || self.session_cancel.is_cancelled() || self.out.is_closed() {
            return Err(HarnessError::Cancelled);
        }
        {
            self.turn_output
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset();
            self.turn_not_gated
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.bridge.clear_turn_credits();
        }
        let (done_tx, mut done_rx) = oneshot::channel::<String>();
        let turn_cancel = cancel.child_token();
        self.turn_mgr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .start_turn(done_tx, turn_cancel.clone());

        struct ActiveTurnGuard<'a> {
            turn_mgr: &'a Mutex<CodexTurnManager>,
            turn_id_ready: &'a Notify,
            turn_output: &'a Mutex<TurnOutputSink>,
            events_tx: &'a HarnessEventSink,
            op_cancel: CancellationToken,
            session_cancel: &'a CancellationToken,
            out: &'a Out,
            revoker: Option<&'a RelayRevoker>,
            completed: bool,
        }
        impl Drop for ActiveTurnGuard<'_> {
            fn drop(&mut self) {
                self.op_cancel.cancel();
                self.turn_mgr
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .finish_turn();
                self.turn_id_ready.notify_waiters();
                if !self.completed {
                    let (_, final_outputs) = self
                        .turn_output
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .finish_turn();
                    final_outputs.emit(self.events_tx);
                    if let Some(rev) = self.revoker {
                        rev.revoke();
                    }
                    self.session_cancel.cancel();
                    self.out.close();
                    self.out.send_stop_sentinel();
                }
            }
        }
        let mut active_guard = ActiveTurnGuard {
            turn_mgr: &self.turn_mgr,
            turn_id_ready: &self.turn_id_ready,
            turn_output: &self.turn_output,
            events_tx: &self.events_tx,
            op_cancel: turn_cancel.clone(),
            session_cancel: &self.session_cancel,
            out: &self.out,
            revoker: self.revoker.as_ref(),
            completed: false,
        };

        let tid_str = self.thread_id();
        let start_fut = self.out.request(
            "turn/start",
            turn_start_params(
                &tid_str,
                text,
                self.toolless,
                self.read_only_scope,
                self.effort.as_deref(),
            ),
        );
        let start_res = tokio::select! {
            biased;
            _ = turn_cancel.cancelled() => {
                // `turn/start` has not returned an authoritative turn ID yet,
                // so remote execution state is indeterminate; guard fails closed.
                return Err(HarnessError::Cancelled);
            }
            _ = self.session_cancel.cancelled() => {
                return Err(HarnessError::Cancelled);
            }
            _ = self.out.wait_closed() => {
                return Err(HarnessError::Exited(
                    "codex app-server closed connection during turn/start".into(),
                ));
            }
            res = tokio::time::timeout(TURN_START_TIMEOUT, start_fut) => match res {
                Ok(r) => r,
                Err(_) => {
                    return Err(HarnessError::Timeout("codex turn/start timed out".into()));
                }
            },
        };
        match start_res {
            Ok(val) => {
                let Some(tid) = parse_turn_id(&val) else {
                    return Err(HarnessError::Protocol(
                        "codex turn/start response missing non-empty turn.id".into(),
                    ));
                };
                // Hold `notif_lock` while establishing `turn_id` and replaying
                // buffered startup frames so live notifications from `reader_task`
                // cannot overtake buffered deltas.
                let _order = self.notif_lock.lock().await;
                let buffered = self
                    .turn_mgr
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .establish_turn_id(tid);
                for notif in buffered {
                    if apply_codex_notification(
                        &self.bridge,
                        &self.events_tx,
                        &self.turn_mgr,
                        &self.turn_id_ready,
                        &self.turn_output,
                        &self.turn_not_gated,
                        notif,
                    ) {
                        self.fail_closed_buffer_overflow();
                        return Err(HarnessError::Protocol(
                            "codex startup notification buffer overflow".into(),
                        ));
                    }
                }
                // Publish replay readiness under `turn_mgr` and wake deferred
                // startup approvals only AFTER buffered startup notifications
                // (including any early `turn/completed`) have been replayed.
                self.turn_mgr
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .mark_replay_done();
                self.turn_id_ready.notify_waiters();
            }
            Err(err) => {
                // Server cleanly refused `turn/start`; no remote turn is running.
                turn_cancel.cancel();
                active_guard.completed = true;
                return Err(HarnessError::Protocol(format!(
                    "codex turn/start failed: {}",
                    redact_token(&err.message, self.secret.as_ref())
                )));
            }
        }

        let status = tokio::select! {
            biased;
            res = &mut done_rx => res.unwrap_or_else(|_| "connection_closed".into()),
            _ = turn_cancel.cancelled() => {
                self.send_interrupt_once().await;
                match tokio::time::timeout(Duration::from_secs(5), &mut done_rx).await {
                    Ok(Ok(st)) => st,
                    // Indeterminate: remote turn did not confirm completion -> guard fails closed.
                    _ => return Err(HarnessError::Cancelled),
                }
            }
            _ = self.session_cancel.cancelled() => {
                self.send_interrupt_once().await;
                return Err(HarnessError::Cancelled);
            }
            _ = self.out.wait_closed() => {
                return Err(HarnessError::Exited(
                    "codex app-server closed connection during turn".into(),
                ));
            }
        };

        if status == "connection_closed" {
            return Err(HarnessError::Exited(
                "codex app-server closed connection during turn".into(),
            ));
        }
        let (text_out, final_outputs) = self
            .turn_output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish_turn();
        final_outputs.emit(&self.events_tx);
        let not_gated = self.take_pending_not_gated();
        let denials = self.bridge.take_turn_denials();
        let status = redact_token(&status, self.secret.as_ref());
        self.events_tx.emit(ExternalHarnessEvent::TurnCompleted {
            stop_reason: status.clone(),
        });
        turn_cancel.cancel();
        active_guard.completed = true;
        Ok(ExternalHarnessTurnResult {
            stop_reason: status,
            text: text_out,
            not_gated: not_gated
                .into_iter()
                .map(NotGatedAction::into_identity)
                .collect(),
            denials,
        })
    }

    fn fail_closed_buffer_overflow(&self) {
        self.events_tx.emit(ExternalHarnessEvent::Error {
            message: "codex startup notification buffer overflow".into(),
        });
        self.turn_mgr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close_on_eof();
        self.turn_id_ready.notify_waiters();
        if let Some(rev) = &self.revoker {
            rev.revoke();
        }
        self.session_cancel.cancel();
        self.out.close();
    }

    /// Native mid-turn steer via `turn/steer`.
    pub fn clear_queued_steers(&self) {
        let _mgr = self.turn_mgr.lock().unwrap_or_else(|e| e.into_inner());
        self.draining
            .store(true, std::sync::atomic::Ordering::Release);
        drop(_mgr);
        self.turn_id_ready.notify_waiters();
    }

    pub fn supports_confirmed_live_steer(&self) -> bool {
        self.capabilities.supports_confirmed_live_steer()
            && !self
                .live_steer_disabled
                .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Inspect current pre-dispatch readiness for confirmed live steering without
    /// writing any wire bytes.
    pub fn live_steer_readiness(&self) -> LiveSteerReadiness {
        if !self.supports_confirmed_live_steer() {
            return LiveSteerReadiness::Unsupported;
        }
        if self.draining.load(std::sync::atomic::Ordering::Acquire)
            || self.session_cancel.is_cancelled()
            || self.out.is_closed()
        {
            return LiveSteerReadiness::Unavailable;
        }
        let mgr = self.turn_mgr.lock().unwrap_or_else(|e| e.into_inner());
        if self.draining.load(std::sync::atomic::Ordering::Acquire) {
            return LiveSteerReadiness::Unavailable;
        }
        mgr.live_steer_readiness()
    }

    /// Wait deterministically via `Notify` until `turn/start` establishes
    /// `turn_id` or the turn/session stops.
    pub async fn wait_live_steer_ready(&self) {
        loop {
            let notified = self.turn_id_ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.live_steer_readiness() != LiveSteerReadiness::TurnStarting {
                return;
            }
            tokio::select! {
                biased;
                _ = &mut notified => {}
                _ = self.session_cancel.cancelled() => return,
                _ = self.out.wait_closed() => return,
            }
        }
    }

    /// Single-path confirmed live mid-turn steer via `turn/steer` (never delegates
    /// to `steer()` with a second draining check, so pre-dispatch drain races
    /// always classify deterministically with zero wire bytes sent).
    pub async fn steer_live(&self, text: &str, _steer_id: &str) -> LiveSteerOutcome {
        if !self.supports_confirmed_live_steer() {
            return LiveSteerOutcome::DefiniteRefusal {
                reason: "harness 'codex' does not support confirmed mid-turn steering".into(),
                latch_session_off: true,
            };
        }
        if self.session_cancel.is_cancelled() || self.out.is_closed() {
            return LiveSteerOutcome::DefiniteRefusal {
                reason: "codex session is closed or cancelled".into(),
                latch_session_off: false,
            };
        }
        let tid_str = self.thread_id();
        let pending = {
            let mgr = self.turn_mgr.lock().unwrap_or_else(|e| e.into_inner());
            if self.draining.load(std::sync::atomic::Ordering::Acquire) {
                return LiveSteerOutcome::DefiniteRefusal {
                    reason: "harness 'codex' is draining".into(),
                    latch_session_off: false,
                };
            }
            let turn_id = match mgr.lookup_live_steer() {
                LiveSteerLookup::Idle => {
                    return LiveSteerOutcome::DefiniteRefusal {
                        reason: "no active codex turn".into(),
                        latch_session_off: false,
                    };
                }
                LiveSteerLookup::Cancelling => {
                    return LiveSteerOutcome::DefiniteRefusal {
                        reason: "codex turn is cancelling".into(),
                        latch_session_off: false,
                    };
                }
                LiveSteerLookup::Starting => return LiveSteerOutcome::TurnStarting,
                LiveSteerLookup::Ready(tid) => tid,
            };
            // Register and enqueue synchronously while holding `turn_mgr` so
            // `clear_queued_steers()` cannot race between the drain check and write.
            match self
                .out
                .start_request("turn/steer", turn_steer_params(&tid_str, &turn_id, text))
            {
                Ok(pending) => pending,
                Err(err) => {
                    let clean = redact_token(&err.message, self.secret.as_ref());
                    return LiveSteerOutcome::DefiniteRefusal {
                        reason: format!("codex turn/steer not sent: {clean}"),
                        latch_session_off: false,
                    };
                }
            }
        };
        match pending.wait().await {
            Ok(val) => {
                if val.get("accepted").and_then(Value::as_bool) == Some(false) {
                    LiveSteerOutcome::DefiniteRefusal {
                        reason: "codex declined mid-turn steer".into(),
                        latch_session_off: false,
                    }
                } else {
                    LiveSteerOutcome::Accepted
                }
            }
            Err(err) => {
                let clean = redact_token(&err.message, self.secret.as_ref());
                match err.code {
                    METHOD_NOT_FOUND => {
                        self.live_steer_disabled
                            .store(true, std::sync::atomic::Ordering::Release);
                        self.turn_id_ready.notify_waiters();
                        LiveSteerOutcome::DefiniteRefusal {
                            reason: format!("codex turn/steer unsupported (-32601): {clean}"),
                            latch_session_off: true,
                        }
                    }
                    INVALID_PARAMS | -32600 => LiveSteerOutcome::DefiniteRefusal {
                        reason: format!("codex turn/steer refused ({}): {clean}", err.code),
                        latch_session_off: false,
                    },
                    _ => LiveSteerOutcome::Indeterminate {
                        reason: format!("codex turn/steer indeterminate ({}): {clean}", err.code),
                    },
                }
            }
        }
    }

    pub async fn steer(&self, text: &str) -> Result<ExternalHarnessSteerResult> {
        if self.draining.load(std::sync::atomic::Ordering::Acquire) {
            return Err(HarnessError::Disabled(
                "harness 'codex' is draining and cannot accept steers".into(),
            ));
        }
        let turn_id = match self
            .turn_mgr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_for_steer()
        {
            SteerTurnLookup::Idle => return Ok(ExternalHarnessSteerResult::Idle),
            SteerTurnLookup::Starting => {
                return Err(HarnessError::Protocol(
                    "codex turn is still starting; retry steer shortly".into(),
                ));
            }
            SteerTurnLookup::Ready(tid) => tid,
        };
        let tid_str = self.thread_id();
        self.out
            .request("turn/steer", turn_steer_params(&tid_str, &turn_id, text))
            .await
            .map_err(|e| {
                HarnessError::Protocol(format!(
                    "codex turn/steer failed: {}",
                    redact_token(&e.message, self.secret.as_ref())
                ))
            })?;
        Ok(ExternalHarnessSteerResult::InjectedMidTurn)
    }

    /// Cancel the active turn via `turn/interrupt`.
    pub async fn cancel_turn(&self) {
        self.turn_mgr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel_active();
        self.turn_id_ready.notify_waiters();
        self.send_interrupt_once().await;
    }

    /// Interrupt the current turn and start a fresh turn with `text`.
    pub async fn interrupt_and_send(
        &self,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<ExternalHarnessTurnResult> {
        self.cancel_turn().await;
        self.prompt(text, cancel).await
    }

    async fn send_interrupt_once(&self) {
        let turn_id = self
            .turn_mgr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_interrupt_turn_id();
        if let Some(turn_id) = turn_id {
            let tid_str = self.thread_id();
            let _ = tokio::time::timeout(
                Duration::from_secs(3),
                self.out
                    .request("turn/interrupt", turn_interrupt_params(&tid_str, &turn_id)),
            )
            .await;
        }
    }

    /// Immediately revoke the relay token, cancel active work, close stdio, and
    /// terminate the `codex app-server` process group even while another
    /// reference is in flight.
    pub async fn terminate(&self) {
        if let Some(rev) = &self.revoker {
            rev.revoke();
        }
        self.turn_mgr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel_active();
        self.session_cancel.cancel();
        self.out.send_stop_sentinel();
        self.out.close();
        if let Some(mut proc) = self.process.lock().await.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = proc.shutdown();
            })
            .await;
        }
    }

    /// Revoke relay token, unsubscribe thread while transport is still live,
    /// then cancel session and shut down `codex app-server` off async workers.
    pub async fn shutdown(mut self) {
        if let Some(rev) = self.revoker.take() {
            rev.revoke();
        }
        let tid_str = self.thread_id();
        if !tid_str.is_empty() && !self.out.is_closed() && !self.session_cancel.is_cancelled() {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                self.out
                    .request("thread/unsubscribe", json!({ "threadId": tid_str })),
            )
            .await;
        }
        self.session_cancel.cancel();
        self.out.send_stop_sentinel();
        self.out.close();
        if let Some(handle) = self.writer_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        if let Some(mut proc) = self.process.lock().await.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = proc.shutdown();
            })
            .await;
        }
        if let Some(handle) = self.reader_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(7), handle).await;
        }
    }
}

impl Drop for CodexSession {
    fn drop(&mut self) {
        if let Some(rev) = self.revoker.take() {
            rev.revoke();
        }
        self.session_cancel.cancel();
        self.out.close();
        self.out.send_stop_sentinel();
    }
}

struct CodexReaderCtx {
    out: Arc<Out>,
    bridge: Arc<PermissionBridge>,
    events_tx: HarnessEventSink,
    thread_id: Arc<Mutex<String>>,
    turn_mgr: Arc<Mutex<CodexTurnManager>>,
    turn_id_ready: Arc<Notify>,
    notif_lock: Arc<AsyncMutex<()>>,
    turn_not_gated: Arc<Mutex<TurnNotGatedBuffer>>,
    turn_output: Arc<Mutex<TurnOutputSink>>,
    session_cancel: CancellationToken,
    secret: Option<RelayToken>,
    revoker: Option<RelayRevoker>,
    callbacks_sem: Arc<Semaphore>,
}

fn matches_active_thread(ctx: &CodexReaderCtx, params: &Value) -> bool {
    let expected = ctx.thread_id.lock().unwrap_or_else(|e| e.into_inner());
    if expected.is_empty() {
        return false;
    }
    match params.get("threadId").and_then(Value::as_str) {
        Some(got) if !got.is_empty() => got == expected.as_str(),
        _ => false,
    }
}

async fn dispatch_codex_inbound(ctx: &CodexReaderCtx, frame: Value, callbacks: &mut JoinSet<()>) {
    let has_method = frame.get("method").and_then(Value::as_str).is_some();
    let has_id = frame.get("id").is_some_and(|v| !v.is_null());

    // Always resolve JSON-RPC responses immediately before any lock acquisition
    // so `turn/start` responses are never delayed by notification ordering.
    if !has_method && has_id {
        ctx.out.on_response(&frame);
        return;
    }

    let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
    let params = frame.get("params").cloned().unwrap_or(Value::Null);

    if has_id {
        let id = frame["id"].clone();
        if !matches_active_thread(ctx, &params) {
            ctx.out.fail(
                &id,
                RpcError::params("approval missing or mismatched threadId"),
            );
            return;
        }
        let Some(req_turn_id) = parse_turn_id(&params) else {
            ctx.out
                .fail(&id, RpcError::params("approval missing turnId"));
            return;
        };

        let check = ctx
            .turn_mgr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .check_approval(&req_turn_id);
        let (wait_for_id, turn_cancel) = match check {
            ApprovalDecisionCheck::Accept(cancel) => (false, cancel),
            ApprovalDecisionCheck::WaitForTurnId(cancel) => (true, cancel),
            ApprovalDecisionCheck::Reject(reason) => {
                ctx.out.fail(&id, RpcError::params(reason));
                return;
            }
        };

        if !wait_for_id && let Some(item_id) = extract_approval_item_id(&params) {
            ctx.bridge.mark_gated(&item_id);
        }

        let Ok(permit) = ctx.callbacks_sem.clone().try_acquire_owned() else {
            ctx.out.fail(
                &id,
                RpcError::internal("too many concurrent approval callbacks"),
            );
            return;
        };
        let out = Arc::clone(&ctx.out);
        let bridge = Arc::clone(&ctx.bridge);
        let events_tx = ctx.events_tx.clone();
        let turn_mgr = Arc::clone(&ctx.turn_mgr);
        let turn_id_ready = Arc::clone(&ctx.turn_id_ready);
        let session_cancel = ctx.session_cancel.clone();
        let secret = ctx.secret.clone();
        let method_owned = method.to_owned();
        callbacks.spawn(async move {
            let _permit = permit;
            let combined = turn_cancel.child_token();
            let combined_for_watch = combined.clone();
            let session_for_watch = session_cancel.clone();
            let watch = tokio::spawn(async move {
                session_for_watch.cancelled().await;
                combined_for_watch.cancel();
            });

            if wait_for_id {
                // Defer approval evaluation until `turn/start` response sets
                // the authoritative `turn_id`.
                let accepted = loop {
                    let notified = turn_id_ready.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if combined.is_cancelled() {
                        break Err("approval cancelled before turn established");
                    }
                    let decision = turn_mgr
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .check_approval(&req_turn_id);
                    match decision {
                        ApprovalDecisionCheck::Accept(_) => break Ok(()),
                        ApprovalDecisionCheck::Reject(reason) => break Err(reason),
                        ApprovalDecisionCheck::WaitForTurnId(_) => {}
                    }
                    tokio::select! {
                        biased;
                        _ = combined.cancelled() => break Err("approval cancelled before turn established"),
                        _ = &mut notified => {}
                    }
                };
                if let Err(reason) = accepted {
                    watch.abort();
                    out.fail(&id, RpcError::params(reason));
                    return;
                }
                if let Some(item_id) = extract_approval_item_id(&params) {
                    bridge.mark_gated(&item_id);
                }
            }

            let reply = handle_approval_request(
                &method_owned,
                &params,
                &bridge,
                &events_tx,
                secret.as_ref(),
                &combined,
            )
            .await;
            watch.abort();
            out.reply(&id, reply);
        });
        return;
    }

    // Session-level non-turn notice (e.g. `mcpServer/startupFailed`) does not
    // carry a turn ID or mutate turn state.
    if method == "mcpServer/startupFailed" {
        let notif = parse_notification_with_secret(method, &params, ctx.secret.as_ref(), |id| {
            ctx.bridge.is_gated(id)
        });
        if let CodexNotification::Notice(message) = notif {
            let message = ctx
                .turn_output
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .redact_str(&message);
            ctx.events_tx.emit(ExternalHarnessEvent::Notice { message });
        }
        return;
    }

    if !matches_active_thread(ctx, &params) {
        return;
    }

    // Serialize live notifications with startup buffer replay so deltas cannot reorder.
    let _order = ctx.notif_lock.lock().await;
    let notif = parse_notification_with_secret(method, &params, ctx.secret.as_ref(), |id| {
        ctx.bridge.is_gated(id)
    });
    if apply_codex_notification(
        &ctx.bridge,
        &ctx.events_tx,
        &ctx.turn_mgr,
        &ctx.turn_id_ready,
        &ctx.turn_output,
        &ctx.turn_not_gated,
        notif,
    ) {
        ctx.events_tx.emit(ExternalHarnessEvent::Error {
            message: "codex startup notification buffer overflow".into(),
        });
        ctx.turn_mgr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close_on_eof();
        ctx.turn_id_ready.notify_waiters();
        if let Some(rev) = &ctx.revoker {
            rev.revoke();
        }
        ctx.session_cancel.cancel();
        ctx.out.close();
    }
}

/// Applies one decoded Codex notification. Returns `true` if the startup
/// notification buffer overflowed (caller must fail closed immediately).
fn apply_codex_notification(
    bridge: &PermissionBridge,
    events_tx: &HarnessEventSink,
    turn_mgr: &Mutex<CodexTurnManager>,
    turn_id_ready: &Notify,
    turn_output: &Mutex<TurnOutputSink>,
    turn_not_gated: &Mutex<TurnNotGatedBuffer>,
    notif: CodexNotification,
) -> bool {
    match notif {
        // `turn/started` never establishes the expected turn ID; only the
        // authoritative `turn/start` RPC response does.
        CodexNotification::TurnStarted { .. } => false,
        CodexNotification::TurnCompleted { turn_id, status } => {
            let outcome = turn_mgr
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .handle_turn_completed(&turn_id, status);
            match outcome {
                TurnCompletedOutcome::Completed(_stop_reason) => {
                    // `CodexSession::prompt` emits `ExternalHarnessEvent::TurnCompleted`
                    // AFTER flushing remaining deltas and pending not-gated actions.
                    turn_id_ready.notify_waiters();
                    false
                }
                TurnCompletedOutcome::Buffered | TurnCompletedOutcome::Ignored => false,
                TurnCompletedOutcome::BufferOverflow => true,
            }
        }
        CodexNotification::TextDelta { turn_id, text } => {
            let outcome = turn_mgr
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .accept_or_buffer(
                    &turn_id,
                    CodexNotification::TextDelta {
                        turn_id: turn_id.clone(),
                        text: text.clone(),
                    },
                );
            match outcome {
                BufferOutcome::Accepted => {
                    let outputs = turn_output
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .on_text_chunk(&text);
                    outputs.emit(events_tx);
                    false
                }
                BufferOutcome::Buffered | BufferOutcome::Ignored => false,
                BufferOutcome::BufferOverflow => true,
            }
        }
        CodexNotification::ThinkingDelta { turn_id, text } => {
            let outcome = turn_mgr
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .accept_or_buffer(
                    &turn_id,
                    CodexNotification::ThinkingDelta {
                        turn_id: turn_id.clone(),
                        text: text.clone(),
                    },
                );
            match outcome {
                BufferOutcome::Accepted => {
                    let outputs = turn_output
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .on_thinking_chunk(&text);
                    outputs.emit(events_tx);
                    false
                }
                BufferOutcome::Buffered | BufferOutcome::Ignored => false,
                BufferOutcome::BufferOverflow => true,
            }
        }
        CodexNotification::ToolItem { turn_id, call } => {
            let outcome = turn_mgr
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .accept_or_buffer(
                    &turn_id,
                    CodexNotification::ToolItem {
                        turn_id: turn_id.clone(),
                        call: call.clone(),
                    },
                );
            match outcome {
                BufferOutcome::Accepted => {
                    // Correlate against `PermissionBridge` with private raw tool_call_id
                    // before redacting all outbound fields.
                    let tool_identity = crate::acp_client::parse::extract_tool_identity(
                        call.title(),
                        call.raw_input(),
                        None,
                    );
                    let relay_tool = crate::acp_client::parse::extract_relay_tool_name(
                        call.title(),
                        call.raw_input(),
                        None,
                    );
                    let input_digest =
                        crate::permission::InputDigest::from_option(call.raw_input());
                    let relay_args_digest = if relay_tool.is_some() {
                        call.raw_input()
                            .and_then(|v| v.get("arguments"))
                            .and_then(crate::permission::canonical_json_digest)
                    } else {
                        None
                    };
                    let raw_not_gated = bridge.observe_tool_call_with_context(
                        call.tool_call_id(),
                        &tool_identity,
                        call.title(),
                        call.kind(),
                        call.status(),
                        None,
                        None,
                        Path::new(""),
                        &[],
                        false,
                        input_digest,
                        None,
                        relay_tool,
                        relay_args_digest,
                    );
                    let gated = bridge.is_gated(call.tool_call_id());
                    let call = (*call).with_gated(gated);
                    let (flushed, call, not_gated) = {
                        let mut sink = turn_output.lock().unwrap_or_else(|e| e.into_inner());
                        let flushed = sink.on_tool_boundary();
                        (
                            flushed,
                            sink.redact_tool_call(call),
                            raw_not_gated.map(|ng| sink.redact_not_gated(ng)),
                        )
                    };
                    flushed.emit(events_tx);
                    if let Some(not_gated) = not_gated {
                        turn_not_gated
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .record(not_gated.clone());
                        events_tx.emit(not_gated.into_event());
                    }
                    events_tx.emit(call.into_event());
                    false
                }
                BufferOutcome::Buffered | BufferOutcome::Ignored => false,
                BufferOutcome::BufferOverflow => true,
            }
        }
        CodexNotification::TokenUsage { turn_id, snapshot } => {
            let outcome = if let Some(tid) = turn_id {
                turn_mgr
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .accept_or_buffer(
                        &tid,
                        CodexNotification::TokenUsage {
                            turn_id: Some(tid.clone()),
                            snapshot: snapshot.clone(),
                        },
                    )
            } else {
                BufferOutcome::Accepted
            };
            match outcome {
                BufferOutcome::Accepted => {
                    let maybe_usage = turn_mgr
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record_token_usage(&snapshot);
                    if let Some(usage) = maybe_usage {
                        events_tx.emit(usage.into_event());
                    }
                    false
                }
                BufferOutcome::Buffered | BufferOutcome::Ignored => false,
                BufferOutcome::BufferOverflow => true,
            }
        }
        CodexNotification::Notice(message) => {
            let message = turn_output
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .redact_str(&message);
            events_tx.emit(ExternalHarnessEvent::Notice { message });
            false
        }
        CodexNotification::Ignored => false,
    }
}

fn append_stderr(err: HarnessError, stderr: &str) -> HarnessError {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        return err;
    }
    match err {
        HarnessError::Startup(msg) => HarnessError::Startup(format!("{msg} (stderr: {trimmed})")),
        HarnessError::Timeout(msg) => HarnessError::Timeout(format!("{msg} (stderr: {trimmed})")),
        other => other,
    }
}
