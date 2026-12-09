//! Pure authorization, write-scope enforcement, client-fs gating, and explicit
//! confirmation helpers for external harnesses.

use super::{harness_script, *};
use crate::{
    harness_api::{ExternalActionKind, ExternalActionRequest, ExternalGateDecision},
    tools::{PermissionGate, PreparedOperation},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

const MAX_EXTERNAL_COMMAND_AUTH_BYTES: usize = 256 * 1024;
const MAX_JOURNAL_TITLE_BYTES: usize = 1024;
const MAX_JOURNAL_REASON_BYTES: usize = 1024;
const MAX_JOURNAL_CMD_BYTES: usize = 4096;
const MAX_JOURNAL_PATH_BYTES: usize = 512;
const MAX_JOURNAL_PATHS: usize = 16;

fn action_kind_str(kind: ExternalActionKind) -> &'static str {
    match kind {
        ExternalActionKind::Read => "read",
        ExternalActionKind::Edit => "edit",
        ExternalActionKind::Delete => "delete",
        ExternalActionKind::Move => "move",
        ExternalActionKind::Search => "search",
        ExternalActionKind::Execute => "execute",
        ExternalActionKind::Fetch => "fetch",
        ExternalActionKind::Mcp => "mcp",
        ExternalActionKind::Permissions => "permissions",
        ExternalActionKind::Other => "other",
    }
}

