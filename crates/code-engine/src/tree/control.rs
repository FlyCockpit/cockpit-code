//! Agent-tree operations on `Control`: stopping, messaging, questions and owned work.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NormalizedTurnStatus {
    Done,
    Cancelled,
    Failed,
}

pub(super) fn normalize_external_stop_reason(raw: &str) -> NormalizedTurnStatus {
    match raw.trim().to_ascii_lowercase().as_str() {
        "cancelled" | "canceled" | "interrupted" => NormalizedTurnStatus::Cancelled,
        "failed" | "error" | "aborted" => NormalizedTurnStatus::Failed,
        _ => NormalizedTurnStatus::Done,
    }
}

/// Maximum bounded denial-recovery follow-up prompts sent on the same live
/// harness session when the harness aborts a turn immediately after a tool
/// permission/scope denial (e.g., Copilot CLI returning `stopReason: "cancelled"`).
pub(super) const MAX_DENIAL_RECOVERY_ATTEMPTS: usize = 2;

fn should_attempt_denial_recovery(
    outcome: &crate::harness_api::ExternalHarnessTurnResult,
    cancelled: bool,
    attempts_used: usize,
) -> bool {
    if cancelled || attempts_used >= MAX_DENIAL_RECOVERY_ATTEMPTS || outcome.denials.is_empty() {
        return false;
    }
    match normalize_external_stop_reason(&outcome.stop_reason) {
        NormalizedTurnStatus::Cancelled => true,
        NormalizedTurnStatus::Done => outcome.text.trim().is_empty(),
        NormalizedTurnStatus::Failed => false,
    }
}

/// True when a completed turn (after any bounded recovery attempts) still ended
/// as a post-denial abort — either `stopReason: "cancelled"` or an empty
/// `end_turn` — without cockpit-code cancelling the turn.
fn is_exhausted_denial_abort(
    outcome: &crate::harness_api::ExternalHarnessTurnResult,
    cancelled: bool,
) -> bool {
    if cancelled || outcome.denials.is_empty() {
        return false;
    }
    match normalize_external_stop_reason(&outcome.stop_reason) {
        NormalizedTurnStatus::Cancelled => true,
        NormalizedTurnStatus::Done => outcome.text.trim().is_empty(),
        NormalizedTurnStatus::Failed => false,
    }
}

fn format_denial_recovery_prompt(denials: &[crate::harness_api::ExternalHarnessDenial]) -> String {
    let mut lines = Vec::with_capacity(denials.len());
    for d in denials {
        let reason = d.reason.trim();
        if reason.is_empty() {
            lines.push(format!("- [{}] {}", d.kind, d.title));
        } else {
            lines.push(format!("- [{}] {}: {}", d.kind, d.title, reason));
        }
    }
    format!(
        "One or more tool actions in your previous turn were denied by cockpit-code's permission or write-scope policy (the turn was NOT cancelled by the user):\n{}\n\nDo NOT retry those denied actions. Continue your task using only allowed read/tool operations, or respond clearly summarizing what you completed and what was blocked by policy.",
        lines.join("\n")
    )
}

pub(super) fn fallback_denial_report(
    denials: &[crate::harness_api::ExternalHarnessDenial],
    partial_text: &str,
) -> String {
    let mut lines = Vec::with_capacity(denials.len());
    for d in denials {
        let reason = d.reason.trim();
        if reason.is_empty() {
            lines.push(format!("- [{}] {}", d.kind, d.title));
        } else {
            lines.push(format!("- [{}] {}: {}", d.kind, d.title, reason));
        }
    }
    let summary = format!(
        "External harness stopped after permission/scope denial(s):\n{}",
        lines.join("\n")
    );
    let trimmed = partial_text.trim();
    if trimmed.is_empty() {
        summary
    } else {
        format!("{trimmed}\n\n{summary}")
    }
}

/// Shared bounded denial-recovery accumulator used by both root (`harness_root`)
/// and child (`control`) external harness turn loops so both preserve full
/// interrupt, steering, cancellation, and audit reconciliation invariants.
pub(super) struct DenialRecoveryState {
    prompt: String,
    attempts: usize,
    accumulated_text: String,
    accumulated_denials: Vec<crate::harness_api::ExternalHarnessDenial>,
    exhausted_denial_abort: bool,
}

impl DenialRecoveryState {
    pub(super) fn new(initial_prompt: String) -> Self {
        Self {
            prompt: initial_prompt,
            attempts: 0,
            accumulated_text: String::new(),
            accumulated_denials: Vec::new(),
            exhausted_denial_abort: false,
        }
    }

    pub(super) fn prompt(&self) -> &str {
        &self.prompt
    }

    /// True if the final attempt ended as an unrecovered post-denial abort
    /// (either `stopReason: "cancelled"` or an empty final attempt after
    /// denials), preserved independently of any earlier partial display text.
    pub(super) fn exhausted_denial_abort(&self) -> bool {
        self.exhausted_denial_abort
    }

    /// Inspect `outcome` from the current prompt step. Returns `true` when a
    /// bounded recovery follow-up should run on the same live harness session
    /// (updating `self.prompt()`), or `false` after merging all accumulated
    /// text and denials into `outcome`.
    pub(super) fn advance_or_finish(
        &mut self,
        outcome: &mut crate::harness_api::ExternalHarnessTurnResult,
        allow_retry: bool,
    ) -> bool {
        if allow_retry && should_attempt_denial_recovery(outcome, false, self.attempts) {
            self.attempts += 1;
            self.prompt = format_denial_recovery_prompt(&outcome.denials);
            self.accumulated_denials
                .extend(std::mem::take(&mut outcome.denials));
            let trimmed = outcome.text.trim();
            if !trimmed.is_empty() {
                if !self.accumulated_text.is_empty() {
                    self.accumulated_text.push_str("\n\n");
                }
                self.accumulated_text.push_str(trimmed);
            }
            return true;
        }
        if !self.accumulated_denials.is_empty() {
            let mut merged = std::mem::take(&mut self.accumulated_denials);
            merged.extend(std::mem::take(&mut outcome.denials));
            outcome.denials = merged;
        }
        // Classify the FINAL attempt BEFORE prepending earlier partial text so
        // pre-denial text from attempt 0 can never mask an exhausted empty
        // `end_turn` or `cancelled` final attempt.
        self.exhausted_denial_abort = is_exhausted_denial_abort(outcome, false);
        if !self.accumulated_text.is_empty() {
            let prefix = std::mem::take(&mut self.accumulated_text);
            let tail = outcome.text.trim();
            if tail.is_empty() {
                outcome.text = prefix;
            } else {
                outcome.text = format!("{prefix}\n\n{tail}");
            }
        }
        false
    }
}

