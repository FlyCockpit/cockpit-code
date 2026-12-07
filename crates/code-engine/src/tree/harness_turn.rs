//! External harness turn launch, continuation, and reservation rollback guard.

use super::*;
use crate::harness_api::{ExternalHarnessEntry, QueuedHarnessMessage};
use serde_json::{Value, json};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

/// Maximum UTF-8 bytes included in a resumed-context preamble when spawning a
/// fresh root external harness process onto a session with prior history.
const MAX_RESUMED_CONTEXT_BYTES: usize = 24 * 1024;

/// Maximum UTF-8 bytes kept from a single historical turn in the resumed preamble.
const MAX_RESUMED_ENTRY_BYTES: usize = 3072;

/// Maximum UTF-8 bytes inlined from a single text attachment for an external harness.
const MAX_ATTACHMENT_INLINE_BYTES: usize = 8 * 1024;

fn clip_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn resolve_attachment_path(att_path: &str, assets_dir: &Path) -> Option<PathBuf> {
    let raw = Path::new(att_path);
    if raw.is_absolute() {
        return None;
    }
    let mut comps = raw.components();
    let only = comps.next()?;
    if comps.next().is_some() {
        return None;
    }
    match only {
        std::path::Component::Normal(file) => Some(assets_dir.join(file)),
        _ => None,
    }
}

fn read_bounded_utf8(path: &Path, max_bytes: usize) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > max_bytes as u64 {
        return None;
    }
    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut buf).ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn format_attachment_for_harness(att: &Attachment, assets_dir: &Path) -> String {
    if let Some(placeholder) = &att.placeholder {
        return format!(
            "[Attached file '{}' ({}): {}]",
            att.name, att.mime_type, placeholder
        );
    }
    let resolved = resolve_attachment_path(&att.path, assets_dir);
    let shown_path = resolved
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| att.path.clone());
    let header = format!(
        "[Attached file '{}' ({}) stored at {}]",
        att.name, att.mime_type, shown_path
    );
    let is_text = att.mime_type.starts_with("text/")
        || matches!(
            att.mime_type.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-yaml"
                | "application/toml"
        );
    if is_text
        && let Some(ref resolved_path) = resolved
        && let Some(content) = read_bounded_utf8(resolved_path, MAX_ATTACHMENT_INLINE_BYTES)
    {
        return format!("{header}\n```\n{content}\n```");
    }
    header
}

