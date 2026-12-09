//! External harness tree integration: launches external harness children
//! (`agy`, `claude`, `codex`, `grok`, `opencode`) as first-class nodes in
//! cockpit-code's agent tree, bridges permission/fs/MCP/user-queue/subagent
//! callbacks to `code-engine`, and handles mid-turn steering, interrupts, and
//! cascading cancellation.

use super::{
    harness_aux::HarnessTranscriptBuffer,
    harness_gate, harness_script,
    harness_turn::{
        ExternalReservationGuard, FoldedTaskWrappers, TaskRowGuard, TaskWrapperCandidate,
        continue_external_harness, normalize_harness_task_args, spawn_and_await_external_turn,
    },
    *,
};
use crate::{
    harness_api::{
        AdapterDownloadPrompt, ExternalActionRequest, ExternalGateDecision,
        ExternalHarnessCallbacks, ExternalHarnessEvent, ExternalHarnessLaunchParams, NotGatedDedup,
        SharedMcpDescriptor,
    },
    tools::{PermissionGate, PreparedOperation, ToolBox},
};
use async_trait::async_trait;
use code_config::ConfigStore;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

const MAX_EXTERNAL_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_JOURNAL_TOOL_RAW_INPUT_BYTES: usize = 16 * 1024;
const MAX_JOURNAL_TOOL_OUTPUT_BYTES: usize = 4 * 1024;
const MAX_JOURNAL_TOOL_LOCATIONS: usize = 16;

fn bound_journal_json(value: Option<&Value>, max_bytes: usize) -> Option<Value> {
    let v = value?;
    if serde_json::to_vec(v).is_ok_and(|bytes| bytes.len() <= max_bytes) {
        return Some(v.clone());
    }
    let obj = v.as_object()?;
    let mut compact = serde_json::Map::new();
    for key in [
        "command",
        "cmd",
        "args",
        "arguments",
        "path",
        "file_path",
        "filePath",
        "pattern",
        "query",
        "url",
        "server",
        "tool",
        "cwd",
    ] {
        if let Some(field) = obj.get(key) {
            if let Some(s) = field.as_str() {
                compact.insert(key.into(), json!(harness_script::clip_utf8(s, 1024)));
            } else if serde_json::to_vec(field).is_ok_and(|b| b.len() <= 2048) {
                compact.insert(key.into(), field.clone());
            }
        }
    }
    if compact.is_empty() {
        return None;
    }
    compact.insert("_truncated".into(), json!(true));
    let out = Value::Object(compact);
    serde_json::to_vec(&out)
        .is_ok_and(|bytes| bytes.len() <= max_bytes)
        .then_some(out)
}

fn format_harness_tool_output(content: Option<&str>, raw_output: Option<&Value>) -> Option<String> {
    if let Some(text) = content.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(harness_script::clip_utf8(text, MAX_EXTERNAL_OUTPUT_BYTES));
    }
    let val = raw_output?;
    if val.is_null() {
        return None;
    }
    if let Some(s) = val.as_str() {
        let t = s.trim();
        return (!t.is_empty()).then(|| harness_script::clip_utf8(t, MAX_EXTERNAL_OUTPUT_BYTES));
    }
    if let Some(obj) = val.as_object() {
        if let Some(arr) = obj.get("content").and_then(Value::as_array) {
            let texts: Vec<&str> = arr
                .iter()
                .filter_map(|item| {
                    item.get("text").and_then(Value::as_str).or_else(|| {
                        item.get("content")
                            .and_then(|c| c.get("text"))
                            .and_then(Value::as_str)
                    })
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if !texts.is_empty() {
                return Some(harness_script::clip_utf8(
                    &texts.join("\n"),
                    MAX_EXTERNAL_OUTPUT_BYTES,
                ));
            }
        }
        let mut parts = Vec::new();
        for key in ["output", "stdout", "stderr", "error", "message"] {
            if let Some(v) = obj.get(key) {
                if let Some(s) = v.as_str() {
                    let t = s.trim();
                    if !t.is_empty() {
                        parts.push(t.to_owned());
                    }
                } else if let Some(msg) = v.get("message").and_then(Value::as_str) {
                    let t = msg.trim();
                    if !t.is_empty() {
                        parts.push(t.to_owned());
                    }
                }
            }
        }
        if let Some(code) = obj
            .get("exitCode")
            .or_else(|| obj.get("exit_code"))
            .and_then(Value::as_i64)
            && code != 0
        {
            parts.push(format!("exit {code}"));
        }
        if !parts.is_empty() {
            return Some(harness_script::clip_utf8(
                &parts.join("\n"),
                MAX_EXTERNAL_OUTPUT_BYTES,
            ));
        }
    }
    let rendered = serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string());
    let trimmed = rendered.trim();
    if trimmed.is_empty() || trimmed == "{}" || trimmed == "[]" {
        None
    } else {
        Some(harness_script::clip_utf8(
            trimmed,
            MAX_EXTERNAL_OUTPUT_BYTES,
        ))
    }
}

