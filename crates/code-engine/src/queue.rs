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
/// A `/compact` held until root's turn ends; it runs before any queued message.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QueuedCompaction {
    pub focus: Option<String>,
    /// The model root switches to once the compaction is done.
    pub model: Option<String>,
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
    compaction: Option<QueuedCompaction>,
    /// The model to switch to after the compaction that runs now.
    switch: Option<String>,
    /// A compaction took root mail that no turn has answered yet.
    mail_taken: bool,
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
        // The user wrote to the agent: what they allowed it for one time ends now,
        // not only when the message is delivered.
        self.control.user_prompted(agent, "")?;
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
    /// Compacts root, now if it is idle (`true`), else when its turn ends. A second call
    /// while one is queued replaces what it names.
    pub fn queue_compaction(
        &self,
        focus: Option<String>,
        model: Option<String>,
    ) -> Result<bool, EngineError> {
        self.control.check_owner()?;
        // A focus is the user's word on root's work: what they allowed it for one time ends.
        if focus.is_some() {
            self.control.user_prompted("root", "")?;
        }
        {
            let coordinator = self.coordinator.lock().unwrap();
            if coordinator.closing {
                return Err(EngineError::bad("session is closing"));
            }
            if coordinator.active.as_ref().is_some_and(|t| t.compaction) {
                return Err(EngineError::bad("a compaction is already running"));
            }
            let mut queue = self.control.queue.lock().unwrap();
            let held = queue.compaction.get_or_insert_default();
            held.focus = focus.or(held.focus.take());
            held.model = model.or(held.model.take());
        }
        self.control.changed.notify_waiters();
        self.wake_queue_turn();
        // Under the queue's lock, so that it cannot be reported after its start.
        let queue = self.control.queue.lock().unwrap();
        if let Some(compaction) = queue.compaction.clone() {
            self.control
                .emit(EngineEvent::CompactionQueued { compaction });
        }
        Ok(queue.compaction.is_none())
    }
    /// Drops the queued compaction; `false` without one.
    pub fn drop_compaction(&self) -> bool {
        self.control.drop_compaction()
    }
    /// Starts what waits for an idle root.
    pub(crate) fn wake_queue_turn(&self) {
        let mut events = self.launch(crate::Action::Wake);
        tokio::spawn(async move { while events.recv().await.is_some() {} });
    }
    /// Ends a compaction's turn: applies the model switch that came with it.
    pub(crate) async fn finish_compaction(&self, done: bool, cancel: &CancellationToken) {
        let Some(model) = self.control.queue.lock().unwrap().switch.clone() else {
            return;
        };
        if done && !cancel.is_cancelled() {
            let ready = tokio::select! {
                ready = self.await_model(&model) => ready,
                _ = cancel.cancelled() => Ok(()),
            };
            // A cancel takes this lock, so it comes before the switch or after it.
            let _coordinator = self.coordinator.lock().unwrap();
            let switched = match ready {
                Ok(()) if cancel.is_cancelled() => Ok(()),
                Ok(()) => self.select_model(model, true),
                Err(error) => Err(error),
            };
            if let Err(error) = switched {
                self.control.emit(EngineEvent::Error { error });
            }
        }
        self.control.queue.lock().unwrap().switch = None;
    }
}
impl Control {
    pub(crate) fn compaction_queued(&self) -> bool {
        self.queue.lock().unwrap().compaction.is_some()
    }
    pub(crate) fn drop_compaction(&self) -> bool {
        let mut queue = self.queue.lock().unwrap();
        let Some(compaction) = queue.compaction.take() else {
            return false;
        };
        self.emit(EngineEvent::CompactionDropped { compaction });
        drop(queue);
        self.changed.notify_waiters();
        true
    }
    /// Takes the queued compaction for the turn that starts now.
    fn start_compaction(&self) -> Option<QueuedCompaction> {
        let mut queue = self.queue.lock().unwrap();
        let compaction = queue.compaction.take()?;
        queue.switch = compaction.model.clone();
        self.emit(EngineEvent::CompactionStarted {
            compaction: compaction.clone(),
        });
        Some(compaction)
    }
    /// Takes what an idle root does next: the compaction, then messages, then its goal.
    pub(crate) fn take_waiting(&self, goal: bool) -> Option<crate::Action> {
        if let Some(compaction) = self.start_compaction() {
            return Some(crate::Action::Compact(compaction.focus));
        }
        if self.has_queued("root", true) {
            return Some(crate::Action::Queued);
        }
        (goal && self.goal_state().is_some_and(|g| g.executing()))
            .then_some(crate::Action::GoalContinue)
    }
    /// Whether [`Self::take_waiting`] has something.
    pub(crate) fn work_waits(&self, goal: bool) -> bool {
        self.compaction_queued()
            || self.has_queued("root", true)
            || (goal && self.goal_state().is_some_and(|g| g.executing()))
    }
    /// Root mail is in the history, but root has not answered it: it stays pending.
    pub(crate) fn mail_taken(&self) -> bool {
        self.queue.lock().unwrap().mail_taken
    }
    pub(crate) fn set_mail_taken(&self, taken: bool) {
        self.queue.lock().unwrap().mail_taken = taken;
    }
    /// Runs `commit` for a selected model; it replaces the switch a compaction would make.
    /// As that `switch` itself, only while nothing has replaced it.
    pub(crate) fn choose_model(
        &self,
        switch: bool,
        commit: impl FnOnce() -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let mut queue = self.queue.lock().unwrap();
        if switch && queue.switch.is_none() {
            return Ok(());
        }
        commit()?;
        queue.switch = None;
        if let Some(compaction) = &mut queue.compaction {
            compaction.model = None;
        }
        Ok(())
    }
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
    /// Delivers a message the user sent `agent`, with what they typed in it.
    pub(crate) fn user_message(
        &self,
        agent: &str,
        text: String,
        attachments: Vec<Attachment>,
    ) -> Result<(), EngineError> {
        // A message without typed words still counts as one the user sent; so does
        // a root prompt the engine words after the user acted (a goal's draft).
        let words = crate::user_words::typed(&text).unwrap_or_default();
        self.commit_typed(agent, HistoryEvent::User { text, attachments }, Some(words))?;
        Ok(())
    }
    /// The user acted on `agent`'s work, and, with `onward`, on that of its ancestors
    /// (an answer or a report may go on to them): what they allowed for one time ends.
    pub(crate) fn user_acted(
        self: &Arc<Self>,
        agent: &str,
        onward: bool,
    ) -> Result<(), EngineError> {
        let mut agents = vec![agent.to_owned()];
        if onward {
            let j = self.journal.lock().unwrap();
            agents.extend(j.ancestors(agent).map(str::to_owned));
        }
        // Each of them, whatever becomes of the others; one that cannot be recorded
        // ends all the same in this session.
        let mut result = Ok(());
        for agent in agents {
            if let Err(error) = self.user_prompted(&agent, "") {
                self.journal.lock().unwrap().user_acted_unrecorded(&agent);
                result = result.and(Err(error));
            }
        }
        result
    }
    /// What the user shared from or answered in the terminal `id` goes to its agent:
    /// what they allowed it for one time ends; with `onward` also its ancestors', as a
    /// closed terminal's answer goes on to them once the agent finished.
    pub(crate) fn user_answered_terminal(
        self: &Arc<Self>,
        id: &str,
        onward: bool,
    ) -> Result<(), EngineError> {
        let agent = self
            .terminals
            .infos
            .lock()
            .unwrap()
            .get(id)
            .map(|i| i.agent_id.clone());
        agent.map_or(Ok(()), |agent| self.user_acted(&agent, onward))
    }
    /// Records what the user typed to `agent` where no user message delivers it.
    pub(crate) fn user_prompted(
        self: &Arc<Self>,
        agent: &str,
        text: &str,
    ) -> Result<(), EngineError> {
        // Also without typed words, the user sent the agent something.
        let words = crate::user_words::typed(text).unwrap_or_default();
        let spoke = !words.is_empty();
        self.commit_typed(agent, HistoryEvent::UserSpoke, Some(words))?;
        if spoke {
            self.user_spoke();
        }
        Ok(())
    }
    /// `false`: root's next-turn messages wait, because a compaction goes first.
    fn deliver_queue(self: &Arc<Self>, agent: &str, next_turn: bool) -> Result<bool, EngineError> {
        let mut queue = self.queue.lock().unwrap();
        if agent == "root" && next_turn && queue.compaction.is_some() {
            return Ok(false);
        }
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
            self.user_message(agent, m.text.clone(), m.attachments.clone())?;
            self.emit(EngineEvent::QueuedMessageDelivered { message: m.clone() });
            queue.entries.remove(index);
            changed = true;
        }
        drop(queue);
        if changed {
            self.queue_changed();
            self.user_spoke();
        }
        Ok(true)
    }
}
impl State {
    pub(crate) fn deliver_queue(&self, next_turn: bool) -> Result<bool, EngineError> {
        self.control.deliver_queue(&self.agent_id, next_turn)
    }
}
