//! The permission mode and what a change of it ends.
use super::FORCED;
use crate::{Control, schema::*};
use code_config::{ConfigError, ConfigStore};
use serde_json::json;
use std::sync::Arc;

impl Control {
    pub(crate) fn mode(&self) -> code_config::PermissionMode {
        let mode = self.journal.lock().unwrap().settings.mode;
        mode.unwrap_or_else(|| self.config.lock().unwrap().config().permissions.mode)
    }
    pub(crate) fn unattended(&self) -> bool {
        self.mode() == code_config::PermissionMode::Unattended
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
    /// Run `commit`, which changes the mode. If that makes the session
    /// unattended, close every user terminal and refuse the approvals only the
    /// user could give: nobody is there. Terminal starts and results, answers
    /// and other mode changes hold these locks too, so none falls between.
    pub(crate) fn change_mode(
        self: &Arc<Self>,
        commit: impl FnOnce() -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let result = self.transition(true, commit);
        if self.unattended() {
            self.refuse_ledger_requests();
        }
        result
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
                if self.unattended() {
                    self.refuse_ledger_requests();
                }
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
        if !always && self.mode() == before {
            return result;
        }
        if !self.unattended() {
            drop(approvals);
            self.retry_reviews();
            return result;
        }
        let open = self.terminals.user.lock().unwrap().clone();
        for terminal in open.values() {
            terminal.state.lock().unwrap().forced = Some(FORCED.into());
        }
        for (_, approval) in approvals.extract_if(|_, approval| !approval.every_mode) {
            let _ = approval.decision.send(ApprovalDecision::Deny {
                feedback: crate::UNATTENDED_DENIED.into(),
            });
        }
        drop(approvals);
        // A shutdown closes them itself.
        if !work.closing {
            for (id, terminal) in &open {
                let control = self.clone();
                let id = id.clone();
                work.tasks.push(terminal.runtime.spawn(async move {
                    let _ = control.close_user_terminal(&id, None).await;
                }));
            }
            // Cancel active user_script prompts and running scripts, and convert any
            // parked blocking user_script waiters into non-blocking `whenever` items so
            // no agent stays deadlocked after switching to unattended mode.
            let prompts: Vec<_> =
                std::mem::take(&mut *self.terminals.script_prompts.lock().unwrap())
                    .into_values()
                    .collect();
            for pending in prompts {
                let _ = pending.answer_tx.send(UserScriptPromptAnswer::Cancel);
                self.emit(EngineEvent::UserScriptPromptClosed {
                    item_id: pending.request.item_id,
                    prompt_id: pending.request.prompt_id,
                });
            }
            let script_cancels: Vec<_> = self
                .terminals
                .queue_cancels
                .lock()
                .unwrap()
                .values()
                .cloned()
                .collect();
            for token in script_cancels {
                token.cancel();
            }
            let non_pty_waiters: Vec<(String, _)> = {
                let mut waiters = self.terminals.queue_waiters.lock().unwrap();
                let j = self.journal.lock().unwrap();
                let ids: Vec<String> = waiters
                    .keys()
                    .filter(|id| {
                        !open.contains_key(*id)
                            && j.user_queue_item(id).is_some_and(|item| {
                                matches!(
                                    item.status,
                                    UserActionStatus::Queued | UserActionStatus::Opened
                                )
                            })
                    })
                    .cloned()
                    .collect();
                drop(j);
                ids.into_iter()
                    .filter_map(|id| waiters.remove(&id).map(|tx| (id, tx)))
                    .collect()
            };
            for (id, tx) in non_pty_waiters {
                let converted = {
                    let mut j = self.journal.lock().unwrap();
                    if let Some(mut item) = j.user_queue_item(&id)
                        && !item.status.is_final()
                    {
                        item.wait = "whenever".into();
                        item.updated_at = crate::sessions::now();
                        let agent = if j.agents.contains_key(&item.agent_id) {
                            item.agent_id.clone()
                        } else {
                            "root".into()
                        };
                        let env = j.append(
                            &agent,
                            HistoryEvent::UserQueueUpserted {
                                item: Box::new(item.clone()),
                            },
                        );
                        let waiting = j.waiting_user_queue_count();
                        env.ok().map(|e| (e, item, waiting))
                    } else {
                        None
                    }
                };
                if let Some((envelope, saved, waiting)) = converted {
                    self.emit(EngineEvent::Committed { envelope });
                    self.emit(EngineEvent::UserQueueChanged {
                        item: Box::new(saved),
                        waiting_count: waiting,
                    });
                }
                let _ = tx.send(Ok(json!({
                    "id": id,
                    "userScriptId": id,
                    "status": "queued; session switched to unattended, result arrives when user runs or rejects it",
                })
                .to_string()));
            }
        }
        result
    }
}
