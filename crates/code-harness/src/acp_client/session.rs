//! Live ACP v1 client session: fail-closed handshake, bounded inbound/outbound/event
//! queues, race-free steering & AGY steer draining, atomic cancellation across
//! queued prompts, immediate token revocation on EOF, and non-blocking teardown.

use crate::{
    acp_client::{
        parse::{
            ParsedSessionUpdateRaw, extract_command_from_input, extract_exec_cwd_from_input,
            extract_relay_tool_name, extract_tool_call_content, extract_tool_identity,
            parse_initialize_result_for_plan, parse_new_session_result, parse_permission_request,
            parse_session_update_raw_with_secret, refine_tool_call_kind,
        },
        tool_cache::{PermissionSeed, ToolCallMetaCache},
    },
    client_fs::ClientFsHandler,
    permission::{InputDigest, PermissionBridge, canonical_json_digest, content_sha256},
    process::HarnessProcess,
    relay::{RelayRevoker, acp_mcp_server_entry},
    spec::{
        LaunchPlan, client_capabilities_with_fs, preferred_ask_mode, session_new_meta_with_options,
    },
    types::{
        HarnessCapabilities, HarnessError, HarnessEvent, HarnessEventSink,
        HarnessPermissionDecision, HarnessToolCall, NotGatedAction, RELAY_SERVER_NAME,
        RelayConnectionInfo, RelayToken, Result, SteerMode, SteerOutcome, TurnNotGatedBuffer,
        TurnOutcome, TurnOutputSink, clip_untrusted_text, redact_token,
    },
};
use code_acp::{
    codec::{CLIENT_MAX_FRAME_BYTES, LineReader},
    rpc::{INVALID_PARAMS, METHOD_NOT_FOUND, Out, RpcError},
};
use code_config::HarnessKind;
use code_engine::harness_api::{LiveSteerOutcome, LiveSteerReadiness};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    sync::{Mutex as AsyncMutex, Notify, Semaphore, mpsc},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

const MAX_INBOUND_QUEUE: usize = 64;
const MAX_OUTBOUND_QUEUE: usize = 64;
const MAX_OUTBOUND_QUEUED_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONCURRENT_CALLBACKS: usize = 16;
const AGY_STEER_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct TurnState {
    active: bool,
    draining: bool,
    live_steer_disabled: bool,
    queued_steers: VecDeque<String>,
    cancel: Option<CancellationToken>,
    cancel_sent: bool,
    agy_steers: VecDeque<JoinHandle<Result<()>>>,
    agy_dispatched: bool,
}

struct AbortHandlesOnDrop(VecDeque<JoinHandle<Result<()>>>);

impl Drop for AbortHandlesOnDrop {
    fn drop(&mut self) {
        for h in self.0.drain(..) {
            h.abort();
        }
    }
}

/// Active external harness session speaking ACP v1 over stdio.
pub struct AcpSession {
    harness_name: String,
    kind: Option<HarnessKind>,
    session_id: String,
    capabilities: HarnessCapabilities,
    out: Arc<Out>,
    process: Arc<AsyncMutex<Option<HarnessProcess>>>,
    stderr_fallback: Arc<Mutex<String>>,
    events_tx: HarnessEventSink,
    turn_state: Arc<Mutex<TurnState>>,
    turn_ready: Arc<Notify>,
    turn_not_gated: Arc<Mutex<TurnNotGatedBuffer>>,
    turn_output: Arc<Mutex<TurnOutputSink>>,
    usage_tracker: Arc<Mutex<super::usage::AcpUsageTracker>>,
    bridge: Arc<PermissionBridge>,
    prompt_lock: AsyncMutex<()>,
    reader_task: Option<JoinHandle<()>>,
    writer_task: Option<JoinHandle<()>>,
    session_cancel: CancellationToken,
    secret: Option<RelayToken>,
    revoker: Option<RelayRevoker>,
}