fn harness_name_for_agent(control: &Control, agent_id: &str) -> Option<String> {
    if let Some(h) = control.external_harnesses.get(agent_id) {
        return Some(h.harness_name().to_owned());
    }
    let j = control.journal.lock().unwrap();
    if agent_id == "root" {
        return j
            .settings
            .model
            .as_deref()
            .and_then(code_config::parse_harness_model_id)
            .map(|(h, _)| h);
    }
    j.agents.get(agent_id).map(|a| a.agent.clone())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn commit_harness_permission(
    control: &Control,
    agent_id: &str,
    tool_call_id: &str,
    harness: Option<String>,
    action_kind: &str,
    title: &str,
    decision: &str,
    reason: Option<&str>,
    command: Option<&str>,
    paths: &[String],
) {
    let bounded_paths = paths
        .iter()
        .take(MAX_JOURNAL_PATHS)
        .map(|p| harness_script::clip_utf8(p, MAX_JOURNAL_PATH_BYTES))
        .collect();
    let _ = control.commit(
        agent_id,
        HistoryEvent::HarnessPermission {
            tool_call_id: harness_script::clip_utf8(tool_call_id, 256),
            harness,
            action_kind: harness_script::clip_utf8(action_kind, 64),
            title: harness_script::clip_utf8(title, MAX_JOURNAL_TITLE_BYTES),
            decision: decision.to_owned(),
            reason: reason.map(|r| harness_script::clip_utf8(r, MAX_JOURNAL_REASON_BYTES)),
            command: command.map(|c| harness_script::clip_utf8(c, MAX_JOURNAL_CMD_BYTES)),
            paths: bounded_paths,
        },
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_op(
    control: &Control,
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
    let harness = call.arguments["harness"].as_str().map(str::to_owned);
    let mut op = PreparedOperation::metadata(call, cwd.to_path_buf(), target);
    op.agent_id = agent_id.to_owned();
    op.breadcrumb = control.breadcrumb(agent_id);
    op.harness = harness;
    if let Some(cmd) = command {
        op.command = Some(cmd);
    }
    if let Some(sh) = shell {
        op.shell = sh.to_owned();
    }
    let _ = op.locate(&control.spaces);
    op
}

pub(super) fn agent_scope_flags(control: &Control, agent_id: &str) -> (bool, bool) {
    if agent_id == "root" {
        return (false, false);
    }
    let j = control.journal.lock().unwrap();
    let eff = crate::scopes::effective(&j, agent_id);
    let is_read_only = eff.paths.is_empty() && eff.grants.is_empty();
    let own_restricted = j.scopes.get(agent_id).is_some_and(|s| {
        s.paths.is_empty() || s.exclusive || !s.paths.iter().any(|p| p == &j.header.cwd)
    });
    let sibling_exclusive = j.scopes.iter().any(|(id, s)| {
        id != agent_id
            && !crate::scopes::is_ancestor(&j, id, agent_id)
            && !crate::scopes::is_ancestor(&j, agent_id, id)
            && s.exclusive
            && !s.paths.is_empty()
            && j.agents.get(id).is_some_and(|a| {
                matches!(
                    a.status.as_str(),
                    "running" | "waiting" | "compacting" | "roadblocked"
                ) || a.status.starts_with("queued")
            })
    });
    (
        is_read_only,
        is_read_only || own_restricted || sibling_exclusive,
    )
}

fn is_ambiguous_bulk_mutation(title: &str, raw_input: Option<&Value>) -> bool {
    let lower_title = title.to_ascii_lowercase();
    if lower_title.contains("apply_patch") || lower_title.contains("apply patch") {
        return true;
    }
    let Some(val) = raw_input else {
        return false;
    };
    let Some(obj) = val.as_object() else {
        return true;
    };
    const BULK_KEYS: &[&str] = &[
        "patch",
        "patch_text",
        "patchText",
        "diff",
        "edits",
        "changes",
        "files",
    ];
    if BULK_KEYS
        .iter()
        .any(|k| obj.get(*k).is_some_and(|v| !v.is_null()))
    {
        return true;
    }
    if obj.get("input").and_then(Value::as_str).is_some_and(|s| {
        s.contains("*** Begin Patch")
            || s.contains("*** Update File:")
            || s.contains("*** Add File:")
            || s.contains("*** Delete File:")
    }) {
        return true;
    }
    false
}

fn resolve_harness_paths(
    cwd: &Path,
    raw_paths: &[String],
) -> std::result::Result<Vec<(String, PathBuf)>, String> {
    let resolver = crate::paths::Resolver::new(cwd.to_path_buf());
    let mut resolved_pairs: Vec<(String, PathBuf)> = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        if raw.is_empty()
            || raw.trim().is_empty()
            || raw.contains('\0')
            || raw.trim_start().starts_with('~')
        {
            return Err(format!("invalid harness path '{raw}'"));
        }
        match resolver.resolve_literal(raw) {
            Ok(resolved) => resolved_pairs.push((raw.clone(), resolved)),
            Err(err) => return Err(format!("invalid harness path '{raw}': {err}")),
        }
    }
    Ok(resolved_pairs)
}

fn check_action_scope(
    control: &Control,
    agent_id: &str,
    action_kind: ExternalActionKind,
    title: &str,
    raw_input: Option<&Value>,
    resolved_pairs: &[(String, PathBuf)],
) -> std::result::Result<(), String> {
    let (is_read_only, has_restricted_write_scope) = agent_scope_flags(control, agent_id);
    if (is_read_only || has_restricted_write_scope) && is_ambiguous_bulk_mutation(title, raw_input)
    {
        return Err(
            "bulk/patch mutation cannot be confined to this agent's restricted write scope".into(),
        );
    }
    match action_kind {
        ExternalActionKind::Edit | ExternalActionKind::Delete | ExternalActionKind::Move => {
            if is_read_only {
                return Err(
                    "write/delete action is blocked under this agent's read-only scope (scope: [])"
                        .into(),
                );
            }
            if resolved_pairs.is_empty() && has_restricted_write_scope {
                return Err(
                    "opaque write/delete action rejected under restricted agent write scope".into(),
                );
            }
            for (_, resolved) in resolved_pairs {
                if control.write_scope_blocked(agent_id, resolved) {
                    return Err(format!(
                        "write path '{}' is outside this agent's write scope",
                        resolved.display()
                    ));
                }
            }
        }
        ExternalActionKind::Execute => {
            if is_read_only {
                return Err(
                    "shell execution is blocked under this agent's read-only scope (scope: [])"
                        .into(),
                );
            }
            if has_restricted_write_scope {
                return Err(
                    "shell execution cannot be confined to this agent's restricted write scope"
                        .into(),
                );
            }
        }
        ExternalActionKind::Mcp | ExternalActionKind::Permissions | ExternalActionKind::Other => {
            if is_read_only {
                return Err(format!(
                    "external action '{title}' cannot be verified as read-only under this agent's read-only scope"
                ));
            }
            if has_restricted_write_scope {
                return Err(format!(
                    "opaque external action '{title}' cannot be confined to this agent's restricted write scope"
                ));
            }
        }
        ExternalActionKind::Read | ExternalActionKind::Search | ExternalActionKind::Fetch => {}
    }
    Ok(())
}

pub(super) fn check_shared_mcp_scope(
    control: &Control,
    agent_id: &str,
    server: &str,
    tool: &str,
) -> std::result::Result<(), String> {
    let (is_read_only, has_restricted_write_scope) = agent_scope_flags(control, agent_id);
    if is_read_only {
        return Err(format!(
            "shared MCP tool '{server}.{tool}' cannot be verified as read-only under this agent's read-only scope"
        ));
    }
    if has_restricted_write_scope {
        return Err(format!(
            "shared MCP tool '{server}.{tool}' cannot be confined to this agent's restricted write scope"
        ));
    }
    Ok(())
}

pub(super) async fn ask_explicit_approval(
    control: &Arc<Control>,
    agent_id: &str,
    tool: &str,
    reason: String,
    details: Value,
    cancel: &CancellationToken,
) -> std::result::Result<bool, String> {
    if control.unattended() {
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
    control.approvals.lock().unwrap().insert(
        id.clone(),
        crate::PendingApproval {
            decision: tx,
            every_mode: false,
            safety: None,
            agent: agent_id.to_owned(),
        },
    );
    let mut guard = ApprovalCleanupGuard {
        control: Arc::clone(control),
        id: id.clone(),
        clock_started: false,
    };
    if control.unattended() {
        return Err(format!(
            "cannot prompt for {tool} confirmation in unattended mode: {reason}"
        ));
    }
    let request = ApprovalRequest {
        call_id: format!("ext-confirm-{id}"),
        parent_call_id: None,
        id: id.clone(),
        agent_id: agent_id.to_owned(),
        breadcrumb: control.breadcrumb(agent_id),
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
    let _ = control.commit(
        agent_id,
        HistoryEvent::ApprovalRequested {
            request: request.clone(),
        },
    );
    control
        .goal_clock
        .lock()
        .unwrap()
        .wait(format!("approval:{id}"));
    guard.clock_started = true;
    control.emit(EngineEvent::ApprovalRequest { request });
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
    let _ = control.commit(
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

/// RAII drop guard ensuring that if an in-flight `authorize_action` or
/// `authorize_fs` future is dropped early (for example when `PermissionBridge::decide`
/// wins a `tokio::select!` cancellation race), a `"cancel"` `HarnessPermission`
/// record is still committed durably exactly once.
struct PermissionCommitGuard<'a> {
    control: &'a Control,
    agent_id: &'a str,
    tool_call_id: String,
    harness: Option<String>,
    action_kind: &'static str,
    title: String,
    command: Option<String>,
    paths: Vec<String>,
    committed: bool,
}

impl<'a> PermissionCommitGuard<'a> {
    fn commit_once(&mut self, decision: &str, reason: Option<&str>) {
        if self.committed {
            return;
        }
        self.committed = true;
        commit_harness_permission(
            self.control,
            self.agent_id,
            &self.tool_call_id,
            self.harness.clone(),
            self.action_kind,
            &self.title,
            decision,
            reason,
            self.command.as_deref(),
            &self.paths,
        );
    }
}

impl Drop for PermissionCommitGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.commit_once("cancel", None);
        }
    }
}

pub(super) async fn authorize_action(
    control: &Control,
    gate: &Arc<dyn PermissionGate>,
    agent_id: &str,
    cwd: &Path,
    req: ExternalActionRequest,
    cancel: &CancellationToken,
) -> ExternalGateDecision {
    let mut commit_guard = PermissionCommitGuard {
        control,
        agent_id,
        tool_call_id: req.tool_call_id.clone(),
        harness: Some(req.harness.clone()),
        action_kind: action_kind_str(req.action_kind),
        title: req.title.clone(),
        command: req.command.clone(),
        paths: req.paths.clone(),
        committed: false,
    };
    let decision = authorize_action_inner(control, gate, agent_id, cwd, &req, cancel).await;
    let (decision_str, reason) = match &decision {
        ExternalGateDecision::AllowOnce | ExternalGateDecision::AllowAlways => ("allow", None),
        ExternalGateDecision::Reject(r) => ("reject", Some(r.as_str())),
        ExternalGateDecision::Cancel => ("cancel", None),
    };
    commit_guard.commit_once(decision_str, reason);
    decision
}

async fn authorize_action_inner(
    control: &Control,
    gate: &Arc<dyn PermissionGate>,
    agent_id: &str,
    cwd: &Path,
    req: &ExternalActionRequest,
    cancel: &CancellationToken,
) -> ExternalGateDecision {
    if cancel.is_cancelled() {
        return ExternalGateDecision::Cancel;
    }
    // The harness executes after the approval response, beyond the engine's launch checks.
    if cfg!(windows) && req.action_kind == ExternalActionKind::Execute {
        return ExternalGateDecision::Reject(
            "external harness execution is unavailable on Windows because the engine cannot enforce approval at launch".into(),
        );
    }
    let resolved_pairs = match resolve_harness_paths(cwd, &req.paths) {
        Ok(pairs) => pairs,
        Err(reason) => return ExternalGateDecision::Reject(reason),
    };

    if let Err(reason) = check_action_scope(
        control,
        agent_id,
        req.action_kind,
        &req.title,
        req.raw_input.as_ref(),
        &resolved_pairs,
    ) {
        return ExternalGateDecision::Reject(reason);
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
        let resolver = crate::paths::Resolver::new(cwd.to_path_buf());
        let mut exec_cwd: Option<PathBuf> = None;
        if let Some(raw_obj) = req.raw_input.as_ref().and_then(Value::as_object) {
            for key in [
                "cwd",
                "workdir",
                "workingDirectory",
                "working_directory",
                "directory",
                "dir",
            ] {
                if let Some(val) = raw_obj.get(key) {
                    let Some(raw_dir) = val.as_str() else {
                        return ExternalGateDecision::Reject(format!(
                            "invalid non-string execute '{key}' field"
                        ));
                    };
                    let trimmed = raw_dir.trim();
                    if trimmed.is_empty() || raw_dir.contains('\0') || trimmed.starts_with('~') {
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
        let mut shell_op = build_op(
            control, agent_id, cwd, tool_name, shell_args, None, op_cmd, op_shell,
        );
        if let Some(dir) = exec_cwd {
            shell_op.execution_cwd = Some(dir);
        }
        if let Err(err) = gate.authorize(&shell_op, cancel).await {
            if cancel.is_cancelled() {
                return ExternalGateDecision::Cancel;
            }
            return ExternalGateDecision::Reject(err.to_string());
        }
        for (raw, resolved) in &resolved_pairs {
            let path_op = build_op(
                control,
                agent_id,
                cwd,
                "read",
                json!({
                    "harness": req.harness.as_str(),
                    "title": req.title,
                    "path": raw,
                }),
                Some(resolved.clone()),
                None,
                None,
            );
            if let Err(err) = gate.authorize(&path_op, cancel).await {
                if cancel.is_cancelled() {
                    return ExternalGateDecision::Cancel;
                }
                return ExternalGateDecision::Reject(err.to_string());
            }
        }
        let fresh_pairs = match resolve_harness_paths(cwd, &req.paths) {
            Ok(pairs) => pairs,
            Err(reason) => return ExternalGateDecision::Reject(reason),
        };
        if let Err(reason) = check_action_scope(
            control,
            agent_id,
            req.action_kind,
            &req.title,
            req.raw_input.as_ref(),
            &fresh_pairs,
        ) {
            return ExternalGateDecision::Reject(reason);
        }
        // The files the command's approval read may have changed while its
        // paths were authorized.
        if let Err(err) = gate.confirm(&shell_op) {
            return ExternalGateDecision::Reject(err.to_string());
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
        ExternalActionKind::Mcp | ExternalActionKind::Permissions | ExternalActionKind::Other => {
            "mcp"
        }
    };

    if resolved_pairs.is_empty() {
        let args = json!({
            "harness": req.harness.as_str(),
            "title": req.title,
            "command": req.command,
            "rawInput": req.raw_input,
        });
        let op = build_op(control, agent_id, cwd, tool_name, args, None, None, None);
        if let Err(err) = gate.authorize(&op, cancel).await {
            if cancel.is_cancelled() {
                return ExternalGateDecision::Cancel;
            }
            return ExternalGateDecision::Reject(err.to_string());
        }
        let fresh_pairs = match resolve_harness_paths(cwd, &req.paths) {
            Ok(pairs) => pairs,
            Err(reason) => return ExternalGateDecision::Reject(reason),
        };
        if let Err(reason) = check_action_scope(
            control,
            agent_id,
            req.action_kind,
            &req.title,
            req.raw_input.as_ref(),
            &fresh_pairs,
        ) {
            return ExternalGateDecision::Reject(reason);
        }
        return ExternalGateDecision::AllowOnce;
    }

    for (raw, resolved) in &resolved_pairs {
        let args = json!({
            "harness": req.harness.as_str(),
            "title": req.title,
            "path": raw,
            "paths": req.paths,
            "rawInput": req.raw_input,
        });
        let op = build_op(
            control,
            agent_id,
            cwd,
            tool_name,
            args,
            Some(resolved.clone()),
            None,
            None,
        );
        if let Err(err) = gate.authorize(&op, cancel).await {
            if cancel.is_cancelled() {
                return ExternalGateDecision::Cancel;
            }
            return ExternalGateDecision::Reject(err.to_string());
        }
    }
    let fresh_pairs = match resolve_harness_paths(cwd, &req.paths) {
        Ok(pairs) => pairs,
        Err(reason) => return ExternalGateDecision::Reject(reason),
    };
    if let Err(reason) = check_action_scope(
        control,
        agent_id,
        req.action_kind,
        &req.title,
        req.raw_input.as_ref(),
        &fresh_pairs,
    ) {
        return ExternalGateDecision::Reject(reason);
    }
    ExternalGateDecision::AllowOnce
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn authorize_fs(
    control: &Control,
    gate: &Arc<dyn PermissionGate>,
    agent_id: &str,
    cwd: &Path,
    write: bool,
    path: &Path,
    before_bytes: Option<&[u8]>,
    write_content: Option<&str>,
    cancel: &CancellationToken,
) -> std::result::Result<(), String> {
    let path_str = path.display().to_string();
    let title = format!(
        "client fs {}: {path_str}",
        if write { "write" } else { "read" }
    );
    let kind = if write { "edit" } else { "read" };
    let mut commit_guard = PermissionCommitGuard {
        control,
        agent_id,
        tool_call_id: String::new(),
        harness: harness_name_for_agent(control, agent_id),
        action_kind: kind,
        title,
        command: None,
        paths: vec![path_str],
        committed: false,
    };
    let res = authorize_fs_inner(
        control,
        gate,
        agent_id,
        cwd,
        write,
        path,
        before_bytes,
        write_content,
        cancel,
    )
    .await;
    let (decision_str, reason) = match &res {
        Ok(()) => ("allow", None),
        Err(_) if cancel.is_cancelled() => ("cancel", None),
        Err(msg) => ("reject", Some(msg.as_str())),
    };
    commit_guard.commit_once(decision_str, reason);
    res
}

#[allow(clippy::too_many_arguments)]
async fn authorize_fs_inner(
    control: &Control,
    gate: &Arc<dyn PermissionGate>,
    agent_id: &str,
    cwd: &Path,
    write: bool,
    path: &Path,
    before_bytes: Option<&[u8]>,
    write_content: Option<&str>,
    cancel: &CancellationToken,
) -> std::result::Result<(), String> {
    let check_fs_write_scope = || -> std::result::Result<(), String> {
        if write {
            let (is_read_only, _) = agent_scope_flags(control, agent_id);
            if is_read_only {
                return Err(
                    "client fs write is blocked under this agent's read-only scope (scope: [])"
                        .into(),
                );
            }
            let resolver = crate::paths::Resolver::new(cwd.to_path_buf());
            let fresh_target = resolver
                .resolve_literal(&path.to_string_lossy())
                .map_err(|err| format!("invalid harness write path '{}': {err}", path.display()))?;
            if control.write_scope_blocked(agent_id, &fresh_target) {
                return Err(format!(
                    "write path '{}' is outside this agent's write scope",
                    fresh_target.display()
                ));
            }
        }
        Ok(())
    };
    check_fs_write_scope()?;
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
    let mut op = build_op(
        control,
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
    gate.authorize(&op, cancel)
        .await
        .map_err(|e| e.to_string())?;
    check_fs_write_scope()
}

pub(super) fn commit_fs_write(
    gate: &Arc<dyn PermissionGate>,
    agent_id: &str,
    path: &Path,
    action: Box<dyn FnOnce() -> std::result::Result<(), String> + Send + '_>,
) -> std::result::Result<(), String> {
    let path_lock = crate::tools::path_barrier(path);
    let _path_guard = path_lock.lock().unwrap_or_else(|e| e.into_inner());
    gate.commit_checked(
        Some((agent_id, path)),
        Box::new(|| action().map_err(|e| anyhow::anyhow!(e))),
    )
    .map_err(|e| e.to_string())
}