impl Control {
    pub(crate) async fn stop_subtree(
        self: &Arc<Self>,
        caller: &str,
        target: &str,
        reason: &str,
    ) -> Result<Value, EngineError> {
        if reason.trim().is_empty() {
            return Err(EngineError::bad("stop reason must not be empty"));
        }
        let (target, parent, ids, runs, stopped_harnesses, killed_envelopes) = {
            let mut j = self.journal.lock().unwrap();
            let target = j.resolve_agent_id(target)?;
            if !crate::agents::descendant(&j, caller, &target) {
                return Err(EngineError::bad(
                    "agents stop is limited to your descendants",
                ));
            }
            let has_live_harness = self.external_harnesses.get(&target).is_some();
            if !has_live_harness
                && !matches!(
                    j.agents[&target].status.as_str(),
                    "running" | "waiting" | "compacting" | "roadblocked"
                )
                && !j.agents[&target].status.starts_with("queued")
            {
                return Err(EngineError::bad(
                    "target is already terminal; inspect it with agents show",
                ));
            }
            let parent = j.agents[&target].parent_id.clone().unwrap();
            let ids = j
                .agents
                .keys()
                .filter(|id| *id == &target || crate::agents::descendant(&j, &target, id))
                .cloned()
                .collect::<Vec<_>>();
            let runs = {
                let runtime = self.runtime.agents.lock().unwrap();
                ids.iter()
                    .filter(|id| {
                        !matches!(j.agents[*id].status.as_str(), "done" | "failed" | "killed")
                    })
                    .filter_map(|id| runtime.get(id).cloned())
                    .collect::<Vec<_>>()
            };
            // Atomically close and take external harness entries while holding
            // `journal` so idle/finishing harnesses cannot admit new turns concurrently.
            let mut stopped_harnesses = Vec::new();
            let mut killed_envelopes = Vec::new();
            for id in &ids {
                if let Some(handle) = self.external_harnesses.take(id) {
                    if let Some(mut agent) = j.agents.get(id).cloned()
                        && matches!(agent.status.as_str(), "done" | "failed")
                    {
                        agent.status = "killed".into();
                        let _ = j.update_agent(agent.clone());
                        if let Ok(env) = j.append(id, HistoryEvent::AgentState { agent }) {
                            killed_envelopes.push((id.clone(), env));
                        }
                    }
                    stopped_harnesses.push(handle);
                }
            }
            // Serialize stop intent with admission and the runner's terminal write.
            // Revoke barriers only after releasing journal/runtime locks.
            for run in &runs {
                run.cancel.cancel();
            }
            (
                target,
                parent,
                ids,
                runs,
                stopped_harnesses,
                killed_envelopes,
            )
        };
        for (killed_id, env) in killed_envelopes {
            self.emit(EngineEvent::Committed { envelope: env });
            self.emit(EngineEvent::AgentStatus {
                agent_id: killed_id.clone(),
                status: "killed".into(),
                question_id: None,
                breadcrumb: self.breadcrumb(&killed_id),
            });
        }
        for run in &runs {
            run.barrier.revoke();
        }
        for run in runs {
            run.join().await?;
        }
        // Shut down all taken external harness child processes and revoke their
        // relay tokens across the entire cancelled subtree.
        for handle in stopped_harnesses {
            handle.shutdown().await;
        }
        for id in &ids {
            self.fallback_pending_user_queue_deliveries(id);
        }
        let report = format!(
            "Stopped by {caller}: {reason}\nPartial progress:\n{}",
            crate::progress::facts(self, &target)
        );
        for id in &ids {
            self.end_agent_heartbeats(id, HeartbeatStatus::Stopped, "agent stopped");
        }
        self.commit(
            caller,
            HistoryEvent::AgentStopped {
                target: target.clone(),
                reason: reason.into(),
                report: report.clone(),
            },
        )?;
        self.message(&target, &parent, report.clone())?;
        Ok(
            json!({"id":crate::ids::short(&target),"agentId":target,"state":"stopped","reason":reason,"stopped":ids,"partialProgress":report}),
        )
    }
    pub(crate) fn breadcrumb(&self, id: &str) -> String {
        session_tools::breadcrumb(&self.journal.lock().unwrap().agents, id)
    }

    /// Re-validate exclusive mode, harness enablement, and canonical session
    /// model/provider toggles for an existing external harness child.
    fn check_external_child_admission(
        &self,
        agent_id: &str,
        entry: &crate::harness_api::ExternalHarnessEntry,
    ) -> Result<(), EngineError> {
        let j = self.journal.lock().unwrap();
        if j.settings.exclusive.is_some() {
            return Err(EngineError::bad(
                "external harnesses cannot run follow-up turns in exclusive mode",
            ));
        }
        let harness_name = entry.handle().harness_name().to_owned();
        if !self.is_harness_enabled_with_journal(&j, &harness_name) {
            return Err(EngineError::bad(format!(
                "external harness '{harness_name}' is disabled for this session"
            )));
        }
        let child_model = entry.handle().model_name().map(str::to_owned).or_else(|| {
            j.agents.get(agent_id).and_then(|a| {
                a.model
                    .as_deref()
                    .and_then(|m| code_config::parse_harness_model_id(m).map(|(_, model)| model))
            })
        });
        self.check_harness_subagent_toggles_with_journal(
            &j,
            &harness_name,
            child_model.as_deref(),
            false,
        )
    }