impl AcpSession {
    /// Spawn the harness process, perform ACP `initialize` + `session/new`,
    /// and enforce ask-everything mode (failing closed if it cannot be set).
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        plan: &LaunchPlan,
        cwd: &Path,
        relay: Option<&RelayConnectionInfo>,
        revoker: Option<RelayRevoker>,
        extra_env: &[(&str, &str)],
        startup_timeout: Duration,
        bridge: Arc<PermissionBridge>,
        client_fs: Arc<ClientFsHandler>,
        events_tx: impl Into<HarnessEventSink>,
    ) -> Result<(Self, HarnessCapabilities)> {
        let events_tx = events_tx.into();
        let harness_name = plan.name().to_owned();
        let kind = plan.kind();
        let ask_option_hint = plan.ask_permission_option().map(ToOwned::to_owned);
        let secret = relay.map(|r| r.token().clone());
        let (process, io) = HarnessProcess::spawn(plan, cwd, extra_env, secret.clone())?;
        let (stdin_std, stdout) = io.into_parts();
        let mut stdin = tokio::process::ChildStdin::from_std(stdin_std).map_err(|e| {
            HarnessError::Startup(format!("failed to register async ACP stdin pipe: {e}"))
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
        let turn_state = Arc::new(Mutex::new(TurnState::default()));
        let turn_ready = Arc::new(Notify::new());
        let turn_not_gated = Arc::new(Mutex::new(TurnNotGatedBuffer::new()));
        let turn_output = Arc::new(Mutex::new(TurnOutputSink::new(secret.clone())));
        let usage_tracker = Arc::new(Mutex::new(super::usage::AcpUsageTracker::default()));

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
            .name(format!("acp-reader-{harness_name}"))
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
                HarnessError::Startup(format!("failed to start ACP reader thread: {e}"))
            })?;

        let reader_ctx = ReaderContext {
            harness_name: harness_name.clone(),
            cwd: cwd.to_path_buf(),
            ask_option_hint,
            out: Arc::clone(&out),
            bridge: Arc::clone(&bridge),
            client_fs: Arc::clone(&client_fs),
            events_tx: events_tx.clone(),
            turn_state: Arc::clone(&turn_state),
            turn_not_gated: Arc::clone(&turn_not_gated),
            turn_output: Arc::clone(&turn_output),
            usage_tracker: Arc::clone(&usage_tracker),
            tool_calls: Mutex::new(ToolCallMetaCache::new(secret.clone())),
            session_cancel: session_cancel.clone(),
            secret: secret.clone(),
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
                    _ = reader_ctx.session_cancel.cancelled() => break,
                    _ = reader_ctx.out.wait_closed() => break,
                    next = frame_rx.recv() => match next {
                        Some(v) => v,
                        None => break,
                    },
                };
                match item {
                    Ok(frame) => dispatch_inbound(&reader_ctx, frame, &mut callbacks),
                    Err(msg) => {
                        let clean = redact_token(&msg, reader_ctx.secret.as_ref());
                        reader_ctx
                            .events_tx
                            .emit(HarnessEvent::Error { message: clean });
                        break;
                    }
                }
            }
            if let Some(rev) = revoker_for_eof {
                rev.revoke();
            }
            reader_ctx.session_cancel.cancel();
            reader_ctx.out.close();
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

        let mut session = Self {
            harness_name: harness_name.clone(),
            kind,
            session_id: String::new(),
            capabilities: HarnessCapabilities::new(
                harness_name.clone(),
                harness_name.clone(),
                None,
                SteerMode::EndOfTurnQueue,
                false,
                client_fs.allow_read(),
                client_fs.allow_write(),
            ),
            out,
            process,
            stderr_fallback,
            events_tx,
            turn_state,
            turn_ready,
            turn_not_gated,
            turn_output,
            usage_tracker,
            bridge,
            prompt_lock: AsyncMutex::new(()),
            reader_task: Some(reader_task),
            writer_task: Some(writer_task),
            session_cancel,
            secret,
            revoker,
        };

        let handshake =
            tokio::time::timeout(startup_timeout, session.handshake(plan, cwd, relay)).await;
        match handshake {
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
                        "{harness_name} ACP handshake exceeded {}s",
                        startup_timeout.as_secs()
                    )),
                    &stderr,
                ))
            }
        }
    }

    async fn handshake(
        &mut self,
        plan: &LaunchPlan,
        cwd: &Path,
        relay: Option<&RelayConnectionInfo>,
    ) -> Result<HarnessCapabilities> {
        let init_params = json!({
            "protocolVersion": 1,
            "clientCapabilities": client_capabilities_with_fs(
                plan.read_text_file(),
                plan.write_text_file(),
            ),
            "clientInfo": {
                "name": "cockpit-code",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let init_res = self
            .out
            .request("initialize", init_params)
            .await
            .map_err(|e| {
                HarnessError::Startup(format!(
                    "ACP initialize failed: {}",
                    redact_token(&e.message, self.secret.as_ref())
                ))
            })?;
        let init_info = parse_initialize_result_for_plan(plan, &init_res);
        self.capabilities = init_info.capabilities().clone();

        let mut mcp_servers = Vec::new();
        if let Some(info) = relay
            && init_info.should_send_http_mcp(self.kind)
        {
            mcp_servers.push(acp_mcp_server_entry(info));
        }

        let mut new_params = json!({
            "cwd": cwd.to_string_lossy(),
            "mcpServers": mcp_servers,
        });
        if let Some(meta) =
            session_new_meta_with_options(self.kind, plan.is_toolless(), plan.is_read_only_scope())
        {
            new_params["_meta"] = meta;
        }
        let new_res = self
            .out
            .request("session/new", new_params)
            .await
            .map_err(|e| {
                HarnessError::Startup(format!(
                    "ACP session/new failed: {}",
                    redact_token(&e.message, self.secret.as_ref())
                ))
            })?;
        let sess_info = parse_new_session_result(&new_res).ok_or_else(|| {
            HarnessError::Protocol("ACP session/new response missing sessionId".into())
        })?;
        self.session_id = sess_info.session_id().to_owned();

        // Fail-closed ask-mode enforcement: built-ins with a required ask mode
        // MUST enter it; custom harnesses with an `askPermissionOption` that
        // matches an advertised ACP mode also switch into it fail-closed.
        let required_mode = self.kind.and_then(preferred_ask_mode).or_else(|| {
            plan.ask_permission_option()
                .filter(|opt| sess_info.has_mode(opt))
        });
        if let Some(ask_mode) = required_mode
            && sess_info.current_mode() != Some(ask_mode)
        {
            self.out
                .request(
                    "session/set_mode",
                    json!({
                        "sessionId": self.session_id,
                        "modeId": ask_mode,
                    }),
                )
                .await
                .map_err(|e| {
                    HarnessError::Startup(format!(
                        "failed to enforce ask mode '{ask_mode}' for {}: {}",
                        self.harness_name,
                        redact_token(&e.message, self.secret.as_ref())
                    ))
                })?;
        }

        // Apply requested model if specified and different from current session model.
        if let Some(target_model) = plan.model()
            && sess_info.current_model() != Some(target_model)
        {
            let set_res = self
                .out
                .request(
                    "session/set_model",
                    json!({
                        "sessionId": self.session_id,
                        "modelId": target_model,
                    }),
                )
                .await;
            if let Err(err) = set_res {
                if let Some(opt_id) = sess_info.model_config_option_id() {
                    self.out
                        .request(
                            "session/set_config_option",
                            json!({
                                "sessionId": self.session_id,
                                "configId": opt_id,
                                "value": target_model,
                            }),
                        )
                        .await
                        .map_err(|e2| {
                            HarnessError::Startup(format!(
                                "failed to select model '{target_model}' for {}: {}",
                                self.harness_name,
                                redact_token(&e2.message, self.secret.as_ref())
                            ))
                        })?;
                } else {
                    return Err(HarnessError::Startup(format!(
                        "failed to select model '{target_model}' for {}: {}",
                        self.harness_name,
                        redact_token(&err.message, self.secret.as_ref())
                    )));
                }
            }
        }
        // Apply requested reasoning effort via ACP `session/set_config_option`
        // when the agent advertises a thought_level / reasoning_effort config option.
        if let Some(target_effort) = plan.effort()
            && sess_info.default_effort() != Some(target_effort)
            && let Some(opt_id) = sess_info.effort_config_option_id()
        {
            self.out
                .request(
                    "session/set_config_option",
                    json!({
                        "sessionId": self.session_id,
                        "configId": opt_id,
                        "value": target_effort,
                    }),
                )
                .await
                .map_err(|e| {
                    HarnessError::Startup(format!(
                        "failed to select effort '{target_effort}' for {}: {}",
                        self.harness_name,
                        redact_token(&e.message, self.secret.as_ref())
                    ))
                })?;
        }
        Ok(self.capabilities.clone())
    }

    pub fn harness_name(&self) -> &str {
        &self.harness_name
    }

    pub fn kind(&self) -> Option<HarnessKind> {
        self.kind
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn is_turn_active(&self) -> bool {
        self.turn_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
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
    /// (including synthetic overflow records) for lossless engine reconciliation
    /// on error or cancellation paths.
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
            self.events_tx.emit(HarnessEvent::NotGated(ng));
        }
        drained
    }

    /// Execute one prompt turn (plus any queued end-of-turn steers) under a
    /// single operation cancellation token and outer RAII drop guard.
    pub async fn prompt(&self, text: &str, cancel: &CancellationToken) -> Result<TurnOutcome> {
        let _guard = self.prompt_lock.lock().await;
        if cancel.is_cancelled() || self.session_cancel.is_cancelled() || self.out.is_closed() {
            return Err(HarnessError::Cancelled);
        }
        self.turn_not_gated
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.bridge.clear_turn_credits();

        // Single cancellation token covers the entire prompt + queued-steer + AGY-drain cycle.
        let op_cancel = cancel.child_token();
        self.turn_output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset();
        let (mut current_pending, mut current_prompt_seq) = {
            let mut st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
            let mut tracker = self.usage_tracker.lock().unwrap_or_else(|e| e.into_inner());
            tracker.reset_turn();
            let pending = self
                .out
                .start_request_owned(
                    "session/prompt",
                    json!({
                        "sessionId": self.session_id,
                        "prompt": [{ "type": "text", "text": text }],
                    }),
                )
                .map_err(|e| {
                    if op_cancel.is_cancelled() || self.session_cancel.is_cancelled() {
                        HarnessError::Cancelled
                    } else {
                        HarnessError::Protocol(format!(
                            "ACP session/prompt error {}: {}",
                            e.code,
                            redact_token(&e.message, self.secret.as_ref())
                        ))
                    }
                })?;
            let seq = tracker.begin_prompt();
            drop(tracker);
            st.active = true;
            st.cancel = Some(op_cancel.clone());
            st.cancel_sent = false;
            st.queued_steers.clear();
            for h in st.agy_steers.drain(..) {
                h.abort();
            }
            st.agy_dispatched = false;
            (pending, seq)
        };
        self.turn_ready.notify_waiters();

        struct PromptDropGuard<'a> {
            turn_state: &'a Mutex<TurnState>,
            turn_ready: &'a Notify,
            turn_output: &'a Mutex<TurnOutputSink>,
            events_tx: &'a HarnessEventSink,
            op_cancel: CancellationToken,
            session_cancel: &'a CancellationToken,
            out: &'a Out,
            revoker: Option<&'a RelayRevoker>,
            session_id: &'a str,
            completed: bool,
        }
        impl Drop for PromptDropGuard<'_> {
            fn drop(&mut self) {
                self.op_cancel.cancel();
                {
                    let mut st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
                    st.active = false;
                    st.cancel = None;
                    st.cancel_sent = false;
                    st.queued_steers.clear();
                    for h in st.agy_steers.drain(..) {
                        h.abort();
                    }
                    st.agy_dispatched = false;
                }
                self.turn_ready.notify_waiters();
                if !self.completed {
                    let (_, final_outputs) = self
                        .turn_output
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .finish_turn();
                    final_outputs.emit(self.events_tx);
                    if !self.session_id.is_empty() {
                        let _ = self
                            .out
                            .try_notify("session/cancel", json!({ "sessionId": self.session_id }));
                    }
                    if let Some(rev) = self.revoker {
                        rev.revoke();
                    }
                    self.session_cancel.cancel();
                    self.out.close();
                    self.out.send_stop_sentinel();
                }
            }
        }
        let mut prompt_guard = PromptDropGuard {
            turn_state: &self.turn_state,
            turn_ready: &self.turn_ready,
            turn_output: &self.turn_output,
            events_tx: &self.events_tx,
            op_cancel: op_cancel.clone(),
            session_cancel: &self.session_cancel,
            out: &self.out,
            revoker: self.revoker.as_ref(),
            session_id: &self.session_id,
            completed: false,
        };

        let mut combined_text = String::new();
        let mut combined_not_gated = Vec::new();
        let mut combined_denials = Vec::new();

        loop {
            let stop_reason = self
                .await_single_prompt(current_pending, current_prompt_seq, &op_cancel)
                .await?;

            // Unified loop: drain any in-flight `agy` concurrent steer handles under
            // cancellation-safe ownership (`AbortHandlesOnDrop`), then atomically
            // recheck BOTH `agy_steers` and `queued_steers` under `turn_state` before
            // snapshotting final output or becoming idle.
            let next_steer: Option<String> = loop {
                let mut batch = AbortHandlesOnDrop({
                    let mut st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
                    std::mem::take(&mut st.agy_steers)
                });
                while let Some(handle) = batch.0.front_mut() {
                    let awaited = tokio::select! {
                        biased;
                        _ = op_cancel.cancelled() => {
                            self.send_cancel_once();
                            return Err(HarnessError::Cancelled);
                        }
                        _ = self.session_cancel.cancelled() => {
                            self.send_cancel_once();
                            return Err(HarnessError::Cancelled);
                        }
                        res = tokio::time::timeout(AGY_STEER_DRAIN_TIMEOUT, handle) => {
                            match res {
                                Ok(joined) => joined,
                                Err(_) => {
                                    self.send_cancel_once();
                                    self.events_tx.emit(HarnessEvent::Error {
                                        message: "agy mid-turn steer timed out during drain".into(),
                                    });
                                    return Err(HarnessError::Timeout(
                                        "agy mid-turn steer timed out during drain".into(),
                                    ));
                                }
                            }
                        }
                    };
                    let _ = batch.0.pop_front();
                    if let Ok(Err(err)) = awaited {
                        self.events_tx.emit(HarnessEvent::Error {
                            message: err.to_string(),
                        });
                    }
                }
                drop(batch);

                // Atomically check both queues under `turn_state` BEFORE snapshotting
                // or marking the turn idle.
                let mut st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
                let stop = stop_reason == "cancelled"
                    || op_cancel.is_cancelled()
                    || self.session_cancel.is_cancelled();
                if stop {
                    let had_unconfirmed_agy = st.agy_dispatched || !st.agy_steers.is_empty();
                    st.queued_steers.clear();
                    for h in st.agy_steers.drain(..) {
                        h.abort();
                    }
                    st.active = false;
                    st.cancel = None;
                    st.cancel_sent = false;
                    if had_unconfirmed_agy {
                        return Err(HarnessError::Cancelled);
                    }
                    break None;
                }
                if !st.agy_steers.is_empty() {
                    continue;
                }
                st.agy_dispatched = false;
                if let Some(next_text) = st.queued_steers.pop_front() {
                    st.cancel_sent = false;
                    break Some(next_text);
                }
                st.active = false;
                st.cancel = None;
                st.cancel_sent = false;
                break None;
            };

            // Snapshot text & ungated actions AFTER all concurrent AGY steers settle
            // and queues have been checked atomically, flushing all buffered deltas
            // BEFORE emitting `TurnCompleted` so `ReplyEnd` never splits a trailing delta.
            let (chunk_text, final_outputs) = self
                .turn_output
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .finish_turn();
            final_outputs.emit(&self.events_tx);
            if !chunk_text.is_empty() {
                if !combined_text.is_empty() {
                    combined_text.push_str("\n\n");
                }
                combined_text.push_str(&chunk_text);
            }
            // Drain deferred not-gated audit records BEFORE every sub-prompt
            // `TurnCompleted` so unmatched `in_progress` tool calls from a
            // steered subturn are emitted before `ReplyEnd`.
            combined_not_gated.extend(self.take_pending_not_gated());
            combined_denials.extend(self.bridge.take_turn_denials());
            if let Some(steer_text) = next_steer {
                self.events_tx
                    .emit(HarnessEvent::TurnCompleted { stop_reason });
                if self.session_cancel.is_cancelled() || self.out.is_closed() {
                    return Err(HarnessError::Cancelled);
                }
                if op_cancel.is_cancelled() {
                    let safe_to_reuse = {
                        let mut st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
                        if !st.agy_dispatched && st.agy_steers.is_empty() {
                            st.active = false;
                            st.cancel = None;
                            true
                        } else {
                            false
                        }
                    };
                    if safe_to_reuse {
                        prompt_guard.completed = true;
                    }
                    return Err(HarnessError::Cancelled);
                }
                self.turn_output
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reset();
                let (pending, next_seq) = {
                    let _st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
                    let mut tracker = self.usage_tracker.lock().unwrap_or_else(|e| e.into_inner());
                    tracker.reset_turn();
                    let pending = self
                        .out
                        .start_request_owned(
                            "session/prompt",
                            json!({
                                "sessionId": self.session_id,
                                "prompt": [{ "type": "text", "text": steer_text }],
                            }),
                        )
                        .map_err(|e| {
                            if op_cancel.is_cancelled() || self.session_cancel.is_cancelled() {
                                HarnessError::Cancelled
                            } else {
                                HarnessError::Protocol(format!(
                                    "ACP session/prompt error {}: {}",
                                    e.code,
                                    redact_token(&e.message, self.secret.as_ref())
                                ))
                            }
                        })?;
                    (pending, tracker.begin_prompt())
                };
                current_pending = pending;
                current_prompt_seq = next_seq;
                continue;
            }
            self.events_tx.emit(HarnessEvent::TurnCompleted {
                stop_reason: stop_reason.clone(),
            });
            op_cancel.cancel();
            prompt_guard.completed = true;
            return Ok(
                TurnOutcome::new(stop_reason, combined_text, combined_not_gated)
                    .with_denials(combined_denials),
            );
        }
    }

    async fn await_single_prompt(
        &self,
        pending: code_acp::rpc::OwnedPendingRequest,
        prompt_seq: u64,
        op_cancel: &CancellationToken,
    ) -> Result<String> {
        let req_fut = pending.wait();
        tokio::pin!(req_fut);

        let reply = tokio::select! {
            biased;
            res = &mut req_fut => res,
            _ = op_cancel.cancelled() => {
                self.send_cancel_once();
                match tokio::time::timeout(Duration::from_secs(5), &mut req_fut).await {
                    Ok(res) => res,
                    Err(_) => return Err(HarnessError::Cancelled),
                }
            }
            _ = self.session_cancel.cancelled() => {
                self.send_cancel_once();
                return Err(HarnessError::Cancelled);
            }
        };

        let res = reply.map_err(|e| {
            if op_cancel.is_cancelled() || self.session_cancel.is_cancelled() {
                HarnessError::Cancelled
            } else {
                HarnessError::Protocol(format!(
                    "ACP session/prompt error {}: {}",
                    e.code,
                    redact_token(&e.message, self.secret.as_ref())
                ))
            }
        })?;
        if let Some(usage) = crate::types::HarnessUsage::from_acp_prompt_response(&res)
            && let Some(reconciled) = self
                .usage_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .on_prompt_response_for(prompt_seq, usage)
        {
            self.events_tx.emit(HarnessEvent::Usage(reconciled));
        }
        let raw_stop_reason = res
            .get("stopReason")
            .or_else(|| res.get("stop_reason"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let stop_reason = redact_token(raw_stop_reason, self.secret.as_ref());
        Ok(stop_reason)
    }

    /// Steer the active turn atomically under `turn_state`.
    pub async fn steer(&self, text: &str) -> Result<SteerOutcome> {
        {
            let st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
            if st.draining {
                return Err(HarnessError::Disabled(format!(
                    "harness '{}' is draining and cannot accept steers",
                    self.harness_name
                )));
            }
        }
        match self.capabilities.steer_mode() {
            SteerMode::AcpSteering => {
                if !self.is_turn_active() {
                    return Ok(SteerOutcome::Idle);
                }
                let res = self
                    .out
                    .request(
                        "_session/steering",
                        json!({
                            "sessionId": self.session_id,
                            "prompt": [{ "type": "text", "text": text }],
                            "idleBehavior": "promptRequired",
                        }),
                    )
                    .await;
                if res.is_ok() {
                    return Ok(SteerOutcome::InjectedMidTurn);
                }
                let mut st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
                if st.draining {
                    return Err(HarnessError::Disabled(format!(
                        "harness '{}' is draining and cannot accept steers",
                        self.harness_name
                    )));
                }
                if st.active {
                    st.queued_steers.push_back(text.to_owned());
                    Ok(SteerOutcome::QueuedForEndOfTurn)
                } else {
                    Ok(SteerOutcome::Idle)
                }
            }
            SteerMode::AcpConcurrentPrompt => {
                let mut st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
                if st.draining {
                    return Err(HarnessError::Disabled(format!(
                        "harness '{}' is draining and cannot accept steers",
                        self.harness_name
                    )));
                }
                if !st.active
                    || st.cancel_sent
                    || self.session_cancel.is_cancelled()
                    || st
                        .cancel
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                {
                    return Ok(SteerOutcome::Idle);
                }
                let secret = self.secret.clone();
                let usage_tracker = Arc::clone(&self.usage_tracker);
                // Hold `usage_tracker` across outbound enqueue + `begin_prompt()`
                // (under `turn_state`, matching the strict `turn_state ->
                // usage_tracker -> out.pending` lock order) so sequence order
                // matches FIFO wire order and inbound `usage_update` cannot race.
                let (pending, prompt_seq) = {
                    let mut tracker = usage_tracker.lock().unwrap_or_else(|e| e.into_inner());
                    let pending = self
                        .out
                        .start_request_owned(
                            "session/prompt",
                            json!({
                                "sessionId": self.session_id,
                                "prompt": [{ "type": "text", "text": text }],
                            }),
                        )
                        .map_err(|e| {
                            HarnessError::Protocol(format!(
                                "agy mid-turn steer failed: {}",
                                redact_token(&e.message, secret.as_ref())
                            ))
                        })?;
                    let seq = tracker.begin_prompt();
                    (pending, seq)
                };
                let events_tx = self.events_tx.clone();
                let handle = tokio::spawn(async move {
                    let res = pending.wait().await.map_err(|e| {
                        HarnessError::Protocol(format!(
                            "agy mid-turn steer failed: {}",
                            redact_token(&e.message, secret.as_ref())
                        ))
                    })?;
                    if let Some(usage) = crate::types::HarnessUsage::from_acp_prompt_response(&res)
                        && let Some(reconciled) = usage_tracker
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .on_prompt_response_for(prompt_seq, usage)
                    {
                        events_tx.emit(HarnessEvent::Usage(reconciled));
                    }
                    Ok(())
                });
                st.agy_dispatched = true;
                st.agy_steers.push_back(handle);
                Ok(SteerOutcome::InjectedMidTurn)
            }
            SteerMode::EndOfTurnQueue | SteerMode::CodexTurnSteer => {
                let mut st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
                if st.draining {
                    return Err(HarnessError::Disabled(format!(
                        "harness '{}' is draining and cannot accept steers",
                        self.harness_name
                    )));
                }
                if !st.active {
                    return Ok(SteerOutcome::Idle);
                }
                st.queued_steers.push_back(text.to_owned());
                Ok(SteerOutcome::QueuedForEndOfTurn)
            }
        }
    }

    /// Whether this live ACP session supports confirmed synchronous mid-turn
    /// steering via `_session/steering` (and has not latched it off).
    pub fn supports_confirmed_live_steer(&self) -> bool {
        self.capabilities.supports_confirmed_live_steer()
            && !self
                .turn_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .live_steer_disabled
    }

    /// Whether this live ACP session uses concurrent-prompt mid-turn steering
    /// (`SteerMode::AcpConcurrentPrompt`), which never uses `queued_steers`.
    pub fn supports_concurrent_prompt_steer(&self) -> bool {
        self.capabilities.steer_mode() == SteerMode::AcpConcurrentPrompt
    }

    /// Inspect current pre-dispatch readiness for confirmed live steering without
    /// writing any wire bytes.
    pub fn live_steer_readiness(&self) -> LiveSteerReadiness {
        let st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
        if !self.capabilities.supports_confirmed_live_steer() || st.live_steer_disabled {
            return LiveSteerReadiness::Unsupported;
        }
        if st.draining
            || st.cancel_sent
            || self.session_cancel.is_cancelled()
            || self.out.is_closed()
            || st
                .cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        {
            return LiveSteerReadiness::Unavailable;
        }
        if st.active {
            LiveSteerReadiness::Ready
        } else {
            LiveSteerReadiness::TurnStarting
        }
    }

    /// Wait deterministically via `Notify` until this session transitions out of
    /// [`LiveSteerReadiness::TurnStarting`].
    pub async fn wait_live_steer_ready(&self) {
        loop {
            let notified = self.turn_ready.notified();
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

    /// Attempt confirmed live mid-turn steering via ACP `_session/steering`
    /// with idempotency key `steer_id`. Never falls back to an internal queue.
    pub async fn steer_live(&self, text: &str, steer_id: &str) -> LiveSteerOutcome {
        let pending = {
            let st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
            if !self.capabilities.supports_confirmed_live_steer() || st.live_steer_disabled {
                return LiveSteerOutcome::DefiniteRefusal {
                    reason: format!(
                        "harness '{}' does not support confirmed mid-turn steering",
                        self.harness_name
                    ),
                    latch_session_off: true,
                };
            }
            if st.draining {
                return LiveSteerOutcome::DefiniteRefusal {
                    reason: format!("harness '{}' is draining", self.harness_name),
                    latch_session_off: false,
                };
            }
            if !st.active
                || st.cancel_sent
                || self.session_cancel.is_cancelled()
                || self.out.is_closed()
                || st
                    .cancel
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
            {
                return LiveSteerOutcome::DefiniteRefusal {
                    reason: format!(
                        "harness '{}' has no active steerable turn",
                        self.harness_name
                    ),
                    latch_session_off: false,
                };
            }
            // Register and enqueue synchronously while holding `turn_state` so
            // `clear_queued_steers()` cannot race between the drain check and write.
            match self.out.start_request(
                "_session/steering",
                json!({
                    "sessionId": self.session_id,
                    "prompt": [{ "type": "text", "text": text }],
                    "idleBehavior": "promptRequired",
                    "_meta": { "cockpitSteerId": steer_id },
                }),
            ) {
                Ok(pending) => pending,
                Err(err) => {
                    let clean = redact_token(&err.message, self.secret.as_ref());
                    return LiveSteerOutcome::DefiniteRefusal {
                        reason: format!("_session/steering not sent: {clean}"),
                        latch_session_off: false,
                    };
                }
            }
        };
        match pending.wait().await {
            Ok(val) => {
                if val.get("accepted").and_then(Value::as_bool) == Some(false) {
                    LiveSteerOutcome::DefiniteRefusal {
                        reason: format!("harness '{}' declined mid-turn steer", self.harness_name),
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
                        self.turn_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .live_steer_disabled = true;
                        self.turn_ready.notify_waiters();
                        LiveSteerOutcome::DefiniteRefusal {
                            reason: format!("_session/steering unsupported (-32601): {clean}"),
                            latch_session_off: true,
                        }
                    }
                    INVALID_PARAMS | -32600 => LiveSteerOutcome::DefiniteRefusal {
                        reason: format!("_session/steering refused ({}): {clean}", err.code),
                        latch_session_off: false,
                    },
                    _ => LiveSteerOutcome::Indeterminate {
                        reason: format!("_session/steering indeterminate ({}): {clean}", err.code),
                    },
                }
            }
        }
    }

    /// Mark draining and drop any queued end-of-turn steers (e.g. when a harness
    /// is disabled mid-session and enters drain-after-current-turn mode).
    pub fn clear_queued_steers(&self) {
        let mut st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
        st.draining = true;
        st.queued_steers.clear();
        drop(st);
        self.turn_ready.notify_waiters();
    }

    /// Cancel the currently running turn and drop any stale queued steers.
    pub fn cancel_turn(&self) {
        let should_send = {
            let mut st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
            st.queued_steers.clear();
            for h in st.agy_steers.drain(..) {
                h.abort();
            }
            if let Some(tok) = st.cancel.as_ref() {
                tok.cancel();
            }
            if st.active && !st.cancel_sent {
                st.cancel_sent = true;
                true
            } else {
                false
            }
        };
        if should_send {
            self.send_cancel_notification();
        }
        self.turn_ready.notify_waiters();
    }

    /// Interrupt the current turn (cancel it and clear stale queued steers),
    /// then run `text` as a fresh turn.
    pub async fn interrupt_and_send(
        &self,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<TurnOutcome> {
        self.cancel_turn();
        self.prompt(text, cancel).await
    }

    fn send_cancel_once(&self) {
        let should_send = {
            let mut st = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.cancel_sent {
                st.cancel_sent = true;
                true
            } else {
                false
            }
        };
        if should_send {
            self.send_cancel_notification();
        }
        self.turn_ready.notify_waiters();
    }

    fn send_cancel_notification(&self) {
        if !self.session_id.is_empty() {
            self.out
                .notify("session/cancel", json!({ "sessionId": self.session_id }));
        }
    }

    /// Immediately revoke the relay token, cancel active work, close stdio, and
    /// terminate the process group even while another reference is in flight.
    pub async fn terminate(&self) {
        if let Some(rev) = &self.revoker {
            rev.revoke();
        }
        self.session_cancel.cancel();
        self.cancel_turn();
        self.out.send_stop_sentinel();
        self.out.close();
        if let Some(mut proc) = self.process.lock().await.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = proc.shutdown();
            })
            .await;
        }
    }

    /// Revoke relay token, cancel callbacks, close stdio, and terminate process group
    /// without blocking Tokio async worker threads.
    pub async fn shutdown(mut self) {
        if let Some(rev) = self.revoker.take() {
            rev.revoke();
        }
        self.session_cancel.cancel();
        self.cancel_turn();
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

impl Drop for AcpSession {
    fn drop(&mut self) {
        if let Some(rev) = self.revoker.take() {
            rev.revoke();
        }
        self.session_cancel.cancel();
        self.out.close();
        self.out.send_stop_sentinel();
    }
}

struct ReaderContext {
    harness_name: String,
    cwd: PathBuf,
    ask_option_hint: Option<String>,
    out: Arc<Out>,
    bridge: Arc<PermissionBridge>,
    client_fs: Arc<ClientFsHandler>,
    events_tx: HarnessEventSink,
    turn_state: Arc<Mutex<TurnState>>,
    turn_not_gated: Arc<Mutex<TurnNotGatedBuffer>>,
    turn_output: Arc<Mutex<TurnOutputSink>>,
    usage_tracker: Arc<Mutex<super::usage::AcpUsageTracker>>,
    tool_calls: Mutex<ToolCallMetaCache>,
    session_cancel: CancellationToken,
    secret: Option<RelayToken>,
    callbacks_sem: Arc<Semaphore>,
}

fn dispatch_inbound(ctx: &ReaderContext, frame: Value, callbacks: &mut JoinSet<()>) {
    let has_method = frame.get("method").and_then(Value::as_str).is_some();
    let has_id = frame.get("id").is_some_and(|v| !v.is_null());

    if !has_method && has_id {
        ctx.out.on_response(&frame);
        return;
    }

    let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
    let params = frame.get("params").cloned().unwrap_or(Value::Null);

    if has_id {
        let id = frame["id"].clone();
        if method == "session/request_permission" {
            if let Some(tc_id) = params
                .get("toolCall")
                .or_else(|| params.get("tool_call"))
                .and_then(|tc| tc.get("toolCallId").or_else(|| tc.get("tool_call_id")))
                .and_then(Value::as_str)
            {
                ctx.bridge.mark_gated(tc_id);
            }
            if let Some(parsed) = parse_permission_request(&ctx.harness_name, &params) {
                let req = parsed.request();
                let kind_str = match req.kind() {
                    crate::permission::HarnessActionKind::Read => "read",
                    crate::permission::HarnessActionKind::Edit => "edit",
                    crate::permission::HarnessActionKind::Execute => "execute",
                    crate::permission::HarnessActionKind::Search => "search",
                    crate::permission::HarnessActionKind::Fetch => "fetch",
                    crate::permission::HarnessActionKind::Mcp => "mcp",
                    crate::permission::HarnessActionKind::Permissions => "permissions",
                    crate::permission::HarnessActionKind::Other => "other",
                };
                let exec_cwd = req.raw_input().and_then(extract_exec_cwd_from_input);
                let perm_tc = params.get("toolCall").or_else(|| params.get("tool_call"));
                let perm_meta_tool = perm_tc.and_then(|tc| {
                    tc.pointer("/_meta/claudeCode/toolName")
                        .or_else(|| tc.pointer("/_meta/toolName"))
                        .or_else(|| tc.pointer("/_meta/tool_name"))
                        .and_then(Value::as_str)
                });
                let (perm_content, perm_diff_paths) = perm_tc
                    .map(|tc| extract_tool_call_content(tc, ctx.secret.as_ref()))
                    .unwrap_or((None, Vec::new()));
                let perm_raw_output = perm_tc
                    .and_then(|tc| tc.get("rawOutput").or_else(|| tc.get("raw_output")))
                    .cloned();
                let mut seed_paths = req.paths().to_vec();
                for p in perm_diff_paths {
                    if !seed_paths.iter().any(|existing| existing == &p) {
                        seed_paths.push(p);
                    }
                }
                let tool_identity =
                    extract_tool_identity(req.title(), req.raw_input(), perm_meta_tool);
                ctx.bridge.record_gated_signature(
                    req.tool_call_id(),
                    &tool_identity,
                    kind_str,
                    req.command(),
                    exec_cwd.as_deref(),
                    &ctx.cwd,
                    req.paths(),
                    req.raw_input(),
                );
                ctx.tool_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .seed_permission(PermissionSeed {
                        id: req.tool_call_id(),
                        title: req.title(),
                        kind: kind_str,
                        paths: &seed_paths,
                        raw_input: req.raw_input(),
                        raw_output: perm_raw_output,
                        content: perm_content,
                        meta_tool_name: perm_meta_tool,
                    });
            }
        }

        let Ok(permit) = ctx.callbacks_sem.clone().try_acquire_owned() else {
            ctx.out.fail(
                &id,
                RpcError::internal("too many concurrent client callbacks"),
            );
            return;
        };
        let out = Arc::clone(&ctx.out);
        let bridge = Arc::clone(&ctx.bridge);
        let client_fs = Arc::clone(&ctx.client_fs);
        let events_tx = ctx.events_tx.clone();
        let harness_name = ctx.harness_name.clone();
        let cwd = ctx.cwd.clone();
        let ask_option_hint = ctx.ask_option_hint.clone();
        let cancel = ctx
            .turn_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel
            .clone()
            .unwrap_or_else(|| ctx.session_cancel.clone());
        let session_cancel = ctx.session_cancel.clone();
        let secret = ctx.secret.clone();
        let method_owned = method.to_owned();
        callbacks.spawn(async move {
            let _permit = permit;
            let combined = cancel.child_token();
            let combined_for_watch = combined.clone();
            let watch = tokio::spawn(async move {
                session_cancel.cancelled().await;
                combined_for_watch.cancel();
            });
            handle_server_request(
                &harness_name,
                &cwd,
                ask_option_hint.as_deref(),
                &method_owned,
                &id,
                &params,
                &out,
                &bridge,
                &client_fs,
                &events_tx,
                secret.as_ref(),
                &combined,
            )
            .await;
            watch.abort();
        });
        return;
    }

    if method == "session/update" {
        match parse_session_update_raw_with_secret(&params, ctx.secret.as_ref()) {
            ParsedSessionUpdateRaw::TextDelta(text) => {
                let outputs = ctx
                    .turn_output
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .on_text_chunk(&text);
                outputs.emit(&ctx.events_tx);
            }
            ParsedSessionUpdateRaw::ThinkingDelta(text) => {
                let outputs = ctx
                    .turn_output
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .on_thinking_chunk(&text);
                outputs.emit(&ctx.events_tx);
            }
            ParsedSessionUpdateRaw::ToolCall(raw_update) => {
                let raw_update = *raw_update;
                let tool_call_id = raw_update.tool_call_id.clone();
                let status = raw_update.status.clone();
                let merged = ctx
                    .tool_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .merge_update(raw_update);
                let title = merged.title;
                let raw_input = merged.raw_input;
                let paths = merged.paths;
                // Candidates carrying any extracted native filesystem paths can
                // never receive loopback relay attribution.
                let has_native_paths = !paths.is_empty() || merged.paths_truncated;
                let relay_tool = if has_native_paths {
                    None
                } else if merged.raw_input_dropped {
                    // Use the pre-drop validated relay identity computed on the full rawInput.
                    merged.relay_tool_from_input
                } else {
                    extract_relay_tool_name(
                        &title,
                        raw_input.as_ref(),
                        merged.meta_tool_name.as_deref(),
                    )
                };
                let mut kind = refine_tool_call_kind(
                    &merged.kind,
                    &title,
                    raw_input.as_ref(),
                    &paths,
                    relay_tool.is_some(),
                );
                // Preserve execution/edit classification even when an oversized
                // `rawInput` (> 64 KiB) was dropped from the metadata cache.
                if relay_tool.is_none() {
                    if merged.looks_exec {
                        kind = "execute".to_owned();
                    } else if merged.looks_edit
                        && matches!(kind.as_str(), "read" | "search" | "fetch" | "other")
                    {
                        kind = "edit".to_owned();
                    }
                }
                let command = raw_input.as_ref().and_then(extract_command_from_input);
                let exec_cwd = raw_input.as_ref().and_then(extract_exec_cwd_from_input);
                let tool_identity = extract_tool_identity(
                    &title,
                    raw_input.as_ref(),
                    merged.meta_tool_name.as_deref(),
                );
                let relay_args_digest = if relay_tool.is_some() {
                    if merged.raw_input_dropped {
                        merged.relay_args_digest
                    } else if let Some(input) = raw_input.as_ref()
                        && input
                            .get("server")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.eq_ignore_ascii_case(RELAY_SERVER_NAME))
                        && let Some(args) = input.get("arguments")
                    {
                        canonical_json_digest(args)
                    } else if let InputDigest::Present(d) = merged.input_digest {
                        Some(d)
                    } else {
                        None
                    }
                } else {
                    None
                };
                // Correlate against `PermissionBridge` using the private raw tool_call_id
                // and merged metadata before redacting all outbound fields.
                let raw_not_gated = ctx.bridge.observe_tool_call_with_context(
                    &tool_call_id,
                    &tool_identity,
                    &title,
                    &kind,
                    &status,
                    command.as_deref(),
                    exec_cwd.as_deref(),
                    &ctx.cwd,
                    &paths,
                    merged.paths_truncated,
                    merged.input_digest,
                    merged.write_content_digest,
                    relay_tool,
                    relay_args_digest,
                );
                let gated = ctx.bridge.is_gated(&tool_call_id);
                let raw_tc =
                    HarnessToolCall::new(tool_call_id, title, kind, status, gated, raw_input)
                        .with_raw_output(merged.raw_output)
                        .with_content(merged.content)
                        .with_locations(paths)
                        .with_meta_tool_name(merged.meta_tool_name);
                let (flushed, tc, not_gated) = {
                    let mut sink = ctx.turn_output.lock().unwrap_or_else(|e| e.into_inner());
                    let flushed = sink.on_tool_boundary();
                    (
                        flushed,
                        sink.redact_tool_call(raw_tc),
                        raw_not_gated.map(|ng| sink.redact_not_gated(ng)),
                    )
                };
                flushed.emit(&ctx.events_tx);
                if let Some(not_gated) = not_gated {
                    ctx.turn_not_gated
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record(not_gated.clone());
                    ctx.events_tx.emit(HarnessEvent::NotGated(not_gated));
                }
                ctx.events_tx.emit(HarnessEvent::ToolCall(tc));
            }
            ParsedSessionUpdateRaw::ModeChanged(mode) => {
                let mode = redact_token(&mode, ctx.secret.as_ref());
                ctx.events_tx.emit(HarnessEvent::ModeChanged { mode });
            }
            ParsedSessionUpdateRaw::Usage(usage) => {
                if let Some(reconciled) = ctx
                    .usage_tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .on_stream_update(usage)
                {
                    ctx.events_tx.emit(HarnessEvent::Usage(reconciled));
                }
            }
            ParsedSessionUpdateRaw::Notice(message) => {
                let message = redact_token(&message, ctx.secret.as_ref());
                ctx.events_tx.emit(HarnessEvent::Notice { message });
            }
            ParsedSessionUpdateRaw::Ignored => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_server_request(
    harness_name: &str,
    cwd: &Path,
    ask_option_hint: Option<&str>,
    method: &str,
    id: &Value,
    params: &Value,
    out: &Arc<Out>,
    bridge: &Arc<PermissionBridge>,
    client_fs: &Arc<ClientFsHandler>,
    events_tx: &HarnessEventSink,
    secret: Option<&RelayToken>,
    cancel: &CancellationToken,
) {
    let secret_str = secret.map(|t| t.expose()).filter(|s| !s.is_empty());
    match method {
        "session/request_permission" => {
            let Some(parsed) = parse_permission_request(harness_name, params) else {
                out.fail(
                    id,
                    RpcError::params("invalid session/request_permission params"),
                );
                return;
            };
            let req = parsed.request();
            bridge.mark_gated(req.tool_call_id());
            let decision = match req.sanitize_for_gate(secret) {
                Ok(clean) => {
                    let oversized = clean.is_command_oversized();
                    let (decision, reached_gate) = bridge.decide_with_audit(&clean, cancel).await;
                    if !reached_gate {
                        let (dec_str, reason) = match &decision {
                            crate::permission::GateDecision::AllowOnce
                            | crate::permission::GateDecision::AllowAlways => ("allow", None),
                            crate::permission::GateDecision::Reject(r) => {
                                ("reject", Some(clip_untrusted_text(r, 1024)))
                            }
                            crate::permission::GateDecision::Cancel => ("cancel", None),
                        };
                        events_tx.emit(HarnessEvent::PermissionDecision(
                            HarnessPermissionDecision {
                                tool_call_id: clean.tool_call_id().to_owned(),
                                title: clean.title().to_owned(),
                                kind: clean.kind().as_str().to_owned(),
                                decision: dec_str.into(),
                                reason,
                                command: if oversized {
                                    None
                                } else {
                                    clean.command().map(|c| clip_untrusted_text(c, 4096))
                                },
                                paths: clean.paths().iter().take(16).cloned().collect(),
                            },
                        ));
                    }
                    decision
                }
                Err(reason) => {
                    let clean_id = redact_token(req.tool_call_id(), secret);
                    let clean_title = redact_token(req.title(), secret);
                    bridge.record_denial(&clean_id, &clean_title, req.kind().as_str(), reason);
                    events_tx.emit(HarnessEvent::PermissionDecision(
                        HarnessPermissionDecision {
                            tool_call_id: clean_id,
                            title: clean_title,
                            kind: req.kind().as_str().to_owned(),
                            decision: "reject".into(),
                            reason: Some(reason.to_owned()),
                            command: None,
                            paths: Vec::new(),
                        },
                    ));
                    crate::permission::GateDecision::Reject(reason.to_owned())
                }
            };
            let outcome = PermissionBridge::pick_acp_option_with_hint(
                &decision,
                parsed.options(),
                ask_option_hint,
            );
            let outcome = match outcome {
                Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                None => json!({ "outcome": "cancelled" }),
            };
            let mut result = json!({ "outcome": outcome });
            if let crate::permission::GateDecision::Reject(ref reason) = decision {
                let clean_reason = clip_untrusted_text(&redact_token(reason, secret), 1024);
                result["_meta"] = json!({ "reason": clean_reason });
            }
            out.respond(id, result);
        }
        "fs/read_text_file" => {
            let Some(path) = params.get("path").and_then(Value::as_str) else {
                out.fail(id, RpcError::params("fs/read_text_file missing path"));
                return;
            };
            if secret_str.is_some_and(|s| path.contains(s)) {
                let reason = "refused client fs request containing relay bearer token";
                let clean_path = redact_token(path, secret);
                let title = format!("client fs read: {clean_path}");
                bridge.record_denial("", &title, "read", reason);
                events_tx.emit(HarnessEvent::PermissionDecision(
                    HarnessPermissionDecision {
                        tool_call_id: String::new(),
                        title,
                        kind: "read".into(),
                        decision: "reject".into(),
                        reason: Some(reason.into()),
                        command: None,
                        paths: vec![clean_path],
                    },
                ));
                out.fail(id, RpcError::new(-32001, reason));
                return;
            }
            let line = params
                .get("line")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let (fs_res, reached_gate) = client_fs
                .read_text_file_with_audit(path, line, limit, cancel)
                .await;
            match fs_res {
                Ok(content) => {
                    bridge.record_client_fs(false, cwd, path, None);
                    out.respond(id, json!({ "content": content }));
                }
                Err(err) => {
                    let clean_path = redact_token(path, secret);
                    let title = format!("client fs read: {clean_path}");
                    let err_msg = redact_token(&err.to_string(), secret);
                    if matches!(err, HarnessError::PermissionDenied(_))
                        || (!reached_gate && matches!(err, HarnessError::PathViolation(_)))
                    {
                        bridge.record_denial("", &title, "read", &err_msg);
                    }
                    if !reached_gate {
                        if matches!(err, HarnessError::Cancelled) {
                            events_tx.emit(HarnessEvent::PermissionDecision(
                                HarnessPermissionDecision {
                                    tool_call_id: String::new(),
                                    title,
                                    kind: "read".into(),
                                    decision: "cancel".into(),
                                    reason: None,
                                    command: None,
                                    paths: vec![clean_path],
                                },
                            ));
                        } else if matches!(
                            err,
                            HarnessError::PermissionDenied(_) | HarnessError::PathViolation(_)
                        ) {
                            events_tx.emit(HarnessEvent::PermissionDecision(
                                HarnessPermissionDecision {
                                    tool_call_id: String::new(),
                                    title,
                                    kind: "read".into(),
                                    decision: "reject".into(),
                                    reason: Some(clip_untrusted_text(&err_msg, 1024)),
                                    command: None,
                                    paths: vec![clean_path],
                                },
                            ));
                        }
                    }
                    out.fail(id, RpcError::new(-32001, err_msg));
                }
            }
        }
        "fs/write_text_file" => {
            let (Some(path), Some(content)) = (
                params.get("path").and_then(Value::as_str),
                params.get("content").and_then(Value::as_str),
            ) else {
                out.fail(
                    id,
                    RpcError::params("fs/write_text_file missing path or content"),
                );
                return;
            };
            if secret_str.is_some_and(|s| path.contains(s) || content.contains(s)) {
                let reason = "refused client fs write containing relay bearer token";
                let clean_path = redact_token(path, secret);
                let title = format!("client fs write: {clean_path}");
                bridge.record_denial("", &title, "edit", reason);
                events_tx.emit(HarnessEvent::PermissionDecision(
                    HarnessPermissionDecision {
                        tool_call_id: String::new(),
                        title,
                        kind: "edit".into(),
                        decision: "reject".into(),
                        reason: Some(reason.into()),
                        command: None,
                        paths: vec![clean_path],
                    },
                ));
                out.fail(id, RpcError::new(-32001, reason));
                return;
            }
            let (fs_res, reached_gate) = client_fs
                .write_text_file_with_audit(path, content, cancel)
                .await;
            match fs_res {
                Ok(()) => {
                    bridge.record_client_fs(true, cwd, path, Some(content_sha256(content)));
                    out.respond(id, json!({}));
                }
                Err(err) => {
                    let clean_path = redact_token(path, secret);
                    let title = format!("client fs write: {clean_path}");
                    let err_msg = redact_token(&err.to_string(), secret);
                    if matches!(err, HarnessError::PermissionDenied(_))
                        || (!reached_gate && matches!(err, HarnessError::PathViolation(_)))
                    {
                        bridge.record_denial("", &title, "edit", &err_msg);
                    }
                    if !reached_gate {
                        if matches!(err, HarnessError::Cancelled) {
                            events_tx.emit(HarnessEvent::PermissionDecision(
                                HarnessPermissionDecision {
                                    tool_call_id: String::new(),
                                    title,
                                    kind: "edit".into(),
                                    decision: "cancel".into(),
                                    reason: None,
                                    command: None,
                                    paths: vec![clean_path],
                                },
                            ));
                        } else if matches!(
                            err,
                            HarnessError::PermissionDenied(_) | HarnessError::PathViolation(_)
                        ) {
                            events_tx.emit(HarnessEvent::PermissionDecision(
                                HarnessPermissionDecision {
                                    tool_call_id: String::new(),
                                    title,
                                    kind: "edit".into(),
                                    decision: "reject".into(),
                                    reason: Some(clip_untrusted_text(&err_msg, 1024)),
                                    command: None,
                                    paths: vec![clean_path],
                                },
                            ));
                        }
                    }
                    out.fail(id, RpcError::new(-32001, err_msg));
                }
            }
        }
        _ => out.fail(
            id,
            RpcError::new(
                METHOD_NOT_FOUND,
                format!("unsupported client method: {method}"),
            ),
        ),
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
