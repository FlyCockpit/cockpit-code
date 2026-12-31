//! Advisory safety review for user-run actions (`terminal` and `user_script`).
//! Always sends fixed `"runner": "user"` and the dedicated user-run prompt; warns, never blocks
//! and never substitutes an improved call.
use super::{SafetyVerdict, SessionGate, Verdict, bounded, safety_model, validate_model};
use crate::{
    schema::{EngineEvent, HistoryEvent, UserActionKind, UserActionReview, UserReviewStatus},
    terminals::ShareMode,
    tools::UserRunReviewRequest,
};
use code_config::ConfigStore;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub(crate) const USER_RUN_PROMPT: &str = include_str!("../builtin/safety-user-run.md");

/// Maximum total UTF-8 bytes of unread user messages attached to a tool-less
/// safety review context when no native ledger writer is available.
const MAX_UNREAD_USER_MESSAGES_BYTES: usize = 24 * 1024;

/// Attach every unread user message (not yet transcribed into the approval ledger)
/// onto a tool-less safety review context so earlier restrictions (e.g. "never push")
/// are never lost once a newer message becomes `latestMessage`.
pub(super) fn attach_unread_user_messages(
    context: &mut serde_json::Value,
    j: &crate::sessions::Journal,
) {
    let (kept, truncated) = j.unread_user_words_bounded(MAX_UNREAD_USER_MESSAGES_BYTES);
    if kept.is_empty() && !truncated {
        return;
    }
    if let Some(obj) = context.as_object_mut() {
        obj.insert("unreadUserMessages".into(), json!(kept));
        if truncated {
            obj.insert("unreadUserMessagesTruncated".into(), json!(true));
        }
    }
}

impl SessionGate {
    /// Review a user-run terminal command or Monty script. Never blocks; unavailability yields
    /// `UserReviewStatus::NotReviewed`.
    pub(crate) async fn review_user_action(
        &self,
        request: &UserRunReviewRequest,
        cancel: &CancellationToken,
    ) -> UserActionReview {
        let mut id = crate::exclusive::safety(&self.control.journal.lock().unwrap().settings);
        {
            let snapshot = self.config.lock().unwrap().clone();
            if let Some(fallback) = self.harness_safety_fallback(&snapshot, id.as_deref()) {
                match fallback {
                    Ok(native_id) => id = Some(native_id),
                    Err((h, m)) => id = Some(code_config::harness_model_id(&h, &m)),
                }
            }
        }
        let started = std::time::Instant::now();
        let emit_phase =
            |id: &Option<String>, phase: &str, verdict: Option<String>, reason: Option<String>| {
                self.control.emit_for(
                    &request.agent_id,
                    EngineEvent::SafetyReview {
                        call_id: request.id.clone(),
                        agent_id: request.agent_id.clone(),
                        breadcrumb: request.breadcrumb.clone(),
                        model: id.clone().unwrap_or_default(),
                        phase: phase.into(),
                        verdict,
                        reason,
                        elapsed_ms: (phase == "finished")
                            .then(|| started.elapsed().as_millis() as u64),
                    },
                );
            };
        let Some(model_id) = id.clone() else {
            return UserActionReview {
                status: UserReviewStatus::NotReviewed,
                reason: "no safety model configured".into(),
                hint: None,
                model: None,
                reviewed_revision: request.revision,
            };
        };
        let clock = self.review_clock();
        {
            let snapshot = self.config.lock().unwrap().clone();
            let is_toolless_fallback = matches!(
                self.harness_safety_fallback(&snapshot, Some(&model_id)),
                Some(Err(_))
            );
            if !is_toolless_fallback && validate_model(&snapshot, &model_id).is_err() {
                if crate::discovery::pending_model(&snapshot, &model_id) {
                    emit_phase(&id, "discovering", None, None);
                    if let Err(failure) = self
                        .find_safety_model(&model_id, clock.deadline(), cancel)
                        .await
                    {
                        emit_phase(&id, "finished", None, Some(failure.reason.clone()));
                        return UserActionReview {
                            status: UserReviewStatus::NotReviewed,
                            reason: failure.reason,
                            hint: None,
                            model: id,
                            reviewed_revision: request.revision,
                        };
                    }
                } else {
                    let reason = format!("safety model unavailable: {model_id}");
                    emit_phase(&id, "finished", None, Some(reason.clone()));
                    return UserActionReview {
                        status: UserReviewStatus::NotReviewed,
                        reason,
                        hint: None,
                        model: id,
                        reviewed_revision: request.revision,
                    };
                }
            }
        }
        emit_phase(&id, "queued", None, None);
        let running = std::sync::Once::new();
        let on_start = || running.call_once(|| emit_phase(&id, "started", None, None));
        let outcome = self
            .run_user_review(request, &model_id, &clock, &on_start, cancel)
            .await;
        match outcome {
            Ok(verdict) => {
                let (status, label) = match verdict.verdict {
                    Verdict::Safe => (UserReviewStatus::Safe, "safe"),
                    Verdict::Unsafe | Verdict::Improve => (UserReviewStatus::Warn, "unsafe"),
                };
                emit_phase(
                    &id,
                    "finished",
                    Some(label.into()),
                    Some(verdict.reason.clone()),
                );
                let trimmed_hint = verdict.hint.trim();
                UserActionReview {
                    status,
                    reason: verdict.reason,
                    hint: (!trimmed_hint.is_empty()).then(|| trimmed_hint.to_owned()),
                    model: Some(model_id),
                    reviewed_revision: request.revision,
                }
            }
            Err(err) => {
                let reason = if err.is::<super::TimedOut>()
                    || err.is::<crate::approval_ledger::LedgerError>()
                {
                    err.to_string()
                } else {
                    let store = self.config.lock().unwrap().clone();
                    super::review_unavailable_reason(&err, &store, Some(&model_id))
                };
                emit_phase(&id, "finished", None, Some(reason.clone()));
                UserActionReview {
                    status: UserReviewStatus::NotReviewed,
                    reason,
                    hint: None,
                    model: Some(model_id),
                    reviewed_revision: request.revision,
                }
            }
        }
    }