/// Extract external harness name (built-in or configured custom ACP harness)
/// from `task` or `agents` arguments (`harness` or `agent`).
pub(crate) fn requested_harness_name(store: &ConfigStore, args: &Value) -> Option<String> {
    if let Some(raw) = args.get("harness").and_then(Value::as_str) {
        let trimmed = raw.trim().to_ascii_lowercase();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    let raw = args.get("agent").and_then(Value::as_str)?;
    let normalized = raw.trim().to_ascii_lowercase();
    if matches!(normalized.as_str(), "build" | "plan" | "explore") {
        return None;
    }
    if store
        .config()
        .resolve_harness_by_name(&normalized)
        .is_some()
    {
        Some(normalized)
    } else {
        None
    }
}

/// Decoupled native subagent spawner closure injected by `tree::execute` so
/// `tree::harness` never statically couples into the `tree::launch` / `execute`
/// recursion cycle.
pub(crate) type NativeChildSpawner = Arc<
    dyn Fn(
            State,
            Value,
            String,
            CancellationToken,
        ) -> Pin<Box<dyn Future<Output = Result<String, EngineError>> + Send>>
        + Send
        + Sync,
>;

/// Shared callbacks connecting `code-harness` back into `code-engine`'s gate,
/// MCP manager, Monty script runtime, user queue, agent tree, and journal.
pub(crate) struct EngineHarnessCallbacks {
    control: Arc<Control>,
    config: Arc<Mutex<ConfigStore>>,
    gate: Arc<dyn PermissionGate>,
    session_cwd: PathBuf,
    not_gated_dedup: Arc<Mutex<NotGatedDedup>>,
    native_launcher: NativeChildSpawner,
    /// Immutable `(harness_name, full_model_id)` captured when spawning `"root"`
    /// so usage emitted during a mid-turn `/model` switch is never misattributed.
    root_identity: Option<(String, String)>,
    /// Bounded tracker of `cockpit-code-mcp` `agents(action="start")` protocol
    /// wrapper tool-call IDs folded because a native `task` row represents them.
    folded_task_wrappers: Arc<Mutex<FoldedTaskWrappers>>,
    /// Bounded accumulator for interleaved harness thinking & prose segments
    /// persisted for `/resume` causal-order parity.
    transcript_buf: Mutex<HarnessTranscriptBuffer>,
}

impl EngineHarnessCallbacks {
    pub(crate) fn new(
        control: Arc<Control>,
        config: Arc<Mutex<ConfigStore>>,
        gate: Arc<dyn PermissionGate>,
        session_cwd: PathBuf,
        not_gated_dedup: Arc<Mutex<NotGatedDedup>>,
        native_launcher: NativeChildSpawner,
        root_identity: Option<(String, String)>,
    ) -> Arc<Self> {
        Arc::new(Self {
            control,
            config,
            gate,
            session_cwd,
            not_gated_dedup,
            native_launcher,
            root_identity,
            folded_task_wrappers: Arc::new(Mutex::new(FoldedTaskWrappers::default())),
            transcript_buf: Mutex::new(HarnessTranscriptBuffer::default()),
        })
    }

    fn flush_transcript(&self, agent_id: &str) {
        let mut buf = self
            .transcript_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ev) = buf.flush(agent_id) {
            let _ = self.control.commit(agent_id, ev);
        }
    }

    fn finish_transcript_turn(&self, agent_id: &str) {
        let mut buf = self
            .transcript_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ev) = buf.finish_turn(agent_id) {
            let _ = self.control.commit(agent_id, ev);
        }
    }

    pub(super) fn shared_mcp_servers(&self) -> BTreeSet<String> {
        let store = self.config.lock().unwrap().clone();
        if !store.config().is_mcp_sharing_enabled() {
            return BTreeSet::new();
        }
        self.control
            .mcp
            .statuses()
            .into_iter()
            .filter(|s| s.enabled && store.mcp(&s.name).is_some_and(|m| m.is_shared()))
            .map(|s| s.name)
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn build_op(
        &self,
        agent_id: &str,
        cwd: &Path,
        tool_name: &str,
        arguments: Value,
        target: Option<PathBuf>,
        command: Option<String>,
        shell: Option<&str>,
    ) -> PreparedOperation {
        harness_gate::build_op(
            &self.control,
            agent_id,
            cwd,
            tool_name,
            arguments,
            target,
            command,
            shell,
        )
    }

    fn harness_name_for(&self, agent_id: &str) -> Option<String> {
        if let Some(h) = self.control.external_harnesses.get(agent_id) {
            return Some(h.harness_name().to_owned());
        }
        if agent_id == "root" {
            if let Some((prov, _)) = &self.root_identity {
                return code_config::parse_harness_provider_key(prov)
                    .or_else(|| Some(prov.clone()));
            }
            let j = self.control.journal.lock().unwrap();
            return j
                .settings
                .model
                .as_deref()
                .and_then(code_config::parse_harness_model_id)
                .map(|(h, _)| h);
        }
        let j = self.control.journal.lock().unwrap();
        j.agents.get(agent_id).map(|a| a.agent.clone())
    }

    async fn ask_explicit_approval(
        &self,
        agent_id: &str,
        tool: &str,
        reason: String,
        details: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, String> {
        harness_gate::ask_explicit_approval(&self.control, agent_id, tool, reason, details, cancel)
            .await
    }

    async fn handle_authorize_action(
        &self,
        agent_id: &str,
        cwd: &Path,
        req: ExternalActionRequest,
        cancel: &CancellationToken,
    ) -> ExternalGateDecision {
        harness_gate::authorize_action(&self.control, &self.gate, agent_id, cwd, req, cancel).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_authorize_fs(
        &self,
        agent_id: &str,
        cwd: &Path,
        write: bool,
        path: &Path,
        before_bytes: Option<&[u8]>,
        write_content: Option<&str>,
        cancel: &CancellationToken,
    ) -> std::result::Result<(), String> {
        harness_gate::authorize_fs(
            &self.control,
            &self.gate,
            agent_id,
            cwd,
            write,
            path,
            before_bytes,
            write_content,
            cancel,
        )
        .await
    }

    fn handle_commit_fs_write(
        &self,
        agent_id: &str,
        path: &Path,
        action: Box<dyn FnOnce() -> std::result::Result<(), String> + Send + '_>,
    ) -> std::result::Result<(), String> {
        harness_gate::commit_fs_write(&self.gate, agent_id, path, action)
    }

    async fn handle_list_shared_mcp_tools(
        &self,
        server_filter: Option<&str>,
        cancel: &CancellationToken,
    ) -> std::result::Result<Vec<SharedMcpDescriptor>, String> {
        let shared = self.shared_mcp_servers();
        if shared.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for srv in shared {
            if server_filter.is_some_and(|f| f != srv) {
                continue;
            }
            if let Ok(tools) = self.control.mcp.catalog(&srv, cancel).await {
                for t in tools {
                    out.push(SharedMcpDescriptor {
                        server: srv.clone(),
                        tool: t.name,
                        description: t.description,
                        input_schema: t.input_schema,
                    });
                }
            }
        }
        Ok(out)
    }

    async fn handle_describe_shared_mcp_tool(
        &self,
        server: &str,
        tool: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<SharedMcpDescriptor, String> {
        let shared = self.shared_mcp_servers();
        if !shared.contains(server) {
            return Err(format!("MCP server '{server}' is not shared or disabled"));
        }
        let tools = self
            .control
            .mcp
            .catalog(server, cancel)
            .await
            .map_err(|e| e.to_string())?;
        let found = tools
            .into_iter()
            .find(|t| t.name == tool)
            .ok_or_else(|| format!("MCP tool '{server}.{tool}' not found"))?;
        Ok(SharedMcpDescriptor {
            server: server.to_owned(),
            tool: found.name,
            description: found.description,
            input_schema: found.input_schema,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_call_shared_mcp_tool(
        &self,
        agent_id: &str,
        cwd: &Path,
        server: &str,
        tool: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        let shared = self.shared_mcp_servers();
        if !shared.contains(server) {
            return Err(format!("MCP server '{server}' is not shared or disabled"));
        }
        harness_gate::check_shared_mcp_scope(&self.control, agent_id, server, tool)?;
        let op = self.build_op(
            agent_id,
            cwd,
            "mcp",
            json!({ "server": server, "tool": tool, "arguments": arguments }),
            None,
            None,
            None,
        );
        self.gate
            .authorize(&op, cancel)
            .await
            .map_err(|e| e.to_string())?;
        harness_gate::check_shared_mcp_scope(&self.control, agent_id, server, tool)?;
        let res = self
            .control
            .mcp
            .call(server, tool, arguments, cancel)
            .await
            .map_err(|e| e.to_string())?;
        Ok(harness_script::clip_utf8(
            &res.to_string(),
            MAX_EXTERNAL_OUTPUT_BYTES,
        ))
    }

    async fn handle_run_shared_script(
        &self,
        agent_id: &str,
        cwd: &Path,
        code: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        let shared = self.shared_mcp_servers();
        harness_script::run_restricted_monty(
            self,
            &self.control,
            &self.config,
            &self.gate,
            &shared,
            agent_id,
            cwd,
            code,
            cancel,
        )
        .await
    }

    async fn handle_queue_terminal(
        &self,
        agent_id: &str,
        cwd: &Path,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        let out = crate::user_terminal::execute_for_external(
            &self.control,
            &self.gate,
            agent_id,
            cwd,
            &arguments,
            cancel,
        )
        .await
        .map_err(|e| e.to_string())?;
        if cancel.is_cancelled() {
            return Err("cancelled before recording terminal result".into());
        }
        self.control
            .commit(
                agent_id,
                HistoryEvent::ScriptCall {
                    parent_call_id: None,
                    call: ToolCall {
                        id: format!("ext-term-{}", Uuid::new_v4()),
                        name: "terminal".into(),
                        arguments,
                        complete: true,
                    },
                    result: Some(ToolResultData {
                        output: out.clone(),
                        is_error: false,
                        details: ToolResultDetails::default(),
                    }),
                },
            )
            .map_err(|e| e.to_string())?;
        self.control.ack_blocking_tool_result(&out);
        Ok(out)
    }

    async fn handle_queue_user_script(
        &self,
        agent_id: &str,
        cwd: &Path,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        let out = crate::user_terminal::script::execute_for_external(
            &self.control,
            &self.gate,
            &self.config,
            agent_id,
            cwd,
            &arguments,
            cancel,
        )
        .await
        .map_err(|e| e.to_string())?;
        if cancel.is_cancelled() {
            return Err("cancelled before recording user_script result".into());
        }
        self.control
            .commit(
                agent_id,
                HistoryEvent::ScriptCall {
                    parent_call_id: None,
                    call: ToolCall {
                        id: format!("ext-uscript-{}", Uuid::new_v4()),
                        name: "user_script".into(),
                        arguments,
                        complete: true,
                    },
                    result: Some(ToolResultData {
                        output: out.clone(),
                        is_error: false,
                        details: ToolResultDetails::default(),
                    }),
                },
            )
            .map_err(|e| e.to_string())?;
        self.control.ack_blocking_tool_result(&out);
        Ok(out)
    }

    async fn handle_manage_agents(
        &self,
        caller_agent_id: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| "agents requires action".to_owned())?;
        match action {
            "list" => crate::agents::list(&self.control, caller_agent_id, &arguments)
                .map(|v| v.to_string())
                .map_err(|e| e.to_string()),
            "show" | "status" => {
                let id = arguments
                    .get("id")
                    .or_else(|| arguments.get("agentId"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "agents show/status requires id or agentId".to_owned())?;
                crate::agents::show(&self.control, caller_agent_id, id)
                    .map(|v| v.to_string())
                    .map_err(|e| e.to_string())
            }
            "stop" => {
                let id = arguments
                    .get("id")
                    .or_else(|| arguments.get("agentId"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "agents stop requires id or agentId".to_owned())?;
                let reason = arguments
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("stopped by parent harness");
                self.control
                    .stop_subtree(caller_agent_id, id, reason)
                    .await
                    .map(|v| v.to_string())
                    .map_err(|e| e.to_string())
            }
            "message" | "steer" => {
                let to_raw = arguments
                    .get("to")
                    .or_else(|| arguments.get("agentId"))
                    .or_else(|| arguments.get("id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "agents message/steer requires to or agentId".to_owned())?;
                let text = arguments
                    .get("text")
                    .or_else(|| arguments.get("prompt"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "agents message/steer requires text or prompt".to_owned())?;
                let to = {
                    let j = self.control.journal.lock().unwrap();
                    let resolved = if to_raw == "parent" {
                        j.agents
                            .get(caller_agent_id)
                            .and_then(|a| a.parent_id.clone())
                            .ok_or_else(|| "caller has no parent".to_owned())?
                    } else {
                        j.resolve_agent_id(to_raw).map_err(|e| e.to_string())?
                    };
                    let parent = j
                        .agents
                        .get(caller_agent_id)
                        .and_then(|a| a.parent_id.as_deref());
                    if parent != Some(resolved.as_str())
                        && !crate::agents::descendant(&j, caller_agent_id, &resolved)
                    {
                        return Err(
                            "messages may target only your direct parent or descendants".into()
                        );
                    }
                    resolved
                };
                if self
                    .control
                    .steer_external_harness(
                        caller_agent_id,
                        &to,
                        text.to_owned(),
                        code_config::QueueClass::Steer,
                        None,
                    )
                    .map_err(|e| e.to_string())?
                {
                    return Ok(json!({ "sent": true, "to": to, "steered": true }).to_string());
                }
                self.control
                    .message(caller_agent_id, &to, text.to_owned())
                    .map_err(|e| e.to_string())?;
                Ok(json!({ "sent": true, "to": to }).to_string())
            }
            "start" => {
                // Capture the caller's turn generation BEFORE any guard start
                // work so a concurrent `on_turn_completed` can never race and
                // bind an old-turn guard to the next turn's generation.
                let turn_gen = self
                    .folded_task_wrappers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .turn_generation(caller_agent_id);
                if cancel.is_cancelled() {
                    return Err("cancelled".into());
                }
                let (caller_cwd, caller_remaining) = {
                    let j = self.control.journal.lock().unwrap();
                    let cwd = j
                        .executions
                        .get(caller_agent_id)
                        .map(|e| e.cwd.clone())
                        .unwrap_or_else(|| self.session_cwd.clone());
                    let rem = j
                        .executions
                        .get(caller_agent_id)
                        .and_then(|e| e.remaining_depth)
                        .or_else(|| {
                            let max = self.config.lock().unwrap().config().subagents.max_depth?;
                            Some(max.saturating_sub(j.depth(caller_agent_id)))
                        });
                    (cwd, rem)
                };
                let task_call_id = format!("ext-agent-{}", Uuid::new_v4());
                let store_snap = self.config.lock().unwrap().clone();
                let resolved_harness = requested_harness_name(&store_snap, &arguments);
                let task_args =
                    normalize_harness_task_args(&arguments, resolved_harness.as_deref());
                // Flush any buffered thinking/prose BEFORE committing the native `task`
                // start so `/resume` preserves `thinking -> prose -> task -> thinking` order.
                self.flush_transcript(caller_agent_id);
                // Emit native `task` ToolStart BEFORE launch so `AgentStarted`
                // with `task_call_id` links live ChildLink immediately; credit
                // `folded_task_wrappers` ONLY when `TaskRowGuard` finishes.
                let task_guard = TaskRowGuard::start(
                    Arc::clone(&self.control),
                    caller_agent_id.to_owned(),
                    task_call_id.clone(),
                    task_args,
                )
                .with_folded_wrappers(
                    Arc::clone(&self.folded_task_wrappers),
                    turn_gen,
                    cancel.clone(),
                    &arguments,
                );
                let res = if let Some(harness_name) = resolved_harness {
                    start_external_harness_detached(
                        Arc::clone(&self.control),
                        Arc::clone(&self.config),
                        Arc::clone(&self.gate),
                        Arc::clone(&self.native_launcher),
                        self.session_cwd.clone(),
                        caller_agent_id.to_owned(),
                        caller_cwd,
                        caller_remaining,
                        harness_name,
                        arguments,
                        task_call_id,
                        cancel.clone(),
                    )
                    .await
                    .map_err(|e| e.to_string())
                } else {
                    // Start a native cockpit-code subagent (`build` / `plan` / `explore`)
                    // under `caller_agent_id`, sharing the exact same `max_depth` and tree.
                    let role = arguments
                        .get("agent")
                        .and_then(Value::as_str)
                        .unwrap_or("build");
                    let mut child_args = arguments.clone();
                    if let Some(obj) = child_args.as_object_mut() {
                        obj.remove("action");
                        obj.insert("agent".into(), json!(role));
                    }
                    let store = self.config.lock().unwrap().clone();
                    let tools = ToolBox::for_session(
                        caller_cwd.clone(),
                        Arc::clone(&self.gate),
                        &self.control,
                        Arc::clone(&self.control.lsp),
                    );
                    let synthetic = State {
                        store,
                        tools,
                        gate: Arc::clone(&self.gate),
                        config: Arc::clone(&self.config),
                        control: Arc::clone(&self.control),
                        cwd: caller_cwd,
                        anchor: None,
                        agent_id: caller_agent_id.to_owned(),
                        remaining_depth: caller_remaining,
                        model_override: None,
                        effort_override: None,
                        compact_request: Arc::default(),
                        job_id: None,
                        script_depth: 0,
                        parent_call_id: None,
                        warned_context: false,
                        compacted_estimate: None,
                        child_profile: None,
                        continuing: false,
                        guidance_turn: Arc::default(),
                        guidance_notices: Arc::default(),
                        context_state: crate::context::BoundaryState::default(),
                        active_model: None,
                        model_cache: crate::ModelCache::default(),
                        heartbeat_epoch: self.control.heartbeat_epoch(),
                    };
                    let is_background = child_args
                        .get("background")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !is_background {
                        (self.native_launcher)(synthetic, child_args, task_call_id, cancel.clone())
                            .await
                            .map_err(|e| e.to_string())
                    } else {
                        match self.control.admit_child_epoch(Some(cancel)) {
                            Err(e) => Err(e.to_string()),
                            Ok(children_epoch) => {
                                // Background children must outlive the external parent's normal
                                // turn completion (when `RelayTurnCancelGuard` drops and cancels
                                // the turn-scoped relay token), while still cascading explicit
                                // parent subtree cancellation AND indeterminate-steer epoch
                                // cancellation, and failing closed if cancelled before admission.
                                let (bg_cancel, _epoch_link) = if caller_agent_id != "root" {
                                    let tok = self
                                        .control
                                        .runtime
                                        .agents
                                        .lock()
                                        .unwrap()
                                        .get(caller_agent_id)
                                        .map(|r| r.cancel.child_token())
                                        .unwrap_or_default();
                                    let guard = children_epoch.link(&tok);
                                    (tok, guard)
                                } else {
                                    (children_epoch.child_token(), None)
                                };
                                let launch_fut = (self.native_launcher)(
                                    synthetic,
                                    child_args,
                                    task_call_id,
                                    bg_cancel.clone(),
                                );
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => {
                                        bg_cancel.cancel();
                                        Err("cancelled".into())
                                    }
                                    res = launch_fut => res.map_err(|e| e.to_string()),
                                }
                            }
                        }
                    }
                };
                match &res {
                    Ok(out) => task_guard.finish(out.clone(), false),
                    Err(err) => task_guard.finish(err.clone(), true),
                }
                res
            }
            other => Err(format!("unknown agents action '{other}'")),
        }
    }

    async fn handle_confirm_adapter_download(
        &self,
        agent_id: &str,
        prompt: AdapterDownloadPrompt,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, String> {
        let reason = format!(
            "Download pinned claude-agent-acp v{} ({}) from {} (sha256: {})?",
            prompt.version, prompt.platform, prompt.url, prompt.sha256
        );
        self.ask_explicit_approval(
            agent_id,
            "harness_adapter_download",
            reason,
            json!({
                "version": prompt.version,
                "platform": prompt.platform,
                "url": prompt.url,
                "sha256": prompt.sha256,
            }),
            cancel,
        )
        .await
    }

    async fn handle_confirm_npx_fallback(
        &self,
        agent_id: &str,
        package: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, String> {
        let reason = format!("Fall back to running pinned package `{package}` via `npx`?");
        self.ask_explicit_approval(
            agent_id,
            "harness_npx_fallback",
            reason,
            json!({ "package": package }),
            cancel,
        )
        .await
    }

    fn handle_on_event(&self, agent_id: &str, event: ExternalHarnessEvent) {
        match event {
            ExternalHarnessEvent::TextDelta { text } => {
                {
                    let mut buf = self
                        .transcript_buf
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(ev) = buf.push_text(agent_id, &text) {
                        let _ = self.control.commit(agent_id, ev);
                    }
                }
                self.control
                    .emit_for(agent_id, EngineEvent::Text { delta: text });
            }
            ExternalHarnessEvent::ThinkingDelta { text } => {
                {
                    let mut buf = self
                        .transcript_buf
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(ev) = buf.push_thinking(agent_id, &text) {
                        let _ = self.control.commit(agent_id, ev);
                    }
                }
                self.control
                    .emit_for(agent_id, EngineEvent::Reasoning { delta: text });
            }
            ExternalHarnessEvent::ToolCall {
                tool_call_id,
                title,
                kind,
                status,
                gated,
                raw_input,
                raw_output,
                content,
                locations,
                meta_tool_name,
            } => {
                let is_start = matches!(status.as_str(), "pending" | "in_progress");
                let is_error = status == "failed";
                if self
                    .folded_task_wrappers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .should_fold(TaskWrapperCandidate {
                        agent_id,
                        tool_call_id: &tool_call_id,
                        kind: &kind,
                        title: &title,
                        is_start,
                        is_error,
                        raw_input: raw_input.as_ref(),
                        locations: &locations,
                        meta_tool_name: meta_tool_name.as_deref(),
                    })
                {
                    return;
                }
                self.flush_transcript(agent_id);
                let harness = self.harness_name_for(agent_id);
                let output = if is_start {
                    None
                } else {
                    let real = format_harness_tool_output(content.as_deref(), raw_output.as_ref());
                    match real {
                        Some(text) => Some(text),
                        None if is_error => Some(format!("{title} ({status})")),
                        None if !gated => {
                            let who = harness.as_deref().unwrap_or("harness");
                            Some(format!("[approved by {who} settings]"))
                        }
                        None => Some(String::new()),
                    }
                };
                let bounded_locations: Vec<String> = locations
                    .iter()
                    .take(MAX_JOURNAL_TOOL_LOCATIONS)
                    .map(|p| harness_script::clip_utf8(p, 512))
                    .collect();
                let clipped_meta = meta_tool_name
                    .as_deref()
                    .map(|m| harness_script::clip_utf8(m, 256));
                let bounded_raw_input =
                    bound_journal_json(raw_input.as_ref(), MAX_JOURNAL_TOOL_RAW_INPUT_BYTES);
                let _ = self.control.commit(
                    agent_id,
                    HistoryEvent::HarnessToolCall {
                        tool_call_id: harness_script::clip_utf8(&tool_call_id, 256),
                        harness,
                        title: harness_script::clip_utf8(&title, 1024),
                        action_kind: harness_script::clip_utf8(&kind, 64),
                        status: harness_script::clip_utf8(&status, 64),
                        gated,
                        raw_input: bounded_raw_input.clone(),
                        locations: bounded_locations.clone(),
                        meta_tool_name: clipped_meta.clone(),
                        output: output
                            .as_deref()
                            .filter(|o| !o.is_empty())
                            .map(|o| harness_script::clip_utf8(o, MAX_JOURNAL_TOOL_OUTPUT_BYTES)),
                        is_error,
                    },
                );
                let mut args_obj = serde_json::Map::new();
                args_obj.insert("title".into(), json!(title));
                args_obj.insert("kind".into(), json!(kind));
                args_obj.insert("gated".into(), json!(gated));
                if let Some(ri) = bounded_raw_input {
                    args_obj.insert("rawInput".into(), ri);
                }
                if !bounded_locations.is_empty() {
                    args_obj.insert("locations".into(), json!(bounded_locations));
                }
                if let Some(meta) = clipped_meta {
                    args_obj.insert("metaToolName".into(), json!(meta));
                }
                let args = Value::Object(args_obj);
                let tool_name = format!("harness.{kind}");
                // Always emit `ToolStart` (idempotent in TUI): creates a row for
                // terminal-only calls and updates existing rows in place with
                // enriched title/kind/rawInput/locations/metaToolName.
                self.control.emit_for(
                    agent_id,
                    EngineEvent::ToolStart {
                        call: ToolCall {
                            id: tool_call_id.clone(),
                            name: tool_name.clone(),
                            arguments: args,
                            complete: true,
                        },
                    },
                );
                if !is_start {
                    self.control.emit_for(
                        agent_id,
                        EngineEvent::ToolEnd {
                            id: tool_call_id,
                            name: tool_name,
                            output: output.unwrap_or_default(),
                            is_error,
                            details: ToolResultDetails::default(),
                        },
                    );
                }
            }
            ExternalHarnessEvent::PermissionDecision {
                tool_call_id,
                title,
                kind,
                decision,
                reason,
                command,
                paths,
            } => {
                harness_gate::commit_harness_permission(
                    &self.control,
                    agent_id,
                    &tool_call_id,
                    self.harness_name_for(agent_id),
                    &kind,
                    &title,
                    &decision,
                    reason.as_deref(),
                    command.as_deref(),
                    &paths,
                );
            }
            ExternalHarnessEvent::NotGated {
                tool_call_id,
                title,
                kind,
            } => {
                if self
                    .not_gated_dedup
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(&tool_call_id)
                {
                    let harness = self.harness_name_for(agent_id);
                    let _ = self.control.commit(
                        agent_id,
                        HistoryEvent::HarnessNotGated {
                            tool_call_id: tool_call_id.clone(),
                            title: title.clone(),
                            action_kind: kind.clone(),
                            harness: harness.clone(),
                        },
                    );
                    self.control.emit_for(
                        agent_id,
                        EngineEvent::HarnessNotGated {
                            tool_call_id,
                            title,
                            action_kind: kind,
                            harness,
                        },
                    );
                }
            }
            ExternalHarnessEvent::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                reasoning_tokens,
                context_used,
                context_window,
                cost_usd,
            } => {
                if context_used.is_some() || context_window.is_some() {
                    let used = context_used.unwrap_or(0);
                    let warning = context_used
                        .zip(context_window)
                        .is_some_and(|(u, w)| w > 0 && u.saturating_mul(100) / w >= 85);
                    self.control.emit_for(
                        agent_id,
                        EngineEvent::Context {
                            meter: crate::schema::ContextMeter {
                                used,
                                window: context_window,
                                output_reservation: 0,
                                source: "harness".into(),
                                warning,
                            },
                        },
                    );
                }
                let has_reported_usage = input_tokens.is_some()
                    || output_tokens.is_some()
                    || cache_read_tokens.is_some()
                    || cache_write_tokens.is_some()
                    || reasoning_tokens.is_some()
                    || cost_usd.is_some();
                if !has_reported_usage {
                    return;
                }
                let (session_id, provider, model) = {
                    let j = self.control.journal.lock().unwrap();
                    let sid = j.header.id.clone();
                    if agent_id == "root" {
                        if let Some((prov, mdl)) = &self.root_identity {
                            (sid, prov.clone(), mdl.clone())
                        } else {
                            let root_model = j.settings.model.clone().or_else(|| {
                                self.config.lock().unwrap().config().default_model.clone()
                            });
                            let prov = self
                                .control
                                .external_harnesses
                                .get("root")
                                .map(|h| code_config::harness_provider_key(h.harness_name()))
                                .or_else(|| {
                                    root_model.as_deref().and_then(|m| {
                                        code_config::parse_harness_model_id(m)
                                            .map(|(h, _)| code_config::harness_provider_key(&h))
                                    })
                                })
                                .unwrap_or_else(|| "harness:unknown".into());
                            let mdl = root_model.unwrap_or_else(|| format!("{prov}/default"));
                            (sid, prov, mdl)
                        }
                    } else {
                        let agent = j.agents.get(agent_id);
                        let raw_harness = agent
                            .map(|a| a.agent.clone())
                            .unwrap_or_else(|| "unknown".into());
                        let prov = code_config::harness_provider_key(&raw_harness);
                        let mdl = agent
                            .and_then(|a| a.model.clone())
                            .unwrap_or_else(|| prov.clone());
                        (sid, prov, mdl)
                    }
                };
                let usage = crate::schema::UsageRecord {
                    call_id: format!("ext-usage-{}", Uuid::new_v4()),
                    session_id,
                    agent_id: agent_id.to_owned(),
                    provider,
                    endpoint: "harness".into(),
                    attempt: 1,
                    input_estimate: None,
                    model,
                    kind: "agent".into(),
                    tokens: crate::schema::Tokens {
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                        reasoning_tokens,
                    },
                    cost_usd,
                    partial: false,
                    context_used,
                    context_window,
                    quota: None,
                };
                let _ = self.control.commit(
                    agent_id,
                    HistoryEvent::Usage {
                        usage: usage.clone(),
                    },
                );
                self.control
                    .emit_for(agent_id, EngineEvent::Usage { usage });
            }
            ExternalHarnessEvent::Notice { message } => {
                let text = format!("[harness notice] {message}");
                let _ = self.control.commit(
                    agent_id,
                    HistoryEvent::Message {
                        from: "harness".into(),
                        to: agent_id.to_owned(),
                        text: text.clone(),
                    },
                );
                self.control.emit(EngineEvent::AgentMessage {
                    from: "harness".into(),
                    to: agent_id.to_owned(),
                    text,
                    breadcrumb: self.control.breadcrumb(agent_id),
                });
            }
            ExternalHarnessEvent::Error { message } => {
                self.finish_transcript_turn(agent_id);
                self.control.emit_for(
                    agent_id,
                    EngineEvent::Error {
                        error: EngineError::bad(message),
                    },
                );
            }
            ExternalHarnessEvent::TurnCompleted { .. } => {
                self.finish_transcript_turn(agent_id);
                self.folded_task_wrappers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .on_turn_completed(agent_id);
                self.control.emit_for(agent_id, EngineEvent::ReplyEnd);
            }
        }
    }
    fn handle_manage_heartbeat(
        &self,
        agent_id: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        let Some((turn_cancel, epoch)) = self
            .control
            .external_harnesses
            .get_entry(agent_id)
            .and_then(|e| e.active_turn_heartbeat_context())
        else {
            return Err("heartbeat tool requires an active harness turn".into());
        };
        let Some(barrier) = self.control.harness_turn_barriers.get(agent_id) else {
            return Err("heartbeat tool requires an active harness turn".into());
        };
        if cancel.is_cancelled() || turn_cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        crate::mail::heartbeat::execute(
            &self.control,
            agent_id,
            epoch,
            &arguments,
            &turn_cancel,
            &barrier,
        )
        .map_err(|e| e.message)
    }
}

#[async_trait]
impl ExternalHarnessCallbacks for EngineHarnessCallbacks {
    async fn authorize_action(
        &self,
        agent_id: &str,
        cwd: &Path,
        req: ExternalActionRequest,
        cancel: &CancellationToken,
    ) -> ExternalGateDecision {
        self.handle_authorize_action(agent_id, cwd, req, cancel)
            .await
    }

    async fn authorize_fs(
        &self,
        agent_id: &str,
        cwd: &Path,
        write: bool,
        path: &Path,
        before_bytes: Option<&[u8]>,
        write_content: Option<&str>,
        cancel: &CancellationToken,
    ) -> std::result::Result<(), String> {
        self.handle_authorize_fs(
            agent_id,
            cwd,
            write,
            path,
            before_bytes,
            write_content,
            cancel,
        )
        .await
    }

    fn commit_fs_write(
        &self,
        agent_id: &str,
        path: &Path,
        action: Box<dyn FnOnce() -> std::result::Result<(), String> + Send + '_>,
    ) -> std::result::Result<(), String> {
        self.handle_commit_fs_write(agent_id, path, action)
    }

    async fn list_shared_mcp_tools(
        &self,
        server_filter: Option<&str>,
        cancel: &CancellationToken,
    ) -> std::result::Result<Vec<SharedMcpDescriptor>, String> {
        self.handle_list_shared_mcp_tools(server_filter, cancel)
            .await
    }

    async fn describe_shared_mcp_tool(
        &self,
        server: &str,
        tool: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<SharedMcpDescriptor, String> {
        self.handle_describe_shared_mcp_tool(server, tool, cancel)
            .await
    }

    async fn call_shared_mcp_tool(
        &self,
        agent_id: &str,
        cwd: &Path,
        server: &str,
        tool: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        self.handle_call_shared_mcp_tool(agent_id, cwd, server, tool, arguments, cancel)
            .await
    }

    async fn run_shared_script(
        &self,
        agent_id: &str,
        cwd: &Path,
        code: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        self.handle_run_shared_script(agent_id, cwd, code, cancel)
            .await
    }

    async fn queue_terminal(
        &self,
        agent_id: &str,
        cwd: &Path,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        self.handle_queue_terminal(agent_id, cwd, arguments, cancel)
            .await
    }

    async fn queue_user_script(
        &self,
        agent_id: &str,
        cwd: &Path,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        self.handle_queue_user_script(agent_id, cwd, arguments, cancel)
            .await
    }

    async fn manage_agents(
        &self,
        caller_agent_id: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        self.handle_manage_agents(caller_agent_id, arguments, cancel)
            .await
    }

    async fn manage_heartbeat(
        &self,
        agent_id: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        self.handle_manage_heartbeat(agent_id, arguments, cancel)
    }

    async fn confirm_adapter_download(
        &self,
        agent_id: &str,
        prompt: AdapterDownloadPrompt,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, String> {
        self.handle_confirm_adapter_download(agent_id, prompt, cancel)
            .await
    }

    async fn confirm_npx_fallback(
        &self,
        agent_id: &str,
        package: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, String> {
        self.handle_confirm_npx_fallback(agent_id, package, cancel)
            .await
    }

    fn on_event(&self, agent_id: &str, event: ExternalHarnessEvent) {
        self.handle_on_event(agent_id, event);
    }

    fn on_turn_finished(&self, agent_id: &str) {
        self.finish_transcript_turn(agent_id);
    }

    fn on_flush_transcript_and_run(&self, agent_id: &str, action: Box<dyn FnOnce() + Send + '_>) {
        let mut buf = self
            .transcript_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ev) = buf.flush(agent_id) {
            let _ = self.control.commit(agent_id, ev);
        }
        action();
    }
}

impl Drop for EngineHarnessCallbacks {
    fn drop(&mut self) {
        let mut buf = self
            .transcript_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (agent_id, ev) in buf.drain_all() {
            let _ = self.control.commit(&agent_id, ev);
        }
    }
}

/// Entry point from `tree::execute` when a `task` tool call targets an external harness.
pub(crate) async fn start_external_harness(
    state: &State,
    harness_name: &str,
    args: &Value,
    task_call_id: &str,
    cancel: &CancellationToken,
    approved_cwd: Option<&Path>,
    native_launcher: NativeChildSpawner,
) -> Result<String, EngineError> {
    if let Some(target_id) = super::task_continue(args)? {
        return continue_external_harness(state, target_id, args, task_call_id, cancel).await;
    }
    let session_cwd = state.control.journal.lock().unwrap().header.cwd.clone();
    let resolver = crate::paths::Resolver::new(state.cwd.clone());
    let cwd = resolver
        .resolve(args["cwd"].as_str().unwrap_or("."))
        .map_err(|e| EngineError::bad(e.to_string()))?;
    if !crate::paths::metadata(&cwd).is_ok_and(|meta| meta.is_dir()) {
        return Err(EngineError::bad("child cwd is not a directory"));
    }
    resolver
        .validate(&cwd)
        .map_err(|e| EngineError::bad(e.to_string()))?;
    if !cwd.starts_with(&session_cwd) && approved_cwd != Some(cwd.as_path()) {
        return Err(EngineError::bad(
            "child cwd is outside the session directory and was not approved",
        ));
    }

    start_external_harness_core(
        Arc::clone(&state.control),
        Arc::clone(&state.config),
        Arc::clone(&state.gate),
        native_launcher,
        Some(&state.tools),
        session_cwd,
        state.agent_id.clone(),
        cwd,
        state.current_remaining_depth(),
        harness_name.to_owned(),
        args,
        task_call_id,
        cancel,
    )
    .await
}

/// Boxed wrapper so `manage_agents(action: "start")` can spawn nested external
/// harnesses recursively without infinite future size.
#[allow(clippy::too_many_arguments)]
fn start_external_harness_detached(
    control: Arc<Control>,
    config: Arc<Mutex<ConfigStore>>,
    gate: Arc<dyn PermissionGate>,
    native_launcher: NativeChildSpawner,
    session_cwd: PathBuf,
    parent_id: String,
    parent_cwd: PathBuf,
    parent_remaining: Option<usize>,
    harness_name: String,
    args: Value,
    task_call_id: String,
    cancel: CancellationToken,
) -> Pin<Box<dyn Future<Output = Result<String, EngineError>> + Send>> {
    Box::pin(async move {
        let resolver = crate::paths::Resolver::new(parent_cwd);
        let cwd = resolver
            .resolve(args["cwd"].as_str().unwrap_or("."))
            .map_err(|e| EngineError::bad(e.to_string()))?;
        if !crate::paths::metadata(&cwd).is_ok_and(|meta| meta.is_dir()) {
            return Err(EngineError::bad("child cwd is not a directory"));
        }
        resolver
            .validate(&cwd)
            .map_err(|e| EngineError::bad(e.to_string()))?;
        if !cwd.starts_with(&session_cwd) {
            return Err(EngineError::bad(
                "external harness cannot start a child outside the session directory",
            ));
        }
        start_external_harness_core(
            control,
            config,
            gate,
            native_launcher,
            None,
            session_cwd,
            parent_id,
            cwd,
            parent_remaining,
            harness_name,
            &args,
            &task_call_id,
            &cancel,
        )
        .await
    })
}

#[allow(clippy::too_many_arguments)]
async fn start_external_harness_core(
    control: Arc<Control>,
    config: Arc<Mutex<ConfigStore>>,
    gate: Arc<dyn PermissionGate>,
    native_launcher: NativeChildSpawner,
    parent_tools: Option<&crate::tools::ToolBox>,
    session_cwd: PathBuf,
    parent_id: String,
    cwd: PathBuf,
    parent_remaining: Option<usize>,
    harness_name: String,
    args: &Value,
    task_call_id: &str,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    if control.flat_mode() {
        if parent_id != "root" {
            return Err(EngineError::bad(
                "flat-mode children cannot start subagents",
            ));
        }
        if args.get("maxDescendants").is_some() {
            return Err(EngineError::bad(
                "maxDescendants is unavailable in flat mode",
            ));
        }
    }
    if control.journal.lock().unwrap().settings.exclusive.is_some() {
        return Err(EngineError::bad(
            "external harnesses cannot be launched in exclusive mode",
        ));
    }
    if parent_remaining == Some(0) {
        let depth = control.journal.lock().unwrap().depth(&parent_id);
        let max = config
            .lock()
            .unwrap()
            .config()
            .subagents
            .max_depth
            .unwrap_or(depth);
        return Err(EngineError::bad(format!(
            "subagent depth exhausted: depth {depth} of {max}; cannot launch depth {}",
            depth + 1
        )));
    }
    let store_snapshot = config.lock().unwrap().clone();
    let normalized_harness = harness_name.trim().to_ascii_lowercase();
    let resolved_cfg = control
        .resolve_effective_harness(&normalized_harness)
        .ok_or_else(|| {
            EngineError::bad(format!("unknown external harness '{normalized_harness}'"))
        })?;
    if !resolved_cfg.is_enabled() {
        return Err(EngineError::bad(format!(
            "external harness '{normalized_harness}' is disabled"
        )));
    }
    let host = control.harness_host().ok_or_else(|| {
        EngineError::bad("external harness runtime is not configured for this session")
    })?;
    let prompt = args["prompt"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| EngineError::bad("prompt required"))?
        .to_owned();
    let harness_key = code_config::harness_provider_key(&normalized_harness);
    let mut requested_model = args["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            code_config::parse_harness_model_id(s)
                .filter(|(h, _)| h == &normalized_harness)
                .map(|(_, m)| m)
                .unwrap_or_else(|| s.to_owned())
        });
    let title = args["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(80).collect::<String>())
        .unwrap_or_else(|| {
            let first = prompt.lines().next().unwrap_or(&normalized_harness).trim();
            first.chars().take(80).collect()
        });
    let background = args["background"] == true;
    let child_remaining = parent_remaining.map(|d| d.saturating_sub(1));

    // Capture the shared child-admission epoch token BEFORE checking indeterminate
    // steers or entering the journal lock so any concurrent indeterminate-steer
    // cancellation cascade either cancels this token or is already visible via
    // `has_indeterminate_steers()`, leaving zero escape window for background children.
    let children_epoch_cancel = control.admit_child_epoch(Some(cancel))?;

    let id = format!("{normalized_harness}-{}", Uuid::new_v4());
    let (child_depth, max_depth, agent, execution, run, is_read_only_scope) = {
        let mut j = control.journal.lock().unwrap();
        if j.settings.exclusive.is_some() {
            return Err(EngineError::bad(
                "external harnesses cannot be launched in exclusive mode",
            ));
        }
        control.check_harness_subagent_toggles_with_journal(
            &j,
            &normalized_harness,
            requested_model.as_deref(),
            true,
        )?;
        super::launch::check_capacity(&j, &parent_id, &store_snapshot)?;
        let mut policy = j
            .executions
            .get(&parent_id)
            .map(|e| e.model_policy.clone())
            .unwrap_or_default();
        if let Some(value) = args.get("models") {
            let layer: crate::ModelPolicy = serde_json::from_value(value.clone())
                .map_err(|e| EngineError::bad(e.to_string()))?;
            layer.validate()?;
            policy.push(layer);
        }
        if !policy.is_empty() {
            if let Some(ref m) = requested_model {
                let candidate = code_config::harness_model_id(&normalized_harness, m);
                if !crate::subtree::permits(&policy, &candidate) {
                    return Err(EngineError::bad(format!(
                        "model '{candidate}' is not permitted by this agent's model policy"
                    )));
                }
            } else {
                let default_raw = control
                    .harness_probes
                    .lock()
                    .unwrap()
                    .default_model(&normalized_harness);
                match default_raw {
                    Some(m) => {
                        let candidate = code_config::harness_model_id(&normalized_harness, &m);
                        if !crate::subtree::permits(&policy, &candidate) {
                            return Err(EngineError::bad(format!(
                                "default model '{candidate}' for harness '{normalized_harness}' is not permitted by this agent's model policy; pass an explicit permitted model"
                            )));
                        }
                        // Pin the policy-verified model explicitly at launch so the
                        // harness cannot run a different live default model.
                        requested_model = Some(m);
                    }
                    None => {
                        return Err(EngineError::bad(format!(
                            "this agent's model policy restricts allowed models; pass an explicit permitted model for harness '{normalized_harness}'"
                        )));
                    }
                }
            }
        }
        // Pin the probed default model when known so continuation and queued-turn
        // toggle checks validate the exact model the child actually launched with.
        if requested_model.is_none()
            && let Some(m) = control
                .harness_probes
                .lock()
                .unwrap()
                .default_model(&normalized_harness)
        {
            requested_model = Some(m);
        }
        control.check_harness_subagent_toggles_with_journal(
            &j,
            &normalized_harness,
            requested_model.as_deref(),
            false,
        )?;
        let model_label = match &requested_model {
            Some(m) => code_config::harness_model_id(&normalized_harness, m),
            None => harness_key.clone(),
        };
        let agent = AgentRecord {
            agent_id: id.clone(),
            parent_id: Some(parent_id.clone()),
            agent: normalized_harness.clone(),
            model: Some(model_label),
            status: "running".into(),
            created_at: sessions::now(),
            stable_prompt: String::new(),
        };
        let inherited_budget =
            crate::subtree::remaining(&j, &parent_id).map(|n| n.saturating_sub(1));
        let max_descendants = match args.get("maxDescendants") {
            Some(value) => {
                let cap = value.as_u64().ok_or_else(|| {
                    EngineError::bad("maxDescendants must be a nonnegative integer")
                })?;
                Some(inherited_budget.map_or(cap, |n| n.min(cap)))
            }
            None => inherited_budget,
        };
        let execution = AgentExecution {
            title,
            spawning_context: j.contexts.get(&parent_id).copied(),
            max_descendants,
            model_policy: policy,
            launch_id: Uuid::new_v4().to_string(),
            original_task: prompt.clone(),
            agent_id: id.clone(),
            cwd: cwd.clone(),
            remaining_depth: child_remaining,
            task: prompt.clone(),
            background,
            reasoning_effort: None,
        };
        let scope = crate::scopes::task_scope(&j, &parent_id, &id, &cwd, args)?;
        let is_read_only_scope = scope.paths.is_empty() && scope.grants.is_empty();
        // Reserve `AgentRun` atomically inside the journal admission lock so a
        // concurrent `stop_subtree` or indeterminate-steer cascade can never miss
        // this child or let it proceed uncancelled.
        if cancel.is_cancelled() || children_epoch_cancel.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        let run = AgentRun::new(parent_id.clone(), &children_epoch_cancel.child_token());
        j.register(agent.clone())?;
        let append_res: Result<(EventEnvelope, EventEnvelope, EventEnvelope), EngineError> =
            (|| {
                let env1 = j.append(
                    &id,
                    HistoryEvent::AgentStarted {
                        agent: agent.clone(),
                        execution: execution.clone(),
                        task_call_id: Some(task_call_id.to_owned()),
                    },
                )?;
                let env2 = j.append(&id, HistoryEvent::AgentScope { scope })?;
                let env3 = j.append(
                    &id,
                    HistoryEvent::User {
                        text: prompt.clone(),
                        attachments: vec![],
                    },
                )?;
                Ok((env1, env2, env3))
            })();
        let (env1, env2, env3) = match append_res {
            Ok(envs) => envs,
            Err(err) => {
                let mut failed = agent.clone();
                failed.status = "failed".into();
                let _ = j.update_agent(failed);
                return Err(err);
            }
        };
        control
            .runtime
            .agents
            .lock()
            .unwrap()
            .insert(id.clone(), Arc::clone(&run));
        let depth = j.depth(&id);
        let max_d = store_snapshot.config().subagents.max_depth;
        drop(j);
        control.emit(EngineEvent::Committed { envelope: env1 });
        control.emit(EngineEvent::Committed { envelope: env2 });
        control.emit(EngineEvent::Committed { envelope: env3 });
        (depth, max_d, agent, execution, run, is_read_only_scope)
    };
    let run_cancel = run.cancel.clone();
    let mut reservation = ExternalReservationGuard {
        control: Arc::clone(&control),
        id: id.clone(),
        run: Arc::clone(&run),
        entry: None,
        armed: true,
    };
    control.emit(EngineEvent::AgentStarted {
        agent: agent.clone(),
        execution: execution.clone(),
        breadcrumb: control.breadcrumb(&id),
        task_call_id: Some(task_call_id.to_owned()),
    });

    let not_gated_dedup = Arc::new(Mutex::new(NotGatedDedup::new()));
    let callbacks = EngineHarnessCallbacks::new(
        Arc::clone(&control),
        Arc::clone(&config),
        Arc::clone(&gate),
        session_cwd,
        Arc::clone(&not_gated_dedup),
        native_launcher,
        None,
    );
    let shared_servers: Vec<String> = callbacks.shared_mcp_servers().into_iter().collect();
    let launch_params = ExternalHarnessLaunchParams {
        harness: normalized_harness.clone(),
        resolved_config: if is_read_only_scope {
            resolved_cfg.with_write_text_file(false)
        } else {
            resolved_cfg
        },
        model: requested_model.clone(),
        effort: None,
        session_id: control.harness_session_key(),
        agent_id: id.clone(),
        cwd,
        depth: child_depth,
        max_depth,
        allow_user_queue: control.user_terminals_enabled(),
        allow_agents: true,
        allow_client_fs: true,
        toolless: false,
        read_only_scope: is_read_only_scope,
        enabled_harnesses: control.enabled_harness_names(),
        config: store_snapshot,
        shared_mcp_servers: shared_servers,
    };

    // Link startup cancellation to BOTH `run.cancel` (for `stop_subtree`) and
    // caller `cancel` (for foreground cancellation) so neither can hang startup.
    let spawn_cancel = run_cancel.child_token();
    let cancel_bridge = if !background {
        let parent_c = cancel.clone();
        let child_c = spawn_cancel.clone();
        Some(tokio::spawn(async move {
            parent_c.cancelled().await;
            child_c.cancel();
        }))
    } else {
        None
    };

    // Mark relay usage before spawning so `SessionLifetime::drop` always cleans up
    // the loopback MCP relay even if all harness children exit before drop.
    control.external_harnesses.mark_relay_used();
    let spawned = host
        .spawn_harness(
            launch_params,
            callbacks as Arc<dyn ExternalHarnessCallbacks>,
            &spawn_cancel,
        )
        .await;
    if let Some(bridge) = cancel_bridge {
        bridge.abort();
    }
    let handle = match spawned {
        Ok(h) => h,
        Err(err) => {
            reservation.armed = false;
            let st = if spawn_cancel.is_cancelled() {
                "killed"
            } else {
                "failed"
            };
            let _ = control.agent_status(&id, st);
            *run.result.lock().unwrap() = Some(Err(EngineError::bad(err.clone())));
            run.done.notify_waiters();
            control.changed.notify_waiters();
            control.resume_for_mail(None);
            return Err(EngineError::bad(err));
        }
    };

    // Re-check enablement, subagent toggles, and cancellation after async startup
    // (e.g., adapter download confirmation or handshake) so a concurrent mid-session
    // disable never slips a newly spawned child past the gate.
    if run_cancel.is_cancelled()
        || !control.is_harness_subagent_allowed(&normalized_harness, requested_model.as_deref())
    {
        handle.shutdown().await;
        return Err(EngineError::bad(format!(
            "external harness '{normalized_harness}' was disabled or cancelled during startup"
        )));
    }

    let entry = control.external_harnesses.register_active(
        id.clone(),
        Arc::clone(&handle),
        not_gated_dedup,
    );
    reservation.entry = Some(Arc::clone(&entry));

    // Final post-registration check closes any narrow race between toggle/enablement
    // checks and `register_active` so `mark_draining` cannot miss this entry.
    if run_cancel.is_cancelled()
        || entry.is_draining()
        || !control.is_harness_subagent_allowed(&normalized_harness, requested_model.as_deref())
    {
        let _ = entry.close();
        if let Some(dead) = control.external_harnesses.take(&id) {
            dead.shutdown().await;
        }
        return Err(EngineError::bad(format!(
            "external harness '{normalized_harness}' was disabled or cancelled during startup"
        )));
    }

    let job_id = if background {
        match control.start_job(
            &parent_id,
            "task",
            format!("{normalized_harness} ({})", execution.title),
            Some(id.clone()),
            run_cancel.clone(),
            run.barrier.clone(),
        ) {
            Ok(job) => Some(job.id.clone()),
            Err(err) => {
                let _ = entry.close();
                if let Some(dead) = control.external_harnesses.take(&id) {
                    dead.shutdown().await;
                }
                return Err(err);
            }
        }
    } else {
        None
    };

    reservation.armed = false;
    spawn_and_await_external_turn(
        control,
        id,
        parent_id,
        Some(normalized_harness),
        parent_tools,
        run,
        entry,
        prompt,
        job_id,
        background,
        cancel,
    )
    .await
}