    /// Steer, queue for next turn, or interrupt a live external harness child node.
    /// Returns `Ok(true)` if `agent_id` is a live external harness (handled),
    /// or `Ok(false)` if it is a native cockpit-code agent.
    pub(crate) fn steer_external_harness(
        self: &Arc<Self>,
        from: &str,
        agent_id: &str,
        text: String,
        class: code_config::QueueClass,
        source_queue_item_id: Option<String>,
    ) -> Result<bool, EngineError> {
        // `"root"` is driven by the root session turn loop and mailbox, never by
        // child external-harness steering/resume.
        if agent_id == "root" {
            return Ok(false);
        }
        let Some(entry) = self.external_harnesses.get_entry(agent_id) else {
            return Ok(false);
        };
        let harness_name = entry.handle().harness_name().to_owned();
        if entry.is_closed() || entry.is_draining() {
            return Err(EngineError::bad(format!(
                "external harness '{harness_name}' is disabled or draining and cannot accept new messages"
            )));
        }
        self.check_external_child_admission(agent_id, &entry)?;
        if let Some(ref item_id) = source_queue_item_id {
            let mut pending = self.terminals.pending_resume_deliveries.lock().unwrap();
            let list = pending.entry(agent_id.to_owned()).or_default();
            if !list.iter().any(|id| id == item_id) {
                list.push(item_id.clone());
            }
        }
        // Always commit child messages as `HistoryEvent::Message` (including `from == "user"`)
        // so `SessionGate::review_context` preserves user provenance instead of treating
        // non-root `HistoryEvent::User` as untrusted parent input.
        self.commit(
            agent_id,
            HistoryEvent::Message {
                from: from.to_owned(),
                to: agent_id.to_owned(),
                text: text.clone(),
            },
        )?;
        self.emit(EngineEvent::AgentMessage {
            from: from.to_owned(),
            to: agent_id.to_owned(),
            text: text.clone(),
            breadcrumb: self.breadcrumb(agent_id),
        });
        let wire_text = if from == "user" {
            text
        } else {
            format!("[message from {from}]\n{text}")
        };
        let msg = crate::harness_api::QueuedHarnessMessage {
            text: wire_text,
            source_queue_item_id,
            heartbeat_meta: None,
        };

        if class == code_config::QueueClass::Interrupt {
            match entry.enqueue_interrupt_if_active(msg) {
                crate::harness_api::InterruptAdmission::Queued => return Ok(true),
                crate::harness_api::InterruptAdmission::Idle(idle_msg) => {
                    self.resume_idle_external_harness(agent_id, entry, vec![idle_msg])?;
                    return Ok(true);
                }
                crate::harness_api::InterruptAdmission::Closed(closed_msg) => {
                    if closed_msg.source_queue_item_id.is_some() {
                        self.fallback_pending_user_queue_deliveries(agent_id);
                    }
                    return Err(EngineError::bad(format!(
                        "external harness child {agent_id} is no longer active"
                    )));
                }
            }
        }

        // User-queue deliveries, `NextTurn` messages, and deferred `Steer` for
        // harnesses without live mid-turn steering (anything other than confirmed
        // live-steer harnesses or concurrent-prompt ACP sessions) always route
        // through the engine's guarded outer turn loop so toggles are re-validated
        // before each turn and user-queue acks happen only after actual execution.
        let use_confirmed_live_steer =
            entry.handle().supports_confirmed_live_steer() && !entry.is_live_steer_disabled();
        let use_concurrent_prompt_steer =
            !use_confirmed_live_steer && entry.handle().supports_concurrent_prompt_steer();
        let can_live_steer_child = use_confirmed_live_steer || use_concurrent_prompt_steer;
        if class == code_config::QueueClass::NextTurn
            || msg.source_queue_item_id.is_some()
            || !can_live_steer_child
        {
            match entry.enqueue_next_turn_if_active(msg) {
                Ok(()) => return Ok(true),
                Err(idle_msg) => {
                    self.resume_idle_external_harness(agent_id, entry, vec![idle_msg])?;
                    return Ok(true);
                }
            }
        }

        // Interactive `QueueClass::Steer` for live-steering children: try mid-turn
        // steer if active, otherwise admit a tracked idle continuation.
        if entry.is_active() {
            let control_bg = Arc::clone(self);
            let target = agent_id.to_owned();
            let entry_bg = Arc::clone(&entry);
            let handle = entry.handle();
            tokio::spawn(async move {
                if entry_bg.is_closed() || entry_bg.is_draining() {
                    return;
                }
                if let Err(err) = control_bg.check_external_child_admission(&target, &entry_bg) {
                    control_bg.emit_for(&target, EngineEvent::Error { error: err });
                    return;
                }
                if use_confirmed_live_steer {
                    // Use `steer_live` (never `handle.steer`), so failed live steers
                    // never queue internally inside `AcpSession::queued_steers` and
                    // instead fall back through the engine-owned guarded turn queue.
                    let steer_id = Uuid::new_v4().to_string();
                    match handle.steer_live(&msg.text, &steer_id).await {
                        crate::harness_api::LiveSteerOutcome::Accepted => {}
                        crate::harness_api::LiveSteerOutcome::DefiniteRefusal {
                            latch_session_off,
                            ..
                        } => {
                            if latch_session_off {
                                entry_bg.latch_live_steer_disabled();
                            }
                            if entry_bg.is_closed() || entry_bg.is_draining() {
                                return;
                            }
                            match entry_bg.enqueue_next_turn_if_active(msg) {
                                Ok(()) => {}
                                Err(idle_msg) => {
                                    if let Err(err) = control_bg.resume_idle_external_harness(
                                        &target,
                                        Arc::clone(&entry_bg),
                                        vec![idle_msg],
                                    ) {
                                        control_bg
                                            .emit_for(&target, EngineEvent::Error { error: err });
                                    }
                                }
                            }
                        }
                        crate::harness_api::LiveSteerOutcome::TurnStarting => {
                            if entry_bg.is_closed() || entry_bg.is_draining() {
                                return;
                            }
                            match entry_bg.enqueue_next_turn_if_active(msg) {
                                Ok(()) => {}
                                Err(idle_msg) => {
                                    if let Err(err) = control_bg.resume_idle_external_harness(
                                        &target,
                                        Arc::clone(&entry_bg),
                                        vec![idle_msg],
                                    ) {
                                        control_bg
                                            .emit_for(&target, EngineEvent::Error { error: err });
                                    }
                                }
                            }
                        }
                        crate::harness_api::LiveSteerOutcome::Indeterminate { reason } => {
                            control_bg.emit_for(
                                &target,
                                EngineEvent::Error {
                                    error: EngineError::bad(reason),
                                },
                            );
                        }
                    }
                    return;
                }
                // `agy` uses `SteerMode::AcpConcurrentPrompt`, which injects a
                // concurrent prompt directly rather than queuing internally.
                match handle.steer(&msg.text).await {
                    Ok(crate::harness_api::ExternalHarnessSteerResult::InjectedMidTurn)
                    | Ok(crate::harness_api::ExternalHarnessSteerResult::QueuedForEndOfTurn) => {}
                    Ok(crate::harness_api::ExternalHarnessSteerResult::Idle) => {
                        if let Err(err) = control_bg.resume_idle_external_harness(
                            &target,
                            Arc::clone(&entry_bg),
                            vec![msg],
                        ) {
                            control_bg.emit_for(&target, EngineEvent::Error { error: err });
                        }
                    }
                    Err(err) => {
                        control_bg.emit_for(
                            &target,
                            EngineEvent::Error {
                                error: EngineError::bad(err),
                            },
                        );
                    }
                }
            });
            return Ok(true);
        }

        self.resume_idle_external_harness(agent_id, entry, vec![msg])?;
        Ok(true)
    }

    pub(crate) fn check_external_idle_capacity(
        &self,
        j: &Journal,
        parent: &str,
    ) -> Result<(), EngineError> {
        if j.finalizing
            .iter()
            .any(|ancestor| ancestor == parent || crate::agents::descendant(j, ancestor, parent))
        {
            return Err(EngineError::bad(
                "this subtree is finalizing; new launches and continuations are disabled",
            ));
        }
        if crate::subtree::remaining(j, parent) == Some(0) {
            return Err(EngineError::bad(
                "maxDescendants exhausted for this subtree; wait does not replenish the launch budget",
            ));
        }
        let mut live_children = 0usize;
        let mut live_total = 0usize;
        for agent in j.agents.values().filter(|a| {
            matches!(
                a.status.as_str(),
                "running" | "waiting" | "compacting" | "roadblocked"
            ) || a.status.starts_with("queued")
        }) {
            live_total += 1;
            if agent.parent_id.as_deref() == Some(parent) {
                live_children += 1;
            }
        }
        let cfg = self.config.lock().unwrap();
        let caps = &cfg.config().subagents;
        if live_children >= caps.max_concurrent_children {
            return Err(EngineError::unavailable(
                "maxConcurrentChildren reached; wait for an existing child",
            ));
        }
        if caps.max_total_agents.is_some_and(|n| live_total >= n) {
            return Err(EngineError::unavailable("maxTotalAgents reached"));
        }
        Ok(())
    }

    /// Deliver a generation-checked heartbeat check-in to a live external harness
    /// child without polluting the native `j.mailbox` (which external children
    /// never drain). Stale heartbeats whose ID ended or whose goal generation
    /// changed are dropped silently before committing or starting a turn.
    pub(crate) fn deliver_external_harness_heartbeat(
        self: &Arc<Self>,
        agent_id: &str,
        text: String,
        heartbeat_id: String,
        goal_gen: u64,
    ) -> Result<bool, EngineError> {
        if agent_id == "root" {
            return Ok(false);
        }
        let Some(entry) = self.external_harnesses.get_entry(agent_id) else {
            return Ok(false);
        };
        let harness_name = entry.handle().harness_name().to_owned();
        {
            let j = self.journal.lock().unwrap();
            let hb_valid = !j.has_pending_heartbeat_end(&heartbeat_id)
                && j.heartbeat(&heartbeat_id).is_some_and(|h| {
                    !matches!(
                        h.status,
                        crate::schema::HeartbeatStatus::Stopped
                            | crate::schema::HeartbeatStatus::Cancelled
                            | crate::schema::HeartbeatStatus::Ended
                    )
                });
            if j.settings.exclusive.is_some() || !hb_valid || j.goal_generation() != goal_gen {
                return Ok(true);
            }
            if entry.is_closed()
                || entry.is_draining()
                || !self.is_harness_enabled_with_journal(&j, &harness_name)
            {
                return Err(EngineError::bad(format!(
                    "external harness '{harness_name}' is disabled or draining and cannot accept heartbeats"
                )));
            }
        }
        let msg = crate::harness_api::QueuedHarnessMessage {
            text,
            source_queue_item_id: None,
            heartbeat_meta: Some((heartbeat_id, goal_gen)),
        };
        match entry.enqueue_next_turn_if_active(msg) {
            Ok(()) => Ok(true),
            Err(idle_msg) => {
                self.resume_idle_external_harness(agent_id, entry, vec![idle_msg])?;
                Ok(true)
            }
        }
    }