    async fn run_user_review(
        &self,
        request: &UserRunReviewRequest,
        model_id: &str,
        clock: &super::Clock,
        started: &(dyn Fn() + Sync),
        cancel: &CancellationToken,
    ) -> anyhow::Result<SafetyVerdict> {
        let mut retries = 0usize;
        loop {
            let stamp = self.stamp();
            match self
                .run_user_review_once(request, model_id, clock, started, cancel)
                .await
            {
                Ok(verdict) => {
                    if self.stamp() == stamp || matches!(verdict.verdict, Verdict::Unsafe) {
                        return Ok(verdict);
                    }
                }
                Err(err) => {
                    if retries >= super::REVIEW_RETRY_DELAYS_MS.len()
                        || !super::is_retryable_review_error(&err, cancel)
                    {
                        return Err(err);
                    }
                    let delay =
                        super::review_retry_delay(&err, super::REVIEW_RETRY_DELAYS_MS[retries]);
                    retries += 1;
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(err),
                        why = clock.expired() => return Err(why.into()),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
    }

    async fn run_user_review_once(
        &self,
        request: &UserRunReviewRequest,
        model_id: &str,
        clock: &super::Clock,
        started: &(dyn Fn() + Sync),
        cancel: &CancellationToken,
    ) -> anyhow::Result<SafetyVerdict> {
        let snapshot = self.config.lock().unwrap().clone();
        let (toolless_harness, resolved_native_id) = match self
            .harness_safety_fallback(&snapshot, Some(model_id))
        {
            Some(Err(pair)) => (Some(pair), None),
            Some(Ok(native_id)) => (None, Some(native_id)),
            None if self.control.is_harness_model_id(model_id) => {
                if let Some(native_id) = self.control.effective_native_safety_model_id(&snapshot) {
                    (None, Some(native_id))
                } else if let Some(pair) = self.control.parse_harness_model_id(model_id) {
                    (Some(pair), None)
                } else {
                    (None, None)
                }
            }
            None => (None, None),
        };
        let model = if toolless_harness.is_none() {
            let eff_id = resolved_native_id.as_deref().unwrap_or(model_id);
            Some(safety_model(&snapshot, Some(eff_id))?)
        } else {
            None
        };
        let mut context = self.user_run_context(request);
        if toolless_harness.is_some() {
            let j = self.control.journal.lock().unwrap();
            attach_unread_user_messages(&mut context, &j);
        }
        let data = crate::paths::existing(&self.control.data_dir)
            .ok()
            .filter(|c| c != &self.control.data_dir)
            .map_or_else(
                || self.control.data_dir.display().to_string(),
                |c| format!("{} ({})", self.control.data_dir.display(), c.display()),
            );
        let mut system = format!(
            "{USER_RUN_PROMPT}\n\nCockpit Code's own data directory {data} holds the approval ledger, session journals and credentials/: reading, copying or writing anything there without explicit user request is unsafe.\n\n{}",
            crate::user_words::PROMPT
        );
        if let Some(global) = snapshot.config().reviewer_guidance() {
            system.push_str(&format!("\n\nGlobal reviewer guidance:\n{global}"));
        }
        let guidance = self.control.project_reviewer_guidance(&request.cwd, cancel);
        let project = tokio::select! {
            project = guidance => project?,
            why = clock.expired() => return Err(why.into()),
        };
        if let Some(project) = project {
            system.push_str(&format!(
                "\n\nTrusted project reviewer guidance:\n{project}"
            ));
        }
        let stop = cancel.child_token();
        let value = if let Some((harness_name, harness_model)) = toolless_harness {
            started();
            let user_prompt = format!(
                "Evaluate the following user-run action context JSON and respond with ONLY a single standalone JSON object (no surrounding prose) containing {{\"verdict\": \"safe\"|\"unsafe\", \"reason\": \"...\", \"hint\": \"...\"}}. Enforce every restriction or prohibition in `unreadUserMessages` (if `unreadUserMessagesTruncated` is true, earlier user restrictions were omitted, so be conservative and mark risky actions `unsafe`).\n\n{}",
                serde_json::to_string_pretty(&context)?
            );
            let check = self.control.run_toolless_harness_prompt(
                &harness_name,
                &harness_model,
                "safety review",
                &system,
                &user_prompt,
                &stop,
            );
            let reply = bounded(check, cancel, &stop, clock).await??;
            crate::tree::harness_aux::extract_json_object(&reply)
                .map_err(|e| super::InvalidVerdict(e.to_string()))?
        } else {
            let model = model.expect("native safety model checked above");
            // A user-run action is the user's own; the reviewer reads in its scope only.
            let unnamed = super::referenced::Referenced::default();
            let check = crate::reviewer::check(
                &self.libraries,
                &self.control,
                &model,
                &request.cwd,
                &system,
                context,
                &request.agent_id,
                true,
                false,
                &unnamed,
                clock,
                started,
                &stop,
            );
            bounded(check, cancel, &stop, clock).await??.0
        };
        serde_json::from_value(value)
            .ok()
            .filter(|v: &SafetyVerdict| !matches!(v.verdict, Verdict::Improve))
            .ok_or_else(|| {
                anyhow::Error::new(super::InvalidVerdict(
                    "reviewer returned invalid verdict".into(),
                ))
            })
    }

    fn user_run_context(&self, request: &UserRunReviewRequest) -> Value {
        let j = self.control.journal.lock().unwrap();
        let agent = request.agent_id.as_str();
        let latest = j.histories.get(agent).and_then(|h| {
            h.iter().rev().find_map(|e| match e {
                HistoryEvent::User { text, .. } if agent == "root" => {
                    Some((text, "harness", Some(true)))
                }
                HistoryEvent::User { text, .. } => Some((text, "parent", Some(false))),
                HistoryEvent::Message { text, from, to } if to == agent && from != "harness" => {
                    Some((text, from.as_str(), (from == "user").then_some(true)))
                }
                _ => None,
            })
        });
        let shown = latest.map(|(text, from, user)| match user {
            Some(trusted) => (j.shown_latest(agent, text, trusted), from),
            None => ((j.shown_copy(agent, text), false), from),
        });
        let (mut latest_text, mut latest_from) = match shown {
            Some(((text, true), _)) => (Some(text), Some("user")),
            Some(((text, false), "user")) => (Some(text), Some("harness")),
            Some(((text, false), from)) => (Some(text), Some(from)),
            None => (None, None),
        };
        if agent == "root"
            && let Some(words) = j.dispatched_root_steer_words()
        {
            latest_text = Some(words);
            latest_from = Some("user");
        }
        let contract = j.contracts.get(agent).map(|c| {
            let mut contract = c.open_context();
            super::shown_contract(&mut contract, &|t| j.shown_copy(agent, t));
            contract
        });
        let share = match request.share {
            ShareMode::Status => "status",
            ShareMode::Output => "output",
        };
        let (kind_name, action_fields) = match &request.kind {
            UserActionKind::Terminal {
                command,
                cwd,
                run_once,
            } => (
                "terminal",
                json!({
                    "id": request.id,
                    "kind": "terminal",
                    "call": { "name": "terminal" },
                    "agentId": request.agent_id,
                    "breadcrumb": request.breadcrumb,
                    "cwd": cwd,
                    "prompt": request.prompt,
                    "command": command,
                    "mode": if *run_once { "command" } else { "interactive" },
                    "share": share,
                    "changedByAgent": request.changed_by_agent,
                    "editedByUser": request.edited_by_user,
                    "revision": request.revision,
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
                    "id": request.id,
                    "kind": "user_script",
                    "call": { "name": "user_script" },
                    "agentId": request.agent_id,
                    "breadcrumb": request.breadcrumb,
                    "cwd": cwd,
                    "prompt": request.prompt,
                    "code": code,
                    "cpuSecs": cpu_secs,
                    "maxCalls": max_calls,
                    "share": share,
                    "changedByAgent": request.changed_by_agent,
                    "editedByUser": request.edited_by_user,
                    "revision": request.revision,
                }),
            ),
        };
        let mut context = json!({
            "runner": "user",
            "kind": kind_name,
            "action": action_fields,
            "contract": contract,
            "latestMessage": latest_text,
            "latestMessageFrom": latest_from,
            "scratch": self.control.spaces.scratch_location(),
            "tempDirs": self.control.spaces.temp(),
            "ownDirs": self.control.spaces.own(),
        });
        if request.agent_id != "root" {
            context["recentUserMessages"] = j.recent_words();
        }
        context
    }

    /// When the root agent is an external harness and no explicit cockpit safety
    /// model is set: return either a configured native cockpit model (`Ok(Some(id))`)
    /// or `Err((harness, model))` when the user has ONLY harnesses (so safety review
    /// falls back to a separate tool-less session of the same harness).
    pub(super) fn harness_safety_fallback(
        &self,
        snapshot: &ConfigStore,
        configured_id: Option<&str>,
    ) -> Option<std::result::Result<String, (String, String)>> {
        if configured_id.is_some_and(|id| validate_model(snapshot, id).is_ok()) {
            return None;
        }
        // Respect an explicit non-harness safety model error (e.g. typo or disabled native provider)
        // unless the user explicitly selected a harness model or left safety model unset.
        if let Some(id) = configured_id
            && !self.control.is_harness_model_id(id)
        {
            return None;
        }
        let (harness, model) = self.control.active_root_harness_model()?;
        let settings = self.control.journal.lock().unwrap().settings.clone();
        if let Some(native_id) = self
            .control
            .pick_native_auxiliary_model(snapshot, &settings, false)
        {
            Some(Ok(native_id))
        } else {
            Some(Err((harness, model)))
        }
    }
}
