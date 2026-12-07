//! External harness as the main/root session agent (`harness:<harness>/<model>` via
//! `/model`, `--model`, or `defaultModel`): turn execution, resumed-context
//! seeding, non-suspending interrupt replacement, and lossless `[not gated]`
//! reconciliation.

use super::harness::{EngineHarnessCallbacks, NativeChildSpawner};
use crate::{
    Control, QueuedMessage, State,
    harness_api::{
        ExternalHarnessEntry, ExternalHarnessHandle, ExternalHarnessLaunchParams, LiveSteerOutcome,
        LiveSteerReadiness, NotGatedDedup,
    },
    queue::RootSteerClaim,
    schema::{
        Attachment, CompletionStatus, EngineError, EngineEvent, HistoryEvent, IndeterminateSteer,
        RootSteerStatus, RootSteerTransition,
    },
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

/// Bound for a confirmed live mid-turn steer RPC (`_session/steering` / `turn/steer`).
const ROOT_LIVE_STEER_TIMEOUT: Duration = Duration::from_secs(5);

/// Grace period to settle an already-dispatched live steer RPC when `prompt_fut` finishes first.
const STEER_DRAIN_GRACE: Duration = Duration::from_secs(1);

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

type CancelFut = Pin<Box<dyn Future<Output = ()> + Send>>;
type SteerFut = Pin<Box<dyn Future<Output = LiveSteerOutcome> + Send>>;

struct ActiveSteerMeta {
    queue_id: u64,
    steer_id: String,
    text: String,
    harness: String,
}

struct InFlightSteer {
    queue_id: u64,
    steer_id: String,
    message: QueuedMessage,
    fut: SteerFut,
}

struct SteerTurnFlags {
    must_retire: bool,
    live_steer_disabled: bool,
    indeterminate_error: Option<String>,
}

fn short_steer_id(steer_id: &str) -> &str {
    steer_id.get(..8).unwrap_or(steer_id)
}

fn arm_cancel(
    turn_cancel: &CancellationToken,
    handle: &Arc<dyn ExternalHarnessHandle>,
    pending_cancel: &mut Option<CancelFut>,
) {
    turn_cancel.cancel();
    if pending_cancel.is_none() {
        let h = Arc::clone(handle);
        *pending_cancel = Some(Box::pin(async move {
            h.cancel_turn().await;
        }));
    }
}

#[allow(clippy::too_many_arguments)]
fn fail_closed_indeterminate_steer(
    control: &Arc<Control>,
    mut q: std::sync::MutexGuard<'_, crate::queue::Queue>,
    handle: &Arc<dyn ExternalHarnessHandle>,
    harness_name: &str,
    active: InFlightSteer,
    reason: String,
    turn_cancel: &CancellationToken,
    pending_cancel: &mut Option<CancelFut>,
    flags: &mut SteerTurnFlags,
) {
    // Fail closed while holding `queue` across the journal write so no concurrent
    // resolver can observe a crash orphan before terminal settlement completes,
    // and so `RootSteer::Indeterminate` is visible in `journal` BEFORE rotating
    // the shared child-admission epoch token.
    let _ = control.commit(
        "root",
        HistoryEvent::RootSteer {
            steer_id: active.steer_id.clone(),
            status: RootSteerStatus::Indeterminate,
            text: active.message.text.clone(),
            harness: harness_name.to_owned(),
            reason: Some(reason.clone()),
        },
    );
    q.complete_root_live_steer(active.queue_id, &active.steer_id);
    drop(q);
    arm_cancel(turn_cancel, handle, pending_cancel);
    control.cancel_all_children_for_indeterminate_steer();
    flags.must_retire = true;
    flags.live_steer_disabled = true;
    control.emit(EngineEvent::IndeterminateSteer {
        steer: IndeterminateSteer {
            steer_id: active.steer_id.clone(),
            text: active.message.text,
            harness: harness_name.to_owned(),
            reason: reason.clone(),
            queue_id: Some(active.queue_id),
        },
    });
    control.queue_changed();
    flags.indeterminate_error.get_or_insert_with(|| {
        format!(
            "mid-turn steer ({}) delivery to '{harness_name}' was indeterminate ({reason}); active turn and running children were cancelled and the message was not auto-replayed — use `/steer resend` or `/steer dismiss` to resolve",
            short_steer_id(&active.steer_id),
        )
    });
}

#[allow(clippy::too_many_arguments)]
fn settle_live_steer(
    control: &Arc<Control>,
    entry: &Arc<ExternalHarnessEntry>,
    handle: &Arc<dyn ExternalHarnessHandle>,
    harness_name: &str,
    active: InFlightSteer,
    outcome: LiveSteerOutcome,
    turn_cancel: &CancellationToken,
    pending_cancel: &mut Option<CancelFut>,
    flags: &mut SteerTurnFlags,
    in_flight_meta: &Arc<Mutex<Option<ActiveSteerMeta>>>,
) {
    *in_flight_meta.lock().unwrap_or_else(|e| e.into_inner()) = None;
    match outcome {
        LiveSteerOutcome::Accepted => {
            // Serialize terminal journal commit + queue removal under `queue -> journal`
            // so concurrent `/steer` resolution can never race settlement, and embed
            // `RootSteerStatus::Accepted` on the exact same `HistoryEvent::User` JSONL
            // record so crash recovery applies both or neither.
            let mut q = control.queue.lock().unwrap();
            let accepted_res = control.commit_with_transition_guarded(
                "root",
                HistoryEvent::User {
                    text: active.message.text.clone(),
                    attachments: vec![],
                },
                None,
                Some(RootSteerTransition {
                    steer_id: active.steer_id.clone(),
                    status: RootSteerStatus::Accepted,
                    reason: None,
                }),
                None,
            );
            match accepted_res {
                Ok(_) => {
                    q.complete_root_live_steer(active.queue_id, &active.steer_id);
                    drop(q);
                    control.emit(EngineEvent::QueuedMessageDelivered {
                        message: active.message,
                    });
                    control.queue_changed();
                }
                Err(err) => {
                    fail_closed_indeterminate_steer(
                        control,
                        q,
                        handle,
                        harness_name,
                        active,
                        format!(
                            "accepted mid-turn steer could not be recorded in journal: {}",
                            err.message
                        ),
                        turn_cancel,
                        pending_cancel,
                        flags,
                    );
                }
            }
        }
        LiveSteerOutcome::DefiniteRefusal {
            reason,
            latch_session_off,
        } => {
            let mut q = control.queue.lock().unwrap();
            let commit_res = control.commit(
                "root",
                HistoryEvent::RootSteer {
                    steer_id: active.steer_id.clone(),
                    status: RootSteerStatus::Refused,
                    text: active.message.text.clone(),
                    harness: harness_name.to_owned(),
                    reason: Some(reason),
                },
            );
            match commit_res {
                Ok(_) => {
                    q.release_root_live_steer(
                        active.queue_id,
                        &active.steer_id,
                        true,
                        true,
                        Some(&active.steer_id),
                    );
                    if latch_session_off {
                        q.demote_root_steers_to_next_turn();
                    }
                    drop(q);
                    flags.live_steer_disabled = true;
                    if latch_session_off {
                        entry.latch_live_steer_disabled();
                        control.emit(EngineEvent::AgentMessage {
                            from: "harness".into(),
                            to: "root".into(),
                            text: format!("queued: {harness_name} cannot take input mid-turn"),
                            breadcrumb: control.breadcrumb("root"),
                        });
                    }
                    control.queue_changed();
                }
                Err(err) => {
                    fail_closed_indeterminate_steer(
                        control,
                        q,
                        handle,
                        harness_name,
                        active,
                        format!(
                            "refused mid-turn steer could not be recorded in journal: {}",
                            err.message
                        ),
                        turn_cancel,
                        pending_cancel,
                        flags,
                    );
                }
            }
        }
        LiveSteerOutcome::TurnStarting => {
            let mut q = control.queue.lock().unwrap();
            let commit_res = control.commit(
                "root",
                HistoryEvent::RootSteer {
                    steer_id: active.steer_id.clone(),
                    status: RootSteerStatus::Refused,
                    text: active.message.text.clone(),
                    harness: harness_name.to_owned(),
                    reason: Some("turn is still starting".into()),
                },
            );
            match commit_res {
                Ok(_) => {
                    q.release_root_live_steer(
                        active.queue_id,
                        &active.steer_id,
                        true,
                        true,
                        Some(&active.steer_id),
                    );
                    drop(q);
                    flags.live_steer_disabled = true;
                    control.queue_changed();
                }
                Err(err) => {
                    fail_closed_indeterminate_steer(
                        control,
                        q,
                        handle,
                        harness_name,
                        active,
                        format!(
                            "refused mid-turn steer could not be recorded in journal: {}",
                            err.message
                        ),
                        turn_cancel,
                        pending_cancel,
                        flags,
                    );
                }
            }
        }
        LiveSteerOutcome::Indeterminate { reason } => {
            let q = control.queue.lock().unwrap();
            fail_closed_indeterminate_steer(
                control,
                q,
                handle,
                harness_name,
                active,
                reason,
                turn_cancel,
                pending_cancel,
                flags,
            );
        }
    }
}

/// Drive one complete root turn using an external harness (`harness:<harness>/<model>`).
pub(crate) async fn run_root_harness_turn(
    state: &mut State,
    harness_name: String,
    harness_model: String,
    native_launcher: NativeChildSpawner,
    cancel: &CancellationToken,
    barrier: Arc<CommitBarrier>,
) -> Result<String, EngineError> {
    let control = Arc::clone(&state.control);
    let full_model_id = code_config::harness_model_id(&harness_name, &harness_model);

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
                Some((
                    code_config::harness_provider_key(&harness_name),
                    full_model_id.clone(),
                )),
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
                read_only_scope: false,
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
        in_flight_meta: Arc<Mutex<Option<ActiveSteerMeta>>>,
    }
    impl Drop for RootTurnGuard {
        fn drop(&mut self) {
            if let Some(b) = self.turn_barrier.take() {
                b.revoke();
            }
            self.control.harness_turn_barriers.revoke_and_clear("root");
            let pending_meta = self
                .in_flight_meta
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(meta) = pending_meta {
                // Abnormal unwind while a live steer RPC was already dispatched:
                // hold `queue` across the journal write so concurrent resolvers
                // cannot race settlement, persist `Indeterminate`, remove without
                // auto-replay, then cancel every child and emit `IndeterminateSteer`.
                let reason = "root turn aborted while mid-turn steer was in flight".to_owned();
                {
                    let mut q = self.control.queue.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = self.control.commit(
                        "root",
                        HistoryEvent::RootSteer {
                            steer_id: meta.steer_id.clone(),
                            status: RootSteerStatus::Indeterminate,
                            text: meta.text.clone(),
                            harness: meta.harness.clone(),
                            reason: Some(reason.clone()),
                        },
                    );
                    q.complete_root_live_steer(meta.queue_id, &meta.steer_id);
                    q.release_all_root_in_flight();
                }
                self.control.cancel_all_children_for_indeterminate_steer();
                self.control.emit(EngineEvent::IndeterminateSteer {
                    steer: IndeterminateSteer {
                        steer_id: meta.steer_id,
                        text: meta.text,
                        harness: meta.harness,
                        reason,
                        queue_id: Some(meta.queue_id),
                    },
                });
                self.control.queue_changed();
            } else if self.entry.is_some() {
                self.control
                    .queue
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .release_all_root_in_flight();
            }
            if let Some(entry) = self.entry.take() {
                // Normal completion always clears `self.entry = None` first. Any drop
                // reaching here is an abnormal mid-turn unwind (which drops `prompt_fut`
                // and kills the transport), so unconditionally retire this entry.
                entry.set_active_turn_context(None, None);
                let _ = entry.deactivate_and_take_arrived();
                if let Some(h) = self
                    .control
                    .external_harnesses
                    .take_if_entry("root", &entry)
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
    let in_flight_meta: Arc<Mutex<Option<ActiveSteerMeta>>> = Arc::new(Mutex::new(None));
    let mut guard = RootTurnGuard {
        control: Arc::clone(&control),
        entry: Some(Arc::clone(&entry)),
        turn_barrier: Some(Arc::clone(&turn_barrier)),
        in_flight_meta: Arc::clone(&in_flight_meta),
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
    // and drive confirmed live mid-turn steering (where supported), non-suspending
    // `Interrupt`, and joined `cancel_turn` futures concurrently inside `select!`.
    let prompt_fut = handle.prompt(&prompt_text, &turn_cancel);
    tokio::pin!(prompt_fut);
    let mut cancel_forwarded = false;
    let mut interrupted_for_replacement = false;
    let mut flags = SteerTurnFlags {
        must_retire: false,
        live_steer_disabled: !handle.supports_confirmed_live_steer()
            || entry.is_live_steer_disabled(),
        indeterminate_error: None,
    };
    // If any `Steer` was queued while the harness was still spawning and the live
    // handshake revealed it cannot steer mid-turn, demote now and emit the UI note.
    if flags.live_steer_disabled
        && control
            .queue
            .lock()
            .unwrap()
            .demote_root_steers_to_next_turn()
    {
        control.emit(EngineEvent::AgentMessage {
            from: "harness".into(),
            to: "root".into(),
            text: format!("queued: {harness_name} cannot take input mid-turn"),
            breadcrumb: control.breadcrumb("root"),
        });
        control.queue_changed();
    }
    let mut pending_cancel: Option<CancelFut> = None;
    let mut in_flight_steer: Option<InFlightSteer> = None;

    let turn_res = loop {
        let changed = control.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();

        if !cancel_forwarded
            && !interrupted_for_replacement
            && flags.indeterminate_error.is_none()
            && control.queue.lock().unwrap().has_root_interrupt()
        {
            interrupted_for_replacement = true;
            arm_cancel(&turn_cancel, &handle, &mut pending_cancel);
        }

        let mut waiting_for_turn_ready = false;
        if in_flight_steer.is_none()
            && !cancel_forwarded
            && !interrupted_for_replacement
            && flags.indeterminate_error.is_none()
            && !flags.live_steer_disabled
            && !entry.is_draining()
            && control.queue.lock().unwrap().has_root_text_steer()
        {
            match handle.live_steer_readiness() {
                LiveSteerReadiness::Unsupported => {
                    flags.live_steer_disabled = true;
                    entry.latch_live_steer_disabled();
                    if control
                        .queue
                        .lock()
                        .unwrap()
                        .demote_root_steers_to_next_turn()
                    {
                        control.emit(EngineEvent::AgentMessage {
                            from: "harness".into(),
                            to: "root".into(),
                            text: format!("queued: {harness_name} cannot take input mid-turn"),
                            breadcrumb: control.breadcrumb("root"),
                        });
                        control.queue_changed();
                    }
                }
                LiveSteerReadiness::Unavailable => {}
                LiveSteerReadiness::TurnStarting => {
                    waiting_for_turn_ready = true;
                }
                LiveSteerReadiness::Ready => {
                    let claim = control.queue.lock().unwrap().claim_next_root_live_steer();
                    if let RootSteerClaim::Claimed {
                        queue_id,
                        steer_id,
                        message,
                        words_already_committed,
                        pending_delivery_steer_id,
                    } = claim
                    {
                        let already_dispatched = control
                            .journal
                            .lock()
                            .unwrap()
                            .has_dispatched_steer(&steer_id);
                        if already_dispatched {
                            control
                                .queue
                                .lock()
                                .unwrap()
                                .complete_root_live_steer(queue_id, &steer_id);
                            control.queue_changed();
                        } else {
                            // Step 1: Durably record `RootSteer::Dispatched` + `UserWords`
                            // and bump `approval_stamp()` BEFORE writing any wire bytes.
                            // Permission callbacks for root and every child immediately see
                            // these words without ever blocking on the steer RPC.
                            // If this entry supersedes a prior durable `Refused`/`ResolvedResend`
                            // record, retire that prior ID atomically in the same write.
                            let commit_res = if let Some(prev_sid) = pending_delivery_steer_id {
                                control
                                    .commit_with_transition_guarded(
                                        "root",
                                        HistoryEvent::RootSteer {
                                            steer_id: steer_id.clone(),
                                            status: RootSteerStatus::Dispatched,
                                            text: message.text.clone(),
                                            harness: harness_name.clone(),
                                            reason: None,
                                        },
                                        None,
                                        Some(RootSteerTransition {
                                            steer_id: prev_sid,
                                            status: RootSteerStatus::ResolvedDismiss,
                                            reason: Some("superseded by live-steer retry".into()),
                                        }),
                                        None,
                                    )
                                    .map(|_| ())
                            } else {
                                let words = if words_already_committed {
                                    None
                                } else {
                                    Some(
                                        crate::user_words::typed(&message.text).unwrap_or_default(),
                                    )
                                };
                                control
                                    .commit_typed(
                                        "root",
                                        HistoryEvent::RootSteer {
                                            steer_id: steer_id.clone(),
                                            status: RootSteerStatus::Dispatched,
                                            text: message.text.clone(),
                                            harness: harness_name.clone(),
                                            reason: None,
                                        },
                                        words,
                                    )
                                    .map(|_| ())
                            };
                            match commit_res {
                                Err(err) => {
                                    // Journal commit failed -> zero wire bytes written!
                                    control.queue.lock().unwrap().release_root_live_steer(
                                        queue_id, &steer_id, false, false, None,
                                    );
                                    flags.live_steer_disabled = true;
                                    control.emit_for("root", EngineEvent::Error { error: err });
                                    control.queue_changed();
                                }
                                Ok(_) => {
                                    if !words_already_committed {
                                        control.user_spoke();
                                    }
                                    *in_flight_meta.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some(ActiveSteerMeta {
                                            queue_id,
                                            steer_id: steer_id.clone(),
                                            text: message.text.clone(),
                                            harness: harness_name.clone(),
                                        });
                                    let h = Arc::clone(&handle);
                                    let text = message.text.clone();
                                    let sid = steer_id.clone();
                                    let fut: SteerFut = Box::pin(async move {
                                        match tokio::time::timeout(
                                            ROOT_LIVE_STEER_TIMEOUT,
                                            h.steer_live(&text, &sid),
                                        )
                                        .await
                                        {
                                            Ok(outcome) => outcome,
                                            Err(_) => LiveSteerOutcome::Indeterminate {
                                                reason: format!(
                                                    "mid-turn steer timed out after {}s",
                                                    ROOT_LIVE_STEER_TIMEOUT.as_secs()
                                                ),
                                            },
                                        }
                                    });
                                    in_flight_steer = Some(InFlightSteer {
                                        queue_id,
                                        steer_id,
                                        message,
                                        fut,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        let ready_fut = handle.wait_live_steer_ready();
        tokio::pin!(ready_fut);

        tokio::select! {
            biased;
            _ = async { pending_cancel.as_mut().unwrap().as_mut().await }, if pending_cancel.is_some() => {
                pending_cancel = None;
            }
            outcome = async { in_flight_steer.as_mut().unwrap().fut.as_mut().await }, if in_flight_steer.is_some() => {
                let active = in_flight_steer.take().unwrap();
                settle_live_steer(
                    &control,
                    &entry,
                    &handle,
                    &harness_name,
                    active,
                    outcome,
                    &turn_cancel,
                    &mut pending_cancel,
                    &mut flags,
                    &in_flight_meta,
                );
            }
            res = &mut prompt_fut => break res,
            _ = cancel.cancelled(), if !cancel_forwarded => {
                cancel_forwarded = true;
                arm_cancel(&turn_cancel, &handle, &mut pending_cancel);
            }
            _ = &mut ready_fut, if waiting_for_turn_ready => {}
            _ = &mut changed => {}
        }
    };

    // Settle any in-flight live steer under `STEER_DRAIN_GRACE` BEFORE joining
    // `pending_cancel`, committing `Assistant`, or reusing/shutting down the handle.
    if let Some(mut active) = in_flight_steer.take() {
        let outcome = match tokio::time::timeout(STEER_DRAIN_GRACE, &mut active.fut).await {
            Ok(outcome) => outcome,
            Err(_) => LiveSteerOutcome::Indeterminate {
                reason: "mid-turn steer acknowledgement did not arrive before turn exit".into(),
            },
        };
        settle_live_steer(
            &control,
            &entry,
            &handle,
            &harness_name,
            active,
            outcome,
            &turn_cancel,
            &mut pending_cancel,
            &mut flags,
            &in_flight_meta,
        );
    }

    // Join any in-flight `cancel_turn` RPC before releasing the handle so it can
    // never fire late into a subsequent reused turn; retire on timeout.
    if let Some(cancel_fut) = pending_cancel.take()
        && tokio::time::timeout(CANCEL_JOIN_TIMEOUT, cancel_fut)
            .await
            .is_err()
    {
        flags.must_retire = true;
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
    let harness = Some(handle.harness_name().to_owned());
    for (tool_call_id, title, action_kind) in all_not_gated {
        if entry.mark_not_gated_recorded(&tool_call_id) {
            let _ = control.commit(
                "root",
                HistoryEvent::HarnessNotGated {
                    tool_call_id: tool_call_id.clone(),
                    title: title.clone(),
                    action_kind: action_kind.clone(),
                    harness: harness.clone(),
                },
            );
            control.emit_for(
                "root",
                EngineEvent::HarnessNotGated {
                    tool_call_id,
                    title,
                    action_kind,
                    harness: harness.clone(),
                },
            );
        }
    }

    let outcome = entry.deactivate_and_take_arrived();
    guard.entry = None;
    flags.must_retire |= outcome.draining;

    let result = if let Some(indeterminate_msg) = flags.indeterminate_error {
        flags.must_retire = true;
        let partial_text = match &turn_res {
            Ok(res) => res.text.clone(),
            Err(_) => String::new(),
        };
        let _ = control.commit(
            "root",
            HistoryEvent::Assistant {
                text: partial_text,
                reasoning: vec![],
                tool_calls: vec![],
                replay: None,
                status: CompletionStatus::Cancelled,
                native_reason: "cancelled".into(),
            },
        );
        Err(EngineError::bad(indeterminate_msg))
    } else {
        match turn_res {
            Ok(res) => {
                let (norm_reason, status, is_failure) = classify_root_stop_reason(&res.stop_reason);
                if cancel.is_cancelled() {
                    if is_failure {
                        flags.must_retire = true;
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
                            flags.must_retire = true;
                            Err(e)
                        }
                    }
                } else if is_failure {
                    flags.must_retire = true;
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
                            flags.must_retire = true;
                            Err(e)
                        }
                    }
                }
            }
            Err(_) if cancel.is_cancelled() => {
                flags.must_retire = true;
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
                flags.must_retire = true;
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
                flags.must_retire = true;
                Err(EngineError::bad(format!(
                    "root external harness '{harness_name}' failed: {err}"
                )))
            }
        }
    };

    if flags.must_retire
        && let Some(h) = control.external_harnesses.take("root")
    {
        h.shutdown().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Session, SessionOptions,
        harness_api::{
            ExternalHarnessCallbacks, ExternalHarnessHost, ExternalHarnessSteerResult,
            ExternalHarnessTurnResult,
        },
        schema::IndeterminateSteerResolution,
        tree::AgentRun,
    };
    use async_trait::async_trait;
    use code_config::{ConfigStore, Directories, QueueClass};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::{Notify, oneshot};

    struct MockRootHandle {
        harness: String,
        model: String,
        prompt_entered: Arc<Notify>,
        prompt_release: Arc<Notify>,
        prompt_exited: Arc<Notify>,
        steer_entered: Arc<Notify>,
        steer_release: Arc<Notify>,
        steer_calls: Arc<AtomicUsize>,
        shutdown_called: Arc<AtomicBool>,
        shutdown_done: Arc<Notify>,
        steer_outcome: Arc<Mutex<LiveSteerOutcome>>,
        steer_hang: Arc<AtomicBool>,
        prompts_seen: Arc<Mutex<Vec<String>>>,
        auto_release_prompt: Arc<AtomicBool>,
    }

    #[async_trait]
    impl ExternalHarnessHandle for MockRootHandle {
        fn harness_name(&self) -> &str {
            &self.harness
        }
        fn model_name(&self) -> Option<&str> {
            Some(&self.model)
        }
        async fn prompt(
            &self,
            text: &str,
            cancel: &CancellationToken,
        ) -> Result<ExternalHarnessTurnResult, String> {
            self.prompts_seen.lock().unwrap().push(text.to_owned());
            self.prompt_entered.notify_waiters();
            if self.auto_release_prompt.load(Ordering::SeqCst) {
                self.prompt_exited.notify_waiters();
                return Ok(ExternalHarnessTurnResult {
                    stop_reason: "end_turn".into(),
                    text: format!("mock_done:{text}"),
                    not_gated: vec![],
                });
            }
            let res = tokio::select! {
                _ = self.prompt_release.notified() => Ok(ExternalHarnessTurnResult {
                    stop_reason: "end_turn".into(),
                    text: "mock_done".into(),
                    not_gated: vec![],
                }),
                _ = cancel.cancelled() => Err("cancelled".into()),
            };
            self.prompt_exited.notify_waiters();
            res
        }
        async fn steer(&self, _text: &str) -> Result<ExternalHarnessSteerResult, String> {
            Ok(ExternalHarnessSteerResult::InjectedMidTurn)
        }
        fn supports_confirmed_live_steer(&self) -> bool {
            true
        }
        fn live_steer_readiness(&self) -> LiveSteerReadiness {
            LiveSteerReadiness::Ready
        }
        async fn steer_live(&self, _text: &str, _steer_id: &str) -> LiveSteerOutcome {
            self.steer_calls.fetch_add(1, Ordering::SeqCst);
            self.steer_entered.notify_waiters();
            if self.steer_hang.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            self.steer_release.notified().await;
            self.steer_outcome.lock().unwrap().clone()
        }
        async fn cancel_turn(&self) {}
        async fn interrupt_and_send(
            &self,
            _text: &str,
            _cancel: &CancellationToken,
        ) -> Result<ExternalHarnessTurnResult, String> {
            Ok(ExternalHarnessTurnResult {
                stop_reason: "end_turn".into(),
                text: "mock_int".into(),
                not_gated: vec![],
            })
        }
        async fn shutdown(&self) {
            self.shutdown_called.store(true, Ordering::SeqCst);
            self.shutdown_done.notify_waiters();
        }
    }

    struct MockHost {
        handle: Arc<MockRootHandle>,
    }

    #[async_trait]
    impl ExternalHarnessHost for MockHost {
        async fn spawn_harness(
            &self,
            _params: ExternalHarnessLaunchParams,
            _callbacks: Arc<dyn ExternalHarnessCallbacks>,
            _cancel: &CancellationToken,
        ) -> Result<Arc<dyn ExternalHarnessHandle>, String> {
            Ok(Arc::clone(&self.handle) as Arc<dyn ExternalHarnessHandle>)
        }
        async fn shutdown_session(&self, _session_id: &str) {}
    }

    fn make_mock_session_with_store()
    -> (tempfile::TempDir, ConfigStore, Session, Arc<MockRootHandle>) {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join("config");
        let data_dir = tmp.path().join("data");
        let cache_dir = tmp.path().join("cache");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(cfg_dir.join("providers")).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(
            cfg_dir.join("config.json"),
            r#"{"defaultModel":"harness:claude/claude-opus-4-6","harnesses":{"enabled":true,"claude":{"enabled":true}}}"#,
        )
        .unwrap();
        let store = ConfigStore::load(Directories {
            config: cfg_dir,
            data: data_dir,
            cache: cache_dir,
        })
        .unwrap();
        let handle = Arc::new(MockRootHandle {
            harness: "claude".into(),
            model: "claude-opus-4-6".into(),
            prompt_entered: Arc::new(Notify::new()),
            prompt_release: Arc::new(Notify::new()),
            prompt_exited: Arc::new(Notify::new()),
            steer_entered: Arc::new(Notify::new()),
            steer_release: Arc::new(Notify::new()),
            steer_calls: Arc::new(AtomicUsize::new(0)),
            shutdown_called: Arc::new(AtomicBool::new(false)),
            shutdown_done: Arc::new(Notify::new()),
            steer_outcome: Arc::new(Mutex::new(LiveSteerOutcome::Accepted)),
            steer_hang: Arc::new(AtomicBool::new(false)),
            prompts_seen: Arc::new(Mutex::new(Vec::new())),
            auto_release_prompt: Arc::new(AtomicBool::new(false)),
        });
        let session = Session::create(
            store.clone(),
            work,
            SessionOptions {
                harness_host: Some(Arc::new(MockHost {
                    handle: Arc::clone(&handle),
                })),
                ..Default::default()
            },
        )
        .unwrap();
        (tmp, store, session, handle)
    }

    fn make_mock_session() -> (tempfile::TempDir, Session, Arc<MockRootHandle>) {
        let (tmp, _store, session, handle) = make_mock_session_with_store();
        (tmp, session, handle)
    }

    /// Matrix #9: Journal write failure at pre-dispatch steer admission writes
    /// ZERO wire bytes (`steer_calls == 0`), preserves entry, emits Error.
    #[tokio::test]
    async fn matrix_09_journal_failure_before_dispatch_writes_zero_wire_bytes() {
        let (_tmp, session, handle) = make_mock_session();
        let mut rx = session.send("hello");
        handle.prompt_entered.notified().await;

        session
            .control
            .journal
            .lock()
            .unwrap()
            .fail_next_root_steer_appends = 1;
        session
            .queue_message("root", "MUST_NOT_HIT_WIRE", QueueClass::Steer)
            .unwrap();

        // Wait deterministically for the EngineEvent::Error emitted by the failed commit.
        let mut saw_journal_error = false;
        let dl = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(dl);
        loop {
            tokio::select! {
                _ = &mut dl => panic!("timed out waiting for injected journal error"),
                ev = rx.recv() => match ev {
                    Some(EngineEvent::Error { error })
                        if error.message.contains("injected root steer journal failure") =>
                    {
                        saw_journal_error = true;
                        break;
                    }
                    None => break,
                    _ => {}
                }
            }
        }
        assert!(saw_journal_error);
        assert_eq!(
            handle.steer_calls.load(Ordering::SeqCst),
            0,
            "ZERO wire bytes may be sent when pre-dispatch journal commit fails"
        );
        // Queue entry was released (not stuck InFlight and not silently dropped).
        assert_eq!(session.queued_messages("root").len(), 1);
        assert!(session.indeterminate_steers().is_empty());

        // Cleanly release prompt and finish.
        session.cancel();
        handle.prompt_release.notify_waiters();
        while let Some(ev) = rx.recv().await {
            if matches!(ev, EngineEvent::TurnEnd { .. }) {
                break;
            }
        }
        session.shutdown().await.unwrap();
    }

    /// Matrix #13a & #13b: Prompt finishes while `steer_fut` is still in flight —
    /// (a) settles `Accepted` within `STEER_DRAIN_GRACE` before committing Assistant
    /// and reuses handle; (b) hangs past `STEER_DRAIN_GRACE` -> settles `Indeterminate`,
    /// cancels children, retires handle, never replays.
    #[tokio::test]
    async fn matrix_13_prompt_finishes_during_inflight_steer_grace_accepted_and_indeterminate() {
        // Subcase (a): prompt finishes first, steer acks within STEER_DRAIN_GRACE.
        {
            let (_tmp, session, handle) = make_mock_session();
            let mut rx = session.send("turn1");
            handle.prompt_entered.notified().await;
            session
                .queue_message("root", "LATE_ACK_STEER", QueueClass::Steer)
                .unwrap();
            handle.steer_entered.notified().await;
            // Finish prompt while steer_live is still suspended, and wait for the
            // explicit `prompt_exited` barrier before releasing steer ack so this test
            // deterministically proves prompt completion preceded acknowledgement!
            let exited = handle.prompt_exited.notified();
            tokio::pin!(exited);
            exited.as_mut().enable();
            handle.prompt_release.notify_waiters();
            exited.await;
            handle.steer_release.notify_waiters();

            let mut delivered = false;
            while let Some(ev) = rx.recv().await {
                if matches!(
                    &ev,
                    EngineEvent::QueuedMessageDelivered { message } if message.text == "LATE_ACK_STEER"
                ) {
                    delivered = true;
                }
                if matches!(ev, EngineEvent::TurnEnd { .. }) {
                    break;
                }
            }
            assert!(delivered, "steer acked during grace must deliver cleanly");
            assert!(
                !handle.shutdown_called.load(Ordering::SeqCst),
                "handle must be reused when steer settles Accepted within grace"
            );
            assert!(session.indeterminate_steers().is_empty());
            session.shutdown().await.unwrap();
        }

        // Subcase (b): prompt finishes first, steer hangs past STEER_DRAIN_GRACE (1s).
        {
            let (_tmp, session, handle) = make_mock_session();
            handle.steer_hang.store(true, Ordering::SeqCst);
            // Register a live child AgentRun to verify child cancellation cascade.
            let child_run = Arc::new(AgentRun::new("root".into(), &CancellationToken::new()));
            session
                .control
                .runtime
                .agents
                .lock()
                .unwrap()
                .insert("child-grace".into(), Arc::clone(&child_run));

            let mut rx = session.send("turn1");
            handle.prompt_entered.notified().await;
            session
                .queue_message("root", "GRACE_TIMEOUT_STEER", QueueClass::Steer)
                .unwrap();
            handle.steer_entered.notified().await;
            handle.prompt_release.notify_waiters();

            let mut saw_ind = false;
            while let Some(ev) = rx.recv().await {
                if matches!(ev, EngineEvent::IndeterminateSteer { .. }) {
                    saw_ind = true;
                }
                if matches!(ev, EngineEvent::TurnEnd { .. }) {
                    break;
                }
            }
            assert!(saw_ind, "grace timeout must settle as IndeterminateSteer");
            assert!(
                child_run.cancel.is_cancelled(),
                "grace-timeout indeterminate steer must cancel every child"
            );
            assert!(
                handle.shutdown_called.load(Ordering::SeqCst),
                "grace-timeout indeterminate steer must retire root handle"
            );
            assert_eq!(session.indeterminate_steers().len(), 1);
            session
                .resolve_indeterminate_steer("", IndeterminateSteerResolution::Dismiss)
                .unwrap();
            session
                .control
                .runtime
                .agents
                .lock()
                .unwrap()
                .remove("child-grace");
            session.shutdown().await.unwrap();
        }
    }

    /// Matrix #14: Dropping `run_root_harness_turn` future while a steer RPC is
    /// in flight triggers `RootTurnGuard::drop` -> retires root handle, cancels
    /// every child, removes `InFlight` without auto-replay, and records durable
    /// `Indeterminate` state.
    #[tokio::test]
    async fn matrix_14_drop_unwind_while_steer_inflight_retires_cancels_and_records_indeterminate()
    {
        let (_tmp, session, handle) = make_mock_session();
        handle.steer_hang.store(true, Ordering::SeqCst);

        let child_run = Arc::new(AgentRun::new("root".into(), &CancellationToken::new()));
        session
            .control
            .runtime
            .agents
            .lock()
            .unwrap()
            .insert("child-drop".into(), Arc::clone(&child_run));

        let (entered_tx, entered_rx) = oneshot::channel::<()>();
        let steer_entered = Arc::clone(&handle.steer_entered);
        let prompt_entered = Arc::clone(&handle.prompt_entered);
        let session_for_task = session.clone();
        let handle_for_task = Arc::clone(&handle);

        let turn_task = tokio::spawn(async move {
            let mut st = session_for_task.state.lock().await;
            let cancel = CancellationToken::new();
            let barrier = Arc::new(CommitBarrier::default());
            let native_launcher: NativeChildSpawner =
                Arc::new(|_, _, _, _| Box::pin(async { Err(EngineError::bad("unused")) }));
            let _ = run_root_harness_turn(
                &mut st,
                "claude".into(),
                "claude-opus-4-6".into(),
                native_launcher,
                &cancel,
                barrier,
            )
            .await;
            drop(handle_for_task);
        });

        prompt_entered.notified().await;
        session
            .queue_message("root", "DROP_UNWIND_STEER", QueueClass::Steer)
            .unwrap();
        steer_entered.notified().await;
        let _ = entered_tx.send(());
        entered_rx.await.unwrap();

        // Arm shutdown_done BEFORE aborting so the Drop's spawned shutdown notifies
        // deterministically with zero sleep polling.
        let shutdown_wait = handle.shutdown_done.notified();
        tokio::pin!(shutdown_wait);
        shutdown_wait.as_mut().enable();
        turn_task.abort();
        let _ = turn_task.await;
        if !handle.shutdown_called.load(Ordering::SeqCst) {
            tokio::time::timeout(Duration::from_secs(5), shutdown_wait)
                .await
                .expect("RootTurnGuard::drop did not shut down handle");
        }
        assert!(
            child_run.cancel.is_cancelled(),
            "RootTurnGuard::drop with in-flight steer must cancel every child"
        );
        assert!(
            session.queued_messages("root").is_empty(),
            "in-flight steer must be removed without auto-replaying on unwind"
        );
        let pending = session.indeterminate_steers();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].text, "DROP_UNWIND_STEER");

        session
            .control
            .runtime
            .agents
            .lock()
            .unwrap()
            .remove("child-drop");
        session.shutdown().await.unwrap();
    }

    /// R1 regressions: atomic settlement write failures (both `Accepted` pair failure
    /// and `DefiniteRefusal` commit failure) MUST fail closed, emit `IndeterminateSteer`
    /// with `queue_id`, cancel children, retire root handle, and leave unresolved state.
    #[tokio::test]
    async fn r1_settlement_journal_failures_fail_closed_and_emit_indeterminate() {
        for (label, outcome) in [
            ("accepted_pair_fail", LiveSteerOutcome::Accepted),
            (
                "refused_commit_fail",
                LiveSteerOutcome::DefiniteRefusal {
                    reason: "declined".into(),
                    latch_session_off: false,
                },
            ),
        ] {
            let (_tmp, session, handle) = make_mock_session();
            *handle.steer_outcome.lock().unwrap() = outcome;
            let child_run = Arc::new(AgentRun::new(
                "root".into(),
                &session.control.current_children_cancel().child_token(),
            ));
            session
                .control
                .runtime
                .agents
                .lock()
                .unwrap()
                .insert("child-settle".into(), Arc::clone(&child_run));

            let mut rx = session.send("turn1");
            handle.prompt_entered.notified().await;
            let qid = session
                .queue_message("root", format!("SETTLE_FAIL_{label}"), QueueClass::Steer)
                .unwrap();
            handle.steer_entered.notified().await;

            // Inject journal failure on the terminal settlement write (`Accepted` pair or `Refused`).
            session
                .control
                .journal
                .lock()
                .unwrap()
                .fail_next_root_steer_appends = 1;
            handle.steer_release.notify_waiters();

            let mut saw_ind_qid = None;
            let mut saw_error = false;
            while let Some(ev) = rx.recv().await {
                match ev {
                    EngineEvent::IndeterminateSteer { steer } => {
                        saw_ind_qid = steer.queue_id;
                    }
                    EngineEvent::Error { error } if error.message.contains("/steer resend") => {
                        saw_error = true;
                    }
                    EngineEvent::TurnEnd { .. } => break,
                    _ => {}
                }
            }
            assert_eq!(
                saw_ind_qid,
                Some(qid),
                "{label}: must emit IndeterminateSteer with queue_id so ACP unblocks"
            );
            assert!(
                saw_error,
                "{label}: must emit Error mentioning /steer resend"
            );
            assert!(
                child_run.cancel.is_cancelled(),
                "{label}: settlement failure must cancel children"
            );
            assert!(
                session.queued_messages("root").is_empty(),
                "{label}: failed settlement must not leave duplicate entry in queue"
            );
            assert_eq!(
                session.indeterminate_steers().len(),
                1,
                "{label}: unresolved indeterminate steer must remain visible for /steer"
            );
            session
                .resolve_indeterminate_steer("", IndeterminateSteerResolution::Dismiss)
                .unwrap();
            assert!(session.indeterminate_steers().is_empty());
            session
                .control
                .runtime
                .agents
                .lock()
                .unwrap()
                .remove("child-settle");
            session.shutdown().await.unwrap();
        }
    }

    /// R1 regressions: `Resend` inserts ahead of queued dependent follow-ups, survives
    /// restart before delivery (reconstructed with `is_queued_message_admitted == true`,
    /// delivered once with `RootSteer::Delivered`), pauses `Action::Mail` / `wait_until_idle`,
    /// and preserves chronological `dispatched_root_steer_words()`.
    #[tokio::test]
    async fn r1_durable_resend_fifo_mail_pause_and_chronological_latest_words() {
        let (_tmp, store, session, handle) = make_mock_session_with_store();
        let session_id = session.id();
        *handle.steer_outcome.lock().unwrap() = LiveSteerOutcome::Indeterminate {
            reason: "rpc timeout".into(),
        };

        let mut rx = session.send("turn1");
        handle.prompt_entered.notified().await;
        session
            .queue_message("root", "STEER_FIRST_CAUSAL", QueueClass::Steer)
            .unwrap();
        handle.steer_entered.notified().await;
        // Queue dependent follow-up while steer is in flight.
        session
            .queue_message("root", "DEPENDENT_SECOND", QueueClass::NextTurn)
            .unwrap();
        handle.steer_release.notify_waiters();
        while let Some(ev) = rx.recv().await {
            if matches!(ev, EngineEvent::TurnEnd { .. }) {
                break;
            }
        }
        assert_eq!(session.indeterminate_steers().len(), 1);
        // `wait_until_idle` must return promptly while indeterminate steer pauses work,
        // automatic `idle_tick` must stay blocked, and child admission must fail closed.
        tokio::time::timeout(Duration::from_secs(2), session.wait_until_idle())
            .await
            .expect("wait_until_idle must not hang on indeterminate steer")
            .unwrap();
        assert!(
            session.idle_tick(false).is_none(),
            "idle compaction must stay paused while indeterminate steer is unresolved"
        );
        assert!(
            session.control.admit_child_epoch(None).is_err(),
            "child admission must fail closed while indeterminate steer is unresolved"
        );

        // `dispatched_root_steer_words()` shows STEER_FIRST_CAUSAL while newer than history.
        assert_eq!(
            session
                .control
                .journal
                .lock()
                .unwrap()
                .dispatched_root_steer_words()
                .as_deref(),
            Some("STEER_FIRST_CAUSAL")
        );

        // Hold `session.state` lock across `Resend` so `Action::Queued` cannot drain
        // before we unconditionally verify FIFO ordering, atomic `unqueue_for_edit`
        // rejection, and crash-before-delivery reconstruction on restart!
        let state_guard = session.state.lock().await;
        let resent_qid = session
            .resolve_indeterminate_steer("", IndeterminateSteerResolution::Resend)
            .unwrap()
            .expect("Resend must return queue_id");
        assert!(
            session.unqueue_for_edit(resent_qid).is_err(),
            "unqueue_for_edit must atomically reject admitted queued messages"
        );
        let queued = session.queued_messages("root");
        assert_eq!(queued.len(), 2, "both resent steer and follow-up must wait");
        assert_eq!(queued[0].text, "STEER_FIRST_CAUSAL");
        assert_eq!(queued[1].text, "DEPENDENT_SECOND");
        // Cancel before releasing `state_guard` so `Action::Queued` cannot commit
        // `STEER_FIRST_CAUSAL` before shutdown (deterministic crash-after-Resend!).
        session.cancel();
        drop(state_guard);
        session.shutdown().await.unwrap();

        // Resume session: STEER_FIRST_CAUSAL was NOT yet delivered, so it MUST
        // unconditionally be reconstructed in `queued_messages("root")` as admitted!
        let handle2 = Arc::new(MockRootHandle {
            harness: "claude".into(),
            model: "claude-opus-4-6".into(),
            prompt_entered: Arc::new(Notify::new()),
            prompt_release: Arc::new(Notify::new()),
            prompt_exited: Arc::new(Notify::new()),
            steer_entered: Arc::new(Notify::new()),
            steer_release: Arc::new(Notify::new()),
            steer_calls: Arc::new(AtomicUsize::new(0)),
            shutdown_called: Arc::new(AtomicBool::new(false)),
            shutdown_done: Arc::new(Notify::new()),
            steer_outcome: Arc::new(Mutex::new(LiveSteerOutcome::Accepted)),
            steer_hang: Arc::new(AtomicBool::new(false)),
            prompts_seen: Arc::new(Mutex::new(Vec::new())),
            auto_release_prompt: Arc::new(AtomicBool::new(true)),
        });
        let resumed = Session::resume(
            store.clone(),
            &session_id,
            SessionOptions {
                harness_host: Some(Arc::new(MockHost {
                    handle: Arc::clone(&handle2),
                })),
                ..Default::default()
            },
        )
        .unwrap();
        let restored = resumed.queued_messages("root");
        assert_eq!(
            restored.len(),
            1,
            "undelivered ResolvedResend must unconditionally survive restart via reconstruction"
        );
        assert_eq!(restored[0].text, "STEER_FIRST_CAUSAL");
        assert!(resumed.unqueue_for_edit(restored[0].id).is_err());
        // Trigger delivery via reclassify (wakes queue turn) and confirm single-line atomic Delivered.
        let mut rsub = resumed.subscribe();
        resumed
            .reclassify(restored[0].id, QueueClass::NextTurn)
            .unwrap();
        while let Some(ev) = rsub.recv().await {
            if matches!(ev, EngineEvent::TurnEnd { .. }) {
                break;
            }
        }
        assert!(
            resumed
                .control
                .journal
                .lock()
                .unwrap()
                .histories
                .get("root")
                .is_some_and(|h| h.iter().any(|e| {
                    matches!(e, HistoryEvent::User { text, .. } if text.contains("STEER_FIRST_CAUSAL"))
                })),
            "reconstructed ResolvedResend must deliver into HistoryEvent::User"
        );
        // Now verify newer user message supersedes older steer in `dispatched_root_steer_words()`.
        let mut rrx = resumed.send("NEWER_RESTRICTION");
        while let Some(ev) = rrx.recv().await {
            if matches!(ev, EngineEvent::TurnEnd { .. }) {
                break;
            }
        }
        assert_eq!(
            resumed
                .control
                .journal
                .lock()
                .unwrap()
                .dispatched_root_steer_words(),
            None,
            "committed newer HistoryEvent::User must supersede earlier steer words"
        );
        resumed.shutdown().await.unwrap();

        // Second resume after Delivered must NOT reconstruct STEER_FIRST_CAUSAL again!
        let resumed2 = Session::resume(store, &session_id, SessionOptions::default()).unwrap();
        assert!(
            resumed2.queued_messages("root").is_empty(),
            "Delivered steer must never be reconstructed a second time"
        );
        resumed2.shutdown().await.unwrap();
    }
}
