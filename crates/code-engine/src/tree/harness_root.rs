//! External harness as the main/root session agent (`<harness>/<model>` via
//! `/model`, `--model`, or `defaultModel`): turn execution, resumed-context
//! seeding, non-suspending interrupt replacement, and lossless `[not gated]`
//! reconciliation.

use super::harness::{EngineHarnessCallbacks, NativeChildSpawner};
use crate::{
    Control, State,
    harness_api::{ExternalHarnessEntry, ExternalHarnessLaunchParams, NotGatedDedup},
    schema::{Attachment, CompletionStatus, EngineError, EngineEvent, HistoryEvent},
    tools::CommitBarrier,
};
use std::{
    future::Future,
    io::Read,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// Maximum UTF-8 bytes included in a resumed-context preamble when spawning a
/// fresh root external harness process onto a session with prior history.
const MAX_RESUMED_CONTEXT_BYTES: usize = 24 * 1024;

/// Maximum UTF-8 bytes kept from a single historical turn in the resumed preamble.
const MAX_RESUMED_ENTRY_BYTES: usize = 3072;

/// Maximum UTF-8 bytes inlined from a single text attachment for an external harness.
const MAX_ATTACHMENT_INLINE_BYTES: usize = 8 * 1024;

/// Bound for joining an active `cancel_turn` RPC before releasing or retiring the handle.
const CANCEL_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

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
fn capture_root_system_instructions(state: &State) -> Option<String> {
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
fn build_root_turn_prompt(
    history: &[HistoryEvent],
    assets_dir: &Path,
    include_resumed_context: bool,
    system_instructions: Option<&str>,
) -> String {
    // Split on the most recent real Assistant reply OR Compaction boundary.
    // Including a Compaction event inside `prior` ensures a freshly spawned
    // post-compaction root harness always receives the compacted summary.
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
        // Reserve and always include the latest compaction handoff independently
        // of the recent-history budget so substantial post-compaction turns can
        // never evict the handoff summary, constraints, or unfinished work.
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
                    title, action_kind, ..
                } => {
                    recent_entries.push(format!("[not gated] {action_kind}: {title}"));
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

/// Normalize external stop reasons across ACP and Codex `app-server`.
fn classify_root_stop_reason(raw: &str) -> (&'static str, CompletionStatus, bool) {
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "cancelled" || lower == "canceled" || lower == "interrupted" {
        ("cancelled", CompletionStatus::Cancelled, false)
    } else if lower == "max_tokens" || lower == "length" {
        ("max_tokens", CompletionStatus::OutputLimit, false)
    } else if lower == "refusal" {
        ("refusal", CompletionStatus::Refusal, false)
    } else if lower == "failed" || lower == "error" || lower.starts_with("error:") {
        ("error", CompletionStatus::Cancelled, true)
    } else {
        ("end_turn", CompletionStatus::EndTurn, false)
    }
}

/// Drive one complete root turn using an external harness (`<harness>/<model>`).
pub(crate) async fn run_root_harness_turn(
    state: &mut State,
    harness_name: String,
    harness_model: String,
    native_launcher: NativeChildSpawner,
    cancel: &CancellationToken,
    barrier: Arc<CommitBarrier>,
) -> Result<String, EngineError> {
    let control = Arc::clone(&state.control);
    let full_model_id = format!("{harness_name}/{harness_model}");

    control.await_initial_harness_probe_if_needed(cancel).await;
    if cancel.is_cancelled() {
        return Err(EngineError::cancelled());
    }

    control.validate_harness_model_selection(&full_model_id)?;
    let desired_effort = control.journal.lock().unwrap().settings.effort.clone();

    let host = control.harness_host().ok_or_else(|| {
        EngineError::bad("external harness runtime is not attached to this session")
    })?;

    let mut spawned_fresh = false;
    let entry: Arc<ExternalHarnessEntry> = match control.external_harnesses.get_entry("root") {
        Some(existing)
            if existing
                .handle()
                .harness_name()
                .eq_ignore_ascii_case(&harness_name)
                && existing.handle().model_name() == Some(harness_model.as_str())
                && existing.handle().effort_name() == desired_effort.as_deref()
                && !existing.is_draining()
                && existing.try_begin_turn() =>
        {
            existing
        }
        existing_opt => {
            if existing_opt.is_some()
                && let Some(old_handle) = control.external_harnesses.take("root")
            {
                old_handle.shutdown().await;
            }
            let resolved_cfg = control
                .resolve_effective_harness(&harness_name)
                .ok_or_else(|| EngineError::bad(format!("unknown harness '{harness_name}'")))?;
            if !resolved_cfg.is_enabled() {
                return Err(EngineError::bad(format!(
                    "external harness '{harness_name}' is disabled for this session"
                )));
            }
            let store_snapshot = state.config.lock().unwrap().clone();
            let session_cwd = control.journal.lock().unwrap().header.cwd.clone();
            let max_depth = store_snapshot.config().subagents.max_depth;
            let not_gated_dedup = Arc::new(Mutex::new(NotGatedDedup::default()));
            let callbacks = EngineHarnessCallbacks::new(
                Arc::clone(&control),
                Arc::clone(&state.config),
                Arc::clone(&state.gate),
                session_cwd,
                Arc::clone(&not_gated_dedup),
                native_launcher,
                Some((harness_name.clone(), full_model_id.clone())),
            );
            let shared_servers: Vec<String> = callbacks.shared_mcp_servers().into_iter().collect();
            let launch_params = ExternalHarnessLaunchParams {
                harness: harness_name.clone(),
                resolved_config: resolved_cfg,
                model: Some(harness_model.clone()),
                effort: desired_effort.clone(),
                session_id: control.harness_session_key(),
                agent_id: "root".into(),
                cwd: state.cwd.clone(),
                depth: 0,
                max_depth,
                allow_user_queue: control.user_terminals_enabled(),
                allow_agents: max_depth != Some(0),
                allow_client_fs: true,
                toolless: false,
                enabled_harnesses: control.enabled_harness_names(),
                config: store_snapshot,
                shared_mcp_servers: shared_servers,
            };
            control.external_harnesses.mark_relay_used();
            let handle = host
                .spawn_harness(launch_params, callbacks, cancel)
                .await
                .map_err(|e| {
                    EngineError::bad(format!(
                        "failed to start root external harness '{harness_name}': {e}"
                    ))
                })?;
            let registered =
                control
                    .external_harnesses
                    .register_active("root".into(), handle, not_gated_dedup);

            // Re-validate full policy, active model/effort, drain, and cancel
            // after async spawn to close all mid-startup TOCTOU races.
            let current_effort = control.journal.lock().unwrap().settings.effort.clone();
            let still_matches = !cancel.is_cancelled()
                && !registered.is_draining()
                && control
                    .validate_harness_model_selection(&full_model_id)
                    .is_ok()
                && control.active_root_harness_model()
                    == Some((harness_name.clone(), harness_model.clone()))
                && current_effort == desired_effort;
            if !still_matches {
                let _ = registered.deactivate_and_take_arrived();
                if let Some(h) = control.external_harnesses.take("root") {
                    h.shutdown().await;
                }
                if cancel.is_cancelled() {
                    return Err(EngineError::cancelled());
                }
                return Err(EngineError::bad(format!(
                    "root external harness '{harness_name}' settings changed while starting"
                )));
            }
            spawned_fresh = true;
            registered
        }
    };

    struct RootTurnGuard {
        control: Arc<Control>,
        entry: Option<Arc<ExternalHarnessEntry>>,
        turn_barrier: Option<Arc<CommitBarrier>>,
    }
    impl Drop for RootTurnGuard {
        fn drop(&mut self) {
            if let Some(b) = self.turn_barrier.take() {
                b.revoke();
            }
            self.control.harness_turn_barriers.revoke_and_clear("root");
            if let Some(entry) = self.entry.take() {
                // Normal completion always clears `self.entry = None` first. Any drop
                // reaching here is an abnormal mid-turn unwind (which drops `prompt_fut`
                // and kills the transport), so unconditionally retire `"root"`.
                entry.set_active_turn_context(None, None);
                let _ = entry.deactivate_and_take_arrived();
                if let Some(h) = self.control.external_harnesses.take("root")
                    && let Ok(rt) = tokio::runtime::Handle::try_current()
                {
                    rt.spawn(async move {
                        h.shutdown().await;
                    });
                }
            }
        }
    }
    let turn_barrier = Arc::new(CommitBarrier::linked(barrier));
    let mut guard = RootTurnGuard {
        control: Arc::clone(&control),
        entry: Some(Arc::clone(&entry)),
        turn_barrier: Some(Arc::clone(&turn_barrier)),
    };

    let history = state.history();
    let assets_dir = control.journal.lock().unwrap().dir.join("assets");
    let sys_instructions = if spawned_fresh {
        capture_root_system_instructions(state)
    } else {
        None
    };
    let prompt_text = build_root_turn_prompt(
        &history,
        &assets_dir,
        spawned_fresh,
        sys_instructions.as_deref(),
    );

    let turn_cancel = cancel.child_token();
    let turn_epoch = control.heartbeat_epoch();
    control
        .harness_turn_barriers
        .set("root", Some(Arc::clone(&turn_barrier)));
    entry.set_active_turn_context(Some(turn_cancel.clone()), Some(turn_epoch));
    let handle = entry.handle();

    // Keep `prompt_fut` pinned across the entire turn so cancellation never
    // prematurely drops the transport future while keeping `"root"` alive,
    // and drive non-suspending `Interrupt` and joined `cancel_turn` futures
    // concurrently inside `select!` without blocking `prompt_fut` or spawning
    // detached cancellation tasks. Mid-turn user messages queue for the next
    // turn rather than live-steering.
    let prompt_fut = handle.prompt(&prompt_text, &turn_cancel);
    tokio::pin!(prompt_fut);
    let mut cancel_forwarded = false;
    let mut interrupted_for_replacement = false;
    let mut must_retire = false;
    type CancelFut = Pin<Box<dyn Future<Output = ()> + Send>>;
    let mut pending_cancel: Option<CancelFut> = None;

    let turn_res = loop {
        let changed = control.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();

        if !cancel_forwarded
            && !interrupted_for_replacement
            && control.queue.lock().unwrap().has_root_interrupt()
        {
            interrupted_for_replacement = true;
            turn_cancel.cancel();
            if pending_cancel.is_none() {
                let h = Arc::clone(&handle);
                pending_cancel = Some(Box::pin(async move {
                    h.cancel_turn().await;
                }));
            }
        }

        tokio::select! {
            biased;
            _ = async { pending_cancel.as_mut().unwrap().as_mut().await }, if pending_cancel.is_some() => {
                pending_cancel = None;
            }
            res = &mut prompt_fut => break res,
            _ = cancel.cancelled(), if !cancel_forwarded => {
                cancel_forwarded = true;
                turn_cancel.cancel();
                if pending_cancel.is_none() {
                    let h = Arc::clone(&handle);
                    pending_cancel = Some(Box::pin(async move {
                        h.cancel_turn().await;
                    }));
                }
            }
            _ = &mut changed => {}
        }
    };

    // Join any in-flight `cancel_turn` RPC before releasing the handle so it can
    // never fire late into a subsequent reused turn; retire on timeout.
    if let Some(cancel_fut) = pending_cancel.take()
        && tokio::time::timeout(CANCEL_JOIN_TIMEOUT, cancel_fut)
            .await
            .is_err()
    {
        must_retire = true;
    }

    if let Some(b) = guard.turn_barrier.take() {
        b.revoke();
    }
    control.harness_turn_barriers.revoke_and_clear("root");
    entry.set_active_turn_context(None, None);

    let mut all_not_gated = handle.take_pending_not_gated();
    if let Ok(ref res) = turn_res {
        all_not_gated.extend(res.not_gated.iter().cloned());
    }
    for (tool_call_id, title, action_kind) in all_not_gated {
        if entry.mark_not_gated_recorded(&tool_call_id) {
            let _ = control.commit(
                "root",
                HistoryEvent::HarnessNotGated {
                    tool_call_id: tool_call_id.clone(),
                    title: title.clone(),
                    action_kind: action_kind.clone(),
                },
            );
            control.emit_for(
                "root",
                EngineEvent::HarnessNotGated {
                    tool_call_id,
                    title,
                    action_kind,
                },
            );
        }
    }

    let outcome = entry.deactivate_and_take_arrived();
    guard.entry = None;
    must_retire |= outcome.draining;

    let result = match turn_res {
        Ok(res) => {
            let (norm_reason, status, is_failure) = classify_root_stop_reason(&res.stop_reason);
            if cancel.is_cancelled() {
                if is_failure {
                    must_retire = true;
                }
                match control.commit(
                    "root",
                    HistoryEvent::Assistant {
                        text: res.text,
                        reasoning: vec![],
                        tool_calls: vec![],
                        replay: None,
                        status: CompletionStatus::Cancelled,
                        native_reason: "cancelled".into(),
                    },
                ) {
                    Ok(_) => Err(EngineError::cancelled()),
                    Err(e) => {
                        must_retire = true;
                        Err(e)
                    }
                }
            } else if is_failure {
                must_retire = true;
                Err(EngineError::bad(format!(
                    "root external harness '{harness_name}' ended with status '{}'",
                    res.stop_reason
                )))
            } else {
                match control.commit(
                    "root",
                    HistoryEvent::Assistant {
                        text: res.text,
                        reasoning: vec![],
                        tool_calls: vec![],
                        replay: None,
                        status,
                        native_reason: norm_reason.into(),
                    },
                ) {
                    Ok(_) => Ok(norm_reason.into()),
                    Err(e) => {
                        must_retire = true;
                        Err(e)
                    }
                }
            }
        }
        Err(_) if cancel.is_cancelled() => {
            must_retire = true;
            match control.commit(
                "root",
                HistoryEvent::Assistant {
                    text: String::new(),
                    reasoning: vec![],
                    tool_calls: vec![],
                    replay: None,
                    status: CompletionStatus::Cancelled,
                    native_reason: "cancelled".into(),
                },
            ) {
                Ok(_) => Err(EngineError::cancelled()),
                Err(e) => Err(e),
            }
        }
        Err(_) if interrupted_for_replacement => {
            must_retire = true;
            match control.commit(
                "root",
                HistoryEvent::Assistant {
                    text: String::new(),
                    reasoning: vec![],
                    tool_calls: vec![],
                    replay: None,
                    status: CompletionStatus::Cancelled,
                    native_reason: "cancelled".into(),
                },
            ) {
                Ok(_) => {
                    // Return Ok("cancelled") with outer `cancel` still live so Session's
                    // turn finalizer immediately wakes `wake_queue_turn()` for the replacement!
                    Ok("cancelled".into())
                }
                Err(e) => Err(e),
            }
        }
        Err(err) => {
            must_retire = true;
            Err(EngineError::bad(format!(
                "root external harness '{harness_name}' failed: {err}"
            )))
        }
    };

    if must_retire && let Some(h) = control.external_harnesses.take("root") {
        h.shutdown().await;
    }
    result
}