/// Capture Cockpit's configured system instructions (`SessionOptions.system_prompt`
/// and/or `config_dir/system.md`) so freshly spawned external root harnesses honor
/// session-level system instructions.
pub(super) fn capture_root_system_instructions(state: &State) -> Option<String> {
    let client_prompt = state
        .control
        .journal
        .lock()
        .unwrap()
        .settings
        .system_prompt
        .clone();
    let system_md_path = state.store.directories().config.join("system.md");
    let system_md = std::fs::read_to_string(&system_md_path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let mut parts = Vec::new();
    match client_prompt {
        Some(cp) => match cp.mode() {
            crate::context::ClientPromptMode::Override => {
                parts.push(cp.text().to_owned());
            }
            crate::context::ClientPromptMode::Append => {
                if let Some(md) = system_md {
                    parts.push(md);
                }
                parts.push(cp.text().to_owned());
            }
        },
        None => {
            if let Some(md) = system_md {
                parts.push(md);
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

/// Build the current root turn's prompt from journal events added after the
/// last non-notice `HistoryEvent::Assistant` or `HistoryEvent::Compaction`,
/// plus an optional system-instructions preamble and compact resumed-context
/// preamble when spawning a fresh root harness process.
pub(super) fn build_root_turn_prompt(
    history: &[HistoryEvent],
    assets_dir: &Path,
    include_resumed_context: bool,
    system_instructions: Option<&str>,
) -> String {
    let split_idx = history.iter().rposition(|e| match e {
        HistoryEvent::Compaction { .. } => true,
        HistoryEvent::Assistant { native_reason, .. } => native_reason != "notice",
        _ => false,
    });
    let split = split_idx.map_or(0, |i| i + 1);
    let prior = &history[..split];
    let current = &history[split..];

    let mut current_parts = Vec::new();
    for ev in current {
        match ev {
            HistoryEvent::User { text, attachments } => {
                let mut line = text.clone();
                for att in attachments {
                    let formatted = format_attachment_for_harness(att, assets_dir);
                    if !line.is_empty() {
                        line.push('\n');
                    }
                    line.push_str(&formatted);
                }
                if !line.trim().is_empty() {
                    current_parts.push(line);
                }
            }
            HistoryEvent::LocalCommand {
                command, exit_code, ..
            } => {
                let status = exit_code
                    .map(|c| format!("exited {c}"))
                    .unwrap_or_else(|| "terminated".into());
                current_parts.push(format!("[Local command `{command}` {status}]"));
            }
            HistoryEvent::SystemReminder { text } if !text.trim().is_empty() => {
                current_parts.push(text.clone());
            }
            _ => {}
        }
    }
    let current_text = if current_parts.is_empty() {
        "Continue.".into()
    } else {
        current_parts.join("\n\n")
    };

    let mut sections = Vec::new();
    if include_resumed_context
        && let Some(sys) = system_instructions.filter(|s| !s.trim().is_empty())
    {
        sections.push(format!(
            "[Cockpit system instructions]\n{sys}\n[End system instructions]"
        ));
    }

    if include_resumed_context && !prior.is_empty() {
        let compaction_idx = prior
            .iter()
            .rposition(|e| matches!(e, HistoryEvent::Compaction { .. }));
        let mut compaction_section: Option<String> = None;
        let recent_start = match compaction_idx {
            Some(idx) => {
                if let HistoryEvent::Compaction { summary } = &prior[idx] {
                    compaction_section = Some(format!("Compacted session summary:\n{summary}"));
                }
                idx + 1
            }
            None => 0,
        };
        let mut recent_entries = Vec::new();
        for ev in &prior[recent_start..] {
            match ev {
                HistoryEvent::User { text, .. } if !text.trim().is_empty() => {
                    recent_entries.push(format!(
                        "User: {}",
                        clip_utf8(text, MAX_RESUMED_ENTRY_BYTES)
                    ));
                }
                HistoryEvent::Assistant {
                    text,
                    native_reason,
                    ..
                } if native_reason != "notice" && !text.trim().is_empty() => {
                    recent_entries.push(format!(
                        "Assistant: {}",
                        clip_utf8(text, MAX_RESUMED_ENTRY_BYTES)
                    ));
                }
                HistoryEvent::HarnessNotGated {
                    title,
                    action_kind,
                    harness,
                    ..
                } => {
                    recent_entries.push(crate::schema::format_harness_preapproved(
                        harness.as_deref(),
                        action_kind,
                        title,
                    ));
                }
                HistoryEvent::HarnessPermission {
                    harness,
                    action_kind,
                    title,
                    decision,
                    reason,
                    ..
                } if decision == "reject" => {
                    recent_entries.push(crate::schema::format_harness_permission(
                        harness.as_deref(),
                        action_kind,
                        title,
                        decision,
                        reason.as_deref(),
                    ));
                }
                _ => {}
            }
        }
        let mut kept = Vec::new();
        let mut total = 0usize;
        for entry in recent_entries.into_iter().rev() {
            if total + entry.len() > MAX_RESUMED_CONTEXT_BYTES && !kept.is_empty() {
                break;
            }
            total += entry.len() + 2;
            kept.push(entry);
        }
        kept.reverse();
        if let Some(summary_entry) = compaction_section {
            kept.insert(0, summary_entry);
        }
        if !kept.is_empty() {
            sections.push(format!(
                "[Resumed cockpit-code session context — prior conversation history]\n{}\n[End resumed context]",
                kept.join("\n\n")
            ));
        }
    }

    sections.push(current_text);
    sections.join("\n\n")
}

pub(super) struct ExternalReservationGuard {
    pub(super) control: Arc<Control>,
    pub(super) id: String,
    pub(super) run: Arc<AgentRun>,
    pub(super) entry: Option<Arc<ExternalHarnessEntry>>,
    pub(super) armed: bool,
}

impl Drop for ExternalReservationGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut had_queue_items = false;
        if let Some(entry) = self.entry.take() {
            let drained = entry.force_deactivate();
            had_queue_items = drained.iter().any(|m| m.source_queue_item_id.is_some());
        }
        let st = if self.run.cancel.is_cancelled() {
            "killed"
        } else {
            "failed"
        };
        let _ = self.control.agent_status(&self.id, st);
        *self.run.result.lock().unwrap() =
            Some(Err(EngineError::bad("external harness launch aborted")));
        self.run.done.notify_waiters();
        self.control.changed.notify_waiters();
        if had_queue_items {
            self.control
                .fallback_pending_user_queue_deliveries(&self.id);
        }
        self.control.resume_for_mail(None);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn spawn_and_await_external_turn(
    control: Arc<Control>,
    id: String,
    parent_id: String,
    harness_name: Option<String>,
    parent_tools: Option<&crate::tools::ToolBox>,
    run: Arc<AgentRun>,
    entry: Arc<ExternalHarnessEntry>,
    prompt: String,
    job_id: Option<String>,
    background: bool,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    let finished = CancellationToken::new();
    if let Some(tools) = parent_tools {
        if !background {
            tools.launched_child(&id);
        }
        tools.launched_run(finished.clone());
    }

    let initial = QueuedHarnessMessage {
        text: prompt,
        source_queue_item_id: None,
        heartbeat_meta: None,
    };
    let task_handle = tokio::spawn(Arc::clone(&control).run_external_turn_task(
        id.clone(),
        parent_id.clone(),
        Arc::clone(&run),
        entry,
        initial,
        job_id.clone(),
        finished,
    ));
    *run.task.lock().await = Some(task_handle);
    run.done.notify_waiters();

    if background {
        let mut resp = json!({
            "agentId": id,
            "id": crate::ids::short(&id),
            "jobId": job_id,
            "status": "running",
        });
        if let Some(h) = harness_name {
            resp["harness"] = json!(h);
        }
        return Ok(resp.to_string());
    }

    if let Some(tools) = parent_tools {
        tools.wait_child(true);
        if !tools.in_background() {
            control.settle_wait_status(&parent_id)?;
        }
        let result = run
            .wait_foreground(&control, &id, cancel, || tools.yield_to_question())
            .await;
        tools.wait_child(false);
        if !tools.in_background() {
            control.settle_wait_status(&parent_id)?;
        }
        return result.map(|v| v.to_string());
    }

    let result = run.wait(cancel).await?;
    Ok(result.to_string())
}

pub(super) async fn continue_external_harness(
    state: &State,
    target_id: &str,
    args: &Value,
    task_call_id: &str,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    if args.get("models").is_some() || args.get("maxDescendants").is_some() {
        return Err(EngineError::bad(
            "continuations retain their subtree policy and budget; set them on the original launch",
        ));
    }
    let prompt = args["prompt"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| EngineError::bad("prompt required"))?
        .to_owned();
    let background = args["background"] == true;

    let children_epoch_cancel = state.control.admit_child_epoch(Some(cancel))?;
    let mut rollback_agent_id: Option<String> = None;
    let cont_res: Result<
        (
            String,
            Arc<ExternalHarnessEntry>,
            Arc<AgentRun>,
            AgentExecution,
        ),
        EngineError,
    > = (|| {
        let mut j = state.control.journal.lock().unwrap();
        if j.settings.exclusive.is_some() {
            return Err(EngineError::bad(
                "external harnesses cannot be continued in exclusive mode",
            ));
        }
        let resolved = j.resolve_agent_id(target_id)?;
        let mut agent = j
            .agents
            .get(&resolved)
            .cloned()
            .ok_or_else(|| EngineError::bad("child not found"))?;
        if agent.parent_id.as_deref() != Some(&state.agent_id) {
            return Err(EngineError::bad(
                "only the creating parent may continue a child",
            ));
        }
        if !matches!(agent.status.as_str(), "done" | "failed") {
            return Err(EngineError::bad(
                "only done or failed children can continue; use message to steer a running child; killed children cannot continue",
            ));
        }
        if j.finalizing.contains(&resolved) {
            return Err(EngineError::bad(
                "this child is finalizing; continuations are disabled",
            ));
        }
        if !state.control.runtime.result_published(&resolved) {
            return Err(EngineError::unavailable(
                "child is still finishing; retry at the next boundary",
            ));
        }
        super::launch::check_capacity(&j, &state.agent_id, &state.store)?;
        let entry = state
            .control
            .external_harnesses
            .get_entry(&resolved)
            .ok_or_else(|| {
                EngineError::bad(format!(
                    "external harness child {resolved} is no longer running; start a new task"
                ))
            })?;
        let harness_name = entry.handle().harness_name().to_owned();
        if !state
            .control
            .is_harness_enabled_with_journal(&j, &harness_name)
        {
            return Err(EngineError::bad(format!(
                "external harness '{harness_name}' is disabled for this session"
            )));
        }
        let child_model = entry.handle().model_name().map(str::to_owned).or_else(|| {
            agent
                .model
                .as_deref()
                .and_then(|m| code_config::parse_harness_model_id(m).map(|(_, model)| model))
        });
        state.control.check_harness_subagent_toggles_with_journal(
            &j,
            &harness_name,
            child_model.as_deref(),
            false,
        )?;
        let mut execution = j
            .executions
            .get(&resolved)
            .cloned()
            .ok_or_else(|| EngineError::bad("child execution metadata unavailable"))?;
        execution.launch_id = Uuid::new_v4().to_string();
        execution.spawning_context = j.contexts.get(&state.agent_id).copied();
        execution.task = prompt.clone();
        execution.background = background;
        let prev_eff = crate::scopes::effective(&j, &resolved);
        let prev_read_only = prev_eff.paths.is_empty() && prev_eff.grants.is_empty();
        let scope =
            crate::scopes::task_scope(&j, &state.agent_id, &resolved, &execution.cwd, args)?;
        let new_read_only = scope.paths.is_empty() && scope.grants.is_empty();
        if new_read_only != prev_read_only {
            return Err(EngineError::bad(
                "cannot change between read-only and writable scope when continuing a live external harness child; start a fresh child instead",
            ));
        }
        if cancel.is_cancelled() || children_epoch_cancel.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        // Claim turn ownership ONLY after all fallible preconditions succeed.
        if !entry.try_begin_turn() {
            return Err(EngineError::unavailable(
                "child is still finishing; retry at the next boundary",
            ));
        }
        let prev_agent = agent.clone();
        agent.status = "running".into();
        let journal_res: Result<(EventEnvelope, EventEnvelope, EventEnvelope), EngineError> =
            (|| {
                j.update_agent(agent.clone())?;
                let env1 = j.append(
                    &resolved,
                    HistoryEvent::AgentStarted {
                        agent: agent.clone(),
                        execution: execution.clone(),
                        task_call_id: Some(task_call_id.to_owned()),
                    },
                )?;
                let env2 = j.append(&resolved, HistoryEvent::AgentScope { scope })?;
                let env3 = j.append(
                    &resolved,
                    HistoryEvent::User {
                        text: prompt.clone(),
                        attachments: vec![],
                    },
                )?;
                Ok((env1, env2, env3))
            })();
        let (env1, env2, env3) = match journal_res {
            Ok(envs) => envs,
            Err(err) => {
                // Revert cleanly while `j` is still held — NEVER drop
                // `ExternalReservationGuard` while holding `journal`.
                let _ = j.update_agent(prev_agent);
                let drained = entry.force_deactivate();
                if drained.iter().any(|m| m.source_queue_item_id.is_some()) {
                    rollback_agent_id = Some(resolved.clone());
                }
                return Err(err);
            }
        };
        let run = AgentRun::new(state.agent_id.clone(), &children_epoch_cancel.child_token());
        state
            .control
            .runtime
            .agents
            .lock()
            .unwrap()
            .insert(resolved.clone(), Arc::clone(&run));
        drop(j);
        state
            .control
            .emit(EngineEvent::Committed { envelope: env1 });
        state
            .control
            .emit(EngineEvent::Committed { envelope: env2 });
        state
            .control
            .emit(EngineEvent::Committed { envelope: env3 });
        state.control.emit(EngineEvent::AgentStarted {
            agent,
            execution: execution.clone(),
            breadcrumb: state.control.breadcrumb(&resolved),
            task_call_id: Some(task_call_id.to_owned()),
        });
        state.control.emit(EngineEvent::AgentStatus {
            agent_id: resolved.clone(),
            status: "running".into(),
            question_id: None,
            breadcrumb: state.control.breadcrumb(&resolved),
        });
        state.control.changed.notify_waiters();
        Ok((resolved, entry, run, execution))
    })();
    let (resolved, entry, run, execution) = match cont_res {
        Ok(v) => v,
        Err(err) => {
            if let Some(rid) = rollback_agent_id {
                state.control.fallback_pending_user_queue_deliveries(&rid);
            }
            return Err(err);
        }
    };
    // Armed strictly AFTER `journal` lock is released so drop rollback can never deadlock.
    let mut reservation = ExternalReservationGuard {
        control: Arc::clone(&state.control),
        id: resolved.clone(),
        run: Arc::clone(&run),
        entry: Some(Arc::clone(&entry)),
        armed: true,
    };

    let job_id = if background {
        let job = state.control.start_job(
            &state.agent_id,
            "task",
            format!("continue ({})", execution.title),
            Some(resolved.clone()),
            run.cancel.clone(),
            run.barrier.clone(),
        )?;
        Some(job.id.clone())
    } else {
        None
    };

    reservation.armed = false;
    spawn_and_await_external_turn(
        Arc::clone(&state.control),
        resolved,
        state.agent_id.clone(),
        None,
        Some(&state.tools),
        run,
        entry,
        prompt,
        job_id,
        background,
        cancel,
    )
    .await
}

const MAX_FOLDED_TASK_WRAPPERS: usize = 512;
const MAX_TASK_ARG_PROMPT_BYTES: usize = 8 * 1024;
const MAX_TASK_ARG_TITLE_BYTES: usize = 512;
const MAX_TASK_JOURNAL_OUTPUT_BYTES: usize = 4 * 1024;

/// Normalize `cockpit-code-mcp` `agents(action="start")` arguments into native
/// `task` tool arguments so TUI and ACP render a native clickable `task` row.
pub(super) fn normalize_harness_task_args(
    arguments: &Value,
    resolved_harness: Option<&str>,
) -> Value {
    let mut obj = arguments.as_object().cloned().unwrap_or_default();
    obj.remove("action");
    if let Some(h) = resolved_harness {
        obj.insert("agent".into(), json!(h));
    } else if obj
        .get("agent")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        obj.insert("agent".into(), json!("build"));
    }
    if let Some(p) = obj
        .get("prompt")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        && p.len() > MAX_TASK_ARG_PROMPT_BYTES
    {
        obj.insert(
            "prompt".into(),
            json!(harness_script::clip_utf8(&p, MAX_TASK_ARG_PROMPT_BYTES)),
        );
    }
    if let Some(t) = obj
        .get("title")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        && t.len() > MAX_TASK_ARG_TITLE_BYTES
    {
        obj.insert(
            "title".into(),
            json!(harness_script::clip_utf8(&t, MAX_TASK_ARG_TITLE_BYTES)),
        );
    }
    let out = Value::Object(obj.clone());
    if serde_json::to_vec(&out).is_ok_and(|b| b.len() <= 16 * 1024) {
        return out;
    }
    // Keep essential presentation fields bounded if extra huge fields were supplied.
    let mut compact = serde_json::Map::new();
    for key in [
        "agent",
        "harness",
        "title",
        "prompt",
        "scope",
        "subscribe",
        "background",
        "model",
        "cwd",
        "continue",
    ] {
        if let Some(v) = obj.get(key)
            && serde_json::to_vec(v).is_ok_and(|b| b.len() <= MAX_TASK_ARG_PROMPT_BYTES + 256)
        {
            compact.insert(key.into(), v.clone());
        }
    }
    Value::Object(compact)
}

struct TaskWrapperBinding {
    folded: Arc<std::sync::Mutex<FoldedTaskWrappers>>,
    turn_gen: u64,
    turn_cancel: CancellationToken,
    args_digest: [u8; 32],
}

/// RAII guard ensuring every synthesized native `task` row started by a harness
/// `agents(action="start")` call emits and commits a matching terminal `ToolEnd`
/// even if the future is cancelled or dropped mid-flight.
pub(super) struct TaskRowGuard {
    control: Arc<Control>,
    caller_agent_id: String,
    call: ToolCall,
    folded_wrappers: Option<TaskWrapperBinding>,
    finished: bool,
}

fn fit_json_string_field(
    obj: &mut serde_json::Map<String, Value>,
    key: &str,
    raw: &str,
    max_bytes: usize,
) {
    let mut cap = raw.len().min(max_bytes);
    loop {
        obj.insert(key.into(), json!(harness_script::clip_utf8(raw, cap)));
        if Value::Object(obj.clone()).to_string().len() <= max_bytes {
            return;
        }
        if cap == 0 {
            obj.remove(key);
            return;
        }
        cap /= 2;
    }
}

fn bound_task_journal_output(output: &str, max_bytes: usize) -> String {
    if output.len() <= max_bytes {
        return output.to_owned();
    }
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(output) {
        // First build the linking skeleton (`agentId`, `jobId`, `status`, `context`)
        // so `/resume` ALWAYS parses valid JSON and restores `ChildLink`.
        let mut essential = serde_json::Map::new();
        for key in ["agentId", "jobId", "status", "context"] {
            if let Some(v) = map.get(key) {
                essential.insert(key.into(), v.clone());
            }
        }
        // Attach diagnostic text fields (`report`, `error`, `contextReason`) only
        // within the remaining byte budget, shrinking as needed for JSON escaping.
        for key in ["report", "error", "contextReason"] {
            if let Some(raw) = map.get(key).and_then(Value::as_str) {
                fit_json_string_field(&mut essential, key, raw, max_bytes);
            }
        }
        if !essential.is_empty() {
            let compact = Value::Object(essential).to_string();
            if compact.len() <= max_bytes {
                return compact;
            }
        }
        // Absolute fallback: preserve at least `agentId` + `status` if present.
        let mut minimal = serde_json::Map::new();
        for key in ["agentId", "status"] {
            if let Some(v) = map.get(key) {
                minimal.insert(key.into(), v.clone());
            }
        }
        if !minimal.is_empty() {
            let compact = Value::Object(minimal).to_string();
            if compact.len() <= max_bytes {
                return compact;
            }
        }
    }
    harness_script::clip_utf8(output, max_bytes)
}

impl TaskRowGuard {
    pub(super) fn start(
        control: Arc<Control>,
        caller_agent_id: String,
        task_call_id: String,
        task_args: Value,
    ) -> Self {
        let call = ToolCall {
            id: task_call_id,
            name: "task".into(),
            arguments: task_args,
            complete: true,
        };
        let _ = control.commit(
            &caller_agent_id,
            HistoryEvent::HarnessTaskCall {
                call: call.clone(),
                result: None,
            },
        );
        control.emit_for(
            &caller_agent_id,
            EngineEvent::ToolStart { call: call.clone() },
        );
        Self {
            control,
            caller_agent_id,
            call,
            folded_wrappers: None,
            finished: false,
        }
    }

    pub(super) fn with_folded_wrappers(
        mut self,
        folded: Arc<std::sync::Mutex<FoldedTaskWrappers>>,
        turn_gen: u64,
        turn_cancel: CancellationToken,
        raw_arguments: &Value,
    ) -> Self {
        self.folded_wrappers = Some(TaskWrapperBinding {
            folded,
            turn_gen,
            turn_cancel,
            args_digest: canonical_args_digest(raw_arguments),
        });
        self
    }

    pub(super) fn finish(mut self, output: String, is_error: bool) {
        self.finished = true;
        self.emit_end(output, is_error);
    }

    fn emit_end(&self, output: String, is_error: bool) {
        if let Some(binding) = &self.folded_wrappers
            && !binding.turn_cancel.is_cancelled()
        {
            binding
                .folded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_synthesized_finish_digest(
                    &self.caller_agent_id,
                    binding.turn_gen,
                    binding.args_digest,
                    is_error,
                );
        }
        let output = if is_error {
            self.control
                .journal
                .lock()
                .unwrap()
                .attach_launched_agent_id(&self.call.id, output)
        } else {
            output
        };
        let journal_output = bound_task_journal_output(&output, MAX_TASK_JOURNAL_OUTPUT_BYTES);
        let _ = self.control.commit(
            &self.caller_agent_id,
            HistoryEvent::HarnessTaskCall {
                call: self.call.clone(),
                result: Some(ToolResultData {
                    output: journal_output,
                    is_error,
                    details: ToolResultDetails::default(),
                }),
            },
        );
        self.control.emit_for(
            &self.caller_agent_id,
            EngineEvent::ToolEnd {
                id: self.call.id.clone(),
                name: self.call.name.clone(),
                output,
                is_error,
                details: ToolResultDetails::default(),
            },
        );
    }
}

impl Drop for TaskRowGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.emit_end("cancelled".into(), true);
        }
    }
}

fn is_cockpit_mcp_agents_name(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    let clean = lower
        .strip_prefix("mcp:")
        .or_else(|| lower.strip_prefix("mcp "))
        .unwrap_or(&lower)
        .trim();
    matches!(
        clean,
        "cockpit-code-mcp/agents"
            | "cockpit-code-mcp.agents"
            | "cockpit-code-mcp:agents"
            | "mcp__cockpit-code-mcp__agents"
    )
}

fn object_has_native_tool_keys(obj: &serde_json::Map<String, Value>) -> bool {
    const NATIVE_KEYS: &[&str] = &[
        "command",
        "cmd",
        "script",
        "argv",
        concat!("ba", "sh"),
        "path",
        "file_path",
        "filePath",
        "old_string",
        "new_string",
        "oldString",
        "newString",
        "changes",
        "patch",
    ];
    NATIVE_KEYS.iter().any(|k| obj.contains_key(*k))
}

fn has_native_tool_evidence(raw: &Value) -> bool {
    let Some(obj) = raw.as_object() else {
        return false;
    };
    if object_has_native_tool_keys(obj) {
        return true;
    }
    obj.get("arguments")
        .and_then(Value::as_object)
        .is_some_and(object_has_native_tool_keys)
}

fn is_disqualified_wrapper(
    kind: &str,
    raw_input: Option<&Value>,
    locations: &[String],
    meta_tool_name: Option<&str>,
) -> bool {
    if !locations.is_empty() {
        return true;
    }
    if !matches!(kind.trim().to_ascii_lowercase().as_str(), "mcp" | "other") {
        return true;
    }
    if let Some(raw) = raw_input {
        if has_native_tool_evidence(raw) {
            return true;
        }
        if let Some(server) = raw.get("server").and_then(Value::as_str)
            && !server.trim().eq_ignore_ascii_case("cockpit-code-mcp")
        {
            return true;
        }
        if let Some(tool) = raw.get("tool").and_then(Value::as_str)
            && !tool.trim().eq_ignore_ascii_case("agents")
        {
            return true;
        }
        for action in [
            raw.get("action").and_then(Value::as_str),
            raw.get("arguments")
                .and_then(|a| a.get("action"))
                .and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        {
            if !action.trim().eq_ignore_ascii_case("start") {
                return true;
            }
        }
    }
    if let Some(meta) = meta_tool_name.map(str::trim).filter(|s| !s.is_empty())
        && !is_cockpit_mcp_agents_name(meta)
    {
        return true;
    }
    false
}

/// Returns true if an external harness tool-call event strictly matches a
/// `cockpit-code-mcp` `agents(action="start")` MCP wrapper with zero
/// contradictory identity or native execution/filesystem evidence.
pub(super) fn is_relay_agents_start_call(
    kind: &str,
    title: &str,
    raw_input: Option<&Value>,
    locations: &[String],
    meta_tool_name: Option<&str>,
) -> bool {
    if is_disqualified_wrapper(kind, raw_input, locations, meta_tool_name) {
        return false;
    }
    let Some(raw) = raw_input else {
        return false;
    };
    if let Some(server) = raw.get("server").and_then(Value::as_str) {
        if !server.trim().eq_ignore_ascii_case("cockpit-code-mcp") {
            return false;
        }
        let Some(tool) = raw.get("tool").and_then(Value::as_str) else {
            return false;
        };
        if !tool.trim().eq_ignore_ascii_case("agents") {
            return false;
        }
        let action = raw
            .get("arguments")
            .and_then(|a| a.get("action"))
            .or_else(|| raw.get("action"))
            .and_then(Value::as_str);
        return action.is_some_and(|a| a.trim().eq_ignore_ascii_case("start"));
    }
    let action = raw.get("action").and_then(Value::as_str);
    if !action.is_some_and(|a| a.trim().eq_ignore_ascii_case("start")) {
        return false;
    }
    match meta_tool_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(_) => true,
        None => is_cockpit_mcp_agents_name(title),
    }
}

fn wrapper_digest_key(agent_id: &str, tool_call_id: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update((agent_id.len() as u64).to_le_bytes());
    h.update(agent_id.as_bytes());
    h.update((tool_call_id.len() as u64).to_le_bytes());
    h.update(tool_call_id.as_bytes());
    h.finalize().into()
}

fn update_canonical_json(h: &mut sha2::Sha256, val: &Value) {
    use sha2::Digest;
    match val {
        Value::Null => h.update(b"N"),
        Value::Bool(b) => h.update(if *b { b"T" } else { b"F" }),
        Value::Number(n) => {
            let s = n.to_string();
            h.update(b"D");
            h.update((s.len() as u64).to_le_bytes());
            h.update(s.as_bytes());
        }
        Value::String(s) => {
            h.update(b"S");
            h.update((s.len() as u64).to_le_bytes());
            h.update(s.as_bytes());
        }
        Value::Array(arr) => {
            h.update(b"A");
            h.update((arr.len() as u64).to_le_bytes());
            for item in arr {
                update_canonical_json(h, item);
            }
        }
        Value::Object(map) => {
            h.update(b"O");
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
            h.update((entries.len() as u64).to_le_bytes());
            for (k, v) in entries {
                h.update((k.len() as u64).to_le_bytes());
                h.update(k.as_bytes());
                update_canonical_json(h, v);
            }
        }
    }
}

fn canonical_args_digest(val: &Value) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    update_canonical_json(&mut h, val);
    h.finalize().into()
}

