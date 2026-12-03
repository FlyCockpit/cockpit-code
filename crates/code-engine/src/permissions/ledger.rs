//! Reading the user's messages into the approval ledger, with the safety model.
use super::Clock;
use crate::{
    ApprovalEntry, Control, LedgerChange, Session,
    approval_ledger::{Reading, SYSTEM},
    schema::{EngineError, HistoryEvent},
    user_words::UserWords,
};
use code_config::PermissionMode;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// Why an action may not use the one-time permissions its review named.
pub(crate) enum OnceRefused {
    /// The ledger or the user's messages changed since the review: review again.
    Stale,
    Refused(String),
}
/// The reading of the user's messages for the approval ledger.
#[derive(Default)]
pub(crate) struct WordsReader {
    /// Ends this reading; `None` while nothing reads.
    pub(super) reading: Option<CancellationToken>,
    /// The reviews that wait for it.
    waiting: usize,
    /// It started when the user spoke and holds up nobody: it reads on alone.
    eager: bool,
    /// The user spoke while a stopped reading wound down: read on after it.
    restart: bool,
    /// It stopped because the last review waiting for it ran out of time, rather
    /// than because it was cancelled.
    late: bool,
    /// What a stopped reading had read of a message.
    pub(super) progress: Option<Progress>,
    /// Since when the reading waits for a model slot; so do the reviews waiting for it.
    pub(super) slot_wait: Option<tokio::time::Instant>,
    /// The clocks of the reviews waiting for it: its waits for a slot are theirs.
    followers: Vec<Arc<Clock>>,
}
impl WordsReader {
    /// The reading's wait for a slot began at `since`, or ended.
    fn slot_wait(&mut self, since: Option<tokio::time::Instant>) {
        self.slot_wait = since;
        for clock in &self.followers {
            match since {
                Some(since) => clock.begin(since),
                None => clock.end(),
            }
        }
    }
}
/// How far a message is read, for the reading that takes it up again.
pub(super) struct Progress {
    message: String,
    done: usize,
    entries: Vec<ApprovalEntry>,
    /// Readings stopped before they read any more of it.
    pub(super) stalls: u32,
}
/// A message whose reading stopped this often without getting further, each time
/// because the reviews waiting for it ran out of time, is kept unread: no review
/// can wait for it.
const STALLS: u32 = 2;
impl Progress {
    /// Keeps what `message` has read, whatever became of the call that read it: a
    /// part may finish as its reading is stopped, or while it winds down. Whether
    /// it got further.
    fn keep(&mut self, message: &Reading) -> bool {
        let (done, entries) = message.progress();
        if done <= self.done {
            return false;
        }
        (self.done, self.entries, self.stalls) = (done, entries, 0);
        true
    }
}
impl WordsReader {
    fn progress(&mut self, words: &UserWords) -> &mut Progress {
        let progress = self.progress.take().filter(|p| p.message == words.message);
        self.progress.insert(progress.unwrap_or(Progress {
            message: words.message.clone(),
            done: 0,
            entries: Vec::new(),
            stalls: 0,
        }))
    }
}
/// A review that waits for the user's messages. When the last one gives up, a
/// reading that only they needed stops, for it may hold the model's only slot; its
/// message stays unread for the next review.
/// The reading's waits for a model slot are the review's from now on, whenever the
/// review is polled.
struct Waiting<'a> {
    reader: &'a Mutex<WordsReader>,
    /// When the review gives up waiting.
    clock: &'a Arc<Clock>,
}
impl<'a> Waiting<'a> {
    fn new(reader: &'a Mutex<WordsReader>, clock: &'a Arc<Clock>) -> Self {
        let mut words = reader.lock().unwrap();
        words.waiting += 1;
        if words.slot_wait.is_some() {
            clock.begin(tokio::time::Instant::now());
        }
        words.followers.push(clock.clone());
        drop(words);
        Self { reader, clock }
    }
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut reader = self.reader.lock().unwrap();
        reader.waiting -= 1;
        // Late while it still waits with the reading: it may have run out of time
        // for slots.
        let late = self.clock.is_over();
        reader.followers.retain(|c| !Arc::ptr_eq(c, self.clock));
        if reader.slot_wait.is_some() {
            self.clock.end();
        }
        // Only the review that stops it says why.
        if reader.waiting == 0
            && !reader.eager
            && let Some(reading) = reader.reading.as_ref().filter(|r| !r.is_cancelled())
        {
            reading.cancel();
            reader.late = late;
        }
    }
}
impl Control {
    fn ledger_change(&self, change: LedgerChange) -> Result<(), EngineError> {
        self.commit("root", HistoryEvent::ApprovalLedger { change })?;
        self.changed.notify_waiters();
        Ok(())
    }
    /// A new message: reads it now where that cannot hold up anyone's model call,
    /// otherwise the first review that needs it does.
    pub(crate) fn user_spoke(self: &Arc<Self>) {
        let id = crate::exclusive::safety(&self.journal.lock().unwrap().settings);
        let store = self.config.lock().unwrap().clone();
        if super::safety_model(&store, id.as_deref()).is_ok_and(|m| self.reads_alone(&m)) {
            self.read_user_words(true);
        }
    }
    /// Whether reading with `model` may go on while no review waits: it cannot
    /// hold up a model call, and reviews will need what it reads.
    fn reads_alone(&self, model: &crate::model::Model) -> bool {
        let mode = self.journal.lock().unwrap().settings.mode;
        let mode = mode.unwrap_or(self.config.lock().unwrap().config().permissions.mode);
        let auto = matches!(mode, PermissionMode::Auto | PermissionMode::Unattended);
        auto && model.context_limits() == (None, None)
    }
    /// `eager`: nobody waits for it.
    fn read_user_words(self: &Arc<Self>, eager: bool) {
        let mut work = self.title_work.lock().unwrap();
        let mut reader = self.reading_words.lock().unwrap();
        let stopped = work.closing || work.cancel.is_cancelled();
        if stopped || self.journal.lock().unwrap().unread_words().is_none() {
            return;
        }
        if let Some(reading) = &reader.reading {
            // One that was stopped finishes first, then a waiting review asks again.
            if reading.is_cancelled() {
                reader.restart |= eager;
            } else {
                reader.eager |= eager;
            }
            return;
        }
        let cancel = work.cancel.child_token();
        reader.reading = Some(cancel.clone());
        reader.eager = eager;
        reader.restart = false;
        reader.late = false;
        let control = self.clone();
        work.tasks.retain(|task| !task.is_finished());
        work.tasks.push(tokio::spawn(async move {
            loop {
                let next = {
                    let mut reader = control.reading_words.lock().unwrap();
                    let unread = control.journal.lock().unwrap().unread_words().cloned();
                    match unread {
                        Some(next) if !cancel.is_cancelled() => next,
                        _ => {
                            reader.reading = None;
                            break;
                        }
                    }
                };
                let read = control.read_words(&next, &cancel).await;
                let stalled = {
                    let mut reader = control.reading_words.lock().unwrap();
                    reader.progress(&next).stalls >= STALLS
                };
                let closing = || {
                    let work = control.title_work.lock().unwrap();
                    work.closing || work.cancel.is_cancelled()
                };
                let change = match read {
                    _ if cancel.is_cancelled() && (!stalled || closing()) => continue,
                    _ if cancel.is_cancelled() => LedgerChange::Unread {
                        entry: ApprovalEntry::unread(
                            &next,
                            "reading it took longer than a review could wait".into(),
                        ),
                    },
                    Ok(entries) => LedgerChange::Read {
                        message: next.message.clone(),
                        entries,
                    },
                    Err(e) => LedgerChange::Unread {
                        entry: ApprovalEntry::unread(&next, e.message),
                    },
                };
                let done = control.ledger_change(change);
                let mut reader = control.reading_words.lock().unwrap();
                reader.progress = None;
                if done.is_err() {
                    reader.reading = None;
                    break;
                }
            }
            let restart = std::mem::take(&mut control.reading_words.lock().unwrap().restart);
            control.changed.notify_waiters();
            if restart {
                control.read_user_words(true);
            }
        }));
    }
    /// Reads one message with the safety model. Each call is retried once, within
    /// one review deadline.
    pub(super) async fn read_words(
        self: &Arc<Self>,
        words: &UserWords,
        cancel: &CancellationToken,
    ) -> Result<Vec<ApprovalEntry>, EngineError> {
        let store = self.config.lock().unwrap().clone();
        let (id, session) = {
            let j = self.journal.lock().unwrap();
            (crate::exclusive::safety(&j.settings), j.header.id.clone())
        };
        // Without a model nothing was tried: the message waits, and the reviews
        // that need it fail as without a model.
        let Ok(model) = super::safety_model(&store, id.as_deref()) else {
            cancel.cancel();
            return Err(EngineError::cancelled());
        };
        // The model or the mode may have changed since the reading started: if it
        // can now hold up a model call, it reads only while a review waits.
        let alone = self.reads_alone(&model);
        {
            let mut reader = self.reading_words.lock().unwrap();
            reader.eager &= alone;
            if !reader.eager && reader.waiting == 0 {
                cancel.cancel();
                return Err(EngineError::cancelled());
            }
        }
        // Taken up where a stopped reading left it.
        let mut message = {
            let mut reader = self.reading_words.lock().unwrap();
            let progress = reader.progress(words);
            Reading::resume(words, progress.done, progress.entries.clone())
        };
        let mut further = false;
        while let Some(text) = message.request() {
            let event = HistoryEvent::User {
                text,
                attachments: vec![],
            };
            let mut request =
                model.prepare(SYSTEM, &[], &[event], &format!("{session}:approvals"))?;
            request.session_id = session.clone();
            request.agent_id = "root".into();
            request.kind = "safety".into();
            let stop = cancel.child_token();
            let control = self.clone();
            let clock = Clock::for_review(store.config()).telling(move |since| {
                control.reading_words.lock().unwrap().slot_wait(since);
                control.changed.notify_waiters();
            });
            let reading = async {
                let mut result = Err(EngineError::cancelled());
                for _ in 0..2 {
                    // Ledger entries are stored under root, but this reader is
                    // session work: acquiring its slot must not start a root turn
                    // or yield any agent's reservation through a parent link.
                    let completion = async {
                        let waiting = clock.slot_wait();
                        let _slot = self.scheduler.review_detached(&model, &stop).await?;
                        drop(waiting);
                        self.auxiliary_unscheduled(&model, &request, &stop).await
                    };
                    result = match completion.await {
                        Ok(done) if done.status.executable() && done.tool_calls.is_empty() => {
                            message.answer(&done.text).map_err(EngineError::bad)
                        }
                        Ok(_) => Err(EngineError::bad("the answer is incomplete")),
                        Err(e) => Err(e),
                    };
                    if result.is_ok() || stop.is_cancelled() {
                        break;
                    }
                }
                result
            };
            let read = super::bounded(reading, cancel, &stop, &clock).await;
            let mut reader = self.reading_words.lock().unwrap();
            // Out of time while other reviews still wait: stopped as if the last
            // one gave up, so overlapping reviews change nothing.
            if matches!(&read, Err(e) if e.is::<super::TimedOut>()) && !reader.eager {
                cancel.cancel();
                reader.late = true;
            }
            let late = reader.late;
            let progress = reader.progress(words);
            further |= progress.keep(&message);
            if cancel.is_cancelled() {
                progress.stalls += u32::from(!further && late);
                return Err(EngineError::cancelled());
            }
            read.map_err(|e| EngineError::bad(e.to_string()))??;
        }
        Ok(message.finish())
    }
    /// Lets one action of `op` use the one-time permissions `ids`, which its review
    /// named when the ledger was at `stamp`: all of them or none, once.
    pub(super) fn use_once(
        &self,
        ids: &[String],
        op: &super::PreparedOperation,
        stamp: (u64, u64),
    ) -> Result<(), OnceRefused> {
        let mut journal = self.journal.lock().unwrap();
        // The review did not see what changed since.
        if journal.approval_stamp() != stamp || journal.unread_words().is_some() {
            return Err(OnceRefused::Stale);
        }
        // A private chat beside the agent uses none of it.
        let usable: Vec<&str> = journal
            .usable_once(&op.agent_id)
            .iter()
            .filter(|_| !op.in_chat)
            .map(|e| e.id.as_str())
            .collect();
        // A standing permission is no one-time one to use up.
        let standing = journal.standing_permissions();
        let mut named: Vec<&String> = ids.iter().filter(|id| !standing.contains(id)).collect();
        named.sort();
        named.dedup();
        if !named.iter().all(|id| usable.contains(&id.as_str())) {
            return Err(OnceRefused::Refused(
                "a one-time permission its review rests on is used, expired or not this agent's"
                    .into(),
            ));
        }
        if named.is_empty() {
            return Ok(());
        }
        let change = LedgerChange::Used {
            ids: named.into_iter().cloned().collect(),
            agent: op.agent_id.clone(),
            tool: op.call.name.clone(),
        };
        let appended = journal.append("root", HistoryEvent::ApprovalLedger { change });
        drop(journal);
        let committed = self.committed(
            "root",
            appended.map_err(|e| EngineError::bad(e.to_string())),
        );
        self.changed.notify_waiters();
        committed.map(|_| ()).map_err(|e| {
            OnceRefused::Refused(format!("its use could not be recorded: {}", e.message))
        })
    }
    /// Waits until every message the user sent is read, for a review that gives
    /// up when `clock` runs out.
    pub(crate) async fn read_ledger(
        self: &Arc<Self>,
        clock: &Arc<Clock>,
    ) -> Result<(), EngineError> {
        let _waiting = Waiting::new(&self.reading_words, clock);
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            self.check_owner()?;
            if self.journal.lock().unwrap().unread_words().is_none() {
                return Ok(());
            }
            let store = self.config.lock().unwrap().clone();
            let id = crate::exclusive::safety(&self.journal.lock().unwrap().settings);
            if let Err(e) = super::safety_model(&store, id.as_deref()) {
                return Err(EngineError::bad(e.to_string()));
            }
            self.read_user_words(false);
            changed.await;
        }
    }
}
impl Session {
    /// What the user allowed and ruled out in this session, oldest first, with the
    /// entries that ended.
    pub fn approval_ledger(&self) -> Vec<ApprovalEntry> {
        self.control.journal.lock().unwrap().approvals()
    }
    /// Ends a permission or restriction, from the next review on. The same words
    /// said again later count again.
    pub fn revoke_approval(&self, id: &str) -> Result<(), EngineError> {
        self.control.check_owner()?;
        let all = self.approval_ledger();
        let Some(entry) = all.iter().find(|e| e.id == id && e.ended.is_none()) else {
            return Err(EngineError::bad("no such approval, or it already ended"));
        };
        self.control.ledger_change(LedgerChange::Revoked {
            id: id.into(),
            restriction: entry.restriction,
            quote: entry.quote.clone(),
            agent: entry.agent.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_stopped_reading_read_is_kept() {
        let text = format!("{}\n\nYou may push.", "filler ".repeat(8 * 1024));
        let words = UserWords {
            message: "m".into(),
            sequence: 1,
            agent: "root".into(),
            time: "t".into(),
            text,
        };
        let mut reader = WordsReader::default();
        let progress = reader.progress(&words);
        progress.stalls = 1;
        let mut message = Reading::resume(&words, 0, vec![]);
        assert!(!progress.keep(&message));
        assert_eq!(progress.stalls, 1);
        // The first part was answered, however the call that read it ended.
        message
            .answer(r#"{"permissions":[],"restrictions":[]}"#)
            .unwrap();
        assert!(message.request().is_some());
        assert!(progress.keep(&message));
        assert_eq!((progress.done, progress.stalls), (message.progress().0, 0));
        assert!(!progress.keep(&message));
    }
}