    /// Admit an idle follow-up turn for a live external harness child through the
    /// tracked continuation & runtime machinery (exclusive check, finalizing check,
    /// capacity check, durable `AgentStarted` launch accounting, fresh `AgentRun`,
    /// and atomic single-lock `try_begin_or_enqueue_batch`).
    pub(crate) fn resume_idle_external_harness(
        self: &Arc<Self>,
        agent_id: &str,
        entry: Arc<crate::harness_api::ExternalHarnessEntry>,
        batch: Vec<crate::harness_api::QueuedHarnessMessage>,
    ) -> Result<(), EngineError> {
        if batch.is_empty() {
            return Ok(());
        }
        let mut has_queue_items = batch.iter().any(|m| m.source_queue_item_id.is_some());

        let admission: Result<Option<(EventEnvelope, AgentRecord, AgentExecution)>, EngineError> =
            (|| {
                // Uniform child-admission protocol inside the `admission` block so
                // `has_queue_items` fallback runs cleanly if admission fails closed,
                // while preserving `queue -> journal` lock order.
                let children_epoch_cancel = self.admit_child_epoch(None)?;
                let mut j = self.journal.lock().unwrap();
                if children_epoch_cancel.is_cancelled() {
                    return Err(EngineError::cancelled());
                }
                if j.settings.exclusive.is_some() {
                    return Err(EngineError::bad(
                        "external harnesses cannot run follow-up turns in exclusive mode",
                    ));
                }
                let mut agent = j
                    .agents
                    .get(agent_id)
                    .cloned()
                    .ok_or_else(|| EngineError::bad("child not found"))?;
                if j.finalizing.contains(agent_id) {
                    return Err(EngineError::bad(
                        "this child is finalizing; continuations are disabled",
                    ));
                }
                let harness_name = entry.handle().harness_name().to_owned();
                if !self.is_harness_enabled_with_journal(&j, &harness_name) {
                    return Err(EngineError::bad(format!(
                        "external harness '{harness_name}' is disabled for this session"
                    )));
                }
                let child_model = entry.handle().model_name().map(str::to_owned).or_else(|| {
                    agent.model.as_deref().and_then(|m| {
                        code_config::parse_harness_model_id(m).map(|(_, model)| model)
                    })
                });
                self.check_harness_subagent_toggles_with_journal(
                    &j,
                    &harness_name,
                    child_model.as_deref(),
                    false,
                )?;
                let parent_id = agent.parent_id.clone().unwrap_or_else(|| "root".to_owned());

                let deactivate_track = |has_q: &mut bool| {
                    let drained = entry.force_deactivate();
                    if drained.iter().any(|m| m.source_queue_item_id.is_some()) {
                        *has_q = true;
                    }
                };

                // Check if already active: hand batch atomically to active runner without
                // failing on `status == "running"`.
                let first = if entry.is_active() {
                    match entry.try_begin_or_enqueue_batch(batch) {
                        crate::harness_api::BatchAdmission::EnqueuedToActive => return Ok(None),
                        crate::harness_api::BatchAdmission::Closed => {
                            return Err(EngineError::bad(format!(
                                "external harness child {agent_id} is no longer active"
                            )));
                        }
                        crate::harness_api::BatchAdmission::Claimed(first) => {
                            if !matches!(agent.status.as_str(), "done" | "failed")
                                || !self.runtime.result_published(agent_id)
                            {
                                deactivate_track(&mut has_queue_items);
                                return Err(EngineError::unavailable(
                                    "child is not ready for a new turn; retry at the next boundary",
                                ));
                            }
                            if let Err(err) = self.check_external_idle_capacity(&j, &parent_id) {
                                deactivate_track(&mut has_queue_items);
                                return Err(err);
                            }
                            first
                        }
                    }
                } else {
                    // Harness appears idle: check ALL fallible preconditions BEFORE claiming `entry.state`.
                    if !matches!(agent.status.as_str(), "done" | "failed")
                        || !self.runtime.result_published(agent_id)
                    {
                        return Err(EngineError::unavailable(
                            "child is not ready for a new turn; retry at the next boundary",
                        ));
                    }
                    self.check_external_idle_capacity(&j, &parent_id)?;
                    if !j.executions.contains_key(agent_id) {
                        return Err(EngineError::bad("child execution metadata unavailable"));
                    }
                    match entry.try_begin_or_enqueue_batch(batch) {
                        crate::harness_api::BatchAdmission::EnqueuedToActive => return Ok(None),
                        crate::harness_api::BatchAdmission::Closed => {
                            return Err(EngineError::bad(format!(
                                "external harness child {agent_id} is no longer active"
                            )));
                        }
                        crate::harness_api::BatchAdmission::Claimed(first) => first,
                    }
                };

                let mut execution = match j.executions.get(agent_id).cloned() {
                    Some(e) => e,
                    None => {
                        deactivate_track(&mut has_queue_items);
                        return Err(EngineError::bad("child execution metadata unavailable"));
                    }
                };
                execution.launch_id = Uuid::new_v4().to_string();
                execution.spawning_context = j.contexts.get(&parent_id).copied();
                execution.task = first.text.clone();
                execution.background = true;
                let prev_agent = agent.clone();
                agent.status = "running".into();
                if let Err(err) = j.update_agent(agent.clone()) {
                    deactivate_track(&mut has_queue_items);
                    return Err(err);
                }
                let env = match j.append(
                    agent_id,
                    HistoryEvent::AgentStarted {
                        agent: agent.clone(),
                        execution: execution.clone(),
                        task_call_id: None,
                    },
                ) {
                    Ok(env) => env,
                    Err(err) => {
                        let _ = j.update_agent(prev_agent);
                        deactivate_track(&mut has_queue_items);
                        return Err(err);
                    }
                };
                let run = AgentRun::new(parent_id.clone(), &children_epoch_cancel.child_token());
                let finished = CancellationToken::new();
                let task_handle = tokio::spawn(Arc::clone(self).run_external_turn_task(
                    agent_id.to_owned(),
                    parent_id,
                    Arc::clone(&run),
                    Arc::clone(&entry),
                    first,
                    None,
                    finished,
                ));
                *run.task.try_lock().unwrap() = Some(task_handle);
                self.runtime
                    .agents
                    .lock()
                    .unwrap()
                    .insert(agent_id.to_owned(), run);
                Ok(Some((env, agent, execution)))
            })();

        match admission {
            Ok(Some((env, agent, execution))) => {
                self.emit(EngineEvent::Committed { envelope: env });
                self.emit(EngineEvent::AgentStarted {
                    agent,
                    execution,
                    breadcrumb: self.breadcrumb(agent_id),
                    task_call_id: None,
                });
                self.emit(EngineEvent::AgentStatus {
                    agent_id: agent_id.to_owned(),
                    status: "running".into(),
                    question_id: None,
                    breadcrumb: self.breadcrumb(agent_id),
                });
                self.changed.notify_waiters();
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(err) => {
                if has_queue_items {
                    self.fallback_pending_user_queue_deliveries(agent_id);
                }
                Err(err)
            }
        }
    }

    pub(crate) fn reconcile_external_not_gated(
        &self,
        id: &str,
        entry: &crate::harness_api::ExternalHarnessEntry,
        items: &[(String, String, String)],
    ) {
        let harness = Some(entry.handle().harness_name().to_owned());
        for (tc_id, title, action_kind) in items {
            if entry.mark_not_gated_recorded(tc_id) {
                let _ = self.commit(
                    id,
                    HistoryEvent::HarnessNotGated {
                        tool_call_id: tc_id.clone(),
                        title: title.clone(),
                        action_kind: action_kind.clone(),
                        harness: harness.clone(),
                    },
                );
                self.emit_for(
                    id,
                    EngineEvent::HarnessNotGated {
                        tool_call_id: tc_id.clone(),
                        title: title.clone(),
                        action_kind: action_kind.clone(),
                        harness: harness.clone(),
                    },
                );
            }
        }
    }

    fn commit_external_turn_outcome(
        &self,
        id: &str,
        entry: &crate::harness_api::ExternalHarnessEntry,
        outcome: &crate::harness_api::ExternalHarnessTurnResult,
    ) -> String {
        self.reconcile_external_not_gated(id, entry, &outcome.not_gated);
        const MAX_TEXT: usize = 256 * 1024;
        let text = if outcome.text.len() > MAX_TEXT {
            let mut end = MAX_TEXT;
            while end > 0 && !outcome.text.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}… [truncated]", &outcome.text[..end])
        } else {
            outcome.text.clone()
        };
        let _ = self.commit(
            id,
            HistoryEvent::Assistant {
                text: text.clone(),
                reasoning: vec![],
                tool_calls: vec![],
                replay: None,
                status: crate::schema::CompletionStatus::EndTurn,
                native_reason: outcome.stop_reason.clone(),
            },
        );
        text
    }