fn wrapper_agents_args_digest(raw_input: Option<&Value>) -> Option<[u8; 32]> {
    let raw = raw_input?;
    if raw.get("server").is_some() || raw.get("tool").is_some() {
        let server_ok = raw
            .get("server")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("cockpit-code-mcp"));
        let tool_ok = raw
            .get("tool")
            .and_then(Value::as_str)
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("agents"));
        if !(server_ok && tool_ok) {
            return None;
        }
        let inner = raw.get("arguments").filter(|v| !v.is_null())?;
        return Some(canonical_args_digest(inner));
    }
    raw.as_object()
        .filter(|m| !m.is_empty())
        .map(|_| canonical_args_digest(raw))
}

pub(super) struct TaskWrapperCandidate<'a> {
    pub(super) agent_id: &'a str,
    pub(super) tool_call_id: &'a str,
    pub(super) kind: &'a str,
    pub(super) title: &'a str,
    pub(super) is_start: bool,
    pub(super) is_error: bool,
    pub(super) raw_input: Option<&'a Value>,
    pub(super) locations: &'a [String],
    pub(super) meta_tool_name: Option<&'a str>,
}

#[derive(Clone)]
struct DeferredWrapper {
    agent_id: String,
    args_digest: Option<[u8; 32]>,
}

