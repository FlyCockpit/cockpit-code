//! Session-local frontend queue. Delivery is committed before an entry leaves the queue.
use crate::{Control, Session, State, schema::*};
use code_config::QueueClass;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub id: u64,
    pub agent: String,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    pub class: QueueClass,
}
/// Why a wait ended for a user's message.
pub(crate) const INTERRUPTED: &str = "interrupted by user";
/// Root's `jobs wait` under way.
#[derive(Clone, Debug, PartialEq)]
pub struct JobWait {
    /// The job, or the question, it waits for.
    pub id: String,
    pub up_to: Duration,
}
pub(crate) type JobWaits = Vec<(Arc<JobWait>, Option<Arc<crate::foreground::Output>>)>;
struct Entry {
    message: QueuedMessage,
    since: Instant,
}
#[derive(Default)]
pub(crate) struct Queue {
    next: u64,
    entries: Vec<Entry>,
}
impl Session {
    pub fn queue_message(
        &self,
        agent: &str,
        text: impl Into<String>,
        class: QueueClass,
    ) -> Result<u64, EngineError> {
        self.queue_message_with_attachments(agent, text, vec![], class)
    }
    pub fn queue_message_with_attachments(
        &self,
        agent: &str,
        text: impl Into<String>,
        attachments: Vec<Attachment>,
        class: QueueClass,
    ) -> Result<u64, EngineError> {
        self.control.check_owner()?;
        let agent = self.resolve_agent_id(agent)?;
        let agent = agent.as_str();
        if self.coordinator.lock().unwrap().closing {
            return Err(EngineError::bad("session is closing"));
        }
        if !self
            .control
            .journal
            .lock()
            .unwrap()
            .agents
            .contains_key(agent)
        {
            return Err(EngineError::bad("agent not found"));
        }
        if agent == "root" && class == QueueClass::Interrupt {
            self.control.pause_goal("user")?;
        }
        let (text, attachments) = self.import_attachment_tags(text.into(), attachments)?;
        let mut queue = self.control.queue.lock().unwrap();
        queue.next += 1;
        let id = queue.next;
        queue.entries.push(Entry {
            message: QueuedMessage {
                id,
                agent: agent.into(),
                text,
                attachments,
                class,
            },
            since: Instant::now(),
        });
        drop(queue);
        if class != QueueClass::NextTurn {
            self.resume_discussion(agent);
        }
        self.control.queue_changed();
        self.wake_queue_turn();
        Ok(id)
    }
    /// The class of a new message for `agent` with config `queueDefault` (`default`): one for
    /// an agent running foreground tasks, or for root in `jobs wait`, reaches it at its next
    /// boundary, not after its turn.
    pub fn queue_class(&self, agent: &str, default: QueueClass) -> QueueClass {
        let agent = self
            .resolve_agent_id(agent)
            .unwrap_or_else(|_| agent.into());
        if default == QueueClass::NextTurn
            && (self.control.foreground_tasks(&agent)
                || (agent == "root" && self.job_wait().is_some()))
        {
            return QueueClass::Steer;
        }
        default
    }
    /// The `jobs wait` root is in: a message sent now ends it.
    pub fn job_wait(&self) -> Option<JobWait> {
        let waits = self.control.job_waits.lock().unwrap();
        let current = waits
            .iter()
            .rev()
            .find(|(_, script)| script.as_ref().is_none_or(|run| !run.is_background()));
        current.map(|(wait, _)| JobWait::clone(wait))
    }
    pub fn queued_messages(&self, agent: &str) -> Vec<QueuedMessage> {
        let agent = self
            .resolve_agent_id(agent)
            .unwrap_or_else(|_| agent.into());
        self.control
            .queue
            .lock()
            .unwrap()
            .entries
            .iter()
            .filter(|e| e.message.agent == agent)
            .map(|e| e.message.clone())
            .collect()
    }
    pub fn reclassify(&self, id: u64, class: QueueClass) -> Result<(), EngineError> {
        self.control.check_owner()?;
        let mut queue = self.control.queue.lock().unwrap();
        let entry = queue
            .entries
            .iter_mut()
            .find(|e| e.message.id == id)
            .ok_or_else(|| EngineError::bad("that message was already sent"))?;
        // A promotion starts its wait when it first becomes steering.
        if entry.message.class == QueueClass::NextTurn && class != QueueClass::NextTurn {
            entry.since = Instant::now();
        }
        entry.message.class = class;
        let agent = entry.message.agent.clone();
        drop(queue);
        if agent == "root" && class == QueueClass::Interrupt {
            self.control.pause_goal("user")?;
        }
        if class != QueueClass::NextTurn {
            self.resume_discussion(&agent);
        }
        self.control.queue_changed();
        self.wake_queue_turn();
        Ok(())
    }
    pub fn unqueue(&self, id: u64) -> Result<Option<(QueuedMessage, usize)>, EngineError> {
        self.control.check_owner()?;
        let mut queue = self.control.queue.lock().unwrap();
        let Some(index) = queue.entries.iter().position(|e| e.message.id == id) else {
            return Ok(None);
        };
        let entry = queue.entries.remove(index);
        drop(queue);
        self.control.queue_changed();
        Ok(Some((entry.message, index)))
    }
    pub(crate) fn wake_queue_turn(&self) {
        if self.is_active() || !self.control.has_queued("root", true) {
            return;
        }
        let mut events = self.launch(crate::Action::Queued);
        tokio::spawn(async move { while events.recv().await.is_some() {} });
    }
}
impl Control {
    fn queue_changed(&self) {
        self.emit(EngineEvent::QueueChanged);
        self.changed.notify_waiters();
    }
    pub(crate) fn has_queued(&self, agent: &str, next_turn: bool) -> bool {
        self.queue.lock().unwrap().entries.iter().any(|e| {
            e.message.agent == agent && (next_turn || e.message.class != QueueClass::NextTurn)
        })
    }
    /// Waits for `agent`'s context slot. A message for it stops it yielding to its
    /// descendants for the rest of its run.
    pub(crate) async fn acquire_boundary(
        &self,
        agent: &str,
        cancel: &CancellationToken,
    ) -> Result<(), EngineError> {
        let acquire = self.scheduler.acquire(agent, cancel);
        tokio::pin!(acquire);
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.has_queued(agent, false) {
                self.scheduler.go_ahead(agent);
            }
            tokio::select! {
                biased;
                result = &mut acquire => return result,
                _ = &mut changed => {},
            }
        }
    }
    pub(crate) fn has_interrupt(&self, agent: &str) -> bool {
        self.queue
            .lock()
            .unwrap()
            .entries
            .iter()
            .any(|e| e.message.agent == agent && e.message.class == QueueClass::Interrupt)
    }
    /// When, and why, a foreground run of `agent` moves to the background; `task` for a `task` call.
    pub(crate) fn background_deadline(
        &self,
        agent: &str,
        started: Instant,
        config: &code_config::Config,
        task: bool,
    ) -> Option<(Instant, &'static str)> {
        if self.scope_service_needed(agent) {
            return Some((Instant::now(), "scope request"));
        }
        if self.has_interrupt(agent) {
            return Some((Instant::now(), "interrupt"));
        }
        let since = self
            .queue
            .lock()
            .unwrap()
            .entries
            .iter()
            .filter(|e| e.message.agent == agent && e.message.class == QueueClass::Steer)
            .map(|e| e.since)
            .min();
        // Root has nothing of its own to finish while it waits for children.
        if task && agent == "root" && since.is_some() {
            return Some((Instant::now(), INTERRUPTED));
        }
        let mailbox = self.mail_since.lock().unwrap().get(agent).copied();
        since.into_iter().chain(mailbox).min().and_then(|since| {
            Some((
                std::cmp::max(
                    started.checked_add(Duration::from_secs(config.steer_background_secs))?,
                    since.checked_add(Duration::from_secs(config.steer_min_wait_secs))?,
                ),
                "steer",
            ))
        })
    }
    fn deliver_queue(&self, agent: &str, next_turn: bool) -> Result<(), EngineError> {
        let mut queue = self.queue.lock().unwrap();
        let mut changed = false;
        let mut index = 0;
        while index < queue.entries.len() {
            let m = &queue.entries[index].message;
            if m.agent != agent || (!next_turn && m.class == QueueClass::NextTurn) {
                index += 1;
                continue;
            }
            if self.discussing(agent) {
                self.commit(
                    agent,
                    HistoryEvent::DiscussionResumed {
                        asker: agent.into(),
                    },
                )?;
                self.changed.notify_waiters();
            }
            // User input is canonical at delivery, never while it is held/editable.
            self.commit(
                agent,
                HistoryEvent::User {
                    text: m.text.clone(),
                    attachments: m.attachments.clone(),
                },
            )?;
            self.emit(EngineEvent::QueuedMessageDelivered { message: m.clone() });
            queue.entries.remove(index);
            changed = true;
        }
        drop(queue);
        if changed {
            self.queue_changed();
        }
        Ok(())
    }
}
impl State {
    pub(crate) fn deliver_queue(&self, next_turn: bool) -> Result<(), EngineError> {
        self.control.deliver_queue(&self.agent_id, next_turn)
    }
}
