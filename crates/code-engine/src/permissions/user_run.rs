//! Advisory safety review for user-run actions (`terminal` and `user_script`).
//! Always sends fixed `"runner": "user"` and the dedicated user-run prompt; warns, never blocks
//! and never substitutes an improved call.
use super::{SafetyVerdict, SessionGate, Verdict, bounded, safety_model, validate_model};
use crate::{
    schema::{EngineEvent, HistoryEvent, UserActionKind, UserActionReview, UserReviewStatus},
    terminals::ShareMode,
    tools::UserRunReviewRequest,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub(crate) const USER_RUN_PROMPT: &str = include_str!("../builtin/safety-user-run.md");

impl SessionGate {
    /// Review a user-run terminal command or Monty script. Never blocks; unavailability yields
    /// `UserReviewStatus::NotReviewed`.
    pub(crate) async fn review_user_action(
        &self,
        request: &UserRunReviewRequest,
        cancel: &CancellationToken,
    ) -> UserActionReview {
        let id = crate::exclusive::safety(&self.control.journal.lock().unwrap().settings);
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
            if validate_model(&snapshot, &model_id).is_err() {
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
                let reason = err.to_string();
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
        let snapshot = self.config.lock().unwrap().clone();
        let model = safety_model(&snapshot, Some(model_id))?;
        let context = self.user_run_context(request);
        let data = std::fs::canonicalize(&self.control.data_dir)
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
        let check = crate::reviewer::check(
            &self.libraries,
            &self.control,
            &model,
            &request.cwd,
            &system,
            context,
            &request.agent_id,
            true,
            clock,
            started,
            &stop,
        );
        let value = bounded(check, cancel, &stop, clock).await??;
        let verdict: SafetyVerdict = serde_json::from_value(value)
            .map_err(|_| anyhow::anyhow!("reviewer returned invalid verdict"))?;
        Ok(verdict)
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
                HistoryEvent::Message { text, from, to } if to == agent => {
                    Some((text, from.as_str(), (from == "user").then_some(true)))
                }
                _ => None,
            })
        });
        let shown = latest.map(|(text, from, user)| match user {
            Some(trusted) => (j.shown_latest(agent, text, trusted), from),
            None => ((j.shown_copy(agent, text), false), from),
        });
        let (latest_text, latest_from) = match shown {
            Some(((text, true), _)) => (Some(text), Some("user")),
            Some(((text, false), "user")) => (Some(text), Some("harness")),
            Some(((text, false), from)) => (Some(text), Some(from)),
            None => (None, None),
        };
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
            "scratch": self.control.spaces.scratch(),
            "tempDirs": self.control.spaces.temp(),
            "ownDirs": self.control.spaces.own(),
        });
        if request.agent_id != "root" {
            context["recentUserMessages"] = j.recent_words();
        }
        context
    }
}