/// Bounded tracker correlating `cockpit-code-mcp` `agents(action="start")`
/// protocol wrappers with actual synthesized `TaskRowGuard` completions via
/// exact canonical request-argument digests and completion outcome. Credits are
/// granted ONLY when `TaskRowGuard` finishes (never while in-flight), and
/// ambiguous concurrent failures with identical arguments stay visible so no
/// pre-dispatch failure can ever steal another call's credit or silently vanish.
#[derive(Default)]
pub(super) struct FoldedTaskWrappers {
    turn_generations: std::collections::HashMap<String, u64>,
    deferred_ids: std::collections::HashMap<[u8; 32], DeferredWrapper>,
    deferred_order: std::collections::VecDeque<[u8; 32]>,
    synthesized_finishes: std::collections::HashMap<(String, [u8; 32], bool), usize>,
    synthesized_order: std::collections::VecDeque<(String, [u8; 32], bool)>,
}

impl FoldedTaskWrappers {
    pub(super) fn turn_generation(&self, agent_id: &str) -> u64 {
        self.turn_generations.get(agent_id).copied().unwrap_or(0)
    }

    #[cfg(test)]
    pub(super) fn record_synthesized_finish(
        &mut self,
        agent_id: &str,
        arguments: &Value,
        is_error: bool,
    ) {
        let turn_gen = self.turn_generation(agent_id);
        self.record_synthesized_finish_digest(
            agent_id,
            turn_gen,
            canonical_args_digest(arguments),
            is_error,
        );
    }

