//! External harness tree integration: launches external harness children
//! (`agy`, `claude`, `codex`, `grok`, `opencode`) as first-class nodes in
//! cockpit-code's agent tree, bridges permission/fs/MCP/user-queue/subagent
//! callbacks to `code-engine`, and handles mid-turn steering, interrupts, and
//! cascading cancellation.

use super::{
    harness_script,
    harness_turn::{
        ExternalReservationGuard, continue_external_harness, spawn_and_await_external_turn,
    },
    *,
};
use crate::{
    harness_api::{
        AdapterDownloadPrompt, ExternalActionKind, ExternalActionRequest, ExternalGateDecision,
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
const MAX_EXTERNAL_COMMAND_AUTH_BYTES: usize = 256 * 1024;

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
        })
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
        let call = ToolCall {
            id: format!("ext-{}", Uuid::new_v4()),
            name: tool_name.to_owned(),
            arguments,
            complete: true,
        };
        let mut op = PreparedOperation::metadata(call, cwd.to_path_buf(), target);
        op.agent_id = agent_id.to_owned();
        op.breadcrumb = self.control.breadcrumb(agent_id);
        if let Some(cmd) = command {
            op.command = Some(cmd);
        }
        if let Some(sh) = shell {
            op.shell = sh.to_owned();
        }
        let _ = op.locate(&self.control.spaces);
        op
    }

    fn has_restricted_write_scope(&self, agent_id: &str) -> bool {
        let j = self.control.journal.lock().unwrap();
        let own_restricted = j.scopes.get(agent_id).is_some_and(|s| {
            s.paths.is_empty() || s.exclusive || !s.paths.iter().any(|p| p == &j.header.cwd)
        });
        let sibling_exclusive = j.scopes.iter().any(|(id, s)| {
            id != agent_id
                && s.exclusive
                && !s.paths.is_empty()
                && j.agents.get(id).is_some_and(|a| {
                    matches!(
                        a.status.as_str(),
                        "running" | "waiting" | "compacting" | "roadblocked"
                    ) || a.status.starts_with("queued")
                })
        });
        own_restricted || sibling_exclusive
    }

    async fn ask_explicit_approval(
        &self,
        agent_id: &str,
        tool: &str,
        reason: String,
        details: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, String> {
        if self.control.unattended() {
            return Err(format!(
                "cannot prompt for {tool} confirmation in unattended mode: {reason}"
            ));
        }
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let id = Uuid::new_v4().to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        struct ApprovalCleanupGuard {
            control: Arc<Control>,
            id: String,
            clock_started: bool,
        }
        impl Drop for ApprovalCleanupGuard {
            fn drop(&mut self) {
                self.control.approvals.lock().unwrap().remove(&self.id);
                if self.clock_started {
                    self.control
                        .goal_clock
                        .lock()
                        .unwrap()
                        .resume(&format!("approval:{}", self.id));
                }
            }
        }
        self.control.approvals.lock().unwrap().insert(
            id.clone(),
            crate::PendingApproval {
                decision: tx,
                every_mode: false,
                safety: None,
                agent: agent_id.to_owned(),
            },
        );
        let mut guard = ApprovalCleanupGuard {
            control: Arc::clone(&self.control),
            id: id.clone(),
            clock_started: false,
        };
        if self.control.unattended() {
            return Err(format!(
                "cannot prompt for {tool} confirmation in unattended mode: {reason}"
            ));
        }
        let request = ApprovalRequest {
            call_id: format!("ext-confirm-{id}"),
            parent_call_id: None,
            id: id.clone(),
            agent_id: agent_id.to_owned(),
            breadcrumb: self.control.breadcrumb(agent_id),
            job_id: None,
            tool: tool.to_owned(),
            target: None,
            diff: None,
            command: None,
            requested: details.clone(),
            resolved: details,
            reason,
            sidecar_verdict: None,
            sidecar_reason: None,
            sidecar_hint: None,
            grant_key: None,
            grant_scope: None,
            safety_unavailable: false,
        };
        let _ = self.control.commit(
            agent_id,
            HistoryEvent::ApprovalRequested {
                request: request.clone(),
            },
        );
        self.control
            .goal_clock
            .lock()
            .unwrap()
            .wait(format!("approval:{id}"));
        guard.clock_started = true;
        self.control.emit(EngineEvent::ApprovalRequest { request });
        let decision = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err("cancelled while awaiting user confirmation".into());
            }
            res = rx => {
                res.map_err(|_| "confirmation channel closed".to_owned())?
            }
        };
        drop(guard);
        let allowed = matches!(decision, ApprovalDecision::Once | ApprovalDecision::Session);
        let _ = self.control.commit(
            agent_id,
            HistoryEvent::Approval {
                id,
                granted: allowed,
                reason: if allowed {
                    "confirmed by user".into()
                } else {
                    "declined by user".into()
                },
                verdict: None,
                hint: None,
            },
        );
        Ok(allowed)
    }

    async fn handle_authorize_action(
        &self,
        agent_id: &str,
        cwd: &Path,
        req: ExternalActionRequest,
        cancel: &CancellationToken,
    ) -> ExternalGateDecision {
        if cancel.is_cancelled() {
            return ExternalGateDecision::Cancel;
        }
        let resolver = crate::paths::Resolver::new(cwd.to_path_buf());
        let mut resolved_pairs: Vec<(String, PathBuf)> = Vec::with_capacity(req.paths.len());
        for raw in &req.paths {
            let trimmed = raw.trim();
            if trimmed.is_empty() || raw.contains('\0') || trimmed.starts_with('~') {
                return ExternalGateDecision::Reject(format!("invalid harness path '{raw}'"));
            }
            match resolver.resolve_literal(raw) {
                Ok(resolved) => resolved_pairs.push((raw.clone(), resolved)),
                Err(err) => {
                    return ExternalGateDecision::Reject(format!(
                        "invalid harness path '{raw}': {err}"
                    ));
                }
            }
        }

        let is_write_action = matches!(
            req.action_kind,
            ExternalActionKind::Edit | ExternalActionKind::Delete | ExternalActionKind::Move
        );
        if is_write_action {
            if resolved_pairs.is_empty() && self.has_restricted_write_scope(agent_id) {
                return ExternalGateDecision::Reject(
                    "opaque write/delete action rejected under restricted agent write scope".into(),
                );
            }
            for (_, resolved) in &resolved_pairs {
                if self.control.write_scope_blocked(agent_id, resolved) {
                    return ExternalGateDecision::Reject(format!(
                        "write path '{}' is outside this agent's write scope",
                        resolved.display()
                    ));
                }
            }
        }

        if req
            .command
            .as_ref()
            .is_some_and(|c| c.len() > MAX_EXTERNAL_COMMAND_AUTH_BYTES)
        {
            return ExternalGateDecision::Reject(format!(
                "command exceeds maximum authorization size ({MAX_EXTERNAL_COMMAND_AUTH_BYTES} bytes)"
            ));
        }

        if req.action_kind == ExternalActionKind::Execute {
            // Inspect ALL working-directory aliases (`cwd`, `workdir`, `workingDirectory`,
            // `working_directory`) without stopping early, failing closed on non-string,
            // empty, NUL, tilde-prefixed (`~`), invalid, or conflicting directories,
            // while keeping `shell_op.cwd` pinned to the agent's permission boundary.
            let mut exec_cwd: Option<PathBuf> = None;
            if let Some(raw_obj) = req.raw_input.as_ref().and_then(Value::as_object) {
                for key in ["cwd", "workdir", "workingDirectory", "working_directory"] {
                    if let Some(val) = raw_obj.get(key) {
                        let Some(raw_dir) = val.as_str() else {
                            return ExternalGateDecision::Reject(format!(
                                "invalid non-string execute '{key}' field"
                            ));
                        };
                        let trimmed = raw_dir.trim();
                        if trimmed.is_empty() || raw_dir.contains('\0') || trimmed.starts_with('~')
                        {
                            return ExternalGateDecision::Reject(format!(
                                "invalid execute '{key}' path '{raw_dir}'"
                            ));
                        }
                        match resolver.resolve_literal(raw_dir) {
                            Ok(resolved_dir) => {
                                if let Some(prev) = &exec_cwd
                                    && prev != &resolved_dir
                                {
                                    return ExternalGateDecision::Reject(format!(
                                        "conflicting execute working directory in '{key}'"
                                    ));
                                }
                                exec_cwd = Some(resolved_dir);
                            }
                            Err(err) => {
                                return ExternalGateDecision::Reject(format!(
                                    "invalid execute '{key}' path '{raw_dir}': {err}"
                                ));
                            }
                        }
                    }
                }
            }
            // Never fall back to untrusted display `req.title` as `op.command`:
            // if the structured command is absent, classify as opaque `"mcp"` with
            // `command = None` so static read-only command matchers cannot auto-approve it.
            let structured_cmd = req.command.clone().filter(|c| !c.trim().is_empty());
            let shell_args = json!({
                "harness": req.harness,
                "title": req.title,
                "command": structured_cmd,
                "paths": req.paths,
                "rawInput": req.raw_input,
            });
            let (tool_name, op_cmd, op_shell) = match structured_cmd {
                Some(cmd) => ("shell", Some(cmd), None),
                None => ("mcp", None, None),
            };
            let mut shell_op =
                self.build_op(agent_id, cwd, tool_name, shell_args, None, op_cmd, op_shell);
            if let Some(dir) = exec_cwd {
                shell_op.execution_cwd = Some(dir);
            }
            if let Err(err) = self.gate.authorize(&shell_op, cancel).await {
                if cancel.is_cancelled() {
                    return ExternalGateDecision::Cancel;
                }
                return ExternalGateDecision::Reject(err.to_string());
            }
            for (raw, resolved) in resolved_pairs {
                let path_op = self.build_op(
                    agent_id,
                    cwd,
                    "read",
                    json!({
                        "harness": req.harness.as_str(),
                        "title": req.title,
                        "path": raw,
                    }),
                    Some(resolved),
                    None,
                    None,
                );
                if let Err(err) = self.gate.authorize(&path_op, cancel).await {
                    if cancel.is_cancelled() {
                        return ExternalGateDecision::Cancel;
                    }
                    return ExternalGateDecision::Reject(err.to_string());
                }
            }
            return ExternalGateDecision::AllowOnce;
        }

        let tool_name = match req.action_kind {
            ExternalActionKind::Execute => unreachable!(),
            ExternalActionKind::Edit | ExternalActionKind::Delete | ExternalActionKind::Move => {
                if resolved_pairs.is_empty() {
                    "mcp"
                } else {
                    "write"
                }
            }
            ExternalActionKind::Read | ExternalActionKind::Search => {
                if resolved_pairs.is_empty() {
                    "mcp"
                } else {
                    "read"
                }
            }
            ExternalActionKind::Fetch => "web_fetch",
            ExternalActionKind::Mcp
            | ExternalActionKind::Permissions
            | ExternalActionKind::Other => "mcp",
        };

        if resolved_pairs.is_empty() {
            let args = json!({
                "harness": req.harness.as_str(),
                "title": req.title,
                "command": req.command,
                "rawInput": req.raw_input,
            });
            let op = self.build_op(agent_id, cwd, tool_name, args, None, None, None);
            if let Err(err) = self.gate.authorize(&op, cancel).await {
                if cancel.is_cancelled() {
                    return ExternalGateDecision::Cancel;
                }
                return ExternalGateDecision::Reject(err.to_string());
            }
            return ExternalGateDecision::AllowOnce;
        }

        for (raw, resolved) in resolved_pairs {
            let args = json!({
                "harness": req.harness.as_str(),
                "title": req.title,
                "path": raw,
                "paths": req.paths,
                "rawInput": req.raw_input,
            });
            let op = self.build_op(agent_id, cwd, tool_name, args, Some(resolved), None, None);
            if let Err(err) = self.gate.authorize(&op, cancel).await {
                if cancel.is_cancelled() {
                    return ExternalGateDecision::Cancel;
                }
                return ExternalGateDecision::Reject(err.to_string());
            }
        }
        ExternalGateDecision::AllowOnce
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
        if write && self.control.write_scope_blocked(agent_id, path) {
            return Err(format!(
                "write path '{}' is outside this agent's write scope",
                path.display()
            ));
        }
        let tool_name = if write { "write" } else { "read" };
        let args = if write {
            let Some(proposed) = write_content else {
                return Err("missing proposed content for client fs write authorization".into());
            };
            json!({
                "path": path.display().to_string(),
                "content": proposed,
            })
        } else {
            json!({ "path": path.display().to_string() })
        };
        let mut op = self.build_op(
            agent_id,
            cwd,
            tool_name,
            args,
            Some(path.to_path_buf()),
            None,
            None,
        );
        if write && let Some(proposed) = write_content {
            harness_script::attach_write_diff(&mut op, path, before_bytes, proposed).await?;
        }
        self.gate
            .authorize(&op, cancel)
            .await
            .map_err(|e| e.to_string())
    }

    fn handle_commit_fs_write(
        &self,
        agent_id: &str,
        path: &Path,
        action: Box<dyn FnOnce() -> std::result::Result<(), String> + Send + '_>,
    ) -> std::result::Result<(), String> {
        let path_lock = crate::tools::path_barrier(path);
        let _path_guard = path_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.gate
            .commit_checked(
                Some((agent_id, path)),
                Box::new(|| action().map_err(|e| anyhow::anyhow!(e))),
            )
            .map_err(|e| e.to_string())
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
                if let Some(harness_name) = requested_harness_name(&store_snap, &arguments) {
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
                        let children_epoch = self
                            .control
                            .admit_child_epoch(Some(cancel))
                            .map_err(|e| e.to_string())?;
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
                self.control
                    .emit_for(agent_id, EngineEvent::Text { delta: text });
            }
            ExternalHarnessEvent::ThinkingDelta { text } => {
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
            } => {
                let args = json!({
                    "title": title,
                    "kind": kind,
                    "gated": gated,
                    "rawInput": raw_input,
                });
                if matches!(status.as_str(), "pending" | "in_progress") {
                    self.control.emit_for(
                        agent_id,
                        EngineEvent::ToolStart {
                            call: ToolCall {
                                id: tool_call_id,
                                name: format!("harness.{kind}"),
                                arguments: args,
                                complete: true,
                            },
                        },
                    );
                } else {
                    let output = if gated {
                        format!("{title} ({status})")
                    } else {
                        format!("[not gated] {title} ({status})")
                    };
                    self.control.emit_for(
                        agent_id,
                        EngineEvent::ToolEnd {
                            id: tool_call_id,
                            name: format!("harness.{kind}"),
                            output,
                            is_error: status == "failed",
                            details: ToolResultDetails::default(),
                        },
                    );
                }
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
                    let _ = self.control.commit(
                        agent_id,
                        HistoryEvent::HarnessNotGated {
                            tool_call_id: tool_call_id.clone(),
                            title: title.clone(),
                            action_kind: kind.clone(),
                        },
                    );
                    self.control.emit_for(
                        agent_id,
                        EngineEvent::HarnessNotGated {
                            tool_call_id,
                            title,
                            action_kind: kind,
                        },
                    );
                }
            }
            ExternalHarnessEvent::Usage {
                input_tokens,
                output_tokens,
                context_used,
                context_window,
                cost_usd,
            } => {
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
                                .map(|h| h.harness_name().to_owned())
                                .or_else(|| {
                                    root_model
                                        .as_deref()
                                        .and_then(|m| m.split_once('/').map(|(p, _)| p.to_owned()))
                                })
                                .unwrap_or_else(|| "harness".into());
                            let mdl = root_model.unwrap_or_else(|| format!("{prov}/default"));
                            (sid, prov, mdl)
                        }
                    } else {
                        let agent = j.agents.get(agent_id);
                        let prov = agent
                            .map(|a| a.agent.clone())
                            .unwrap_or_else(|| "harness".into());
                        let mdl = agent
                            .and_then(|a| a.model.clone())
                            .unwrap_or_else(|| format!("harness/{prov}"));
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
                        input_tokens: Some(input_tokens),
                        output_tokens: Some(output_tokens),
                        cache_read_tokens: None,
                        cache_write_tokens: None,
                        reasoning_tokens: None,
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
                self.control.emit_for(
                    agent_id,
                    EngineEvent::Error {
                        error: EngineError::bad(message),
                    },
                );
            }
            ExternalHarnessEvent::TurnCompleted { .. } => {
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
    if !cwd.is_dir() {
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
        if !cwd.is_dir() {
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
    let mut requested_model = args["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.strip_prefix(&format!("{normalized_harness}/"))
                .unwrap_or(s)
                .to_owned()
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
    let (child_depth, max_depth, agent, execution, run) = {
        let mut j = control.journal.lock().unwrap();
        if j.settings.exclusive.is_some() {
            return Err(EngineError::bad(
                "external harnesses cannot be launched in exclusive mode",
            ));
        }
        if j.settings.disabled_providers.contains(&normalized_harness) {
            return Err(EngineError::bad(format!(
                "external harness '{normalized_harness}' is disabled in session model toggles"
            )));
        }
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
                let candidate = format!("{normalized_harness}/{m}");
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
                        let candidate = format!("{normalized_harness}/{m}");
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
        let harness_prefix = format!("{normalized_harness}/");
        let has_disabled_harness_model = j
            .settings
            .disabled_models
            .iter()
            .any(|m| m.starts_with(&harness_prefix));
        if requested_model.is_none() && has_disabled_harness_model {
            let default_raw = control
                .harness_probes
                .lock()
                .unwrap()
                .default_model(&normalized_harness);
            match default_raw {
                Some(m) => {
                    let full_id = format!("{normalized_harness}/{m}");
                    if j.settings.disabled_models.contains(&full_id) {
                        return Err(EngineError::bad(format!(
                            "default model '{full_id}' is disabled in session model toggles; pass an explicit enabled model"
                        )));
                    }
                    requested_model = Some(m);
                }
                None => {
                    return Err(EngineError::bad(format!(
                        "session model toggles disable models for harness '{normalized_harness}'; pass an explicit enabled model"
                    )));
                }
            }
        }
        if let Some(ref m) = requested_model {
            let full_id = format!("{normalized_harness}/{m}");
            if j.settings.disabled_models.contains(&full_id) {
                return Err(EngineError::bad(format!(
                    "model '{full_id}' is disabled in session model toggles"
                )));
            }
        }
        let model_label = match &requested_model {
            Some(m) => format!("{normalized_harness}/{m}"),
            None => format!("harness/{normalized_harness}"),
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
        (depth, max_d, agent, execution, run)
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
        resolved_config: resolved_cfg,
        model: requested_model,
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

    // Re-check enablement and cancellation after async startup (e.g., adapter
    // download confirmation or handshake) so a concurrent mid-session disable
    // never slips a newly spawned child past the gate.
    if run_cancel.is_cancelled() || !control.is_harness_enabled(&normalized_harness) {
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

    // Final post-registration check closes any narrow race between `is_harness_enabled`
    // and `register_active` so `mark_draining` cannot miss this entry.
    if run_cancel.is_cancelled()
        || entry.is_draining()
        || !control.is_harness_enabled(&normalized_harness)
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