    /// Single owning runner for an external harness `AgentRun`: executes the
    /// initial prompt plus any `Interrupt` replacements and `NextTurn` messages,
    /// durably commits each completed turn, finalizes the run once, and hands any
    /// messages that arrived during finalization to a fresh continuation run.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_external_turn_task(
        self: Arc<Self>,
        id: String,
        parent_id: String,
        run: Arc<AgentRun>,
        entry: Arc<crate::harness_api::ExternalHarnessEntry>,
        initial: crate::harness_api::QueuedHarnessMessage,
        job_id: Option<String>,
        finished: CancellationToken,
    ) {
        struct EntryDeactivateGuard<F: FnOnce()> {
            entry: Arc<crate::harness_api::ExternalHarnessEntry>,
            on_unwind: Option<F>,
        }
        impl<F: FnOnce()> Drop for EntryDeactivateGuard<F> {
            fn drop(&mut self) {
                if let Some(on_unwind) = self.on_unwind.take() {
                    let _ = self.entry.force_deactivate();
                    on_unwind();
                }
            }
        }
        let unwind_control = Arc::clone(&self);
        let unwind_id = id.clone();
        let mut entry_guard = EntryDeactivateGuard {
            entry: Arc::clone(&entry),
            on_unwind: Some(move || {
                unwind_control
                    .harness_turn_barriers
                    .revoke_and_clear(&unwind_id);
                unwind_control.fallback_pending_user_queue_deliveries(&unwind_id);
            }),
        };

        let mut current = initial;
        let mut last_completed: Option<(
            crate::harness_api::ExternalHarnessTurnResult,
            String,
            bool,
            usize,
        )> = None;
        let mut toggle_refused = false;
        let final_res: Result<
            Option<(
                crate::harness_api::ExternalHarnessTurnResult,
                String,
                bool,
                usize,
            )>,
            String,
        > = loop {
            // Re-validate harness enablement and canonical model/provider toggles
            // before every turn (initial and queued follow-up / heartbeat) so toggles
            // flipped while a previous turn was running cannot be bypassed.
            if let Err(err) = self.check_external_child_admission(&id, &entry) {
                if last_completed.is_some() {
                    toggle_refused = true;
                    self.emit_for(&id, EngineEvent::Error { error: err });
                    break Ok(last_completed);
                }
                break Err(err.message);
            }
            let prompt_text = if let Some((ref hb_id, expected_gen)) = current.heartbeat_meta {
                let live_check = {
                    let mut j = self.journal.lock().unwrap();
                    let hb_valid = !j.has_pending_heartbeat_end(hb_id)
                        && j.heartbeat(hb_id).is_some_and(|h| {
                            !matches!(
                                h.status,
                                crate::schema::HeartbeatStatus::Stopped
                                    | crate::schema::HeartbeatStatus::Cancelled
                                    | crate::schema::HeartbeatStatus::Ended
                            )
                        });
                    let still_live = !self.health_cancel.is_cancelled()
                        && j.settings.exclusive.is_none()
                        && hb_valid
                        && j.goal_generation() == expected_gen;
                    if still_live {
                        let env = j.append(
                            &id,
                            HistoryEvent::Message {
                                from: "jobs".into(),
                                to: id.clone(),
                                text: current.text.clone(),
                            },
                        );
                        // External children do not drain the native mailbox; clear it
                        // immediately so recurring heartbeats never coalesce forever.
                        if let Some(mb) = j.mailbox.get_mut(&id) {
                            mb.clear();
                        }
                        Some(env)
                    } else {
                        None
                    }
                };
                match live_check {
                    Some(Ok(env)) => {
                        self.emit(EngineEvent::Committed { envelope: env });
                        self.emit(EngineEvent::AgentMessage {
                            from: "jobs".into(),
                            to: id.clone(),
                            text: current.text.clone(),
                            breadcrumb: self.breadcrumb(&id),
                        });
                        format!("[message from jobs]\n{}", current.text)
                    }
                    Some(Err(err)) => break Err(err.message),
                    None => {
                        if let Some((next_msg, _)) = entry.take_next_while_running() {
                            current = next_msg;
                            continue;
                        }
                        break Ok(last_completed);
                    }
                }
            } else {
                current.text.clone()
            };

            let (turn_res, turn_exhausted_denial, turn_not_gated_count) = {
                let mut recovery = DenialRecoveryState::new(prompt_text);
                let mut seen_not_gated_ids: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                loop {
                    let turn_cancel = run.cancel.child_token();
                    let turn_epoch = self.heartbeat_epoch();
                    let turn_barrier = Arc::new(crate::tools::CommitBarrier::linked(Arc::clone(
                        &run.barrier,
                    )));
                    self.harness_turn_barriers
                        .set(&id, Some(Arc::clone(&turn_barrier)));
                    entry.set_active_turn_context(Some(turn_cancel.clone()), Some(turn_epoch));
                    let step_res = entry.handle().prompt(recovery.prompt(), &turn_cancel).await;
                    turn_barrier.revoke();
                    self.harness_turn_barriers.revoke_and_clear(&id);
                    entry.set_active_turn_context(None, None);

                    match step_res {
                        Ok(mut outcome) => {
                            let allow_retry = !run.cancel.is_cancelled()
                                && !entry.has_pending_interrupt()
                                && !entry.is_draining();
                            if recovery.advance_or_finish(&mut outcome, allow_retry) {
                                let mut retry_ng = std::mem::take(&mut outcome.not_gated);
                                retry_ng.extend(entry.handle().take_pending_not_gated());
                                if !retry_ng.is_empty() {
                                    self.reconcile_external_not_gated(&id, &entry, &retry_ng);
                                    for item in retry_ng {
                                        seen_not_gated_ids.insert(item.0);
                                    }
                                }
                                continue;
                            }
                            for item in &outcome.not_gated {
                                seen_not_gated_ids.insert(item.0.clone());
                            }
                            let count = seen_not_gated_ids.len();
                            break (Ok(outcome), recovery.exhausted_denial_abort(), count);
                        }
                        Err(err) => {
                            break (Err(err), false, seen_not_gated_ids.len());
                        }
                    }
                }
            };

            // Losslessly reconcile any buffered `[not gated]` actions (including
            // synthetic overflow records) on error/cancel paths where `TurnOutcome`
            // was not returned.
            if turn_res.is_err() {
                let leftover = entry.handle().take_pending_not_gated();
                self.reconcile_external_not_gated(&id, &entry, &leftover);
            }

            if run.cancel.is_cancelled() {
                break match turn_res {
                    Ok(outcome) => {
                        let text = self.commit_external_turn_outcome(&id, &entry, &outcome);
                        Ok(Some((outcome, text, false, turn_not_gated_count)))
                    }
                    Err(err) => Err(err),
                };
            }

            if let Some((next_msg, is_interrupt)) = entry.take_next_while_running() {
                if is_interrupt {
                    // Persist non-cancelled partial output if the interrupted turn finished
                    // before cancel arrived; preserve any unacked source queue delivery
                    // by re-enqueueing it behind the replacement turn.
                    let mut acked_current = false;
                    if let Ok(outcome) = turn_res {
                        let norm = normalize_external_stop_reason(&outcome.stop_reason);
                        let exhausted_denial = !run.cancel.is_cancelled() && turn_exhausted_denial;
                        let cleanly_done = norm == NormalizedTurnStatus::Done && !exhausted_denial;
                        if !outcome.not_gated.is_empty()
                            || (!outcome.text.is_empty() && cleanly_done)
                        {
                            let text = self.commit_external_turn_outcome(&id, &entry, &outcome);
                            if cleanly_done {
                                last_completed = Some((outcome, text, false, turn_not_gated_count));
                            }
                        }
                        if cleanly_done {
                            acked_current = true;
                            if let Some(ref item_id) = current.source_queue_item_id {
                                self.ack_user_queue_delivery(&id, item_id);
                            }
                        }
                    }
                    if !acked_current && current.source_queue_item_id.is_some() {
                        entry.requeue_while_active(current);
                    }
                    current = next_msg;
                    continue;
                }
                match turn_res {
                    Ok(outcome) => {
                        let norm = normalize_external_stop_reason(&outcome.stop_reason);
                        let exhausted_denial = !run.cancel.is_cancelled() && turn_exhausted_denial;
                        let text = self.commit_external_turn_outcome(&id, &entry, &outcome);
                        if norm == NormalizedTurnStatus::Done && !exhausted_denial {
                            if let Some(ref item_id) = current.source_queue_item_id {
                                self.ack_user_queue_delivery(&id, item_id);
                            }
                            last_completed = Some((outcome, text, false, turn_not_gated_count));
                            current = next_msg;
                            continue;
                        }
                        break Ok(Some((
                            outcome,
                            text,
                            exhausted_denial,
                            turn_not_gated_count,
                        )));
                    }
                    Err(err) => break Err(err),
                }
            }

            break match turn_res {
                Ok(outcome) => {
                    let norm = normalize_external_stop_reason(&outcome.stop_reason);
                    let exhausted_denial = !run.cancel.is_cancelled() && turn_exhausted_denial;
                    let text = self.commit_external_turn_outcome(&id, &entry, &outcome);
                    if norm == NormalizedTurnStatus::Done
                        && !exhausted_denial
                        && let Some(ref item_id) = current.source_queue_item_id
                    {
                        self.ack_user_queue_delivery(&id, item_id);
                    }
                    Ok(Some((
                        outcome,
                        text,
                        exhausted_denial,
                        turn_not_gated_count,
                    )))
                }
                Err(err) => Err(err),
            };
        };

        let (status, result_val, report_text) = match final_res {
            Ok(Some((outcome, text, exhausted_denial, not_gated_count))) => {
                let norm = normalize_external_stop_reason(&outcome.stop_reason);
                let exhausted_denial = !run.cancel.is_cancelled() && exhausted_denial;
                let st = if run.cancel.is_cancelled() {
                    "killed"
                } else if norm == NormalizedTurnStatus::Failed
                    || norm == NormalizedTurnStatus::Cancelled
                    || exhausted_denial
                {
                    // Never mislabel a harness-initiated abort (such as a post-denial
                    // `stopReason: "cancelled"` or exhausted empty `end_turn`) as
                    // `"killed"` or `"done"` when cockpit-code did not cancel this child.
                    "failed"
                } else {
                    "done"
                };
                let report_out = if st == "failed" && !outcome.denials.is_empty() {
                    fallback_denial_report(&outcome.denials, &text)
                } else {
                    text.clone()
                };
                if st == "failed" {
                    let err_msg = if !outcome.denials.is_empty() {
                        format!(
                            "external harness turn aborted ({}) after {} permission denial(s): {}",
                            outcome.stop_reason,
                            outcome.denials.len(),
                            outcome
                                .denials
                                .iter()
                                .map(|d| format!("{}: {}", d.title, d.reason))
                                .collect::<Vec<_>>()
                                .join("; ")
                        )
                    } else {
                        format!(
                            "external harness turn ended with status '{}'",
                            outcome.stop_reason
                        )
                    };
                    let _ = self.commit(
                        &id,
                        HistoryEvent::TurnError {
                            error: EngineError::bad(err_msg.clone()),
                        },
                    );
                    (st.to_owned(), Err(EngineError::bad(err_msg)), report_out)
                } else {
                    let _ = self.commit(
                        &id,
                        HistoryEvent::AgentReport {
                            report: report_out.clone(),
                            transcript: String::new(),
                        },
                    );
                    let val = json!({
                        "agentId": id,
                        "id": crate::ids::short(&id),
                        "status": st,
                        "stopReason": outcome.stop_reason,
                        "report": report_out,
                        "notGatedCount": not_gated_count,
                    });
                    (st.to_owned(), Ok(val), report_out)
                }
            }
            Ok(None) => {
                let st = if run.cancel.is_cancelled() {
                    "killed"
                } else {
                    "done"
                };
                let val = json!({
                    "agentId": id,
                    "id": crate::ids::short(&id),
                    "status": st,
                    "stopReason": "stale_heartbeat_dropped",
                    "report": "",
                    "notGatedCount": 0,
                });
                (st.to_owned(), Ok(val), String::new())
            }
            Err(err) => {
                let st = if run.cancel.is_cancelled() {
                    "killed"
                } else {
                    "failed"
                };
                let _ = self.commit(
                    &id,
                    HistoryEvent::TurnError {
                        error: EngineError::bad(err.clone()),
                    },
                );
                (st.to_owned(), Err(EngineError::bad(err.clone())), err)
            }
        };

        self.finish_owned(&id).await;
        let final_status = self
            .finish_agent_status(&id, &status, &run.cancel)
            .unwrap_or(status);
        let failed_or_killed =
            matches!(final_status.as_str(), "killed" | "failed") || run.cancel.is_cancelled();
        if failed_or_killed {
            entry_guard.on_unwind = None;
            let _ = entry.force_deactivate();
            if let Some(dead) = self.external_harnesses.take(&id) {
                dead.shutdown().await;
            }
            self.fallback_pending_user_queue_deliveries(&id);
        }
        self.emit(EngineEvent::AgentFinished {
            agent_id: id.clone(),
            status: final_status.clone(),
            report: report_text.clone(),
            transcript: String::new(),
            breadcrumb: self.breadcrumb(&id),
        });
        if let Some(jid) = job_id.as_deref() {
            let _ = self.finish_job(jid, &final_status, report_text, None);
        } else if run.detached_for_question.load(Ordering::Acquire) {
            let _ = self.message(&id, &parent_id, report_text);
        }
        *run.result.lock().unwrap() = Some(result_val);
        run.done.notify_waiters();
        self.changed.notify_waiters();
        finished.cancel();

        if !failed_or_killed {
            entry_guard.on_unwind = None;
            let outcome = entry.deactivate_and_take_arrived();
            let disabled = !self.is_harness_enabled(entry.handle().harness_name());
            if outcome.draining || disabled {
                let _ = entry.close();
                if let Some(dead) = self.external_harnesses.take(&id) {
                    dead.shutdown().await;
                }
                self.end_agent_heartbeats(
                    &id,
                    crate::schema::HeartbeatStatus::Ended,
                    "agent not resumable",
                );
                self.fallback_pending_user_queue_deliveries(&id);
            } else if toggle_refused {
                self.fallback_pending_user_queue_deliveries(&id);
            } else if !outcome.arrived.is_empty() {
                let arrived_heartbeats: Vec<(String, String, u64)> = outcome
                    .arrived
                    .iter()
                    .filter_map(|m| {
                        m.heartbeat_meta
                            .as_ref()
                            .map(|(hb_id, goal_gen)| (m.text.clone(), hb_id.clone(), *goal_gen))
                    })
                    .collect();
                if let Err(err) = self.resume_idle_external_harness(&id, entry, outcome.arrived) {
                    if (err.kind == crate::schema::ErrorKind::Unavailable || err.retryable)
                        && !arrived_heartbeats.is_empty()
                    {
                        let mut q = self.queue.lock().unwrap();
                        for (text, hb_id, goal_gen) in arrived_heartbeats {
                            q.push_heartbeat_mail(&id, text, hb_id, goal_gen);
                        }
                        q.request_continuation(&id);
                    } else {
                        self.emit_for(&id, EngineEvent::Error { error: err });
                    }
                }
            }
        }
        // Wake any deferred native or external child continuations/heartbeats that
        // were waiting on the concurrency slot freed by this external child.
        self.resume_for_mail(None);
    }
    pub(crate) fn emit_for(&self, id: &str, event: EngineEvent) {
        if id == "root"
            || matches!(
                event,
                EngineEvent::Usage { .. } | EngineEvent::Committed { .. }
            )
        {
            self.emit(event);
        } else {
            self.emit(EngineEvent::AgentEvent {
                agent_id: id.into(),
                breadcrumb: self.breadcrumb(id),
                event: Box::new(event),
            });
        }
    }
    pub(crate) fn agent_status(&self, id: &str, status: &str) -> Result<(), EngineError> {
        self.set_agent_status(id, status, None, None).map(|_| ())
    }
    pub(crate) fn finish_agent_status(
        &self,
        id: &str,
        status: &str,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        self.set_agent_status(id, status, None, Some(cancel))
    }
    fn set_agent_status(
        &self,
        id: &str,
        status: &str,
        question_id: Option<&str>,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, EngineError> {
        let (status, envelope) = {
            let mut j = self.journal.lock().unwrap();
            let status = if cancel.is_some_and(CancellationToken::is_cancelled) {
                "killed"
            } else {
                status
            };
            let mut agent = j
                .agents
                .get(id)
                .cloned()
                .ok_or_else(|| EngineError::bad("agent not found"))?;
            if agent.status == status && question_id.is_none() {
                return Ok(status.into());
            }
            agent.status = status.into();
            j.update_agent(agent.clone())?;
            let envelope = j.append(id, HistoryEvent::AgentState { agent })?;
            (status.to_owned(), envelope)
        };
        self.emit(EngineEvent::Committed { envelope });
        self.emit(EngineEvent::AgentStatus {
            agent_id: id.into(),
            status: status.clone(),
            breadcrumb: self.breadcrumb(id),
            question_id: question_id.map(str::to_owned),
        });
        self.scope_owner_ended(id, &status)?;
        if id != "root" {
            match status.as_str() {
                "killed" => self.end_agent_heartbeats(id, HeartbeatStatus::Stopped, "agent killed"),
                "stopped" => {
                    self.end_agent_heartbeats(id, HeartbeatStatus::Stopped, "agent stopped")
                }
                "roadblocked" => {
                    self.end_agent_heartbeats(id, HeartbeatStatus::Ended, "agent roadblocked")
                }
                _ => {}
            }
        }
        self.changed.notify_waiters();
        Ok(status)
    }
    /// The answer, or none once the question no longer blocks: yolo and
    /// unattended release it, and its answer then arrives in the background.
    pub(crate) async fn wait_question(
        &self,
        asker: &str,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, EngineError> {
        self.scheduler.park(asker);
        self.set_agent_status(asker, "waiting", Some(id), None)?;
        self.goal_clock
            .lock()
            .unwrap()
            .wait(format!("question:{id}"));
        let mut result = async {
            let mut owner_check = tokio::time::interval(Duration::from_millis(250));
            loop {
                let notified = self.changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                self.check_owner()?;
                if cancel.is_cancelled() {
                    return Err(EngineError::cancelled());
                }
                // Before the journal is locked: the mode is read from it.
                if !self.may_wait_for_person() {
                    self.release_question_wait(id)?;
                }
                {
                    let j = self.journal.lock().unwrap();
                    let question = j.questions.get(id);
                    // Its answer, even one that is there already, comes as mail.
                    if question.is_some_and(|q| !q.blocking) {
                        return Ok(None);
                    }
                    if let Some(answer) = question.and_then(|q| q.answer.clone()) {
                        return Ok(Some(answer));
                    }
                    // A finalizing recipient has no tools left to answer with, and
                    // waits for this asker before its own final turn.
                    if question
                        .and_then(|q| q.recipient.as_ref())
                        .is_some_and(|to| j.finalizing.contains(to))
                    {
                        return Err(EngineError::bad(
                            "question not answered: the recipient's subtree is finalizing",
                        ));
                    }
                    if j.agents
                        .get(asker)
                        .is_none_or(|a| matches!(a.status.as_str(), "done" | "failed" | "killed"))
                    {
                        return Err(EngineError::cancelled());
                    }
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(EngineError::cancelled()),
                    _ = &mut notified => {},
                    _ = owner_check.tick() => {},
                }
            }
        }
        .await;
        self.goal_clock
            .lock()
            .unwrap()
            .resume(&format!("question:{id}"));
        // Atomically downgrade an unanswered park before a later answer can
        // arrive. If an answer won the cancellation race, retain it in the tool
        // result; otherwise future answers use whenever delivery.
        if result.is_err() {
            let released = self.release_question_wait(id);
            if result
                .as_ref()
                .is_err_and(|e| e.kind == ErrorKind::Unavailable && e.message == "turn cancelled")
                && let Ok(Some(answer)) = released
            {
                result = Ok(Some(answer));
            }
        }
        self.scheduler.wake(asker);
        // Owner loss may prevent persistence. Preserve the original failure.
        let waiting = self
            .journal
            .lock()
            .unwrap()
            .agents
            .get(asker)
            .is_some_and(|a| a.status == "waiting");
        if waiting {
            let restored = self.agent_status(asker, "running");
            if result.is_ok() {
                restored?;
            }
        }
        result
    }
    pub(crate) fn release_question_wait(&self, id: &str) -> Result<Option<String>, EngineError> {
        let update = {
            let mut j = self.journal.lock().unwrap();
            let Some(mut q) = j.questions.get(id).cloned() else {
                return Ok(None);
            };
            // Its answer, even one that is there already, comes as mail.
            if !q.blocking {
                return Ok(None);
            }
            if let Some(answer) = &q.answer {
                return Ok(Some(answer.clone()));
            }
            q.blocking = false;
            let envelope = j.append(
                &q.asker,
                HistoryEvent::Question {
                    question: q.clone(),
                },
            )?;
            (q, envelope)
        };
        self.emit(EngineEvent::Committed { envelope: update.1 });
        self.emit(EngineEvent::Question { question: update.0 });
        self.changed.notify_waiters();
        Ok(None)
    }
    pub(crate) fn message(&self, from: &str, to: &str, text: String) -> Result<(), EngineError> {
        {
            let j = self.journal.lock().unwrap();
            if !j.agents.contains_key(to) || (from != "jobs" && !j.agents.contains_key(from)) {
                return Err(EngineError::bad("message agent not found"));
            }
        }
        let text = if from == "user"
            || self
                .journal
                .lock()
                .unwrap()
                .agents
                .get(to)
                .and_then(|a| a.parent_id.as_deref())
                == Some(from)
        {
            format!("{text}{}", self.context_tag(to, &text))
        } else {
            text
        };
        let event = HistoryEvent::Message {
            from: from.into(),
            to: to.into(),
            text: text.clone(),
        };
        if from != to && from != "jobs" {
            self.commit(from, event.clone())?;
        }
        {
            let mut mail_since = self.mail_since.lock().unwrap();
            self.commit(to, event)?;
            if from != "jobs" {
                mail_since
                    .entry(to.into())
                    .or_insert_with(tokio::time::Instant::now);
            }
        }
        self.emit(EngineEvent::AgentMessage {
            from: from.into(),
            to: to.into(),
            text,
            breadcrumb: self.breadcrumb(to),
        });
        self.changed.notify_waiters();
        Ok(())
    }
    pub(crate) fn has_mail(&self, id: &str) -> bool {
        self.journal
            .lock()
            .unwrap()
            .mailbox
            .get(id)
            .is_some_and(|q| !q.is_empty())
    }
    pub(crate) fn answer_question(&self, id: &str, text: String) -> Result<(), EngineError> {
        let q = self
            .journal
            .lock()
            .unwrap()
            .questions
            .get(id)
            .cloned()
            .ok_or_else(|| EngineError::bad("question not found"))?;
        self.answer_set(id, crate::questions::text_answers(&q, &text))
    }
    pub(crate) fn escalate_question(
        &self,
        id: &str,
        note: Option<String>,
    ) -> Result<(), EngineError> {
        let result = {
            let mut j = self.journal.lock().unwrap();
            (|| {
                let mut q = j
                    .questions
                    .get(id)
                    .ok_or_else(|| EngineError::bad("question not found"))?
                    .clone();
                if q.answer.is_some() {
                    return Err(EngineError::bad("question already answered"));
                }
                if q.recipient.is_none() {
                    return Err(EngineError::bad(
                        "question is already addressed to the user",
                    ));
                }
                q.recipient = q
                    .recipient
                    .as_ref()
                    .and_then(|id| j.agents.get(id))
                    .and_then(|a| a.parent_id.clone());
                q.note = note;
                let envelope = j.append(
                    &q.asker,
                    HistoryEvent::Question {
                        question: q.clone(),
                    },
                )?;
                Ok((q, envelope))
            })()
        };
        let (q, envelope) = result.inspect_err(|e| self.claimed(e))?;
        self.emit(EngineEvent::Committed { envelope });
        if let Some(parent) = &q.recipient {
            self.message(
                &q.asker,
                parent,
                format!(
                    "<question id=\"{}\" from=\"{}\">{} (escalation note: {})</question>",
                    q.id,
                    q.asker,
                    serde_json::to_string(&q.questions).unwrap(),
                    q.note.as_deref().unwrap_or("")
                ),
            )?;
        }
        self.emit(EngineEvent::Question { question: q });
        self.changed.notify_waiters();
        Ok(())
    }
    pub(crate) fn background_snapshot(&self, owner: &str) -> String {
        let j = self.journal.lock().unwrap();
        let children=j.agents.values().filter(|a|a.parent_id.as_deref()==Some(owner)&&(matches!(a.status.as_str(),"running"|"waiting"|"compacting") || a.status.starts_with("queued"))).map(|a|json!({"id":a.agent_id,"agent":a.agent,"model":a.model,"status":a.status,"task":j.executions.get(&a.agent_id).map(|e|&e.task),"lastMessage":j.histories.get(&a.agent_id).and_then(|h|h.iter().rev().find_map(|e|if let HistoryEvent::Message{text,..}=e{Some(text)}else{None}))})).collect::<Vec<_>>();
        let jobs = j
            .jobs
            .values()
            .filter(|job| job.owner == owner && job.running())
            .map(|job| {
                let mut value = json!(job);
                if let Ok(metadata) =
                    std::fs::metadata(j.dir.join("jobs").join(format!("{}.log", job.id)))
                {
                    value["outputBytes"] = json!(metadata.len());
                }
                value
            })
            .collect::<Vec<_>>();
        format!(
            "Running background work: {}",
            json!({"subagents":children,"jobs":jobs})
        )
    }
    pub(crate) async fn finish_owned(&self, owner: &str) {
        let jobs = self
            .journal
            .lock()
            .unwrap()
            .jobs
            .values()
            .filter(|j| j.owner == owner)
            .cloned()
            .collect::<Vec<_>>();
        let mut joined = jobs
            .iter()
            .map(|j| j.id.clone())
            .collect::<std::collections::HashSet<_>>();
        for job in jobs {
            let _ = self.kill_job(owner, &job.id).await;
        }
        // A cancelled script may have launched another owned job just before cancellation.
        // Re-snapshot after joining the original workers so that job is joined as well.
        loop {
            let remaining = self
                .running_owned(owner)
                .into_iter()
                .filter(|j| joined.insert(j.id.clone()))
                .collect::<Vec<_>>();
            if remaining.is_empty() {
                break;
            }
            for job in remaining {
                let _ = self.kill_job(owner, &job.id).await;
            }
        }
        let children = self
            .runtime
            .agents
            .lock()
            .unwrap()
            .values()
            .filter(|a| a.parent == owner)
            .cloned()
            .collect::<Vec<_>>();
        for child in children {
            if child.result.lock().unwrap().is_none() {
                child.barrier.revoke();
                child.cancel.cancel();
                let _ = child.wait(&CancellationToken::new()).await;
            }
            let _ = child.join().await;
        }
        self.script_values.lock().unwrap().remove(owner);
    }
    pub(crate) fn restore_interrupted(&self) -> Result<(), EngineError> {
        let (jobs, agents) = {
            let j = self.journal.lock().unwrap();
            (
                j.jobs
                    .values()
                    .filter(|j| j.running())
                    .cloned()
                    .collect::<Vec<_>>(),
                j.agents
                    .values()
                    .filter(|a| {
                        a.agent_id != "root"
                            && (matches!(a.status.as_str(), "running" | "waiting" | "compacting")
                                || a.status.starts_with("queued"))
                    })
                    .map(|a| a.agent_id.clone())
                    .collect::<Vec<_>>(),
            )
        };
        for mut job in jobs {
            job.status = "interrupted".into();
            job.updated = sessions::now();
            job.report=Some("Previous owner process stopped; background work was interrupted and will not be relaunched.".into());
            self.commit(&job.owner.clone(), HistoryEvent::JobUpdate { job })?;
        }
        for id in agents {
            self.agent_status(&id, "failed")?;
        }
        // No parked future survives process ownership. Retain unanswered
        // questions, but allow any later answer to reach a resumed agent.
        let questions = self
            .journal
            .lock()
            .unwrap()
            .questions
            .values()
            .filter(|q| q.blocking && q.answer.is_none())
            .map(|q| q.id.clone())
            .collect::<Vec<_>>();
        for id in questions {
            self.release_question_wait(&id)?;
        }
        // No parked blocking user-action call survives process restart or fork:
        // convert waiting blocking items to whenever and clear stale terminal handles.
        let blocking_items: Vec<UserQueueItem> = self
            .journal
            .lock()
            .unwrap()
            .user_queue()
            .into_iter()
            .filter(|item| {
                item.status.is_waiting()
                    && (item.wait == "blocking"
                        || item.terminal_id.is_some()
                        || item.status == UserActionStatus::Running)
            })
            .collect();
        for mut item in blocking_items {
            item.wait = "whenever".into();
            item.terminal_id = None;
            if item.status == UserActionStatus::Running {
                item.status = UserActionStatus::Opened;
            }
            item.updated_at = sessions::now();
            let agent = {
                let j = self.journal.lock().unwrap();
                if j.agents.contains_key(&item.agent_id) {
                    item.agent_id.clone()
                } else {
                    "root".into()
                }
            };
            self.commit(
                &agent,
                HistoryEvent::UserQueueUpserted {
                    item: Box::new(item),
                },
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn text_answer_uses_the_structured_answer_journal() {
        let (temp, store) = crate::test_support::store(serde_json::json!({}));
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        let id = session
            .control
            .ask_question("root", "Proceed?".into(), false)
            .unwrap();
        session.control.answer_question(&id, "yes".into()).unwrap();
        assert!(
            session
                .control
                .answer_question(&id, "again".into())
                .is_err()
        );
        assert!(
            session
                .control
                .answer_question("unknown", "yes".into())
                .is_err()
        );
        assert_eq!(
            session.control.journal.lock().unwrap().questions[&id]
                .answers
                .as_ref()
                .unwrap()[0]
                .text
                .as_deref(),
            Some("yes")
        );
        session.shutdown().await.unwrap();
    }
}