    pub(super) fn record_synthesized_finish_digest(
        &mut self,
        agent_id: &str,
        expected_turn_gen: u64,
        args_digest: [u8; 32],
        is_error: bool,
    ) {
        if self.turn_generation(agent_id) != expected_turn_gen {
            return;
        }
        let key = (agent_id.to_owned(), args_digest, is_error);
        let entry = self.synthesized_finishes.entry(key.clone()).or_insert(0);
        if *entry == 0 {
            self.synthesized_order.push_back(key);
        }
        *entry += 1;
        while self.synthesized_order.len() > MAX_FOLDED_TASK_WRAPPERS {
            if let Some(old) = self.synthesized_order.pop_front() {
                self.synthesized_finishes.remove(&old);
            }
        }
    }

    pub(super) fn on_turn_completed(&mut self, agent_id: &str) {
        let entry = self
            .turn_generations
            .entry(agent_id.to_owned())
            .or_insert(0);
        *entry = entry.wrapping_add(1);
        self.synthesized_finishes
            .retain(|(a, _, _), _| a != agent_id);
        self.synthesized_order.retain(|(a, _, _)| a != agent_id);
        self.deferred_ids.retain(|_, d| d.agent_id != agent_id);
        self.deferred_order
            .retain(|k| self.deferred_ids.contains_key(k));
    }

