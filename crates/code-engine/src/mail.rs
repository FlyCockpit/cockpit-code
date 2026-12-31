//! Root mailbox delivery, independent of the frontend's turn receiver.
pub(crate) mod heartbeat;
#[cfg(test)]
mod heartbeat_tests;
use crate::{Action, Control, Session, schema::EngineError};
use std::sync::{Arc, atomic::Ordering};
use tokio::time::{Duration, sleep};

impl Control {
    pub(crate) fn set_mail_taken(&self, taken: bool) {
        self.root_mail_taken.store(taken, Ordering::Release);
        if !taken {
            self.root_heartbeat_mail_taken.lock().unwrap().clear();
        }
    }
    pub(crate) fn root_mail_pending(&self) -> bool {
        let has_mailbox_or_hb = {
            let j = self.journal.lock().unwrap();
            let mailbox_pending = j
                .mailbox
                .get("root")
                .is_some_and(|mail| mail.iter().any(|text| wants_turn(text)));
            let mut hb_taken = self.root_heartbeat_mail_taken.lock().unwrap();
            hb_taken.retain(|(hb_id, goal_gen)| {
                *goal_gen == j.goal_generation()
                    && !j.has_pending_heartbeat_end(hb_id)
                    && j.heartbeat(hb_id).is_some_and(|h| {
                        !matches!(
                            h.status,
                            crate::schema::HeartbeatStatus::Stopped
                                | crate::schema::HeartbeatStatus::Cancelled
                                | crate::schema::HeartbeatStatus::Ended
                        )
                    })
            });
            mailbox_pending || !hb_taken.is_empty()
        };
        has_mailbox_or_hb
            || self.root_mail_taken.load(Ordering::Acquire)
            || self.scope_service_needed("root")
    }
}

/// Whether root mail starts a turn of its own.
pub(crate) fn wants_turn(text: &str) -> bool {
    text.starts_with("Message from ")
        || text.starts_with("Answer to question ")
        || text.starts_with("The user resolved scope request ")
        || text.starts_with("User terminal result for ")
        || text.starts_with("User script result for ")
        || text.starts_with("User action result for ")
        || text.starts_with("Heartbeat check-in")
}

impl Session {
    pub(crate) fn mail_dialog_open(&self) -> bool {
        // Yolo and unattended never hold mail back for a person: subagent reports,
        // heartbeats and mail wake the agent while a request is still open.
        let waits_for_person = self.control.may_wait_for_person();
        // A running question chat, or a request the turn would stall on.
        if !self.control.fork_busy.lock().unwrap().is_empty()
            || (waits_for_person
                && (!self.control.approvals.lock().unwrap().is_empty()
                    || !self.pending_reviewer_guidance().is_empty()))
        {
            return true;
        }
        let j = self.control.journal.lock().unwrap();
        if j.read_only || j.is_closed() || !waits_for_person {
            return j.read_only || j.is_closed();
        }
        j.questions
            .values()
            .any(|q| (q.answer.is_none() && q.recipient.is_none()) || q.discussing)
            || j.contracts.iter().any(|(agent, c)| {
                (agent == "root" && c.roadblock().is_some())
                    || c.proposals.iter().any(|p| {
                        p.resolution.is_none()
                            && c.criteria().any(|criterion| {
                                criterion.id == p.criterion_id && criterion.owner == "user"
                            })
                    })
            })
            || j.header.goal.as_ref().is_some_and(|g| g.phase == "draft")
            || j.scope_requests
                .values()
                .any(|r| r.status == "pending" && r.escalation.is_some())
    }

    /// Whether deliverable root mail or an unserviced root scope request remains.
    pub fn has_pending_mail(&self) -> bool {
        self.control.root_mail_pending()
    }

    /// Starts a mail turn as `watch_mail_turns` does.
    #[cfg(test)]
    pub(crate) fn launch_mail_turn(
        &self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<crate::schema::EngineEvent> {
        self.launch(Action::Mail)
    }

    /// Whether a user cancel suspended automatic root mail turns:
    /// mail waits until the user sends the next message. Survives resume.
    pub fn root_mail_suspended(&self) -> bool {
        self.coordinator.lock().unwrap().mail_suspended
            || self.control.journal.lock().unwrap().root_mail_suspended
    }

    /// Wait for root/background work and deliverable mail to settle. A user cancel
    /// returns promptly; shutdown remains the caller's responsibility.
    pub async fn wait_until_idle(&self) -> Result<(), EngineError> {
        loop {
            let changed = self.control.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let (cancelled, inactive, waiting) = {
                let coordinator = self.coordinator.lock().unwrap();
                let inactive = coordinator.active.is_none();
                (
                    coordinator.mail_suspended || (coordinator.closing && inactive),
                    inactive,
                    self.control.work_waits(coordinator.goal_waits),
                )
            };
            let cancelled = cancelled
                || (inactive
                    && (self.control.journal.lock().unwrap().root_mail_suspended
                        || self.control.has_indeterminate_steers()));
            if cancelled
                || (inactive
                    && !self.control.mail_pending()
                    && !self.control.runtime.has_unfinished()
                    && !self.has_pending_mail()
                    && self.active_heartbeat_count() == 0
                    && !waiting)
            {
                return Ok(());
            }
            changed.await;
        }
    }

    pub(crate) fn watch_mail_turns(&self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Hold only Control while waiting. SessionLifetime must remain droppable
        // when the last frontend clone disappears.
        let control = self.control.clone();
        let lifetime = Arc::downgrade(&self._lifetime);
        let state = Arc::downgrade(&self.state);
        let gate = Arc::downgrade(&self.gate);
        let directories = self.directories.clone();
        runtime.spawn(async move {
            loop {
                let changed = control.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if control.health_cancel.is_cancelled() || lifetime.strong_count() == 0 {
                    break;
                }
                // A mode switch does not wait for the user's word on the goal.
                let goal = control.goal_parked();
                let scopes = control.escalated_scope_waits();
                if goal || scopes || control.root_mail_pending() {
                    if !goal {
                        // A fixed window batches arrivals without starving delivery
                        // when one child keeps sending updates.
                        sleep(Duration::from_millis(75)).await;
                    }
                    let (Some(lifetime), Some(state), Some(gate)) =
                        (lifetime.upgrade(), state.upgrade(), gate.upgrade())
                    else {
                        break;
                    };
                    let session = Session {
                        directories: directories.clone(),
                        state,
                        gate,
                        config: control.config.clone(),
                        control: control.clone(),
                        coordinator: lifetime.coordinator.clone(),
                        _lifetime: lifetime,
                    };
                    if scopes {
                        session.answer_escalated_scopes().await;
                    }
                    if goal {
                        session.wake_queue_turn();
                    }
                    if goal || control.root_mail_pending() {
                        let mut turn = session.launch(Action::Mail);
                        tokio::spawn(async move { while turn.recv().await.is_some() {} });
                    }
                }
                tokio::select! {
                    _ = &mut changed => {},
                    _ = control.health_cancel.cancelled() => break,
                }
            }
        });
    }
}
