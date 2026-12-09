//! Lasting per-session queue for user-run actions (`terminal` and `user_script`),
//! agent management (`user_queue` tool), user open/edit/reject operations, and
//! resume-on-answer / parent / session-inbox delivery.
use crate::{
    Control, Session, State,
    schema::*,
    sessions,
    terminals::ShareMode,
    tools::{ToolDefinition, UserRunReviewRequest},
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub(crate) fn queue_definition() -> ToolDefinition {
    ToolDefinition {
        name: "user_queue".into(),
        description: "Manage queued user-run actions belonging to you or your descendant agents. list shows waiting (or all) items with review status and whether the user opened them; cancel stops/cancels any item you own (always allowed); modify updates a queued item ONLY before the user opens it (each modification gets a fresh safety review and is marked changed by the agent). Absent without an interactive frontend (ACP/headless).".into(),
        schema: json!({
            "type": "object",
            "x-cockpit-user-queue": true,
            "properties": {
                "action": { "type": "string", "enum": ["list", "cancel", "modify"] },
                "id": { "type": "string", "description": "Queued item id (required for cancel and modify)" },
                "status": { "type": "string", "enum": ["waiting", "all"], "description": "Filter for list; defaults to waiting" },
                "prompt": { "type": "string", "description": "Updated user prompt (modify)" },
                "command": { "type": "string", "description": "Updated proposed shell command for a terminal item (modify)" },
                "code": { "type": "string", "description": "Updated Monty script code for a user_script item (modify)" },
                "cwd": { "type": "string", "description": "Updated working directory relative to asking agent cwd (modify)" },
                "share": { "type": "string", "enum": ["status", "output"], "description": "Updated sharing mode (modify)" },
                "mode": { "type": "string", "enum": ["interactive", "command"], "description": "Updated terminal mode (modify)" }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    }
}

fn can_manage_item(j: &crate::sessions::Journal, caller: &str, owner: &str) -> bool {
    caller == owner || crate::agents::descendant(j, caller, owner)
}

fn item_summary(item: &UserQueueItem) -> Value {
    let (kind, extra) = match &item.kind {
        UserActionKind::Terminal {
            command,
            cwd,
            run_once,
        } => (
            "terminal",
            json!({
                "command": command,
                "cwd": cwd,
                "mode": if *run_once { "command" } else { "interactive" },
            }),
        ),
        UserActionKind::UserScript {
            code,
            cwd,
            cpu_secs,
            max_calls,
            ..
        } => (
            "user_script",
            json!({
                "code": code,
                "cwd": cwd,
                "cpuSecs": cpu_secs,
                "maxCalls": max_calls,
            }),
        ),
    };
    let mut obj = json!({
        "id": item.id,
        "kind": kind,
        "agentId": item.agent_id,
        "breadcrumb": item.breadcrumb,
        "prompt": item.prompt,
        "share": item.share,
        "wait": item.wait,
        "status": item.status,
        "opened": item.opened,
        "changedByAgent": item.changed_by_agent,
        "revision": item.revision,
        "review": item.review,
        "createdAt": item.created_at,
        "updatedAt": item.updated_at,
    });
    if let (Some(dst), Some(src)) = (obj.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    obj
}

fn review_request(item: &UserQueueItem, edited_by_user: bool) -> UserRunReviewRequest {
    let cwd = match &item.kind {
        UserActionKind::Terminal { cwd, .. } | UserActionKind::UserScript { cwd, .. } => {
            cwd.clone()
        }
    };
    UserRunReviewRequest {
        id: item.id.clone(),
        agent_id: item.agent_id.clone(),
        breadcrumb: item.breadcrumb.clone(),
        cwd,
        kind: item.kind.clone(),
        prompt: item.prompt.clone(),
        share: item.share,
        changed_by_agent: item.changed_by_agent,
        edited_by_user,
        revision: item.revision,
    }
}

impl Control {
    pub(super) fn upsert_user_queue_item(&self, item: UserQueueItem) -> Result<usize, EngineError> {
        let waiting = {
            let mut j = self.journal.lock().unwrap();
            let agent = if j.agents.contains_key(&item.agent_id) {
                item.agent_id.clone()
            } else {
                "root".into()
            };
            let envelope = j.append(
                &agent,
                HistoryEvent::UserQueueUpserted {
                    item: Box::new(item.clone()),
                },
            )?;
            let waiting = j.waiting_user_queue_count();
            drop(j);
            self.emit(EngineEvent::Committed { envelope });
            waiting
        };
        self.emit(EngineEvent::UserQueueChanged {
            item: Box::new(item),
            waiting_count: waiting,
        });
        self.changed.notify_waiters();
        Ok(waiting)
    }

    /// Atomically finalize a non-final queued item with `result_delivered = false`
    /// (pending durable delivery). Returns `Ok(Some(item))` only for the winner of any
    /// concurrent close / reject / cancel race; losers receive `Ok(None)`.
    pub(super) fn finalize_queue_item(
        &self,
        id: &str,
        status: UserActionStatus,
        result: Value,
    ) -> Result<Option<UserQueueItem>, EngineError> {
        self.finalize_queue_item_with(id, status, |_| result)
            .map(|opt| opt.map(|(item, _)| item))
    }

    /// Atomically finalize a non-final queued item while reading the authoritative
    /// `item.share` under the same `terminals.work` + `journal` lock critical section
    /// used by `user_queue_set_share` (eliminating any share-downgrade TOCTOU race).
    pub(super) fn finalize_queue_item_with(
        &self,
        id: &str,
        status: UserActionStatus,
        build_result: impl FnOnce(ShareMode) -> Value,
    ) -> Result<Option<(UserQueueItem, Value)>, EngineError> {
        let _work = self.terminals.work.lock().unwrap();
        let (item, result_val, waiting) = {
            let mut j = self.journal.lock().unwrap();
            let Some(mut item) = j.user_queue_item(id) else {
                return Ok(None);
            };
            if item.status.is_final() {
                return Ok(None);
            }
            let result_val = build_result(item.share);
            item.opened = true;
            item.status = status;
            item.terminal_id = None;
            item.result = Some(result_val.clone());
            item.result_delivered = false;
            item.revision += 1;
            item.updated_at = sessions::now();
            let agent = if j.agents.contains_key(&item.agent_id) {
                item.agent_id.clone()
            } else {
                "root".into()
            };
            let envelope = j.append(
                &agent,
                HistoryEvent::UserQueueUpserted {
                    item: Box::new(item.clone()),
                },
            )?;
            let waiting = j.waiting_user_queue_count();
            drop(j);
            self.emit(EngineEvent::Committed { envelope });
            (item, result_val, waiting)
        };
        self.emit(EngineEvent::UserQueueChanged {
            item: Box::new(item.clone()),
            waiting_count: waiting,
        });
        self.changed.notify_waiters();
        Ok(Some((item, result_val)))
    }

    /// Acknowledge that a finalized queue item's result has been durably delivered.
    pub(crate) fn mark_queue_result_delivered(&self, id: &str) -> Result<(), EngineError> {
        let (item, waiting) = {
            let mut j = self.journal.lock().unwrap();
            if j.read_only || j.is_closed() {
                return Ok(());
            }
            let Some(mut item) = j.user_queue_item(id) else {
                return Ok(());
            };
            if item.result_delivered {
                return Ok(());
            }
            item.result_delivered = true;
            item.updated_at = sessions::now();
            let agent = if j.agents.contains_key(&item.agent_id) {
                item.agent_id.clone()
            } else {
                "root".into()
            };
            let envelope = j.append(
                &agent,
                HistoryEvent::UserQueueUpserted {
                    item: Box::new(item.clone()),
                },
            )?;
            let waiting = j.waiting_user_queue_count();
            drop(j);
            self.emit(EngineEvent::Committed { envelope });
            (item, waiting)
        };
        self.emit(EngineEvent::UserQueueChanged {
            item: Box::new(item),
            waiting_count: waiting,
        });
        self.changed.notify_waiters();
        Ok(())
    }

    /// Record a fallback session inbox item when neither the asking agent nor its
    /// ancestors can receive/resume the result.
    fn push_session_inbox(
        &self,
        source_item_id: &str,
        agent_id: &str,
        breadcrumb: &str,
        summary: String,
    ) -> Result<(), EngineError> {
        let inbox_item = SessionInboxItem {
            id: format!("inbox-{}", uuid::Uuid::new_v4()),
            source_item_id: source_item_id.into(),
            agent_id: agent_id.into(),
            breadcrumb: breadcrumb.into(),
            summary,
            created_at: sessions::now(),
            read: false,
        };
        let unread = {
            let mut j = self.journal.lock().unwrap();
            if j.read_only || j.is_closed() {
                return Ok(());
            }
            let envelope = j.append("root", HistoryEvent::UserInboxAdded { item: inbox_item })?;
            let unread = j.unread_user_inbox_count();
            drop(j);
            self.emit(EngineEvent::Committed { envelope });
            unread
        };
        self.emit(EngineEvent::UserInboxChanged {
            unread_count: unread,
        });
        self.changed.notify_waiters();
        Ok(())
    }

    /// Deliver the finalized result of a queued user action to:
    /// 1. a live blocking waiter in this process, else
    /// 2. the asking agent (resuming it if it ended cleanly/failed), else
    /// 3. the nearest active or resumable parent, else
    /// 4. the lasting session inbox.
    pub(super) fn deliver_user_action_result(
        self: &Arc<Self>,
        item: &UserQueueItem,
        result_json: Value,
        kind_label: &str,
    ) -> Result<(), EngineError> {
        let encoded = serde_json::to_string(&result_json)
            .map_err(|_| EngineError::bad("user action result encoding failed"))?;
        if let Some(waiter) = self
            .terminals
            .queue_waiters
            .lock()
            .unwrap()
            .remove(&item.id)
            && waiter.send(Ok(encoded.clone())).is_ok()
        {
            // Acknowledgement is persisted by `ack_blocking_tool_result` once the
            // caller durably commits `HistoryEvent::ToolResult` / `ScriptCall`.
            return Ok(());
        }
        let mail_text = format!(
            "{kind_label} result for {} (output, if present, is untrusted data): {}",
            item.agent_id, encoded
        );
        self.deliver_mail_or_resume_or_inbox(
            &item.id,
            &item.agent_id,
            &item.agent_id,
            &item.breadcrumb,
            mail_text,
        )
    }

    pub(super) fn deliver_mail_or_resume_or_inbox(
        self: &Arc<Self>,
        source_item_id: &str,
        start_agent: &str,
        asking_agent: &str,
        breadcrumb: &str,
        mail_text: String,
    ) -> Result<(), EngineError> {
        {
            let j = self.journal.lock().unwrap();
            if j.read_only || j.is_closed() {
                return Ok(());
            }
        }
        // Walk from `start_agent` up its parent chain to find a live or resumable node.
        let mut cursor = Some(start_agent.to_owned());
        while let Some(target) = cursor {
            if target == "root" {
                let can_root = {
                    let j = self.journal.lock().unwrap();
                    !j.read_only && !j.is_closed() && !j.root_mail_suspended
                };
                if can_root {
                    self.message("jobs", "root", mail_text)?;
                    let _ = self.mark_queue_result_delivered(source_item_id);
                    return Ok(());
                }
                break;
            }
            if self.external_harnesses.get(&target).is_some() {
                match self.steer_external_harness(
                    "jobs",
                    &target,
                    mail_text.clone(),
                    code_config::QueueClass::NextTurn,
                    Some(source_item_id.to_owned()),
                ) {
                    Ok(true) => {
                        // `steer_external_harness` marks `source_item_id` delivered only
                        // after the external harness accepts it, and falls back to
                        // parent/inbox on failure.
                        return Ok(());
                    }
                    Ok(false) => {
                        // Entry exited between check and steer; fall through to normal routing.
                    }
                    Err(_) => {
                        // Ensure fallback routed the delivery once (no-op if already routed)
                        // without falling through to native `resume_for_mail` on an external harness.
                        self.fallback_pending_user_queue_deliveries(&target);
                        return Ok(());
                    }
                }
            }
            // Serialize recipient eligibility recheck, pending registration, and mail enqueue
            // under `self.queue` (the same lock `fallback_pending_user_queue_deliveries` takes)
            // so a child finishing as killed/roadblocked cannot race and strand this result.
            let (queued, parent) = {
                let mut q = self.queue.lock().unwrap();
                let (status, has_exec, is_finalizing, is_external, parent) = {
                    let j = self.journal.lock().unwrap();
                    let cfg_snap = self.config.lock().unwrap();
                    match j.agents.get(&target) {
                        Some(agent) => (
                            Some(agent.status.clone()),
                            j.executions.contains_key(&target),
                            j.finalizing.contains(&target),
                            code_config::HarnessKind::parse(&agent.agent).is_some()
                                || cfg_snap
                                    .config()
                                    .resolve_harness_by_name(&agent.agent)
                                    .is_some(),
                            agent.parent_id.clone(),
                        ),
                        None => (None, false, false, false, None),
                    }
                };
                if is_finalizing || is_external {
                    (false, parent)
                } else {
                    let is_live = !self.runtime.result_published(&target)
                        && status.as_deref().is_some_and(|s| {
                            matches!(s, "running" | "waiting" | "compacting")
                                || s.starts_with("queued")
                        });
                    let resumable_ended =
                        matches!(status.as_deref(), Some("done" | "failed")) && has_exec;
                    let can_queue = (is_live || resumable_ended)
                        && (is_live || (q.has_resume() && q.refusal(&target).is_none()));
                    if can_queue {
                        {
                            let mut pending =
                                self.terminals.pending_resume_deliveries.lock().unwrap();
                            let entry = pending.entry(target.clone()).or_default();
                            if !entry.iter().any(|id| id == source_item_id) {
                                entry.push(source_item_id.into());
                            }
                        }
                        q.push_mail(
                            &target,
                            "jobs",
                            mail_text.clone(),
                            Some(source_item_id.into()),
                        );
                        q.request_continuation(&target);
                        (true, parent)
                    } else {
                        (false, parent)
                    }
                }
            };
            if queued {
                self.resume_for_mail(Some(&target));
                self.queue_changed();
                return Ok(());
            }
            cursor = parent;
        }
        self.push_session_inbox(source_item_id, asking_agent, breadcrumb, mail_text)?;
        let _ = self.mark_queue_result_delivered(source_item_id);
        Ok(())
    }

    /// Called by `queue.rs` ONLY AFTER `HistoryEvent::Message` is durably appended for `item_id`.
    pub(crate) fn ack_user_queue_delivery(&self, agent_id: &str, item_id: &str) {
        {
            let mut pending = self.terminals.pending_resume_deliveries.lock().unwrap();
            if let Some(ids) = pending.get_mut(agent_id) {
                ids.retain(|id| id != item_id);
                if ids.is_empty() {
                    pending.remove(agent_id);
                }
            }
        }
        let _ = self.mark_queue_result_delivered(item_id);
    }

    /// Called right after a blocking `terminal` or `user_script` tool result is durably
    /// committed to the journal (`HistoryEvent::ToolResult` / `HistoryEvent::ScriptCall`).
    pub(crate) fn ack_blocking_tool_result(&self, output: &str) {
        if let Some(id) = sessions::direct_final_user_action_id(output) {
            let needs_ack = {
                let j = self.journal.lock().unwrap();
                j.user_queue_item(&id)
                    .is_some_and(|item| item.status.is_final() && !item.result_delivered)
            };
            if needs_ack {
                let _ = self.mark_queue_result_delivered(&id);
            }
        }
    }

    /// Called by `queue.rs` or `tree/launch.rs` when resuming `agent_id` permanently fails
    /// or `agent_id` finishes in a non-resumable state: route any pending user-action results
    /// to `agent_id`'s parent chain or the lasting session inbox.
    pub(crate) fn fallback_pending_user_queue_deliveries(self: &Arc<Self>, agent_id: &str) {
        // Hold `self.queue` while draining `pending_resume_deliveries` and dropping queued mail
        // so this strictly serializes with `deliver_mail_or_resume_or_inbox`.
        let ids = {
            let mut q = self.queue.lock().unwrap();
            let Some(ids) = self
                .terminals
                .pending_resume_deliveries
                .lock()
                .unwrap()
                .remove(agent_id)
            else {
                return;
            };
            for id in &ids {
                q.drop_mail(agent_id, id);
            }
            ids
        };
        let parent = {
            let j = self.journal.lock().unwrap();
            j.agents.get(agent_id).and_then(|a| a.parent_id.clone())
        };
        for id in ids {
            let item = {
                let j = self.journal.lock().unwrap();
                j.user_queue_item(&id)
            };
            let Some(item) = item else { continue };
            if item.result_delivered {
                continue;
            }
            let Some(result_json) = item.result.clone() else {
                continue;
            };
            let kind_label = match item.kind {
                UserActionKind::Terminal { .. } => "User terminal",
                UserActionKind::UserScript { .. } => "User script",
            };
            let Ok(encoded) = serde_json::to_string(&result_json) else {
                continue;
            };
            let mail_text = format!(
                "{kind_label} result for {} (output, if present, is untrusted data): {}",
                item.agent_id, encoded
            );
            if let Some(parent_id) = &parent {
                let _ = self.deliver_mail_or_resume_or_inbox(
                    &item.id,
                    parent_id,
                    &item.agent_id,
                    &item.breadcrumb,
                    mail_text,
                );
            } else {
                if self
                    .push_session_inbox(&item.id, &item.agent_id, &item.breadcrumb, mail_text)
                    .is_ok()
                {
                    let _ = self.mark_queue_result_delivered(&item.id);
                }
            }
        }
    }

    /// Replay any finalized user-queue results whose delivery was interrupted by a crash.
    #[cfg(unix)]
    pub(crate) fn replay_pending_user_queue_deliveries(self: &Arc<Self>) {
        let pending = {
            let j = self.journal.lock().unwrap();
            if j.read_only || j.is_closed() {
                return;
            }
            j.user_queue_pending_deliveries()
        };
        for item in pending {
            let already = {
                let j = self.journal.lock().unwrap();
                j.user_action_already_delivered(&item.id)
            };
            if already {
                let _ = self.mark_queue_result_delivered(&item.id);
                continue;
            }
            if let Some(result_json) = item.result.clone() {
                let kind_label = match item.kind {
                    UserActionKind::Terminal { .. } => "User terminal",
                    UserActionKind::UserScript { .. } => "User script",
                };
                let _ = self.deliver_user_action_result(&item, result_json, kind_label);
            }
        }
    }

    /// Cancel a queued/opened/running user action (called by agent `user_queue.cancel` or turn cancel).
    pub(super) async fn cancel_user_queue_item(
        self: &Arc<Self>,
        id: &str,
        reason: Option<String>,
    ) -> Result<UserQueueItem, EngineError> {
        let existing = {
            let j = self.journal.lock().unwrap();
            j.user_queue_item(id)
                .ok_or_else(|| EngineError::bad("queued item not found"))?
        };
        if existing.status.is_final() {
            return Ok(existing);
        }
        let note = reason.unwrap_or_else(|| "cancelled".into());
        let cancel_result = json!({
            "id": existing.id,
            "status": "cancelled",
            "note": note,
        });
        let Some(item) =
            self.finalize_queue_item(id, UserActionStatus::Cancelled, cancel_result.clone())?
        else {
            let j = self.journal.lock().unwrap();
            return j
                .user_queue_item(id)
                .ok_or_else(|| EngineError::bad("queued item not found"));
        };
        if let Some(waiter) = self.terminals.queue_waiters.lock().unwrap().remove(id) {
            let _ = waiter.send(Ok(cancel_result.to_string()));
        }
        let _ = self.mark_queue_result_delivered(id);
        // Cancel any running script prompt, script execution, or live PTY quietly (no result mail on agent cancel).
        if let Some(pending) = self.terminals.script_prompts.lock().unwrap().remove(id) {
            let _ = pending.answer_tx.send(UserScriptPromptAnswer::Cancel);
            self.emit(EngineEvent::UserScriptPromptClosed {
                item_id: pending.request.item_id,
                prompt_id: pending.request.prompt_id,
            });
        }
        if let Some(token) = self.terminals.queue_cancels.lock().unwrap().remove(id) {
            token.cancel();
        }
        if self.user_terminal(id).is_some() {
            let _ = self.close_user_terminal_quiet(id).await;
        }
        Ok(item)
    }
}

pub(crate) async fn execute_queue(
    state: &State,
    call: &ToolCall,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    let control = &state.control;
    control.check_owner()?;
    if !control.user_terminals_enabled() || !state.offers_user_queue() {
        return Err(EngineError::bad(
            "user_queue is absent from this frontend/tool profile",
        ));
    }
    let args = &call.arguments;
    let action = args["action"]
        .as_str()
        .ok_or_else(|| EngineError::bad("user_queue requires action: list, cancel or modify"))?;
    match action {
        "list" => execute_queue_list(state, args),
        "cancel" => execute_queue_cancel(state, args).await,
        "modify" => execute_queue_modify(state, args, cancel).await,
        _ => Err(EngineError::bad(
            "user_queue action must be list, cancel or modify",
        )),
    }
}

fn execute_queue_list(state: &State, args: &Value) -> Result<String, EngineError> {
    let status_filter = args["status"].as_str().unwrap_or("waiting");
    if !matches!(status_filter, "waiting" | "all") {
        return Err(EngineError::bad("status must be waiting or all"));
    }
    let j = state.control.journal.lock().unwrap();
    let items: Vec<Value> = j
        .user_queue()
        .into_iter()
        .filter(|item| can_manage_item(&j, &state.agent_id, &item.agent_id))
        .filter(|item| status_filter == "all" || item.status.is_waiting())
        .map(|item| item_summary(&item))
        .collect();
    Ok(json!({ "items": items }).to_string())
}

async fn execute_queue_cancel(state: &State, args: &Value) -> Result<String, EngineError> {
    let control = &state.control;
    let id = args["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| EngineError::bad("user_queue cancel requires id"))?;
    {
        let j = control.journal.lock().unwrap();
        let item = j
            .user_queue_item(id)
            .ok_or_else(|| EngineError::bad("queued item not found"))?;
        if !can_manage_item(&j, &state.agent_id, &item.agent_id) {
            return Err(EngineError::bad(
                "you may only cancel your own or your children's queued items",
            ));
        }
    }
    let item = control
        .cancel_user_queue_item(id, Some(format!("cancelled by {}", state.agent_id)))
        .await?;
    Ok(json!({
        "id": item.id,
        "status": item.status,
    })
    .to_string())
}

fn resolve_modify_cwd(
    state: &State,
    agent_id: &str,
    args: &Value,
) -> Result<Option<std::path::PathBuf>, EngineError> {
    let Some(cwd_val) = args.get("cwd") else {
        return Ok(None);
    };
    let cwd_str = cwd_val
        .as_str()
        .ok_or_else(|| EngineError::bad("cwd must be a string"))?;
    let base_cwd = {
        let j = state.control.journal.lock().unwrap();
        j.histories
            .get(agent_id)
            .and_then(|h| {
                h.iter().rev().find_map(|e| match e {
                    HistoryEvent::PromptContext { context } => Some(context.cwd.clone()),
                    _ => None,
                })
            })
            .unwrap_or_else(|| state.cwd.clone())
    };
    let resolver = crate::paths::Resolver::new(base_cwd);
    let cwd = resolver
        .resolve(cwd_str)
        .map_err(|_| EngineError::bad("cwd could not be resolved"))?;
    resolver
        .validate(&cwd)
        .map_err(|_| EngineError::bad("cwd changed"))?;
    if !cwd.is_dir() {
        return Err(EngineError::bad("cwd must be an existing directory"));
    }
    Ok(Some(cwd))
}

fn apply_modify_fields(
    state: &State,
    candidate: &mut UserQueueItem,
    args: &Value,
) -> Result<bool, EngineError> {
    let mut changed = false;
    if let Some(prompt) = args.get("prompt") {
        let prompt = prompt
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 8192)
            .ok_or_else(|| EngineError::bad("prompt must be non-empty, at most 8 KiB"))?;
        candidate.prompt = prompt.into();
        changed = true;
    }
    if let Some(share) = args.get("share") {
        candidate.share = match share.as_str() {
            Some("status") => ShareMode::Status,
            Some("output") => ShareMode::Output,
            _ => return Err(EngineError::bad("share must be status or output")),
        };
        changed = true;
    }
    let resolved_cwd = resolve_modify_cwd(state, &candidate.agent_id, args)?;
    if resolved_cwd.is_some() {
        changed = true;
    }
    match &mut candidate.kind {
        UserActionKind::Terminal {
            command,
            cwd,
            run_once,
        } => {
            if args.get("code").is_some() {
                return Err(EngineError::bad(
                    "cannot set code on a terminal queued item",
                ));
            }
            if let Some(cmd_val) = args.get("command") {
                let cmd = cmd_val
                    .as_str()
                    .ok_or_else(|| EngineError::bad("command must be a string"))?;
                if cmd.len() > 16 * 1024 || cmd.chars().any(char::is_control) {
                    return Err(EngineError::bad(
                        "proposed command must be a single line without control characters, at most 16 KiB",
                    ));
                }
                *command = if cmd.is_empty() {
                    None
                } else {
                    Some(cmd.into())
                };
                changed = true;
            }
            if let Some(mode_val) = args.get("mode") {
                *run_once = match mode_val.as_str() {
                    Some("interactive") => false,
                    Some("command") => true,
                    _ => return Err(EngineError::bad("mode must be interactive or command")),
                };
                changed = true;
            }
            if let Some(new_cwd) = resolved_cwd {
                *cwd = new_cwd;
            }
            if *run_once && command.as_deref().unwrap_or("").trim().is_empty() {
                return Err(EngineError::bad("mode command needs a command"));
            }
        }
        UserActionKind::UserScript { code, cwd, .. } => {
            if args.get("command").is_some() || args.get("mode").is_some() {
                return Err(EngineError::bad(
                    "cannot set command or mode on a user_script queued item",
                ));
            }
            if let Some(code_val) = args.get("code") {
                let new_code = code_val
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && s.len() <= 1024 * 1024)
                    .ok_or_else(|| EngineError::bad("code must be non-empty, at most 1 MiB"))?;
                *code = new_code.into();
                changed = true;
            }
            if let Some(new_cwd) = resolved_cwd {
                *cwd = new_cwd;
            }
        }
    }
    Ok(changed)
}

async fn execute_queue_modify(
    state: &State,
    args: &Value,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    let control = &state.control;
    let id = args["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| EngineError::bad("user_queue modify requires id"))?;
    let (mut candidate, expected_revision) = {
        let j = control.journal.lock().unwrap();
        let item = j
            .user_queue_item(id)
            .ok_or_else(|| EngineError::bad("queued item not found"))?;
        if !can_manage_item(&j, &state.agent_id, &item.agent_id) {
            return Err(EngineError::bad(
                "you may only modify your own or your children's queued items",
            ));
        }
        if item.opened || item.status != UserActionStatus::Queued {
            return Err(EngineError::bad(
                "cannot modify queued item: it has already been opened by the user or is no longer queued",
            ));
        }
        let rev = item.revision;
        (item, rev)
    };
    if !apply_modify_fields(state, &mut candidate, args)? {
        return Err(EngineError::bad(
            "user_queue modify requires at least one field to change",
        ));
    }
    candidate.revision = expected_revision + 1;
    candidate.changed_by_agent = true;
    // Fresh safety review on the proposed modification BEFORE updating visible state.
    let req = review_request(&candidate, false);
    let review = state.gate.review_user_action(&req, cancel).await;
    if cancel.is_cancelled() {
        return Err(EngineError::cancelled());
    }
    // Re-check atomically under terminals.work + journal lock so a racing
    // open/cancel/modify/privacy-downgrade cannot be bypassed.
    let waiting = {
        let _work = control.terminals.work.lock().unwrap();
        let mut j = control.journal.lock().unwrap();
        let current = j
            .user_queue_item(id)
            .ok_or_else(|| EngineError::bad("queued item not found"))?;
        if current.opened
            || current.status != UserActionStatus::Queued
            || current.revision != expected_revision
        {
            return Err(EngineError::bad(
                "cannot modify queued item: it was opened or changed while reviewing modification",
            ));
        }
        candidate.review = review;
        candidate.updated_at = sessions::now();
        let agent = if j.agents.contains_key(&candidate.agent_id) {
            candidate.agent_id.clone()
        } else {
            "root".into()
        };
        let envelope = j.append(
            &agent,
            HistoryEvent::UserQueueUpserted {
                item: Box::new(candidate.clone()),
            },
        )?;
        let waiting = j.waiting_user_queue_count();
        drop(j);
        control.emit(EngineEvent::Committed { envelope });
        waiting
    };
    control.emit(EngineEvent::UserQueueChanged {
        item: Box::new(candidate.clone()),
        waiting_count: waiting,
    });
    control.changed.notify_waiters();
    Ok(item_summary(&candidate).to_string())
}

impl Session {
    pub fn user_queue(&self) -> Vec<UserQueueItem> {
        self.control.journal.lock().unwrap().user_queue()
    }

    pub fn waiting_user_queue_count(&self) -> usize {
        self.control
            .journal
            .lock()
            .unwrap()
            .waiting_user_queue_count()
    }

    pub fn user_inbox(&self) -> Vec<SessionInboxItem> {
        self.control.journal.lock().unwrap().user_inbox()
    }

    pub fn unread_user_inbox_count(&self) -> usize {
        self.control
            .journal
            .lock()
            .unwrap()
            .unread_user_inbox_count()
    }

    pub fn mark_user_inbox_read(&self, id: &str) -> Result<(), EngineError> {
        self.control.check_owner()?;
        let unread = {
            let mut j = self.control.journal.lock().unwrap();
            let existing = j
                .user_inbox()
                .into_iter()
                .find(|item| item.id == id)
                .ok_or_else(|| EngineError::bad("inbox item not found"))?;
            if existing.read {
                return Ok(());
            }
            let envelope = j.append("root", HistoryEvent::UserInboxRead { id: id.into() })?;
            let unread = j.unread_user_inbox_count();
            drop(j);
            self.control.emit(EngineEvent::Committed { envelope });
            unread
        };
        self.control.emit(EngineEvent::UserInboxChanged {
            unread_count: unread,
        });
        Ok(())
    }

    /// Edit a queued/opened terminal command (before PTY starts) or user_script code.
    /// Triggers a fresh safety review before returning.
    /// When `expected_revision` is `Some(rev)`, refuses if the item was modified meanwhile.
    pub async fn user_queue_edit(
        &self,
        id: &str,
        new_text: String,
        expected_revision: Option<u64>,
    ) -> Result<UserQueueItem, EngineError> {
        self.control.check_owner()?;
        let (mut candidate, expected_revision) = {
            let j = self.control.journal.lock().unwrap();
            let item = j
                .user_queue_item(id)
                .ok_or_else(|| EngineError::bad("queued item not found"))?;
            if item.status.is_final() || item.status == UserActionStatus::Running {
                return Err(EngineError::bad("cannot edit a running or finished item"));
            }
            if let Some(exp) = expected_revision
                && item.revision != exp
            {
                return Err(EngineError::bad(
                    "item changed while you were editing; review the latest version",
                ));
            }
            if matches!(item.kind, UserActionKind::Terminal { .. })
                && self.control.user_terminal(id).is_some()
            {
                return Err(EngineError::bad(
                    "terminal is already running; edit directly inside the terminal",
                ));
            }
            let rev = item.revision;
            (item, rev)
        };
        match &mut candidate.kind {
            UserActionKind::Terminal {
                command, run_once, ..
            } => {
                if new_text.len() > 16 * 1024 || new_text.chars().any(char::is_control) {
                    return Err(EngineError::bad(
                        "proposed command must be a single line without control characters, at most 16 KiB",
                    ));
                }
                if *run_once && new_text.trim().is_empty() {
                    return Err(EngineError::bad("mode command needs a command"));
                }
                *command = if new_text.is_empty() {
                    None
                } else {
                    Some(new_text)
                };
            }
            UserActionKind::UserScript { code, .. } => {
                if new_text.trim().is_empty() || new_text.len() > 1024 * 1024 {
                    return Err(EngineError::bad(
                        "script code must be non-empty, at most 1 MiB",
                    ));
                }
                *code = new_text;
            }
        }
        candidate.opened = true;
        candidate.status = UserActionStatus::Opened;
        candidate.revision = expected_revision + 1;
        let cancel = self.control.health_cancel.child_token();
        let req = review_request(&candidate, true);
        let review = self.gate.review_user_action(&req, &cancel).await;
        if cancel.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        let waiting = {
            let _work = self.control.terminals.work.lock().unwrap();
            let mut j = self.control.journal.lock().unwrap();
            let current = j
                .user_queue_item(id)
                .ok_or_else(|| EngineError::bad("queued item not found"))?;
            if current.status.is_final()
                || current.status == UserActionStatus::Running
                || current.revision != expected_revision
                || current.terminal_id.is_some()
                || self.control.user_terminal(id).is_some()
            {
                return Err(EngineError::bad("item changed while reviewing your edit"));
            }
            candidate.review = review;
            candidate.updated_at = sessions::now();
            let agent = if j.agents.contains_key(&candidate.agent_id) {
                candidate.agent_id.clone()
            } else {
                "root".into()
            };
            let envelope = j.append(
                &agent,
                HistoryEvent::UserQueueUpserted {
                    item: Box::new(candidate.clone()),
                },
            )?;
            let waiting = j.waiting_user_queue_count();
            drop(j);
            self.control.emit(EngineEvent::Committed { envelope });
            waiting
        };
        self.control.emit(EngineEvent::UserQueueChanged {
            item: Box::new(candidate.clone()),
            waiting_count: waiting,
        });
        self.control.changed.notify_waiters();
        Ok(candidate)
    }

    /// Update the share mode of a queued item (can always downgrade to status-only).
    /// Marks the item opened and increments `revision` atomically under `terminals.work` +
    /// `journal` so neither in-flight nor subsequent agent `modify` calls can revert the
    /// downgrade and no concurrent `user_queue_open` can spawn a PTY with stale `Output`.
    pub fn user_queue_set_share(
        &self,
        id: &str,
        share: ShareMode,
    ) -> Result<UserQueueItem, EngineError> {
        self.control.check_owner()?;
        let (live_downgraded, persist_result) = {
            let _work = self.control.terminals.work.lock().unwrap();
            let live_downgraded = if let Some(terminal) = self.control.user_terminal(id) {
                terminal.downgrade_share(share)?;
                true
            } else {
                false
            };
            let persist_result =
                (|| -> Result<Option<(EventEnvelope, UserQueueItem, usize)>, EngineError> {
                    let mut j = self.control.journal.lock().unwrap();
                    let mut item = j
                        .user_queue_item(id)
                        .ok_or_else(|| EngineError::bad("queued item not found"))?;
                    if item.status.is_final() {
                        return Err(EngineError::bad("queued item is already finished"));
                    }
                    if share == ShareMode::Output && item.share == ShareMode::Status {
                        return Err(EngineError::bad("sharing can only become more private"));
                    }
                    if item.share == share && item.opened {
                        return Ok(None);
                    }
                    item.share = share;
                    item.opened = true;
                    if item.status == UserActionStatus::Queued {
                        item.status = UserActionStatus::Opened;
                    }
                    item.revision += 1;
                    item.updated_at = sessions::now();
                    let agent = if j.agents.contains_key(&item.agent_id) {
                        item.agent_id.clone()
                    } else {
                        "root".into()
                    };
                    let envelope = j.append(
                        &agent,
                        HistoryEvent::UserQueueUpserted {
                            item: Box::new(item.clone()),
                        },
                    )?;
                    let waiting = j.waiting_user_queue_count();
                    Ok(Some((envelope, item, waiting)))
                })();
            (live_downgraded, persist_result)
        };
        if live_downgraded {
            self.control.terminal_changed(id, |info| {
                info.share = share;
                if share == ShareMode::Status {
                    info.shared_selection_bytes = 0;
                }
            });
        }
        let Some((envelope, item, waiting)) = persist_result? else {
            let j = self.control.journal.lock().unwrap();
            return j
                .user_queue_item(id)
                .ok_or_else(|| EngineError::bad("queued item not found"));
        };
        self.control.emit(EngineEvent::Committed { envelope });
        self.control.emit(EngineEvent::UserQueueChanged {
            item: Box::new(item.clone()),
            waiting_count: waiting,
        });
        self.control.changed.notify_waiters();
        Ok(item)
    }
}