    fn consume_credit(&mut self, key: &(String, [u8; 32], bool)) -> bool {
        if let Some(count) = self.synthesized_finishes.get_mut(key)
            && *count > 0
        {
            *count -= 1;
            if *count == 0 {
                self.synthesized_finishes.remove(key);
                self.synthesized_order.retain(|k| k != key);
            }
            return true;
        }
        false
    }

    fn drop_credit(&mut self, key: &(String, [u8; 32], bool)) {
        self.synthesized_finishes.remove(key);
        self.synthesized_order.retain(|k| k != key);
    }

    pub(super) fn should_fold(&mut self, c: TaskWrapperCandidate<'_>) -> bool {
        let key =
            (!c.tool_call_id.is_empty()).then(|| wrapper_digest_key(c.agent_id, c.tool_call_id));
        if is_disqualified_wrapper(c.kind, c.raw_input, c.locations, c.meta_tool_name) {
            if let Some(k) = key {
                self.deferred_ids.remove(&k);
                self.deferred_order.retain(|old| *old != k);
            }
            return false;
        }
        let remembered_digest = key
            .and_then(|k| self.deferred_ids.get(&k))
            .map(|d| d.args_digest);
        let remembered = remembered_digest.is_some();
        let matches =
            is_relay_agents_start_call(c.kind, c.title, c.raw_input, c.locations, c.meta_tool_name);
        if !matches && !remembered {
            return false;
        }
        let args_digest =
            wrapper_agents_args_digest(c.raw_input).or_else(|| remembered_digest.flatten());
        if c.is_start {
            if let Some(k) = key {
                let inserted = !self.deferred_ids.contains_key(&k);
                self.deferred_ids.insert(
                    k,
                    DeferredWrapper {
                        agent_id: c.agent_id.to_owned(),
                        args_digest,
                    },
                );
                if inserted {
                    self.deferred_order.push_back(k);
                    while self.deferred_order.len() > MAX_FOLDED_TASK_WRAPPERS {
                        if let Some(old) = self.deferred_order.pop_front() {
                            self.deferred_ids.remove(&old);
                        }
                    }
                }
            }
            return true;
        }
        if let Some(k) = key {
            self.deferred_ids.remove(&k);
            self.deferred_order.retain(|old| *old != k);
        }
        let Some(digest) = args_digest else {
            return false;
        };
        let other_open_same = self
            .deferred_ids
            .values()
            .filter(|d| d.agent_id == c.agent_id && d.args_digest == Some(digest))
            .count();
        let open_total = other_open_same + 1;
        let failed_key = (c.agent_id.to_owned(), digest, true);
        if c.is_error {
            let avail = self
                .synthesized_finishes
                .get(&failed_key)
                .copied()
                .unwrap_or(0);
            if avail == 0 {
                return false;
            }
            if open_total > avail {
                // Ambiguous failure correlation across concurrent identical wrappers:
                // drop the failed credit so no failure can silently disappear.
                self.drop_credit(&failed_key);
                return false;
            }
            return self.consume_credit(&failed_key);
        }
        let ok_key = (c.agent_id.to_owned(), digest, false);
        if self.consume_credit(&ok_key) {
            return true;
        }
        // Harnesses may report MCP `isError: true` tool results as `status: "completed"`.
        let avail_failed = self
            .synthesized_finishes
            .get(&failed_key)
            .copied()
            .unwrap_or(0);
        if avail_failed == 0 {
            return false;
        }
        if open_total > avail_failed {
            self.drop_credit(&failed_key);
            return false;
        }
        self.consume_credit(&failed_key)
    }
}

#[cfg(test)]
mod task_folding_tests {
    use super::*;

