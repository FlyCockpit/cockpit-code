//! The permission mode and what a change of it ends.
use super::FORCED;
use crate::{Control, schema::*};
use code_config::{ConfigError, ConfigStore};
use serde_json::json;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The permission mode at some time, and whether it has changed since: a mode the user
/// left and came back to is not the same one.
#[derive(Clone)]
pub(crate) struct ModeFence {
    mode: code_config::PermissionMode,
    changed: CancellationToken,
}
impl ModeFence {
    pub(crate) fn mode(&self) -> code_config::PermissionMode {
        self.mode
    }
    /// `now`: a change that has not reached the token yet shows in the mode itself.
    pub(crate) fn holds(&self, now: code_config::PermissionMode) -> bool {
        self.mode == now && !self.changed.is_cancelled()
    }
    pub(crate) async fn changed(&self) {
        self.changed.cancelled().await;
    }
}
impl Control {
    pub(crate) fn mode_fence(&self) -> ModeFence {
        // The token first: a mode that changes in between cancels it.
        let changed = self.mode_changed.lock().unwrap().clone();
        let mode = self.mode();
        ModeFence { mode, changed }
    }
    pub(crate) fn mode(&self) -> code_config::PermissionMode {
        let mode = self.journal.lock().unwrap().settings.mode;
        mode.unwrap_or_else(|| self.config.lock().unwrap().config().permissions.mode)
    }
    pub(crate) fn unattended(&self) -> bool {
        self.mode() == code_config::PermissionMode::Unattended
    }
    pub(crate) fn yolo(&self) -> bool {
        self.mode() == code_config::PermissionMode::Yolo
    }
    /// Whether a path may wait for a person to answer. False only in yolo
    /// and unattended modes: neither ever waits.
    pub(crate) fn may_wait_for_person(&self) -> bool {
        !matches!(
            self.mode(),
            code_config::PermissionMode::Yolo | code_config::PermissionMode::Unattended
        )
    }
    /// Serializes Windows shell launch with a change to unattended mode.
    #[cfg(windows)]
    pub(crate) fn with_attended_shell<T>(
        &self,
        action: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let _approvals = self.approvals.lock().unwrap();
        if self.unattended() {
            anyhow::bail!(
                "permission denied: Windows shell actions require explicit approval in an attended session"
            );
        }
        action()
    }
    /// Run `commit`, which changes the mode. If the session then never waits for
    /// a person, end what waits for one: yolo allows the open approvals,
    /// unattended refuses them and closes the user terminals, and both release
    /// blocking questions and user actions. Terminal starts and results, answers
    /// and other mode changes hold these locks too, so none falls between.
    pub(crate) fn change_mode(
        self: &Arc<Self>,
        commit: impl FnOnce() -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let result = self.transition(true, commit);
        self.answer_for_person();
        result
    }
    /// Answers the requests that stay open across turns and only a person could
    /// answer, in the modes that never wait for one.
    pub(crate) fn answer_for_person(self: &Arc<Self>) {
        if self.unattended() {
            self.refuse_ledger_requests();
        }
        // The session's loop answers escalated scope requests.
        self.changed.notify_waiters();
    }
    /// Share the configuration `read` returns, given the shared one. A default
    /// mode that changes the session's takes effect as in `change_mode`. Read
    /// again if another was shared meanwhile: an older one never replaces it,
    /// and no lock is held while reading.
    pub(crate) fn replace_config(
        self: &Arc<Self>,
        mut read: impl FnMut(&ConfigStore) -> Result<ConfigStore, ConfigError>,
    ) -> Result<(), ConfigError> {
        loop {
            let shared = self.config.lock().unwrap().clone();
            let next = read(&shared)?;
            let mode = |store: &ConfigStore| store.config().permissions.mode;
            let changed = mode(&next) != mode(&shared);
            let current = self.transition(false, || {
                let mut config = self.config.lock().unwrap();
                let current = config.same_version(&shared);
                if current {
                    *config = next;
                }
                drop(config);
                if current && changed {
                    self.default_mode_changed(&shared);
                }
                current
            });
            if current {
                self.answer_for_person();
                return Ok(());
            }
        }
    }
    /// The agents that know the mode of `before` hear of the new one. A failure
    /// to record that leaves the change itself in effect.
    fn default_mode_changed(&self, before: &ConfigStore) {
        let follows = {
            let journal = self.journal.lock().unwrap();
            journal.is_persisted() && journal.settings.mode.is_none()
        };
        if follows {
            let _ = self.settings_since(before, vec![("mode".into(), json!(null))]);
        }
    }
    /// `always`: also when the mode is the same after `commit`.
    fn transition<T>(self: &Arc<Self>, always: bool, commit: impl FnOnce() -> T) -> T {
        let mut work = self.terminals.work.lock().unwrap();
        let mut approvals = self.approvals.lock().unwrap();
        let before = self.mode();
        // Not the result: a failure can follow the change taking effect.
        let result = commit();
        if self.mode() != before {
            // Ends the early reviews made under the old mode.
            std::mem::take(&mut *self.mode_changed.lock().unwrap()).cancel();
        }
        if !always && self.mode() == before {
            return result;
        }
        if self.may_wait_for_person() {
            drop(approvals);
            self.retry_reviews();
            return result;
        }
        let unattended = self.unattended();
        // Not held while the rest takes other locks.
        let retired = std::mem::take(&mut *approvals);
        drop(approvals);
        for approval in retired.into_values() {
            let _ = approval.decision.send(if unattended {
                ApprovalDecision::Deny {
                    feedback: crate::UNATTENDED_DENIED.into(),
                }
            } else {
                ApprovalDecision::Once
            });
        }
        self.release_questions();
        if unattended {
            self.close_user_actions(&mut work);
        }
        // A shutdown ends them itself.
        if !work.closing {
            self.release_user_actions(unattended);
        }
        self.changed.notify_waiters();
        result
    }
    /// Turns every blocking question into a background one.
    fn release_questions(&self) {
        let blocking: Vec<String> = {
            let journal = self.journal.lock().unwrap();
            let questions = journal.questions.values();
            questions
                .filter(|q| q.blocking && q.answer.is_none())
                .map(|q| q.id.clone())
                .collect()
        };
        for id in blocking {
            // Its waiter releases it too, should this fail.
            let _ = self.release_question_wait(&id);
        }
    }
    /// Closes the user terminals and ends running user scripts: the user left.
    fn close_user_actions(self: &Arc<Self>, work: &mut crate::TitleWork) {
        let open = self.terminals.user.lock().unwrap().clone();
        for terminal in open.values() {
            terminal.state.lock().unwrap().forced = Some(FORCED.into());
        }
        // A shutdown closes them itself.
        if work.closing {
            return;
        }
        for (id, terminal) in open {
            let control = self.clone();
            let runtime = terminal.runtime.clone();
            work.tasks.push(runtime.spawn(async move {
                let _ = control.close_user_terminal(&id, None).await;
            }));
        }
        let prompts = std::mem::take(&mut *self.terminals.script_prompts.lock().unwrap());
        for pending in prompts.into_values() {
            let _ = pending.answer_tx.send(UserScriptPromptAnswer::Cancel);
            self.emit(EngineEvent::UserScriptPromptClosed {
                item_id: pending.request.item_id,
                prompt_id: pending.request.prompt_id,
            });
        }
        let cancels = self.terminals.queue_cancels.lock().unwrap().clone();
        for token in cancels.into_values() {
            token.cancel();
        }
    }
    /// Turns the user actions an agent waits for into `whenever` ones, so none
    /// stays parked. `unattended`: not those that are being closed, whose result
    /// is about to reach the agent.
    fn release_user_actions(&self, unattended: bool) {
        let released: Vec<(String, _)> = {
            let open = self.terminals.user.lock().unwrap().clone();
            let mut waiters = self.terminals.queue_waiters.lock().unwrap();
            let journal = self.journal.lock().unwrap();
            let releases = |id: &String| {
                journal.user_queue_item(id).is_some_and(|item| {
                    let closing = open.contains_key(id) || item.status == UserActionStatus::Running;
                    !item.status.is_final() && !(unattended && closing)
                })
            };
            waiters.extract_if(.., |id, _| releases(id)).collect()
        };
        let mode = if unattended { "unattended" } else { "yolo" };
        for (id, waiter) in released {
            let key = match self.release_user_action(&id) {
                Some(UserActionKind::Terminal { .. }) => "terminalId",
                _ => "userScriptId",
            };
            let _ = waiter.send(Ok(json!({
                "id": id,
                key: id,
                "status": format!("queued; session switched to {mode}, result arrives when the user finishes or rejects it"),
            })
            .to_string()));
        }
    }
    /// Records that no agent waits for the user action `id` any more; its kind.
    fn release_user_action(&self, id: &str) -> Option<UserActionKind> {
        let (envelope, item, waiting_count) = {
            let mut journal = self.journal.lock().unwrap();
            let mut item = journal
                .user_queue_item(id)
                .filter(|item| !item.status.is_final())?;
            item.wait = "whenever".into();
            item.updated_at = crate::sessions::now();
            let agent = if journal.agents.contains_key(&item.agent_id) {
                item.agent_id.clone()
            } else {
                "root".into()
            };
            let event = HistoryEvent::UserQueueUpserted {
                item: Box::new(item.clone()),
            };
            let envelope = journal.append(&agent, event).ok()?;
            (envelope, item, journal.waiting_user_queue_count())
        };
        let kind = item.kind.clone();
        self.emit(EngineEvent::Committed { envelope });
        self.emit(EngineEvent::UserQueueChanged {
            item: Box::new(item),
            waiting_count,
        });
        Some(kind)
    }
}