    #[test]
    fn folds_only_verified_correlated_cockpit_mcp_agents_start_wrappers() {
        let mut folded = FoldedTaskWrappers::default();
        let args_a = json!({ "action": "start", "agent": "explore", "prompt": "check A" });
        let args_b = json!({ "action": "start", "harness": "disabled-h", "prompt": "check B" });

        // 1) Concurrent interleaving with DIFFERENT arguments: A runs & finishes,
        //    B fails pre-dispatch before A's terminal arrives.
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "codex-mcp-a",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&json!({
                "server": "cockpit-code-mcp",
                "tool": "agents",
                "arguments": args_a
            })),
            locations: &[],
            meta_tool_name: Some("mcp:cockpit-code-mcp/agents"),
        }));
        folded.record_synthesized_finish("root", &args_a, false);

        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "codex-mcp-b",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&json!({
                "server": "cockpit-code-mcp",
                "tool": "agents",
                "arguments": args_b
            })),
            locations: &[],
            meta_tool_name: Some("mcp:cockpit-code-mcp/agents"),
        }));
        // B fails pre-dispatch -> NOT folded!
        assert!(!folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "codex-mcp-b",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: false,
            is_error: true,
            raw_input: Some(&json!({
                "server": "cockpit-code-mcp",
                "tool": "agents",
                "arguments": args_b
            })),
            locations: &[],
            meta_tool_name: Some("mcp:cockpit-code-mcp/agents"),
        }));
        // A's sparse terminal update still folds using its intact credit!
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "codex-mcp-a",
            kind: "other",
            title: "tool call",
            is_start: false,
            is_error: false,
            raw_input: None,
            locations: &[],
            meta_tool_name: None,
        }));

        // 1b) IDENTICAL arguments: A is in-flight (no finish credit yet), B with
        //     IDENTICAL `args_a` fails pre-dispatch and finishes BEFORE A.
        //     B MUST stay visible, and A's later terminal MUST still fold cleanly!
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "ident-a",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&json!({
                "server": "cockpit-code-mcp",
                "tool": "agents",
                "arguments": args_a
            })),
            locations: &[],
            meta_tool_name: Some("mcp:cockpit-code-mcp/agents"),
        }));
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "ident-b",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&json!({
                "server": "cockpit-code-mcp",
                "tool": "agents",
                "arguments": args_a
            })),
            locations: &[],
            meta_tool_name: Some("mcp:cockpit-code-mcp/agents"),
        }));
        // B fails pre-dispatch while A is still in-flight -> NOT folded!
        assert!(!folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "ident-b",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: false,
            is_error: true,
            raw_input: Some(&json!({
                "server": "cockpit-code-mcp",
                "tool": "agents",
                "arguments": args_a
            })),
            locations: &[],
            meta_tool_name: Some("mcp:cockpit-code-mcp/agents"),
        }));
        // Now A finishes successfully -> A's terminal wrapper folds cleanly!
        folded.record_synthesized_finish("root", &args_a, false);
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "ident-a",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: false,
            is_error: false,
            raw_input: Some(&json!({
                "server": "cockpit-code-mcp",
                "tool": "agents",
                "arguments": args_a
            })),
            locations: &[],
            meta_tool_name: Some("mcp:cockpit-code-mcp/agents"),
        }));

        // 1c) IDENTICAL arguments where A ALREADY finished ok AND B fails pre-dispatch
        //     (B's `is_error = true` MUST NOT steal A's `is_error = false` credit),
        //     and where A failed inside manage_agents while B failed pre-dispatch
        //     (ambiguous failure correlation preserves BOTH failures).
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "ident-ok-a",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&args_a),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "ident-ok-b",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&args_a),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));
        folded.record_synthesized_finish("root", &args_a, false);
        assert!(!folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "ident-ok-b",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: false,
            is_error: true,
            raw_input: Some(&args_a),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "ident-ok-a",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: false,
            is_error: false,
            raw_input: Some(&args_a),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));
        // Ambiguous concurrent failures with identical arguments: BOTH stay visible.
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "ident-fail-a",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&args_a),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "ident-fail-b",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&args_a),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));
        folded.record_synthesized_finish("root", &args_a, true);
        assert!(!folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "ident-fail-b",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: false,
            is_error: true,
            raw_input: Some(&args_a),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));
        assert!(!folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "ident-fail-a",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: false,
            is_error: true,
            raw_input: Some(&args_a),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));

        // 2) Spoofed substring prefix `evil-cockpit-code-mcp/agents` is NEVER folded.
        assert!(!folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "spoof-1",
            kind: "mcp",
            title: "evil-cockpit-code-mcp/agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&json!({ "action": "start" })),
            locations: &[],
            meta_tool_name: None,
        }));

        // 3) Contradictory meta_tool_name or native command key is NEVER folded.
        assert!(!folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "spoof-2",
            kind: "other",
            title: "cockpit-code-mcp/agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&json!({ "action": "start", "command": "rm -rf /" })),
            locations: &[],
            meta_tool_name: Some("shell"),
        }));

        // 4) Remembered ID later acquiring native locations is NEVER folded.
        let loc_args = json!({ "action": "start", "harness": "codex" });
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "spoof-later-loc",
            kind: "mcp",
            title: "cockpit-code-mcp/agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&loc_args),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));
        folded.record_synthesized_finish("root", &loc_args, false);
        assert!(!folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "spoof-later-loc",
            kind: "mcp",
            title: "cockpit-code-mcp/agents",
            is_start: false,
            is_error: false,
            raw_input: None,
            locations: &["Cargo.toml".into()],
            meta_tool_name: None,
        }));

        // 5) Non-start actions (`list`) and third-party servers are NOT folded.
        assert!(!folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "acp-mcp-list",
            kind: "mcp",
            title: "cockpit-code-mcp/agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&json!({ "action": "list" })),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));
        assert!(!folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "other-mcp-1",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&json!({
                "server": "other-server",
                "tool": "agents",
                "arguments": { "action": "start" }
            })),
            locations: &[],
            meta_tool_name: Some("mcp:other-server/agents"),
        }));

        // 6) Remembered ID later presenting contradictory `server` (without meta_tool_name)
        //    MUST stay visible and MUST NOT consume the real synthesized finish's credit.
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "spoof-other-server",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&json!({
                "server": "cockpit-code-mcp",
                "tool": "agents",
                "arguments": args_a
            })),
            locations: &[],
            meta_tool_name: Some("mcp:cockpit-code-mcp/agents"),
        }));
        folded.record_synthesized_finish("root", &args_a, false);
        assert!(!folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "spoof-other-server",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: false,
            is_error: false,
            raw_input: Some(&json!({
                "server": "other-server",
                "tool": "agents",
                "arguments": args_a
            })),
            locations: &[],
            meta_tool_name: None,
        }));

        // 7) Sparse wrapped terminal (`{"server":"cockpit-code-mcp","tool":"agents"}`
        //    omitting `arguments`) folds cleanly using the remembered digest and the intact credit.
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "sparse-wrapped-a",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&json!({
                "server": "cockpit-code-mcp",
                "tool": "agents",
                "arguments": args_a
            })),
            locations: &[],
            meta_tool_name: Some("mcp:cockpit-code-mcp/agents"),
        }));
        assert!(folded.should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "sparse-wrapped-a",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: false,
            is_error: false,
            raw_input: Some(&json!({
                "server": "cockpit-code-mcp",
                "tool": "agents"
            })),
            locations: &[],
            meta_tool_name: Some("mcp:cockpit-code-mcp/agents"),
        }));
    }

    #[test]
    fn normalize_task_args_strips_action_and_sets_agent() {
        let args = normalize_harness_task_args(
            &json!({
                "action": "start",
                "harness": "codex",
                "title": "Audit crates",
                "prompt": "inspect code-harness",
                "scope": []
            }),
            Some("codex"),
        );
        assert!(args.get("action").is_none());
        assert_eq!(args["agent"], "codex");
        assert_eq!(args["title"], "Audit crates");
        assert_eq!(args["prompt"], "inspect code-harness");
        assert_eq!(args["scope"], json!([]));
    }

    #[tokio::test]
    async fn task_row_guard_preserves_launched_agent_id_on_failure_and_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let data = tmp.path().join("data");
        let cache = tmp.path().join("cache");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let store = code_config::ConfigStore::load(code_config::Directories {
            config,
            data,
            cache,
        })
        .unwrap();
        let session =
            crate::Session::create(store.clone(), work, crate::SessionOptions::default()).unwrap();

        let huge_stderr = format!("startup failed: {}", "E".repeat(32 * 1024));
        for (call_id, child_id, err_opt) in [
            ("ext-fail-1", "child-fail-1", Some("child crashed")),
            ("ext-fail-big", "child-fail-big", Some(huge_stderr.as_str())),
            ("ext-drop-1", "child-drop-1", None),
        ] {
            let guard = TaskRowGuard::start(
                Arc::clone(&session.control),
                "root".into(),
                call_id.into(),
                json!({ "agent": "codex", "prompt": "work" }),
            );
            let agent_record = crate::sessions::AgentRecord {
                agent_id: child_id.into(),
                parent_id: Some("root".into()),
                agent: "codex".into(),
                model: Some("harness:codex/codex-fast".into()),
                status: "running".into(),
                created_at: "2026-12-07T00:00:00Z".into(),
                stable_prompt: String::new(),
            };
            session
                .control
                .journal
                .lock()
                .unwrap()
                .register(agent_record.clone())
                .unwrap();
            let _ = session.control.commit(
                "root",
                HistoryEvent::AgentStarted {
                    agent: agent_record,
                    execution: crate::schema::AgentExecution {
                        title: "Work".into(),
                        spawning_context: Some(1),
                        max_descendants: None,
                        model_policy: vec![],
                        launch_id: format!("launch-{call_id}"),
                        original_task: "work".into(),
                        reasoning_effort: None,
                        agent_id: child_id.into(),
                        cwd: session.cwd().clone(),
                        remaining_depth: Some(1),
                        task: "work".into(),
                        background: false,
                    },
                    task_call_id: Some(call_id.into()),
                },
            );
            match err_opt {
                Some(err) => guard.finish(err.to_owned(), true),
                None => drop(guard),
            }
        }

        let session_id = session.id().to_owned();
        session.shutdown().await.unwrap();
        let resumed =
            crate::Session::resume(store, &session_id, crate::SessionOptions::default()).unwrap();
        let snap = resumed.snapshot().unwrap();
        let events: Vec<&HistoryEvent> = snap
            .contexts
            .get("root")
            .into_iter()
            .flat_map(|ctxs| ctxs.values())
            .flat_map(|envs| envs.iter().map(|e| &e.event))
            .collect();
        for (call_id, child_id, expected_status) in [
            ("ext-fail-1", "child-fail-1", "failed"),
            ("ext-fail-big", "child-fail-big", "failed"),
            ("ext-drop-1", "child-drop-1", "cancelled"),
        ] {
            let out_str = events
                .iter()
                .find_map(|e| match e {
                    HistoryEvent::HarnessTaskCall {
                        call,
                        result: Some(res),
                    } if call.id == call_id => Some((res.output.clone(), res.is_error)),
                    _ => None,
                })
                .expect("resumed terminal HarnessTaskCall");
            assert!(out_str.1, "{call_id} must be is_error");
            assert!(
                out_str.0.len() <= MAX_TASK_JOURNAL_OUTPUT_BYTES,
                "{call_id} output exceeded journal cap: {}",
                out_str.0.len()
            );
            let parsed: Value = serde_json::from_str(&out_str.0)
                .unwrap_or_else(|e| panic!("{call_id} must be valid JSON ({e}): {}", out_str.0));
            assert_eq!(parsed["agentId"], child_id);
            assert_eq!(parsed["status"], expected_status);
        }
        resumed.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn late_guard_finish_and_drop_after_turn_completed_never_repopulate_credits() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let data = tmp.path().join("data");
        let cache = tmp.path().join("cache");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let store = code_config::ConfigStore::load(code_config::Directories {
            config,
            data,
            cache,
        })
        .unwrap();
        let session =
            crate::Session::create(store, work, crate::SessionOptions::default()).unwrap();

        let folded = Arc::new(std::sync::Mutex::new(FoldedTaskWrappers::default()));
        let args = json!({ "action": "start", "agent": "explore", "prompt": "late check" });

        // Case A: `on_turn_completed("root")` races BETWEEN guard start and
        // wrapper attachment, then the guard finishes explicitly.
        let turn_gen_a = folded.lock().unwrap().turn_generation("root");
        let guard_finish = TaskRowGuard::start(
            Arc::clone(&session.control),
            "root".into(),
            "ext-late-finish".into(),
            json!({ "agent": "explore", "prompt": "late check" }),
        );
        folded.lock().unwrap().on_turn_completed("root");
        let turn_cancel = CancellationToken::new();
        let guard_finish = guard_finish.with_folded_wrappers(
            Arc::clone(&folded),
            turn_gen_a,
            turn_cancel.clone(),
            &args,
        );
        guard_finish.finish("cancelled".into(), true);

        // Next turn: identical pre-dispatch failure MUST stay visible (NOT folded).
        assert!(folded.lock().unwrap().should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "next-turn-fail-1",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&args),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));
        assert!(!folded.lock().unwrap().should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "next-turn-fail-1",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: false,
            is_error: true,
            raw_input: Some(&args),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));

        // Case B: `on_turn_completed("root")` races BETWEEN guard start and
        // wrapper attachment, then the guard is dropped.
        let turn_gen_b = folded.lock().unwrap().turn_generation("root");
        let guard_drop = TaskRowGuard::start(
            Arc::clone(&session.control),
            "root".into(),
            "ext-late-drop".into(),
            json!({ "agent": "explore", "prompt": "late check" }),
        );
        folded.lock().unwrap().on_turn_completed("root");
        let guard_drop =
            guard_drop.with_folded_wrappers(Arc::clone(&folded), turn_gen_b, turn_cancel, &args);
        drop(guard_drop);

        // Next turn: identical pre-dispatch failure MUST stay visible (NOT folded).
        assert!(folded.lock().unwrap().should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "next-turn-fail-2",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: true,
            is_error: false,
            raw_input: Some(&args),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));
        assert!(!folded.lock().unwrap().should_fold(TaskWrapperCandidate {
            agent_id: "root",
            tool_call_id: "next-turn-fail-2",
            kind: "mcp",
            title: "MCP cockpit-code-mcp.agents",
            is_start: false,
            is_error: true,
            raw_input: Some(&args),
            locations: &[],
            meta_tool_name: Some("mcp__cockpit-code-mcp__agents"),
        }));

        session.shutdown().await.unwrap();
    }
}
